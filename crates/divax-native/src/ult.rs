//! SceUlt, the user-level thread library, native.
//!
//! On the Vita, ulthreads are cooperative threads multiplexed over a few worker threads, and the
//! library's mutexes, condition variables and queues live in game-provided memory. Here every
//! ulthread is a host thread started by the platform (`kernel::Platform::spawn`) and each object is host
//! state keyed by the guest address of its opaque structure. The objects are thread-safe on the
//! Vita too, so running ulthreads in parallel instead of interleaved keeps the guest's guarantees.
//! The work areas the game allocates for runtimes and pools are accepted and not used.
//!
//! The engine's links to the library are bound here ([`ENGINE`]); the boot layer's import table
//! points at the same functions.

use crate::guest::stack_arg;
use crate::kernel::platform;
use divax_rt::exec::{self, GuestFn, Stop};
use divax_rt::{Cpu, GuestMemory};
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

pub const SCE_ULT_ERROR_NULL: u32 = 0x8057_0001;
pub const SCE_ULT_ERROR_INVALID: u32 = 0x8057_0004;
pub const SCE_ULT_ERROR_PERMISSION: u32 = 0x8057_0005;
pub const SCE_ULT_ERROR_STATE: u32 = 0x8057_0006;
pub const SCE_ULT_ERROR_BUSY: u32 = 0x8057_0007;
pub const SCE_ULT_ERROR_AGAIN: u32 = 0x8057_0008;

struct UltMutex {
    owner: Option<u64>,
}

struct UltCond {
    mutex: u32,
    waiters: u32,
    permits: u32,
}

struct UltQueue {
    data_size: u32,
    capacity: usize,
    items: VecDeque<Vec<u8>>,
}

#[derive(Default)]
struct Ult {
    mutexes: HashMap<u32, UltMutex>,
    conds: HashMap<u32, UltCond>,
    queues: HashMap<u32, UltQueue>,
    /// Queue data pools: address → how many entries they hold.
    data_pools: HashMap<u32, u32>,
    /// Ulthreads by the address of their structure: `None` while running, then the exit status.
    threads: HashMap<u32, Option<u32>>,
}

fn ult() -> &'static (Mutex<Ult>, Condvar) {
    static ULT: OnceLock<(Mutex<Ult>, Condvar)> = OnceLock::new();
    ULT.get_or_init(Default::default)
}

fn lock() -> MutexGuard<'static, Ult> {
    ult().0.lock().unwrap_or_else(|e| e.into_inner())
}

/// Block until `ready` holds, with the state locked.
fn wait(mut ready: impl FnMut(&mut Ult) -> bool) -> MutexGuard<'static, Ult> {
    let cv = &ult().1;
    let mut guard = lock();
    let started = std::time::Instant::now();
    let mut reported = false;
    while !ready(&mut guard) {
        let (next, timed) = cv
            .wait_timeout(guard, std::time::Duration::from_secs(3))
            .unwrap_or_else(|e| e.into_inner());
        guard = next;
        if timed.timed_out() && !reported && started.elapsed() >= std::time::Duration::from_secs(3)
        {
            reported = true;
            eprintln!(
                "[native] {} has waited 3 s: Ult condition/queue",
                std::thread::current().name().unwrap_or("?")
            );
        }
    }
    guard
}

fn notify() {
    ult().1.notify_all();
}

/// Who owns an ult mutex: one id per host thread.
fn me() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    thread_local! {
        static ID: Cell<u64> = const { Cell::new(0) };
    }
    ID.with(|id| {
        if id.get() == 0 {
            id.set(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        }
        id.get()
    })
}

// ---- runtimes, pools, option parameters ---------------------------------------------------

/// `sceUlt*GetWorkAreaSize(...)`: the game allocates this much and passes it to the create call.
pub fn work_area_size(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (a, b) = (cpu.r[0], cpu.r[1]);
    cpu.r[0] = 0x100 + a.saturating_mul(0x100) + b.saturating_mul(0x40);
}

/// `sceUltQueueDataResourcePoolGetWorkAreaSize(numData, dataSize, numQueueObject)`.
pub fn queue_data_pool_work_area_size(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (count, size, queues) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    cpu.r[0] = 0x100 + count.saturating_mul(size.next_multiple_of(8)) + queues.saturating_mul(0x40);
}

/// Creates and destroys of objects this layer keeps nothing for (runtimes, waiting queue pools),
/// and option parameter initializers: the structure is the game's, zero means success.
pub fn accept(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = if cpu.r[0] == 0 { SCE_ULT_ERROR_NULL } else { 0 };
}

/// `_sceUltQueueDataResourcePoolCreate(pool, name, numData, dataSize, numQueueObject,
/// waitingQueuePool, workArea, opt, buildVersion)`.
pub fn queue_data_pool_create(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (pool, count) = (cpu.r[0], cpu.r[2]);
    if pool == 0 {
        cpu.r[0] = SCE_ULT_ERROR_NULL;
        return;
    }
    lock().data_pools.insert(pool, count);
    cpu.r[0] = 0;
}

pub fn queue_data_pool_destroy(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = lock().data_pools.remove(&cpu.r[0]).is_some();
    cpu.r[0] = if found { 0 } else { SCE_ULT_ERROR_INVALID };
}

// ---- ulthreads -----------------------------------------------------------------------------

/// `_sceUltUlthreadCreate(SceUltUlthread *ulthread, const char *name, int (*entry)(SceUInt32),
/// SceUInt32 arg, void *context, SceSize sizeContext, runtime, opt, buildVersion)`: the context
/// is the ulthread's stack.
pub fn ulthread_create(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (handle, entry, argument) = (cpu.r[0], cpu.r[2], cpu.r[3]);
    let context = stack_arg(cpu, mem, 0);
    let context_size = stack_arg(cpu, mem, 1);
    if handle == 0 || entry == 0 {
        cpu.r[0] = SCE_ULT_ERROR_NULL;
        return;
    }
    let stack_top = if context != 0 && context_size >= 0x400 {
        (context + context_size) & !0xF
    } else {
        match crate::memory::alloc_space(0x10000) {
            Some(base) => base + 0x10000,
            None => {
                cpu.r[0] = SCE_ULT_ERROR_AGAIN;
                return;
            }
        }
    };
    lock().threads.insert(handle, None);
    let done = Box::new(move |status: u32| {
        lock().threads.insert(handle, Some(status));
        notify();
    });
    let name = format!("ulthread 0x{handle:08x}");
    cpu.r[0] = if (platform().spawn)(name, handle, entry, argument, stack_top, done) {
        0
    } else {
        lock().threads.remove(&handle);
        SCE_ULT_ERROR_AGAIN
    };
}

/// `int sceUltUlthreadJoin(SceUltUlthread *ulthread, int32_t *status)`.
pub fn ulthread_join(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (handle, out) = (cpu.r[0], cpu.r[1]);
    if !lock().threads.contains_key(&handle) {
        cpu.r[0] = SCE_ULT_ERROR_INVALID;
        return;
    }
    let status = {
        let mut k = wait(|u| !matches!(u.threads.get(&handle), Some(None)));
        k.threads.remove(&handle).flatten().unwrap_or(0)
    };
    if out != 0 {
        let _ = mem.write_u32(out, status);
    }
    cpu.r[0] = 0;
}

/// `int sceUltUlthreadExit(int32_t status)`.
pub fn ulthread_exit(cpu: &mut Cpu, _: &mut GuestMemory) {
    exec::stop(Stop::ThreadExit { status: cpu.r[0] })
}

pub fn ulthread_yield(cpu: &mut Cpu, _: &mut GuestMemory) {
    std::thread::yield_now();
    cpu.r[0] = 0;
}

// ---- mutexes -------------------------------------------------------------------------------

/// `_sceUltMutexCreate(SceUltMutex *mutex, const char *name, waitingQueuePool, opt, buildVersion)`.
pub fn mutex_create(cpu: &mut Cpu, _: &mut GuestMemory) {
    let handle = cpu.r[0];
    if handle == 0 {
        cpu.r[0] = SCE_ULT_ERROR_NULL;
        return;
    }
    lock().mutexes.insert(handle, UltMutex { owner: None });
    cpu.r[0] = 0;
}

pub fn mutex_destroy(cpu: &mut Cpu, _: &mut GuestMemory) {
    let mut u = lock();
    cpu.r[0] = match u.mutexes.get(&cpu.r[0]) {
        None => SCE_ULT_ERROR_INVALID,
        Some(m) if m.owner.is_some() => SCE_ULT_ERROR_BUSY,
        Some(_) => {
            u.mutexes.remove(&cpu.r[0]);
            0
        }
    };
}

pub fn mutex_lock(cpu: &mut Cpu, _: &mut GuestMemory) {
    let handle = cpu.r[0];
    let me = me();
    match lock().mutexes.get(&handle).map(|m| m.owner) {
        None => {
            cpu.r[0] = SCE_ULT_ERROR_INVALID;
            return;
        }
        Some(Some(owner)) if owner == me => {
            cpu.r[0] = SCE_ULT_ERROR_PERMISSION;
            return;
        }
        Some(_) => {}
    }
    let mut u = wait(|u| u.mutexes.get(&handle).is_none_or(|m| m.owner.is_none()));
    cpu.r[0] = match u.mutexes.get_mut(&handle) {
        Some(m) => {
            m.owner = Some(me);
            0
        }
        None => SCE_ULT_ERROR_INVALID,
    };
}

pub fn mutex_try_lock(cpu: &mut Cpu, _: &mut GuestMemory) {
    let me = me();
    let mut u = lock();
    cpu.r[0] = match u.mutexes.get_mut(&cpu.r[0]) {
        None => SCE_ULT_ERROR_INVALID,
        Some(m) if m.owner.is_some() => SCE_ULT_ERROR_BUSY,
        Some(m) => {
            m.owner = Some(me);
            0
        }
    };
}

fn unlock_mutex(u: &mut Ult, handle: u32) -> u32 {
    let me = me();
    match u.mutexes.get_mut(&handle) {
        None => SCE_ULT_ERROR_INVALID,
        Some(m) if m.owner != Some(me) => SCE_ULT_ERROR_PERMISSION,
        Some(m) => {
            m.owner = None;
            0
        }
    }
}

pub fn mutex_unlock(cpu: &mut Cpu, _: &mut GuestMemory) {
    let code = unlock_mutex(&mut lock(), cpu.r[0]);
    notify();
    cpu.r[0] = code;
}

// ---- condition variables ------------------------------------------------------------------

/// `_sceUltConditionVariableCreate(SceUltConditionVariable *cv, const char *name, SceUltMutex
/// *mutex, opt, buildVersion)`.
pub fn cond_create(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (handle, mutex) = (cpu.r[0], cpu.r[2]);
    if handle == 0 || mutex == 0 {
        cpu.r[0] = SCE_ULT_ERROR_NULL;
        return;
    }
    lock().conds.insert(
        handle,
        UltCond {
            mutex,
            waiters: 0,
            permits: 0,
        },
    );
    cpu.r[0] = 0;
}

pub fn cond_destroy(cpu: &mut Cpu, _: &mut GuestMemory) {
    let mut u = lock();
    cpu.r[0] = match u.conds.get(&cpu.r[0]) {
        None => SCE_ULT_ERROR_INVALID,
        Some(c) if c.waiters > 0 => SCE_ULT_ERROR_BUSY,
        Some(_) => {
            u.conds.remove(&cpu.r[0]);
            0
        }
    };
}

/// `int sceUltConditionVariableWait(cv)`: releases the condition's mutex, waits for a signal,
/// and takes the mutex again.
pub fn cond_wait(cpu: &mut Cpu, _: &mut GuestMemory) {
    let handle = cpu.r[0];
    let me = me();
    let mutex = {
        let mut u = lock();
        let Some(mutex) = u.conds.get(&handle).map(|c| c.mutex) else {
            cpu.r[0] = SCE_ULT_ERROR_INVALID;
            return;
        };
        let code = unlock_mutex(&mut u, mutex);
        if code != 0 {
            cpu.r[0] = code;
            return;
        }
        if let Some(c) = u.conds.get_mut(&handle) {
            c.waiters += 1;
        }
        mutex
    };
    notify();
    let mut u = wait(|u| {
        let signalled = u.conds.get(&handle).is_none_or(|c| c.permits > 0);
        let free = u.mutexes.get(&mutex).is_none_or(|m| m.owner.is_none());
        signalled && free
    });
    if let Some(c) = u.conds.get_mut(&handle) {
        c.permits -= 1;
        c.waiters -= 1;
    }
    if let Some(m) = u.mutexes.get_mut(&mutex) {
        m.owner = Some(me);
    }
    cpu.r[0] = 0;
}

fn signal(cpu: &mut Cpu, all: bool) {
    let mut u = lock();
    cpu.r[0] = match u.conds.get_mut(&cpu.r[0]) {
        None => SCE_ULT_ERROR_INVALID,
        Some(c) => {
            c.permits = if all {
                c.waiters
            } else {
                (c.permits + 1).min(c.waiters)
            };
            0
        }
    };
    drop(u);
    notify();
}

pub fn cond_signal(cpu: &mut Cpu, _: &mut GuestMemory) {
    signal(cpu, false)
}

pub fn cond_signal_all(cpu: &mut Cpu, _: &mut GuestMemory) {
    signal(cpu, true)
}

// ---- queues --------------------------------------------------------------------------------

/// `_sceUltQueueCreate(SceUltQueue *queue, const char *name, SceSize dataSize,
/// waitingQueuePool, queueDataPool, opt, buildVersion)`: holds as many entries as the data pool.
pub fn queue_create(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (handle, data_size) = (cpu.r[0], cpu.r[2]);
    let pool = stack_arg(cpu, mem, 0);
    if handle == 0 || pool == 0 {
        cpu.r[0] = SCE_ULT_ERROR_NULL;
        return;
    }
    let mut u = lock();
    let Some(&capacity) = u.data_pools.get(&pool) else {
        cpu.r[0] = SCE_ULT_ERROR_INVALID;
        return;
    };
    u.queues.insert(
        handle,
        UltQueue {
            data_size,
            capacity: capacity.max(1) as usize,
            items: VecDeque::new(),
        },
    );
    cpu.r[0] = 0;
}

pub fn queue_destroy(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = lock().queues.remove(&cpu.r[0]).is_some();
    notify();
    cpu.r[0] = if found { 0 } else { SCE_ULT_ERROR_INVALID };
}

fn push(cpu: &mut Cpu, mem: &mut GuestMemory, block: bool) {
    let (handle, data) = (cpu.r[0], cpu.r[1]);
    let Some(size) = lock().queues.get(&handle).map(|q| q.data_size) else {
        cpu.r[0] = SCE_ULT_ERROR_INVALID;
        return;
    };
    if data == 0 {
        cpu.r[0] = SCE_ULT_ERROR_NULL;
        return;
    }
    let bytes = mem.read_bytes(data, size).unwrap_or_else(|| {
        exec::stop(Stop::Fault {
            at: cpu.r[14] & !1,
            addr: data,
        })
    });
    let room = |u: &mut Ult| {
        u.queues
            .get(&handle)
            .is_none_or(|q| q.items.len() < q.capacity)
    };
    let mut u = if block {
        wait(room)
    } else {
        let mut u = lock();
        if !room(&mut u) {
            cpu.r[0] = SCE_ULT_ERROR_AGAIN;
            return;
        }
        u
    };
    cpu.r[0] = match u.queues.get_mut(&handle) {
        Some(q) => {
            q.items.push_back(bytes);
            0
        }
        None => SCE_ULT_ERROR_INVALID,
    };
    drop(u);
    notify();
}

fn pop(cpu: &mut Cpu, mem: &mut GuestMemory, block: bool) {
    let (handle, data) = (cpu.r[0], cpu.r[1]);
    if data == 0 {
        cpu.r[0] = SCE_ULT_ERROR_NULL;
        return;
    }
    let ready = |u: &mut Ult| u.queues.get(&handle).is_none_or(|q| !q.items.is_empty());
    let item = {
        let mut u = if block {
            wait(ready)
        } else {
            let mut u = lock();
            if !ready(&mut u) {
                cpu.r[0] = SCE_ULT_ERROR_AGAIN;
                return;
            }
            u
        };
        u.queues.get_mut(&handle).and_then(|q| q.items.pop_front())
    };
    notify();
    match item {
        Some(bytes) => {
            let _ = mem.write_bytes(data, &bytes);
            cpu.r[0] = 0;
        }
        None => cpu.r[0] = SCE_ULT_ERROR_INVALID,
    }
}

pub fn queue_push(cpu: &mut Cpu, mem: &mut GuestMemory) {
    push(cpu, mem, true)
}

pub fn queue_try_push(cpu: &mut Cpu, mem: &mut GuestMemory) {
    push(cpu, mem, false)
}

pub fn queue_pop(cpu: &mut Cpu, mem: &mut GuestMemory) {
    pop(cpu, mem, true)
}

pub fn queue_try_pop(cpu: &mut Cpu, mem: &mut GuestMemory) {
    pop(cpu, mem, false)
}

/// The engine's links to SceUlt.
pub static ENGINE: &[(u32, GuestFn)] = &[
    (0x8144_8860, work_area_size),
    (0x8144_88c0, accept),
    (0x8144_8840, accept),
    (0x8144_88a0, work_area_size),
    (0x8144_8880, accept),
    (0x8144_8910, accept),
    (0x8144_8950, queue_data_pool_work_area_size),
    (0x8144_8830, queue_data_pool_create),
    (0x8144_8810, queue_data_pool_destroy),
    (0x8144_8900, ulthread_create),
    (0x8144_8890, ulthread_join),
    (0x8144_87f0, accept),
    (0x8144_8870, mutex_create),
    (0x8144_8960, mutex_destroy),
    (0x8144_87d0, mutex_lock),
    (0x8144_8930, mutex_try_lock),
    (0x8144_88d0, mutex_unlock),
    (0x8144_8920, cond_create),
    (0x8144_8850, cond_destroy),
    (0x8144_8820, cond_wait),
    (0x8144_88e0, cond_signal),
    (0x8144_8940, cond_signal_all),
    (0x8144_87e0, queue_create),
    (0x8144_8970, queue_destroy),
    (0x8144_88f0, queue_push),
    (0x8144_88b0, queue_try_push),
    (0x8144_8800, queue_try_pop),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_holds_its_pool_size_in_order() {
        let mut mem = GuestMemory::new(0x2000).unwrap();
        let mut c = Cpu::new();
        let (pool, queue, data, out) = (0x100, 0x200, 0x300, 0x400);
        c.r[13] = 0x1f00;
        c.r[0] = pool;
        c.r[2] = 2;
        queue_data_pool_create(&mut c, &mut mem);
        assert_eq!(c.r[0], 0);
        let _ = mem.write_u32(c.r[13], pool);
        (c.r[0], c.r[2]) = (queue, 4);
        queue_create(&mut c, &mut mem);
        assert_eq!(c.r[0], 0);
        for v in [7u32, 8, 9] {
            let _ = mem.write_u32(data, v);
            (c.r[0], c.r[1]) = (queue, data);
            queue_try_push(&mut c, &mut mem);
            let want = if v == 9 { SCE_ULT_ERROR_AGAIN } else { 0 };
            assert_eq!(c.r[0], want, "push {v}");
        }
        for v in [7u32, 8] {
            (c.r[0], c.r[1]) = (queue, out);
            queue_try_pop(&mut c, &mut mem);
            assert_eq!((c.r[0], mem.read_u32(out)), (0, Some(v)));
        }
        (c.r[0], c.r[1]) = (queue, out);
        queue_try_pop(&mut c, &mut mem);
        assert_eq!(c.r[0], SCE_ULT_ERROR_AGAIN);
    }
}
