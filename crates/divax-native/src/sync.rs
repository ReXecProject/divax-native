//! Native mutexes and condition variables for the engine's sync classes.
//!
//! The engine wraps a `SceKernelLwMutexWork` in two mutex classes (`0x8134be6e…` with the work at
//! `+0x18`, and `0x81356f84…`) and a `SceKernelLwCondWork` in a condition class (`0x8134d344…`).
//! Their lock, unlock, wait and signal entry points are replaced here (see [`ENGINE`]); the
//! constructors keep their recompiled code, whose create/delete calls land here as well, as do
//! the libraries' (libfios2, libc) direct calls on the same objects.
//!
//! Each object has its own lock and its own wait queue: a thread sleeping on one is woken only by
//! that one. A released mutex goes straight to the thread that has waited longest, so the thread
//! that released it cannot take it back first; the game relies on that (it sets a flag under a
//! mutex its worker waits for, releases it, and takes it again to wait for the worker).
//!
//! These are native-layer primitives, not a service emulation: the state is a host object with an
//! atomically-checked owner and, only when a thread truly blocks, a futex-backed per-waiter
//! condvar. The object tables are consulted only on a cache miss (create/delete/generation
//! change); the lock/unlock/signal hot path resolves the object from a thread-local cache and
//! never touches a global lock. What a guest thread waits *for* is still its own frame's work —
//! that waiting is the guest's, and exists on the console too; what is gone is any translation
//! or dispatch overhead around it.

use divax_rt::exec::GuestFn;
use divax_rt::{Cpu, GuestMemory};
use std::cell::{Cell, RefCell};
use divax_rt::exec::FastMap;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::thread::LocalKey;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{Duration, Instant};

const ERROR_ILLEGAL_COUNT: u32 = 0x8002_000F;
const ERROR_WAIT_TIMEOUT: u32 = 0x8002_8005;
const ERROR_UNKNOWN_LW_MUTEX_ID: u32 = 0x8002_8181;
const ERROR_LW_MUTEX_RECURSIVE: u32 = 0x8002_8182;
const ERROR_LW_MUTEX_UNLOCK_UDF: u32 = 0x8002_8184;
const ERROR_LW_MUTEX_FAILED_TO_OWN: u32 = 0x8002_8185;
const ERROR_LW_MUTEX_NOT_OWNED: u32 = 0x8002_8186;
const ERROR_LW_COND_ERROR: u32 = 0x8002_81C0;
const ATTR_RECURSIVE: u32 = 0x2;

/// How long a wait without a timeout goes before it is reported as stuck.
const STUCK: Duration = Duration::from_secs(3);

// ---- threads -----------------------------------------------------------------------------------

/// A small number naming the calling host thread; never 0.
fn me() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    thread_local!(static ME: Cell<u32> = const { Cell::new(0) });
    ME.with(|me| {
        if me.get() == 0 {
            me.set(NEXT.fetch_add(1, Ordering::Relaxed));
            names().lock().unwrap_or_else(|e| e.into_inner()).insert(
                me.get(),
                std::thread::current().name().unwrap_or("?").to_string(),
            );
        }
        me.get()
    })
}

fn names() -> &'static Mutex<FastMap<u32, String>> {
    static NAMES: OnceLock<Mutex<FastMap<u32, String>>> = OnceLock::new();
    NAMES.get_or_init(Default::default)
}

fn name(thread: u32) -> String {
    match thread {
        0 => "-".into(),
        t => names()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&t)
            .cloned()
            .unwrap_or_else(|| format!("#{t}")),
    }
}

// ---- objects -----------------------------------------------------------------------------------

#[derive(Default)]
struct MutexState {
    owner: u32,
    count: u32,
    recursive: bool,
    /// Threads waiting for it, longest first, each on its own condvar so a
    /// handoff wakes exactly the next owner (no thundering herd).
    queue: VecDeque<(u32, Arc<Condvar>)>,
    deleted: bool,
}

#[derive(Default)]
struct LwMutex {
    state: Mutex<MutexState>,
}

#[derive(Default)]
struct CondState {
    waiters: u32,
    permits: u32,
    deleted: bool,
}

#[derive(Default)]
struct LwCond {
    mutex: u32,
    state: Mutex<CondState>,
    signalled: Condvar,
}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

type Table<T> = RwLock<FastMap<u32, Arc<T>>>;

fn mutexes() -> &'static Table<LwMutex> {
    static T: OnceLock<Table<LwMutex>> = OnceLock::new();
    T.get_or_init(Default::default)
}

fn conds() -> &'static Table<LwCond> {
    static T: OnceLock<Table<LwCond>> = OnceLock::new();
    T.get_or_init(Default::default)
}

fn find<T>(table: &Table<T>, work: u32) -> Option<Arc<T>> {
    table
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&work)
        .cloned()
}

// ---- lookup cache --------------------------------------------------------------------------------
//
// Lock/unlock/signal run thousands of times a frame, and every one used to take the table's
// RwLock read side (a shared-cacheline RMW every core fights over) and hash the work address.
// The object for an address is stable between create and delete, so each thread caches the last
// few it touched, validated by a generation counter that create/delete bump: a hit costs one
// atomic load (shared read, no RMW) and a pointer compare. A miss falls back to the table.

static MUTEX_GEN: AtomicU64 = AtomicU64::new(0);
static COND_GEN: AtomicU64 = AtomicU64::new(0);
static SEMA_GEN: AtomicU64 = AtomicU64::new(0);

const CACHE_SLOTS: usize = 16;

struct Slot<T> {
    work: u32,
    stamp: u64,
    obj: Option<Arc<T>>,
}

thread_local! {
    static MUTEX_CACHE: RefCell<[Slot<LwMutex>; CACHE_SLOTS]> =
        RefCell::new(std::array::from_fn(|_| Slot { work: 0, stamp: u64::MAX, obj: None }));
    static COND_CACHE: RefCell<[Slot<LwCond>; CACHE_SLOTS]> =
        RefCell::new(std::array::from_fn(|_| Slot { work: 0, stamp: u64::MAX, obj: None }));
    static SEMA_CACHE: RefCell<[Slot<Sema>; CACHE_SLOTS]> =
        RefCell::new(std::array::from_fn(|_| Slot { work: 0, stamp: u64::MAX, obj: None }));
}

fn lookup<T>(
    cache: &'static LocalKey<RefCell<[Slot<T>; CACHE_SLOTS]>>,
    stamp: &AtomicU64,
    table: &Table<T>,
    work: u32,
) -> Option<Arc<T>> {
    let g = stamp.load(Ordering::SeqCst);
    let ix = ((work ^ (work >> 16)) as usize) & (CACHE_SLOTS - 1);
    let hit = cache.with(|c| {
        let slots = c.borrow();
        let s = &slots[ix];
        (s.work == work && s.stamp == g)
            .then(|| s.obj.clone())
            .flatten()
    });
    if let Some(obj) = hit {
        return Some(obj);
    }
    let obj = find(table, work)?;
    // If the generation moved while we looked, the stored entry simply never validates.
    cache.with(|c| {
        c.borrow_mut()[ix] = Slot {
            work,
            stamp: g,
            obj: Some(obj.clone()),
        };
    });
    Some(obj)
}

fn mutex_of(work: u32) -> Option<Arc<LwMutex>> {
    lookup(&MUTEX_CACHE, &MUTEX_GEN, mutexes(), work)
}

fn cond_of(work: u32) -> Option<Arc<LwCond>> {
    lookup(&COND_CACHE, &COND_GEN, conds(), work)
}

fn sema_of(uid: u32) -> Option<Arc<Sema>> {
    lookup(&SEMA_CACHE, &SEMA_GEN, semas(), uid)
}

/// A guest timeout: microseconds at `ptr`, none if `ptr` is 0.
fn deadline(mem: &GuestMemory, ptr: u32) -> Option<Instant> {
    (ptr != 0)
        .then(|| Instant::now() + Duration::from_micros(u64::from(mem.read_u32(ptr).unwrap_or(0))))
}

/// Wait on `cv` until `ready`, the deadline, or forever; `false` on a timeout.
fn wait<'a, T>(
    cv: &Condvar,
    mut g: MutexGuard<'a, T>,
    deadline: Option<Instant>,
    what: &dyn Fn(&T) -> String,
    mut ready: impl FnMut(&mut T) -> bool,
) -> (MutexGuard<'a, T>, bool) {
    // Idle workers sit in condition waits for as long as there is no work: only a mutex held
    // for seconds is worth a line.
    let report = std::any::type_name::<T>().ends_with("MutexState");
    let mut reported = false;
    let started = Instant::now();
    loop {
        if ready(&mut g) {
            return (g, true);
        }
        let now = Instant::now();
        let until = match deadline {
            Some(d) if now >= d => return (g, false),
            Some(d) => d - now,
            None => STUCK,
        };
        let (next, timed_out) = cv.wait_timeout(g, until).unwrap_or_else(|e| e.into_inner());
        g = next;
        if timed_out.timed_out()
            && deadline.is_none()
            && report
            && !reported
            && started.elapsed() >= STUCK
        {
            reported = true;
            eprintln!("[native] {} has waited 3 s: {}", name(me()), what(&g));
        }
    }
}

// ---- lightweight mutex -------------------------------------------------------------------------

fn lock(work: u32, count: u32, timeout: u32, mem: &GuestMemory) -> u32 {
    if count == 0 {
        return ERROR_ILLEGAL_COUNT;
    }
    let Some(m) = mutex_of(work) else {
        return ERROR_UNKNOWN_LW_MUTEX_ID;
    };
    let me = me();
    let mut s = guard(&m.state);
    if s.owner == me {
        if !s.recursive {
            return ERROR_LW_MUTEX_RECURSIVE;
        }
        s.count += count;
        return 0;
    }
    if s.owner == 0 && s.queue.is_empty() {
        s.owner = me;
        s.count = count;
        return 0;
    }
    let handed = Arc::new(Condvar::new());
    s.queue.push_back((me, handed.clone()));
    let describe = |s: &MutexState| {
        let queue: Vec<String> = s.queue.iter().map(|(t, _)| name(*t)).collect();
        format!(
            "LwMutex 0x{work:08x}, owner {} (count {}), queue {queue:?}",
            name(s.owner),
            s.count
        )
    };
    let (mut s, got) = wait(&handed, s, deadline(mem, timeout), &describe, |s| {
        s.owner == me || s.deleted
    });
    if s.deleted {
        return ERROR_UNKNOWN_LW_MUTEX_ID;
    }
    if got || s.owner == me {
        s.count = count;
        return 0;
    }
    s.queue.retain(|(t, _)| *t != me);
    drop(s);
    if timeout != 0 {
        let _ = timeout_expired(mem, timeout);
    }
    ERROR_WAIT_TIMEOUT
}

fn timeout_expired(mem: &GuestMemory, ptr: u32) -> Option<()> {
    let p = mem.base() as usize + ptr as usize;
    // SAFETY: the guest gave this word as its timeout; `contains` keeps it inside the block.
    mem.contains(ptr, 4)
        .then(|| unsafe { (p as *mut u32).write_unaligned(0) })
}

fn unlock(work: u32, count: u32) -> u32 {
    let Some(m) = mutex_of(work) else {
        return ERROR_UNKNOWN_LW_MUTEX_ID;
    };
    let mut s = guard(&m.state);
    if s.owner != me() {
        return ERROR_LW_MUTEX_NOT_OWNED;
    }
    if count > s.count {
        return ERROR_LW_MUTEX_UNLOCK_UDF;
    }
    s.count -= count;
    if s.count == 0 {
        release(&m, &mut s);
    }
    0
}

/// Give the mutex to the longest waiter, if any: only that waiter's
/// condvar is signalled, so a handoff costs one wakeup, not a herd.
fn release(_m: &LwMutex, s: &mut MutexState) {
    s.count = 0;
    match s.queue.pop_front() {
        Some((tid, cv)) => {
            s.owner = tid;
            cv.notify_one();
        }
        None => s.owner = 0,
    }
}

/// `int sceKernelCreateLwMutex(work, name, attr, initCount, opt)`.
pub fn create_lw_mutex(cpu: &mut Cpu, _: &mut GuestMemory) {
    create_mutex(cpu.r[0], cpu.r[2], cpu.r[3]);
    cpu.r[0] = 0;
}

fn create_mutex(work: u32, attr: u32, init: u32) {
    let m = LwMutex::default();
    {
        let mut s = guard(&m.state);
        s.recursive = attr & ATTR_RECURSIVE != 0;
        if init > 0 {
            s.owner = me();
            s.count = init;
        }
    }
    mutexes()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(work, Arc::new(m));
    MUTEX_GEN.fetch_add(1, Ordering::SeqCst);
}

pub fn delete_lw_mutex(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = delete_mutex(cpu.r[0]);
}

fn delete_mutex(work: u32) -> u32 {
    let removed = mutexes()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&work);
    MUTEX_GEN.fetch_add(1, Ordering::SeqCst);
    match removed {
        Some(m) => {
            let mut s = guard(&m.state);
            s.deleted = true;
            for (_, cv) in s.queue.iter() {
                cv.notify_one();
            }
            0
        }
        None => ERROR_UNKNOWN_LW_MUTEX_ID,
    }
}

/// `int sceKernelLockLwMutex(work, lockCount, unsigned *timeout)`.
pub fn lock_lw_mutex(cpu: &mut Cpu, mem: &mut GuestMemory) {
    cpu.r[0] = lock(cpu.r[0], cpu.r[1], cpu.r[2], mem);
}

pub fn try_lock_lw_mutex(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (work, count) = (cpu.r[0], cpu.r[1]);
    let Some(m) = mutex_of(work) else {
        cpu.r[0] = ERROR_UNKNOWN_LW_MUTEX_ID;
        return;
    };
    let me = me();
    let mut s = guard(&m.state);
    cpu.r[0] = if s.owner == 0 && s.queue.is_empty() {
        s.owner = me;
        s.count = count;
        0
    } else if s.owner == me && s.recursive {
        s.count += count;
        0
    } else {
        ERROR_LW_MUTEX_FAILED_TO_OWN
    };
}

pub fn unlock_lw_mutex(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = unlock(cpu.r[0], cpu.r[1]);
}

// ---- lightweight condition variable -----------------------------------------------------------

/// `int sceKernelCreateLwCond(work, name, attr, SceKernelLwMutexWork *mutex, opt)`.
pub fn create_lw_cond(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (work, mutex) = (cpu.r[0], cpu.r[3]);
    conds().write().unwrap_or_else(|e| e.into_inner()).insert(
        work,
        Arc::new(LwCond {
            mutex,
            ..LwCond::default()
        }),
    );
    COND_GEN.fetch_add(1, Ordering::SeqCst);
    cpu.r[0] = 0;
}

pub fn delete_lw_cond(cpu: &mut Cpu, _: &mut GuestMemory) {
    let removed = conds()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&cpu.r[0]);
    COND_GEN.fetch_add(1, Ordering::SeqCst);
    cpu.r[0] = match removed {
        Some(c) => {
            guard(&c.state).deleted = true;
            c.signalled.notify_all();
            0
        }
        None => ERROR_LW_COND_ERROR,
    };
}

/// `int sceKernelWaitLwCond(work, unsigned *timeout)`: give up the cond's mutex entirely, wait for
/// a signal, then take the mutex back with the count it had.
fn wait_cond(work: u32, timeout: u32, mem: &GuestMemory) -> u32 {
    let Some(c) = cond_of(work) else {
        return ERROR_LW_COND_ERROR;
    };
    let Some(m) = mutex_of(c.mutex) else {
        return ERROR_UNKNOWN_LW_MUTEX_ID;
    };
    let me = me();
    // Join the waiters before the mutex goes, so a signal sent as soon as it is free is not lost.
    let mut cs = guard(&c.state);
    let saved = {
        let mut s = guard(&m.state);
        if s.owner != me {
            return ERROR_LW_MUTEX_NOT_OWNED;
        }
        let saved = s.count;
        release(&m, &mut s);
        saved
    };
    cs.waiters += 1;
    let describe = |s: &CondState| {
        format!(
            "LwCond 0x{work:08x} (mutex 0x{:08x}), {} waiting, {} signals",
            c.mutex, s.waiters, s.permits
        )
    };
    let (mut cs, signalled) = wait(&c.signalled, cs, deadline(mem, timeout), &describe, |s| {
        s.permits > 0 || s.deleted
    });
    cs.waiters -= 1;
    let code = if signalled && !cs.deleted {
        cs.permits -= 1;
        0
    } else if cs.deleted {
        ERROR_LW_COND_ERROR
    } else {
        let _ = timeout_expired(mem, timeout);
        ERROR_WAIT_TIMEOUT
    };
    drop(cs);
    // Take the mutex back whatever happened: the caller expects to hold it.
    let mut s = guard(&m.state);
    if s.owner != 0 || !s.queue.is_empty() {
        let handed = Arc::new(Condvar::new());
        s.queue.push_back((me, handed.clone()));
        let describe = |s: &MutexState| {
            format!(
                "LwMutex 0x{:08x} (after cond), owner {}",
                c.mutex,
                name(s.owner)
            )
        };
        s = wait(&handed, s, None, &describe, |s| s.owner == me || s.deleted).0;
    }
    if !s.deleted {
        s.owner = me;
        s.count = saved;
    }
    code
}

pub fn wait_lw_cond(cpu: &mut Cpu, mem: &mut GuestMemory) {
    cpu.r[0] = wait_cond(cpu.r[0], cpu.r[1], mem);
}

fn signal(work: u32, all: bool) -> u32 {
    let Some(c) = cond_of(work) else {
        return ERROR_LW_COND_ERROR;
    };
    let mut s = guard(&c.state);
    if all {
        s.permits = s.waiters;
        c.signalled.notify_all();
    } else if s.waiters > s.permits {
        s.permits += 1;
        c.signalled.notify_one();
    }
    0
}

pub fn signal_lw_cond(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = signal(cpu.r[0], false);
}

pub fn signal_lw_cond_all(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = signal(cpu.r[0], true);
}

// ---- semaphores --------------------------------------------------------------------------------

const ERROR_UNKNOWN_SEMA_ID: u32 = 0x8002_8101;
const ERROR_SEMA_OVF: u32 = 0x8002_8103;

#[derive(Default)]
struct SemaState {
    count: i32,
    max: i32,
    /// Threads currently in `wait_sema` (bounds signal wakeups).
    waiters: u32,
    deleted: bool,
}

#[derive(Default)]
struct Sema {
    state: Mutex<SemaState>,
    changed: Condvar,
}

fn semas() -> &'static Table<Sema> {
    static T: OnceLock<Table<Sema>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// `SceUID sceKernelCreateSema(name, attr, initCount, maxCount, opt)`.
pub fn create_sema(cpu: &mut Cpu, _: &mut GuestMemory) {
    static NEXT: AtomicU32 = AtomicU32::new(0x4100_0001);
    let (init, max) = (cpu.r[2] as i32, cpu.r[3] as i32);
    if init < 0 || max < 1 || init > max {
        cpu.r[0] = ERROR_ILLEGAL_COUNT;
        return;
    }
    let uid = NEXT.fetch_add(2, Ordering::Relaxed);
    let sema = Sema {
        state: Mutex::new(SemaState {
            count: init,
            max,
            waiters: 0,
            deleted: false,
        }),
        changed: Condvar::new(),
    };
    semas()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(uid, Arc::new(sema));
    SEMA_GEN.fetch_add(1, Ordering::SeqCst);
    cpu.r[0] = uid;
}

/// `int sceKernelDeleteSema(SceUID)`: waiters wake with an error.
pub fn delete_sema(cpu: &mut Cpu, _: &mut GuestMemory) {
    let removed = semas()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&cpu.r[0]);
    SEMA_GEN.fetch_add(1, Ordering::SeqCst);
    cpu.r[0] = match removed {
        Some(sema) => {
            guard(&sema.state).deleted = true;
            sema.changed.notify_all();
            0
        }
        None => ERROR_UNKNOWN_SEMA_ID,
    };
}

/// `int sceKernelWaitSema(SceUID, int needCount, SceUInt *timeout)`.
pub fn wait_sema(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (uid, need, timeout) = (cpu.r[0], cpu.r[1] as i32, cpu.r[2]);
    let Some(sema) = sema_of(uid) else {
        cpu.r[0] = ERROR_UNKNOWN_SEMA_ID;
        return;
    };
    let mut s = guard(&sema.state);
    if need < 1 || need > s.max {
        cpu.r[0] = ERROR_ILLEGAL_COUNT;
        return;
    }
    s.waiters += 1;
    let describe = |s: &SemaState| format!("Sema 0x{uid:08x}, count {}/{need}", s.count);
    let (mut s, got) = wait(&sema.changed, s, deadline(mem, timeout), &describe, |s| {
        s.count >= need || s.deleted
    });
    s.waiters -= 1;
    cpu.r[0] = if s.deleted {
        ERROR_UNKNOWN_SEMA_ID
    } else if got {
        s.count -= need;
        0
    } else {
        drop(s);
        let _ = timeout_expired(mem, timeout);
        ERROR_WAIT_TIMEOUT
    };
}

/// `int sceKernelSignalSema(SceUID, int signalCount)`.
pub fn signal_sema(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (uid, n) = (cpu.r[0], cpu.r[1] as i32);
    let Some(sema) = sema_of(uid) else {
        cpu.r[0] = ERROR_UNKNOWN_SEMA_ID;
        return;
    };
    let mut s = guard(&sema.state);
    cpu.r[0] = if n < 1 || s.count + n > s.max {
        ERROR_SEMA_OVF
    } else {
        s.count += n;
        // Wake only as many waiters as the new count can satisfy (one
        // notify per unit, bounded by who is waiting): no herd per signal.
        for _ in 0..n.min(s.waiters as i32) {
            sema.changed.notify_one();
        }
        0
    };
}

// ---- the engine's classes ----------------------------------------------------------------------

/// Note an error an engine call got, once per call and code. The engine ignores them, as it would
/// on the console (it unlocks a few mutexes it never locked, for one).
fn engine_error(what: &'static str, code: u32) {
    if code == 0 {
        return;
    }
    static SEEN: Mutex<Vec<(&str, u32)>> = Mutex::new(Vec::new());
    let mut seen = guard(&SEEN);
    if !seen.contains(&(what, code)) {
        seen.push((what, code));
        eprintln!("[native] {what}: 0x{code:08x} (logged once)");
    }
}

/// `Mutex::lock(this)` (class at `0x8134be6e`, work at `+0x18`): returns true.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8134bfc4(c: &mut Cpu, m: &mut GuestMemory) {
    engine_error("Mutex::lock", lock(c.r[0].wrapping_add(0x18), 1, 0, m));
    c.r[0] = 1;
}

/// `Mutex::unlock(this)`: returns true.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8134bfd4(c: &mut Cpu, _: &mut GuestMemory) {
    engine_error("Mutex::unlock", unlock(c.r[0].wrapping_add(0x18), 1));
    c.r[0] = 1;
}

/// `CondVar::signal(this)`: the result of the signal.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8134d37c(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = signal(c.r[0], false);
}

/// `CondVar::wait(this)`, no timeout: the result of the wait.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8134d384(c: &mut Cpu, m: &mut GuestMemory) {
    let code = wait_cond(c.r[0], 0, m);
    engine_error("CondVar::wait", code);
    c.r[0] = code;
}

/// `LockedMutex::lock(work)` (class at `0x81356f84`, the work at `this`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81356fbc(c: &mut Cpu, m: &mut GuestMemory) {
    let code = lock(c.r[0], 1, 0, m);
    engine_error("LockedMutex::lock", code);
    c.r[0] = code;
}

/// `LockedMutex::unlock(work)`.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81356fd0(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = unlock(c.r[0], 1);
}

// ---- libc's mutex ------------------------------------------------------------------------------

/// libc's own mutex (`0xe00143a4…`, for its streams, heap and other shared state): a bare
/// lightweight mutex work, created recursive. Each call answers 0 or the kernel's error code, and
/// `EINVAL` for a null work.
const LIBC_EINVAL: u32 = 0x8001_0016;
const LIBC_MUTEX_ATTR: u32 = 0x2002;

/// libc's mutex create (`0xe00143a4`): `(work, name)`.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_e00143a4(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = if c.r[0] == 0 {
        LIBC_EINVAL
    } else {
        create_mutex(c.r[0], LIBC_MUTEX_ATTR, 0);
        0
    };
}

/// libc's mutex delete (`0xe00143da`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_e00143da(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = if c.r[0] == 0 {
        LIBC_EINVAL
    } else {
        delete_mutex(c.r[0])
    };
}

/// libc's mutex lock (`0xe00143f4`), no timeout.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_e00143f4(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = if c.r[0] == 0 {
        LIBC_EINVAL
    } else {
        lock(c.r[0], 1, 0, m)
    };
}

/// libc's mutex unlock (`0xe0014412`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_e0014412(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = if c.r[0] == 0 {
        LIBC_EINVAL
    } else {
        unlock(c.r[0], 1)
    };
}

// ---- libfios2's classes -----------------------------------------------------------------------

/// libfios2's mutex: the lightweight mutex work at `+0`, the owner's thread id at `+0x20`, a
/// recursion count at `+0x24` (negative: not counted). Its condition keeps its mutex at `+0x10`.
const FIOS_OWNER: u32 = 0x20;
const FIOS_COUNT: u32 = 0x24;
const FIOS_COND_MUTEX: u32 = 0x10;
/// libfios2's "no thread" id.
const FIOS_NO_THREAD: u32 = 0xe012_cc20;

/// libfios2 asserts these succeed (a breakpoint on the console); here they are noted once.
fn fios_check(what: &'static str, code: u32) {
    engine_error(what, code);
}

fn took(m: &mut GuestMemory, mutex: u32) {
    let _ = m.write_u32(mutex + FIOS_OWNER, divax_rt::system::thread_id());
    let count = m.read_u32(mutex + FIOS_COUNT).unwrap_or(0) as i32;
    if count >= 0 {
        let _ = m.write_u32(mutex + FIOS_COUNT, (count + 1) as u32);
    }
}

fn no_thread(m: &GuestMemory) -> u32 {
    m.read_u32(FIOS_NO_THREAD).unwrap_or(0)
}

/// `FiosMutex::lock(this)` (`0xe0121ffe`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_e0121ffe(c: &mut Cpu, m: &mut GuestMemory) {
    let mutex = c.r[0];
    let code = lock(mutex, 1, 0, m);
    fios_check("fios mutex lock", code);
    if code == 0 {
        took(m, mutex);
    }
}

/// `FiosMutex::tryLock(this) -> bool` (`0xe0122024`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_e0122024(c: &mut Cpu, m: &mut GuestMemory) {
    let mutex = c.r[0];
    c.r[1] = 1;
    try_lock_lw_mutex(c, m);
    let code = c.r[0];
    if code != ERROR_LW_MUTEX_FAILED_TO_OWN && code != ERROR_LW_MUTEX_RECURSIVE {
        fios_check("fios mutex trylock", code);
    }
    if code == 0 {
        took(m, mutex);
    }
    c.r[0] = u32::from(code == 0);
}

/// `FiosMutex::unlock(this)` (`0xe0122066`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_e0122066(c: &mut Cpu, m: &mut GuestMemory) {
    let mutex = c.r[0];
    if m.read_u32(mutex + FIOS_OWNER).unwrap_or(0) != divax_rt::system::thread_id() {
        fios_check(
            "fios mutex unlock (not the owner)",
            ERROR_LW_MUTEX_NOT_OWNED,
        );
    }
    let count = m.read_u32(mutex + FIOS_COUNT).unwrap_or(0) as i32;
    if count > 0 {
        let _ = m.write_u32(mutex + FIOS_COUNT, (count - 1) as u32);
    }
    if count <= 1 {
        let _ = m.write_u32(mutex + FIOS_OWNER, no_thread(m));
    }
    fios_check("fios mutex unlock", unlock(mutex, 1));
}

/// The condition's mutex, checked to be held by the caller.
fn fios_cond_mutex(m: &GuestMemory, cond: u32, what: &'static str) -> u32 {
    let mutex = m.read_u32(cond + FIOS_COND_MUTEX).unwrap_or(0);
    if m.read_u32(mutex + FIOS_OWNER).unwrap_or(0) != divax_rt::system::thread_id() {
        fios_check(what, ERROR_LW_MUTEX_NOT_OWNED);
    }
    mutex
}

/// `FiosCond::wait(this)` (`0xe0121868`): the mutex shows no owner while it waits.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_e0121868(c: &mut Cpu, m: &mut GuestMemory) {
    let cond = c.r[0];
    let mutex = fios_cond_mutex(m, cond, "fios cond wait (mutex not held)");
    let me = divax_rt::system::thread_id();
    let _ = m.write_u32(mutex + FIOS_OWNER, no_thread(m));
    let code = wait_cond(cond, 0, m);
    let _ = m.write_u32(mutex + FIOS_OWNER, me);
    fios_check("fios cond wait", code);
}

/// `FiosCond::signal(this)` (`0xe012197e`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_e012197e(c: &mut Cpu, m: &mut GuestMemory) {
    let cond = c.r[0];
    fios_cond_mutex(m, cond, "fios cond signal (mutex not held)");
    fios_check("fios cond signal", signal(cond, false));
}

/// `FiosCond::signalAll(this)` (`0xe01219aa`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_e01219aa(c: &mut Cpu, m: &mut GuestMemory) {
    let cond = c.r[0];
    fios_cond_mutex(m, cond, "fios cond signalAll (mutex not held)");
    fios_check("fios cond signalAll", signal(cond, true));
}

/// The engine entry points this module replaces.
pub static ENGINE: &[(u32, GuestFn)] = &[
    // The engine's links to the kernel's lock, condition and semaphore calls, and libfios2's
    // constructors' (every other call on these objects is replaced above).
    (0x8144_94a0, create_lw_mutex),
    (0x8144_9340, delete_lw_mutex),
    (0x8144_93a0, lock_lw_mutex),
    (0x8144_9420, unlock_lw_mutex),
    (0x8144_9450, try_lock_lw_mutex),
    (0x8144_93b0, create_lw_cond),
    (0x8144_9400, delete_lw_cond),
    (0x8144_9380, signal_lw_cond),
    (0x8144_94c0, wait_lw_cond),
    (0x8144_9330, create_sema),
    (0x8144_95c0, delete_sema),
    (0x8144_9310, wait_sema),
    (0x8144_95d0, signal_sema),
    (0xe012_3d78, create_lw_mutex),
    (0xe012_3c28, create_lw_cond),
    (0x8134_bfc4, g_8134bfc4),
    (0x8134_bfd4, g_8134bfd4),
    (0x8134_d37c, g_8134d37c),
    (0x8134_d384, g_8134d384),
    (0x8135_6fbc, g_81356fbc),
    (0x8135_6fd0, g_81356fd0),
    (0xe001_43a4, g_e00143a4),
    (0xe001_43da, g_e00143da),
    (0xe001_43f4, g_e00143f4),
    (0xe001_4412, g_e0014412),
    (0xe012_1ffe, g_e0121ffe),
    (0xe012_2024, g_e0122024),
    (0xe012_2066, g_e0122066),
    (0xe012_1868, g_e0121868),
    (0xe012_197e, g_e012197e),
    (0xe012_19aa, g_e01219aa),
];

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
    fn sema_wait_blocks_until_signalled_and_times_out() {
        let run = |f: fn(&mut Cpu, &mut GuestMemory), args: &[u32], mem: &mut GuestMemory| {
            let mut cpu = Cpu::default();
            cpu.r[..args.len()].copy_from_slice(args);
            f(&mut cpu, mem);
            cpu.r[0]
        };
        let mut mem = GuestMemory::new(0x1000).unwrap();
        let sema = run(create_sema, &[0, 0, 0, 1], &mut mem);
        let waiter = std::thread::spawn(move || {
            let mut mem = GuestMemory::new(0x1000).unwrap();
            run(wait_sema, &[sema, 1, 0], &mut mem)
        });
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(run(signal_sema, &[sema, 1], &mut mem), 0);
        assert_eq!(waiter.join().unwrap(), 0);
        // Overflow and an empty semaphore with a 1 ms timeout.
        assert_eq!(run(signal_sema, &[sema, 2], &mut mem), ERROR_SEMA_OVF);
        mem.write_u32(0x100, 1000).unwrap();
        assert_eq!(
            run(wait_sema, &[sema, 1, 0x100], &mut mem),
            ERROR_WAIT_TIMEOUT
        );
        assert_eq!(mem.read_u32(0x100), Some(0));
        assert_eq!(run(delete_sema, &[sema], &mut mem), 0);
        assert_eq!(
            run(signal_sema, &[sema, 1], &mut mem),
            ERROR_UNKNOWN_SEMA_ID
        );
    }

    #[test]
    fn libc_mutex_is_recursive_and_checks_null() {
        let mut mem = GuestMemory::new(1 << 16).unwrap();
        let mut c = Cpu::default();
        let work = 0xa300;
        let call = |c: &mut Cpu, mem: &mut GuestMemory, f: GuestFn, arg: u32| {
            c.r[0] = arg;
            unsafe { f(c, mem) };
            c.r[0]
        };
        assert_eq!(call(&mut c, &mut mem, g_e00143a4, 0), LIBC_EINVAL);
        assert_eq!(call(&mut c, &mut mem, g_e00143a4, work), 0);
        assert_eq!(call(&mut c, &mut mem, g_e00143f4, work), 0);
        assert_eq!(call(&mut c, &mut mem, g_e00143f4, work), 0);
        assert_eq!(call(&mut c, &mut mem, g_e0014412, work), 0);
        assert_eq!(call(&mut c, &mut mem, g_e0014412, work), 0);
        assert_eq!(
            call(&mut c, &mut mem, g_e0014412, work),
            ERROR_LW_MUTEX_NOT_OWNED
        );
        assert_eq!(call(&mut c, &mut mem, g_e00143da, work), 0);
        assert_eq!(
            call(&mut c, &mut mem, g_e00143f4, work),
            ERROR_UNKNOWN_LW_MUTEX_ID
        );
    }

    #[test]
    fn fios_mutex_tracks_owner_and_count() {
        let mut mem = GuestMemory::new(1 << 16).unwrap();
        let mx = 0x9300;
        assert_eq!(call(create_lw_mutex, &[mx, 0, 0, 0], &mut mem), 0);
        mem.write_u32(mx + FIOS_OWNER, 0).unwrap();
        mem.write_u32(mx + FIOS_COUNT, 0).unwrap();
        assert_eq!(call(|c, m| unsafe { g_e0122024(c, m) }, &[mx], &mut mem), 1);
        assert_eq!(
            mem.read_u32(mx + FIOS_OWNER),
            Some(divax_rt::system::thread_id())
        );
        assert_eq!(mem.read_u32(mx + FIOS_COUNT), Some(1));
        // Held (not recursive): a second try fails and changes nothing.
        assert_eq!(call(|c, m| unsafe { g_e0122024(c, m) }, &[mx], &mut mem), 0);
        assert_eq!(mem.read_u32(mx + FIOS_COUNT), Some(1));
        call(|c, m| unsafe { g_e0122066(c, m) }, &[mx], &mut mem);
        assert_eq!(mem.read_u32(mx + FIOS_COUNT), Some(0));
        assert_eq!(mem.read_u32(mx + FIOS_OWNER), Some(0));
        call(|c, m| unsafe { g_e0121ffe(c, m) }, &[mx], &mut mem);
        assert_eq!(mem.read_u32(mx + FIOS_COUNT), Some(1));
        call(|c, m| unsafe { g_e0122066(c, m) }, &[mx], &mut mem);
    }

    #[test]
    fn mutex_goes_to_the_longest_waiter_and_cond_wakes_a_waiter() {
        let mut mem = GuestMemory::new(1 << 16).unwrap();
        let (mx, cv) = (0x100, 0x200);
        assert_eq!(call(create_lw_mutex, &[mx, 0, 0, 0], &mut mem), 0);
        assert_eq!(call(create_lw_cond, &[cv, 0, 0, mx], &mut mem), 0);
        assert_eq!(call(lock_lw_mutex, &[mx, 1, 0], &mut mem), 0);
        // Not recursive: a second lock by the owner fails.
        assert_eq!(
            call(lock_lw_mutex, &[mx, 1, 0], &mut mem),
            ERROR_LW_MUTEX_RECURSIVE
        );
        let waiter = std::thread::spawn(move || {
            let mut mem = GuestMemory::new(1 << 16).unwrap();
            assert_eq!(call(lock_lw_mutex, &[mx, 1, 0], &mut mem), 0);
            // Waits on the cond, releasing the mutex to the main thread.
            assert_eq!(call(wait_lw_cond, &[cv, 0], &mut mem), 0);
            assert_eq!(call(unlock_lw_mutex, &[mx, 1], &mut mem), 0);
        });
        std::thread::sleep(Duration::from_millis(50));
        // Hand-off: unlocking gives it to the waiter, so a try-lock right after fails.
        assert_eq!(call(unlock_lw_mutex, &[mx, 1], &mut mem), 0);
        assert_eq!(
            call(try_lock_lw_mutex, &[mx, 1], &mut mem),
            ERROR_LW_MUTEX_FAILED_TO_OWN
        );
        // The waiter now sits in the cond wait with the mutex free.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(call(lock_lw_mutex, &[mx, 1, 0], &mut mem), 0);
        assert_eq!(call(signal_lw_cond, &[cv], &mut mem), 0);
        assert_eq!(call(unlock_lw_mutex, &[mx, 1], &mut mem), 0);
        waiter.join().unwrap();
    }

    #[test]
    fn an_unlocked_mutex_goes_to_the_waiter_not_back_to_the_unlocker() {
        let mut mem = GuestMemory::new(0x1000).unwrap();
        let work = 0x7_1000;
        assert_eq!(call(create_lw_mutex, &[work, 0, 0, 0], &mut mem), 0);
        assert_eq!(call(lock_lw_mutex, &[work, 1, 0], &mut mem), 0);
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran.clone();
        let other = std::thread::spawn(move || {
            let mut mem = GuestMemory::new(0x1000).unwrap();
            assert_eq!(call(lock_lw_mutex, &[work, 1, 0], &mut mem), 0);
            flag.store(true, Ordering::SeqCst);
            assert_eq!(call(unlock_lw_mutex, &[work, 1], &mut mem), 0);
        });
        let m = mutex_of(work).unwrap();
        while guard(&m.state).queue.is_empty() {
            std::thread::yield_now();
        }
        // Releasing and taking it again at once: the waiter comes first.
        assert_eq!(call(unlock_lw_mutex, &[work, 1], &mut mem), 0);
        assert_eq!(call(lock_lw_mutex, &[work, 1, 0], &mut mem), 0);
        assert!(ran.load(Ordering::SeqCst));
        assert_eq!(call(unlock_lw_mutex, &[work, 1], &mut mem), 0);
        other.join().unwrap();
        // Only the owner may unlock.
        assert_eq!(
            call(unlock_lw_mutex, &[work, 1], &mut mem),
            ERROR_LW_MUTEX_NOT_OWNED
        );
    }

    #[test]
    fn a_timed_lock_times_out() {
        let mut mem = GuestMemory::new(1 << 16).unwrap();
        let mx = 0x300;
        call(create_lw_mutex, &[mx, 0, 0, 1], &mut mem);
        std::thread::spawn(move || {
            let mut mem = GuestMemory::new(1 << 16).unwrap();
            mem.write_u32(0x40, 10_000).unwrap();
            assert_eq!(
                call(lock_lw_mutex, &[mx, 1, 0x40], &mut mem),
                ERROR_WAIT_TIMEOUT
            );
            assert_eq!(mem.read_u32(0x40), Some(0));
        })
        .join()
        .unwrap();
    }
}
