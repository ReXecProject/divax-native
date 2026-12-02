//! SceThreadmgr and the lightweight synchronisation objects of SceLibKernel, on host threads.
//!
//! Every guest thread is a host thread with its own [`Cpu`] and a view of the shared guest memory.
//! Kernel objects live in one [`Kernel`] behind a mutex, and every wait is a wait on one condition
//! variable that any state change notifies: coarse, but each waiter re-checks exactly its own
//! condition, so it is easy to see that it is right. Error codes are the Vita's (as Vita3K has them).
//!
//! The lightweight mutex and condition variable keep their state here, keyed by the address of
//! the work area the guest passes; the guest-visible work area is left alone.

use crate::hle::{arg, cstr};
use divax_rt::exec::{self, Stop};
use divax_rt::{Cpu, GuestMemory};
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const SCE_KERNEL_ERROR_ILLEGAL_COUNT: u32 = 0x8002_000F;
const SCE_KERNEL_ERROR_WAIT_TIMEOUT: u32 = 0x8002_8005;
const SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID: u32 = 0x8002_8022;
const SCE_KERNEL_ERROR_ILLEGAL_STACK_SIZE: u32 = 0x8002_8024;
const SCE_KERNEL_ERROR_NOT_DORMANT: u32 = 0x8002_8028;
const SCE_KERNEL_ERROR_UNKNOWN_SEMA_ID: u32 = 0x8002_8101;
const SCE_KERNEL_ERROR_SEMA_OVF: u32 = 0x8002_8103;
const SCE_KERNEL_ERROR_UNKNOWN_LW_MUTEX_ID: u32 = 0x8002_8181;
const SCE_KERNEL_ERROR_LW_MUTEX_RECURSIVE: u32 = 0x8002_8182;
const SCE_KERNEL_ERROR_LW_MUTEX_UNLOCK_UDF: u32 = 0x8002_8184;
const SCE_KERNEL_ERROR_LW_MUTEX_FAILED_TO_OWN: u32 = 0x8002_8185;
const SCE_KERNEL_ERROR_LW_MUTEX_NOT_OWNED: u32 = 0x8002_8186;
const SCE_KERNEL_ERROR_LW_COND_ERROR: u32 = 0x8002_81C0;
const LW_MUTEX_ATTR_RECURSIVE: u32 = 0x2;

/// The main thread's UID.
pub const MAIN_THREAD: u32 = 0x4001_0003;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Run {
    Dormant,
    Running,
    Done(u32),
}

struct Thread {
    name: String,
    entry: u32,
    stack_size: u32,
    run: Run,
}

struct LwMutex {
    owner: u32,
    count: u32,
    recursive: bool,
    /// Threads waiting for it, longest first.
    queue: VecDeque<u32>,
}

impl LwMutex {
    /// Give it up. The kernel hands a mutex straight to the thread that has waited longest, so the
    /// thread that released it cannot take it back first. The game relies on this: it sets a flag
    /// under a mutex its worker waits for, releases it, and takes it again to wait for the worker.
    fn release(&mut self) {
        self.count = 0;
        self.owner = self.queue.pop_front().unwrap_or(0);
    }

    /// Take it for `me` if it is free or already `me`'s; else join the queue.
    fn take_or_queue(&mut self, me: u32) -> bool {
        if self.owner == 0 {
            self.owner = me;
        }
        if self.owner != me && !self.queue.contains(&me) {
            self.queue.push_back(me);
        }
        self.owner == me
    }
}

struct LwCond {
    mutex: u32,
    waiters: u32,
    permits: u32,
}

struct Sema {
    count: i32,
    max: i32,
}

#[derive(Default)]
pub struct Kernel {
    threads: HashMap<u32, Thread>,
    lw_mutexes: HashMap<u32, LwMutex>,
    lw_conds: HashMap<u32, LwCond>,
    semas: HashMap<u32, Sema>,
    next_uid: u32,
    /// The guest memory, to give each new thread a view of it.
    memory: Option<GuestMemory>,
}

fn kernel() -> &'static (Mutex<Kernel>, Condvar) {
    static KERNEL: OnceLock<(Mutex<Kernel>, Condvar)> = OnceLock::new();
    KERNEL.get_or_init(|| {
        (
            Mutex::new(Kernel {
                next_uid: 0x0040_0001,
                ..Kernel::default()
            }),
            Condvar::new(),
        )
    })
}

fn lock() -> MutexGuard<'static, Kernel> {
    kernel().0.lock().unwrap_or_else(|e| e.into_inner())
}

fn notify() {
    kernel().1.notify_all();
}

thread_local! {
    static CURRENT: Cell<u32> = const { Cell::new(MAIN_THREAD) };
}

fn current() -> u32 {
    CURRENT.with(Cell::get)
}

/// A view of the guest memory for a new host thread.
pub fn memory_view() -> Option<GuestMemory> {
    lock().memory.as_ref().map(GuestMemory::view)
}

/// Remember the guest memory so threads can be started. Called once at boot.
pub fn init(memory: &GuestMemory) {
    let mut k = lock();
    k.memory = Some(memory.view());
    k.threads.insert(
        MAIN_THREAD,
        Thread {
            name: "main".into(),
            entry: 0,
            stack_size: crate::STACK_SIZE,
            run: Run::Running,
        },
    );
}

impl Kernel {
    fn uid(&mut self) -> u32 {
        let uid = self.next_uid;
        self.next_uid += 2;
        uid
    }
}

/// Wait until `ready` holds or the guest timeout (microseconds at `timeout`, none if 0) runs out.
/// On a timeout the remaining time is written back as 0 and `Err` is returned.
fn wait_until(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    timeout: u32,
    mut ready: impl FnMut(&mut Kernel) -> bool,
) -> Result<MutexGuard<'static, Kernel>, u32> {
    let deadline = if timeout == 0 {
        None
    } else {
        let micros = mem.read_u32(timeout).unwrap_or(0);
        Some(Instant::now() + Duration::from_micros(u64::from(micros)))
    };
    let (_, cv) = kernel();
    let mut guard = lock();
    loop {
        if ready(&mut guard) {
            return Ok(guard);
        }
        match deadline {
            None => guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner()),
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    drop(guard);
                    let _ = mem.write_u32(timeout, 0);
                    let _ = cpu;
                    return Err(SCE_KERNEL_ERROR_WAIT_TIMEOUT);
                }
                guard = cv
                    .wait_timeout(guard, deadline - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
    }
}

// ---- lightweight mutex ------------------------------------------------------------------------

/// `int sceKernelCreateLwMutex(SceKernelLwMutexWork *work, const char *name, unsigned attr,
/// int initCount, const SceKernelLwMutexOptParam *opt)`.
pub fn create_lw_mutex(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (work, attr, init) = (cpu.r[0], cpu.r[2], cpu.r[3]);
    let owner = if init > 0 { current() } else { 0 };
    lock().lw_mutexes.insert(
        work,
        LwMutex {
            owner,
            count: init,
            recursive: attr & LW_MUTEX_ATTR_RECURSIVE != 0,
            queue: VecDeque::new(),
        },
    );
    cpu.r[0] = 0;
}

pub fn delete_lw_mutex(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = lock().lw_mutexes.remove(&cpu.r[0]).is_some();
    notify();
    cpu.r[0] = if found {
        0
    } else {
        SCE_KERNEL_ERROR_UNKNOWN_LW_MUTEX_ID
    };
}

/// `int sceKernelLockLwMutex(work, int lockCount, unsigned int *timeout)`.
pub fn lock_lw_mutex(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (work, count, timeout) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let me = current();
    if count == 0 {
        cpu.r[0] = SCE_KERNEL_ERROR_ILLEGAL_COUNT;
        return;
    }
    {
        let k = lock();
        match k.lw_mutexes.get(&work) {
            None => {
                cpu.r[0] = SCE_KERNEL_ERROR_UNKNOWN_LW_MUTEX_ID;
                return;
            }
            Some(m) if m.owner == me && !m.recursive => {
                cpu.r[0] = SCE_KERNEL_ERROR_LW_MUTEX_RECURSIVE;
                return;
            }
            _ => {}
        }
    }
    let result = wait_until(cpu, mem, timeout, |k| {
        k.lw_mutexes
            .get_mut(&work)
            .is_none_or(|m| m.take_or_queue(me))
    });
    let (mut k, code) = match result {
        Ok(k) => (k, 0),
        Err(code) => (lock(), code),
    };
    cpu.r[0] = match k.lw_mutexes.get_mut(&work) {
        // It may have been handed over just as the wait timed out.
        Some(m) if m.owner == me => {
            m.count += count;
            0
        }
        Some(m) => {
            m.queue.retain(|t| *t != me);
            code
        }
        None => SCE_KERNEL_ERROR_UNKNOWN_LW_MUTEX_ID,
    };
}

pub fn try_lock_lw_mutex(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (work, count) = (cpu.r[0], cpu.r[1]);
    let me = current();
    let mut k = lock();
    cpu.r[0] = match k.lw_mutexes.get_mut(&work) {
        None => SCE_KERNEL_ERROR_UNKNOWN_LW_MUTEX_ID,
        Some(m) if m.owner == 0 || (m.owner == me && m.recursive) => {
            m.owner = me;
            m.count += count;
            0
        }
        Some(_) => SCE_KERNEL_ERROR_LW_MUTEX_FAILED_TO_OWN,
    };
}

pub fn unlock_lw_mutex(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (work, count) = (cpu.r[0], cpu.r[1]);
    let me = current();
    let mut k = lock();
    cpu.r[0] = match k.lw_mutexes.get_mut(&work) {
        None => SCE_KERNEL_ERROR_UNKNOWN_LW_MUTEX_ID,
        Some(m) if m.owner != me => SCE_KERNEL_ERROR_LW_MUTEX_NOT_OWNED,
        Some(m) if count > m.count => SCE_KERNEL_ERROR_LW_MUTEX_UNLOCK_UDF,
        Some(m) => {
            m.count -= count;
            if m.count == 0 {
                m.release();
            }
            0
        }
    };
    drop(k);
    notify();
}

// ---- lightweight condition variable ---------------------------------------------------------

/// `int sceKernelCreateLwCond(SceKernelLwCondWork *work, const char *name, unsigned attr,
/// SceKernelLwMutexWork *mutex, const SceKernelLwCondOptParam *opt)`.
pub fn create_lw_cond(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (work, mutex) = (cpu.r[0], cpu.r[3]);
    lock().lw_conds.insert(
        work,
        LwCond {
            mutex,
            waiters: 0,
            permits: 0,
        },
    );
    cpu.r[0] = 0;
}

pub fn delete_lw_cond(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = lock().lw_conds.remove(&cpu.r[0]).is_some();
    notify();
    cpu.r[0] = if found {
        0
    } else {
        SCE_KERNEL_ERROR_LW_COND_ERROR
    };
}

/// `int sceKernelWaitLwCond(work, unsigned int *timeout)`: release the associated mutex
/// entirely, wait for a signal, then take the mutex back with the count it had.
pub fn wait_lw_cond(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (work, timeout) = (cpu.r[0], cpu.r[1]);
    let me = current();
    let (mutex, saved) = {
        let mut k = lock();
        let Some(mutex) = k.lw_conds.get(&work).map(|c| c.mutex) else {
            cpu.r[0] = SCE_KERNEL_ERROR_LW_COND_ERROR;
            return;
        };
        let Some(m) = k.lw_mutexes.get_mut(&mutex).filter(|m| m.owner == me) else {
            cpu.r[0] = SCE_KERNEL_ERROR_LW_MUTEX_NOT_OWNED;
            return;
        };
        let saved = m.count;
        m.release();
        if let Some(c) = k.lw_conds.get_mut(&work) {
            c.waiters += 1;
        }
        (mutex, saved)
    };
    notify();
    let signalled = wait_until(cpu, mem, timeout, |k| {
        k.lw_conds.get(&work).is_none_or(|c| c.permits > 0)
    });
    let code = match signalled {
        Ok(mut k) => {
            if let Some(c) = k.lw_conds.get_mut(&work) {
                c.permits -= 1;
                c.waiters -= 1;
            }
            0
        }
        Err(code) => {
            if let Some(c) = lock().lw_conds.get_mut(&work) {
                c.waiters -= 1;
            }
            code
        }
    };
    // Re-acquire the mutex whatever happened, as the caller expects to hold it.
    let mut k = wait_until(cpu, mem, 0, |k| {
        k.lw_mutexes
            .get_mut(&mutex)
            .is_none_or(|m| m.take_or_queue(me))
    })
    .unwrap_or_else(|_| lock());
    if let Some(m) = k.lw_mutexes.get_mut(&mutex) {
        m.owner = me;
        m.count = saved;
    }
    cpu.r[0] = code;
}

pub fn signal_lw_cond(cpu: &mut Cpu, _: &mut GuestMemory) {
    let mut k = lock();
    cpu.r[0] = match k.lw_conds.get_mut(&cpu.r[0]) {
        Some(c) => {
            if c.waiters > c.permits {
                c.permits += 1;
            }
            0
        }
        None => SCE_KERNEL_ERROR_LW_COND_ERROR,
    };
    drop(k);
    notify();
}

pub fn signal_lw_cond_all(cpu: &mut Cpu, _: &mut GuestMemory) {
    let mut k = lock();
    cpu.r[0] = match k.lw_conds.get_mut(&cpu.r[0]) {
        Some(c) => {
            c.permits = c.waiters;
            0
        }
        None => SCE_KERNEL_ERROR_LW_COND_ERROR,
    };
    drop(k);
    notify();
}

// ---- semaphores ---------------------------------------------------------------------------

/// `SceUID sceKernelCreateSema(const char *name, SceUInt attr, int initVal, int maxVal, opt)`.
pub fn create_sema(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (init, max) = (cpu.r[2] as i32, cpu.r[3] as i32);
    if init < 0 || max < 1 || init > max {
        cpu.r[0] = SCE_KERNEL_ERROR_ILLEGAL_COUNT;
        return;
    }
    let mut k = lock();
    let uid = k.uid();
    k.semas.insert(uid, Sema { count: init, max });
    cpu.r[0] = uid;
}

pub fn delete_sema(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = lock().semas.remove(&cpu.r[0]).is_some();
    notify();
    cpu.r[0] = if found {
        0
    } else {
        SCE_KERNEL_ERROR_UNKNOWN_SEMA_ID
    };
}

/// `int sceKernelWaitSema(SceUID semaid, int needCount, SceUInt *timeout)`.
pub fn wait_sema(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (uid, need, timeout) = (cpu.r[0], cpu.r[1] as i32, cpu.r[2]);
    let max = lock().semas.get(&uid).map(|s| s.max);
    match max {
        None => cpu.r[0] = SCE_KERNEL_ERROR_UNKNOWN_SEMA_ID,
        Some(max) if need < 1 || need > max => cpu.r[0] = SCE_KERNEL_ERROR_ILLEGAL_COUNT,
        Some(_) => {
            let result = wait_until(cpu, mem, timeout, |k| {
                k.semas.get(&uid).is_none_or(|s| s.count >= need)
            });
            cpu.r[0] = match result {
                Ok(mut k) => match k.semas.get_mut(&uid) {
                    Some(s) => {
                        s.count -= need;
                        0
                    }
                    None => SCE_KERNEL_ERROR_UNKNOWN_SEMA_ID,
                },
                Err(code) => code,
            };
        }
    }
}

/// `int sceKernelSignalSema(SceUID semaid, int signalCount)`.
pub fn signal_sema(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (uid, n) = (cpu.r[0], cpu.r[1] as i32);
    let mut k = lock();
    cpu.r[0] = match k.semas.get_mut(&uid) {
        None => SCE_KERNEL_ERROR_UNKNOWN_SEMA_ID,
        Some(s) if n < 1 || s.count + n > s.max => SCE_KERNEL_ERROR_SEMA_OVF,
        Some(s) => {
            s.count += n;
            0
        }
    };
    drop(k);
    notify();
}

// ---- threads --------------------------------------------------------------------------------

/// `SceUID sceKernelCreateThread(const char *name, SceKernelThreadEntry entry, int priority,
/// SceSize stackSize, SceUInt attr, int cpuAffinityMask, const SceKernelThreadOptParam *opt)`.
pub fn create_thread(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (name_ptr, entry, stack_size) = (cpu.r[0], cpu.r[1], cpu.r[3]);
    if stack_size < 0x1000 {
        cpu.r[0] = SCE_KERNEL_ERROR_ILLEGAL_STACK_SIZE;
        return;
    }
    let name = String::from_utf8_lossy(&cstr(cpu, mem, name_ptr, 32)).into_owned();
    let mut k = lock();
    let uid = k.uid();
    k.threads.insert(
        uid,
        Thread {
            name,
            entry,
            stack_size,
            run: Run::Dormant,
        },
    );
    cpu.r[0] = uid;
}

/// `int sceKernelStartThread(SceUID thid, SceSize argSize, const void *argBlock)`: the argument
/// block is copied to the top of the new thread's stack, and the entry gets (argSize, copy).
pub fn start_thread(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (uid, arg_size, arg_ptr) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let (entry, stack_size, name, view) = {
        let mut k = lock();
        let memory = k.memory.as_ref().map(GuestMemory::view);
        let Some(thread) = k.threads.get_mut(&uid) else {
            cpu.r[0] = SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID;
            return;
        };
        if thread.run != Run::Dormant {
            cpu.r[0] = SCE_KERNEL_ERROR_NOT_DORMANT;
            return;
        }
        thread.run = Run::Running;
        (thread.entry, thread.stack_size, thread.name.clone(), memory)
    };
    let Some(mut thread_mem) = view else {
        cpu.r[0] = SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID;
        return;
    };
    let size = stack_size.next_multiple_of(0x1000);
    let Some(base) = crate::hle::alloc_memblock_space(size) else {
        cpu.r[0] = 0x8002_710B; // SCE_KERNEL_ERROR_NO_MEMORY
        return;
    };
    let mut new = Cpu::new();
    new.fpscr = divax_rt::vfp::FPSCR_VITA_INITIAL;
    let mut sp = base + size;
    if arg_size > 0 && arg_ptr != 0 {
        let bytes = mem.read_bytes(arg_ptr, arg_size).unwrap_or_else(|| {
            exec::stop(Stop::Fault {
                at: cpu.r[14] & !1,
                addr: arg_ptr,
            })
        });
        sp = (sp - arg_size) & !0xF;
        let _ = thread_mem.write_bytes(sp, &bytes);
        new.r[1] = sp;
    }
    new.r[0] = arg_size;
    new.r[13] = sp & !7;
    let spawned = std::thread::Builder::new()
        .name(format!("guest {name}"))
        .stack_size(64 << 20)
        .spawn(move || {
            CURRENT.with(|c| c.set(uid));
            init_thread_tls(&mut new, &mut thread_mem, uid, (base, base + size));
            let status = match exec::run(&mut new, &mut thread_mem, entry) {
                Ok(()) => new.r[0],
                Err(Stop::ThreadExit { status }) => status,
                Err(stop) => {
                    eprintln!("[thread {name} 0x{uid:x}] durdu: {stop}");
                    0x8002_8000
                }
            };
            if let Some(t) = lock().threads.get_mut(&uid) {
                t.run = Run::Done(status);
            }
            notify();
        });
    cpu.r[0] = if spawned.is_ok() { 0 } else { 0x8002_8000 };
}

pub fn get_thread_id(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = current();
}

/// `int sceKernelDelayThread(SceUInt delay)`, microseconds.
pub fn delay_thread(cpu: &mut Cpu, _: &mut GuestMemory) {
    std::thread::sleep(Duration::from_micros(u64::from(cpu.r[0])));
    cpu.r[0] = 0;
}

/// `int sceKernelWaitThreadEnd(SceUID thid, int *pExitStatus, SceUInt *pTimeout)`.
pub fn wait_thread_end(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (uid, status_out, timeout) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    if !lock().threads.contains_key(&uid) {
        cpu.r[0] = SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID;
        return;
    }
    let result = wait_until(cpu, mem, timeout, |k| {
        k.threads
            .get(&uid)
            .is_none_or(|t| matches!(t.run, Run::Done(_) | Run::Dormant))
    });
    cpu.r[0] = match result {
        Ok(k) => match k.threads.get(&uid).map(|t| t.run) {
            Some(Run::Done(status)) => {
                drop(k);
                if status_out != 0 {
                    let _ = mem.write_u32(status_out, status);
                }
                status
            }
            _ => 0,
        },
        Err(code) => code,
    };
}

pub fn delete_thread(cpu: &mut Cpu, _: &mut GuestMemory) {
    let mut k = lock();
    cpu.r[0] = match k.threads.get(&cpu.r[0]).map(|t| t.run) {
        None => SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID,
        Some(Run::Running) => SCE_KERNEL_ERROR_NOT_DORMANT,
        Some(_) => {
            k.threads.remove(&cpu.r[0]);
            0
        }
    };
}

/// `int sceKernelExitDeleteThread(int status)`: ends the calling thread.
pub fn exit_delete_thread(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let status = arg(cpu, mem, 0);
    exec::stop(Stop::ThreadExit { status })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(f: fn(&mut Cpu, &mut GuestMemory), args: &[u32], mem: &mut GuestMemory) -> u32 {
        let mut cpu = Cpu::new();
        cpu.r[..args.len()].copy_from_slice(args);
        f(&mut cpu, mem);
        cpu.r[0]
    }

    #[test]
    fn an_unlocked_mutex_goes_to_the_waiter_not_back_to_the_unlocker() {
        let mut mem = GuestMemory::new(0x1000).unwrap();
        let work = 0x7_1000;
        assert_eq!(call(create_lw_mutex, &[work, 0, 0, 0], &mut mem), 0);
        assert_eq!(call(lock_lw_mutex, &[work, 1, 0], &mut mem), 0);
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran.clone();
        let other = std::thread::spawn(move || {
            CURRENT.with(|c| c.set(0x1236));
            let mut mem = GuestMemory::new(0x1000).unwrap();
            assert_eq!(call(lock_lw_mutex, &[work, 1, 0], &mut mem), 0);
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(call(unlock_lw_mutex, &[work, 1], &mut mem), 0);
        });
        while lock().lw_mutexes[&work].queue.is_empty() {
            std::thread::yield_now();
        }
        // Releasing and taking it again at once: the waiter comes first.
        assert_eq!(call(unlock_lw_mutex, &[work, 1], &mut mem), 0);
        assert_eq!(call(lock_lw_mutex, &[work, 1, 0], &mut mem), 0);
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(call(unlock_lw_mutex, &[work, 1], &mut mem), 0);
        other.join().unwrap();
    }

    #[test]
    fn lw_mutex_is_exclusive_across_threads() {
        let mut mem = GuestMemory::new(0x1000).unwrap();
        let work = 0x7_0000; // only a key; the work area is not touched
        assert_eq!(call(create_lw_mutex, &[work, 0, 0, 0], &mut mem), 0);
        assert_eq!(call(lock_lw_mutex, &[work, 1, 0], &mut mem), 0);
        // Not recursive: the owner locking again is an error, not a deadlock.
        assert_eq!(
            call(lock_lw_mutex, &[work, 1, 0], &mut mem),
            SCE_KERNEL_ERROR_LW_MUTEX_RECURSIVE
        );
        let other = std::thread::spawn(move || {
            CURRENT.with(|c| c.set(0x1234));
            let mut mem = GuestMemory::new(0x1000).unwrap();
            call(try_lock_lw_mutex, &[work, 1], &mut mem)
        })
        .join()
        .unwrap();
        assert_eq!(other, SCE_KERNEL_ERROR_LW_MUTEX_FAILED_TO_OWN);
        assert_eq!(call(unlock_lw_mutex, &[work, 1], &mut mem), 0);
        assert_eq!(
            call(unlock_lw_mutex, &[work, 1], &mut mem),
            SCE_KERNEL_ERROR_LW_MUTEX_NOT_OWNED
        );
    }

    #[test]
    fn sema_wait_blocks_until_signalled_and_times_out() {
        let mut mem = GuestMemory::new(0x1000).unwrap();
        let sema = call(create_sema, &[0, 0, 0, 1], &mut mem);
        let waiter = std::thread::spawn(move || {
            let mut mem = GuestMemory::new(0x1000).unwrap();
            call(wait_sema, &[sema, 1, 0], &mut mem)
        });
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(call(signal_sema, &[sema, 1], &mut mem), 0);
        assert_eq!(waiter.join().unwrap(), 0);
        // Overflow and an empty semaphore with a 1 ms timeout.
        assert_eq!(
            call(signal_sema, &[sema, 2], &mut mem),
            SCE_KERNEL_ERROR_SEMA_OVF
        );
        mem.write_u32(0x100, 1000).unwrap();
        assert_eq!(
            call(wait_sema, &[sema, 1, 0x100], &mut mem),
            SCE_KERNEL_ERROR_WAIT_TIMEOUT
        );
        assert_eq!(mem.read_u32(0x100), Some(0));
    }
}

/// Start the display queue thread: it runs the game's display callback once per queued entry,
/// in order, with the entry's copy of the callback data, on a guest thread of its own.
pub fn spawn_display_queue(callback: u32) -> std::sync::mpsc::Sender<u32> {
    let (sender, receiver) = std::sync::mpsc::channel::<u32>();
    let (uid, view) = {
        let mut k = lock();
        let uid = k.uid();
        k.threads.insert(
            uid,
            Thread {
                name: "SceGxmDisplayQueue".into(),
                entry: callback,
                stack_size: 0x4000,
                run: Run::Running,
            },
        );
        (uid, k.memory.as_ref().map(GuestMemory::view))
    };
    let stack = crate::hle::alloc_memblock_space(0x4000).unwrap_or(0);
    std::thread::Builder::new()
        .name("guest SceGxmDisplayQueue".into())
        .stack_size(64 << 20)
        .spawn(move || {
            CURRENT.with(|c| c.set(uid));
            let Some(mut mem) = view else { return };
            let mut tls = Cpu::new();
            init_thread_tls(&mut tls, &mut mem, uid, (stack, stack + 0x4000));
            for data in receiver {
                let mut cpu = Cpu::new();
                cpu.tpidruro = tls.tpidruro;
                cpu.fpscr = divax_rt::vfp::FPSCR_VITA_INITIAL;
                cpu.r[13] = stack + 0x4000 - 16;
                cpu.r[0] = data;
                if let Err(stop) = exec::run(&mut cpu, &mut mem, callback) {
                    eprintln!("[SceGxmDisplayQueue] durdu: {stop}");
                    crate::gxm::display_entry_done();
                    break;
                }
                crate::gxm::display_entry_done();
            }
        })
        .expect("display queue thread");
    sender
}

// ---- process and thread queries --------------------------------------------------------------

/// The process's UID.
pub const PROCESS_ID: u32 = 0x0010_0005;
/// `SCE_KERNEL_DEFAULT_PRIORITY_USER`.
const DEFAULT_PRIORITY: u32 = 0x1000_0100;

pub fn get_process_id(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = PROCESS_ID;
}

pub fn get_thread_current_priority(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = DEFAULT_PRIORITY;
}

/// `int sceKernelGetThreadInfo(SceUID thid, SceKernelThreadInfo *info)`: thid 0 is the caller.
/// Fills size, process, name[32], attr, status, entry, stack, stack size and priorities.
pub fn get_thread_info(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (uid, info) = (cpu.r[0], cpu.r[1]);
    let uid = if uid == 0 { current() } else { uid };
    let found = {
        let k = lock();
        k.threads
            .get(&uid)
            .map(|t| (t.name.clone(), t.entry, t.stack_size, t.run))
    };
    let Some((name, entry, stack_size, run)) = found else {
        cpu.r[0] = SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID;
        return;
    };
    if info == 0 {
        cpu.r[0] = 0x8002_0006; // SCE_KERNEL_ERROR_ILLEGAL_ADDR
        return;
    }
    let size = mem.read_u32(info).unwrap_or(0).min(0x80);
    let mut out = vec![0u8; size as usize];
    let mut put = |at: usize, v: u32| {
        if at + 4 <= out.len() {
            out[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
    };
    put(0, size);
    put(4, PROCESS_ID);
    let status = match run {
        Run::Running => 1,
        Run::Dormant => 0x10,
        Run::Done(_) => 0x10,
    };
    for (at, v) in [
        (0x28, 0),
        (0x2C, status),
        (0x30, entry),
        (0x34, 0),
        (0x38, stack_size),
        (0x3C, DEFAULT_PRIORITY),
        (0x40, DEFAULT_PRIORITY),
    ] {
        put(at, v);
    }
    let name = name.as_bytes();
    let n = name.len().min(31).min(out.len().saturating_sub(8));
    if out.len() > 8 {
        out[8..8 + n].copy_from_slice(&name[..n]);
    }
    let _ = mem.write_bytes(info, &out);
    cpu.r[0] = 0;
}

thread_local! {
    /// This thread's TLS area (the kernel's 0x800 bytes, then the program's block).
    static TLS_AREA: Cell<u32> = const { Cell::new(0) };
}

/// The kernel's part of a thread's TLS area, below the program's (Vita3K's `SCE_KERNEL_TLS_SIZE`).
pub const KERNEL_TLS_SIZE: u32 = 0x800;
/// The per-process stack canary (Vita3K's `STACK_CHECK_GUARD`); also `__stack_chk_guard`.
pub const STACK_CHECK_GUARD: u32 = 0xC325_C2A7;

/// Give the calling host thread its guest TLS area, as the Vita kernel does for a new thread:
/// slots 1–3 and 6–9 (thread id, stack top and bottom, setjmp key, stack guard, priority,
/// affinity), then a copy of the program's TLS template; TPIDRURO points at the program's part.
pub fn init_thread_tls(cpu: &mut Cpu, mem: &mut GuestMemory, uid: u32, stack: (u32, u32)) {
    let (template, filesz, memsz) = crate::hle::tls_template();
    let size = KERNEL_TLS_SIZE + memsz.next_multiple_of(16);
    let area = crate::hle::driver_alloc(size);
    if area == 0 {
        return;
    }
    let mut bytes = vec![0u8; size as usize];
    let mut slot =
        |key: usize, v: u32| bytes[4 * key..4 * key + 4].copy_from_slice(&v.to_le_bytes());
    slot(1, uid);
    slot(2, stack.1);
    slot(3, stack.0);
    slot(6, 0xFEFA_7314);
    slot(7, STACK_CHECK_GUARD);
    slot(8, DEFAULT_PRIORITY);
    slot(9, 0);
    if filesz != 0
        && let Some(init) = mem.read_bytes(template, filesz)
    {
        let at = KERNEL_TLS_SIZE as usize;
        bytes[at..at + filesz as usize].copy_from_slice(&init);
    }
    let _ = mem.write_bytes(area, &bytes);
    TLS_AREA.with(|t| t.set(area));
    cpu.tpidruro = area + KERNEL_TLS_SIZE;
}

/// `void *sceKernelGetTLSAddr(int key)`: slot `key` (0..0x100) of the thread's TLS area.
pub fn get_tls_addr(cpu: &mut Cpu, _: &mut GuestMemory) {
    let key = cpu.r[0];
    let area = TLS_AREA.with(Cell::get);
    cpu.r[0] = if key >= 0x100 || area == 0 {
        0
    } else {
        area + key * 4
    };
}

/// `int sceKernelExitThread(int status)`: ends the calling thread (it can be waited for).
pub fn exit_thread(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let status = arg(cpu, mem, 0);
    exec::stop(Stop::ThreadExit { status })
}

/// `SceUInt64 sceKernelGetSystemTimeWide(void)`: microseconds since boot.
pub fn get_system_time_wide(cpu: &mut Cpu, _: &mut GuestMemory) {
    static START: OnceLock<Instant> = OnceLock::new();
    let micros = START.get_or_init(Instant::now).elapsed().as_micros() as u64;
    cpu.r[0] = micros as u32;
    cpu.r[1] = (micros >> 32) as u32;
}

/// Wait until every guest thread but the main one has ended, or until `deadline`. Returns how many
/// were still running.
pub fn wait_other_threads(deadline: Option<Instant>) -> usize {
    let (_, cv) = kernel();
    let mut guard = lock();
    loop {
        let running = guard
            .threads
            .iter()
            .filter(|(uid, t)| **uid != MAIN_THREAD && t.run == Run::Running)
            .count();
        if running == 0 {
            return 0;
        }
        let wait = match deadline {
            Some(d) => match d.checked_duration_since(Instant::now()) {
                Some(left) => left.min(Duration::from_millis(200)),
                None => return running,
            },
            None => Duration::from_millis(200),
        };
        guard = cv
            .wait_timeout(guard, wait)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}
