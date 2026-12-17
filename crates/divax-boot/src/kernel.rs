//! SceThreadmgr and the lightweight synchronisation objects of SceLibKernel, on host threads.
//!
//! Every guest thread is a host thread with its own [`Cpu`] and a view of the shared guest memory.
//! Kernel objects live in one [`Kernel`] behind a mutex, and every wait is a wait on one condition
//! variable that any state change notifies: coarse, but each waiter re-checks exactly its own
//! condition, so it is easy to see that it is right. Error codes match the PS Vita kernel ABI.
//!
//! The lightweight mutex and condition variable keep their state here, keyed by the address of
//! the work area the guest passes; the guest-visible work area is left alone.

use divax_rt::exec::{self, Stop};
use divax_rt::{Cpu, GuestMemory};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const SCE_KERNEL_ERROR_WAIT_TIMEOUT: u32 = 0x8002_8005;
const SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID: u32 = 0x8002_8022;
const SCE_KERNEL_ERROR_ILLEGAL_STACK_SIZE: u32 = 0x8002_8024;
const SCE_KERNEL_ERROR_NOT_DORMANT: u32 = 0x8002_8028;

/// The main thread's UID.
pub(crate) const MAIN_THREAD: u32 = divax_rt::system::MAIN_THREAD;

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

#[derive(Default)]
pub struct Kernel {
    threads: HashMap<u32, Thread>,
    next_uid: u32,
    /// The guest memory, to give each new thread a view of it.
    memory: Option<GuestMemory>,
}

/// Host stack of a guest thread. Desktop hosts give every guest thread 64 MiB;
/// iOS caps the usable virtual address space (~3.4 GiB on a 2 GB phone) and the
/// guest space is a compact window inside it, so 8 MiB (the same order as the
/// 1 MiB guest stack) keeps dozens of guest threads affordable.
fn guest_host_stack() -> usize {
    if cfg!(target_os = "ios") { 8 << 20 } else { 64 << 20 }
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

fn current() -> u32 {
    divax_rt::system::thread_id()
}

/// A view of the guest memory for a new host thread.
/// `kernel::Platform::spawn`: guest code on a new host thread with its own TLS (ulthreads).
/// Round-robin placement slot for guest worker threads: slot 0 is the guest
/// main thread (set in `boot_with`), slot 1 the display queue, the rest spread
/// over the remaining physical cores in turn.
fn next_guest_slot() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The engine's sound thread entry (`0x8138de8a`): place it on the audio core reserved by the
/// platform so it runs every update on time whatever the guest threads are doing.
fn pin_guest_thread(entry: u32) {
    if (entry & !1) == 0x8138_de8a {
        crate::platform::pin_to(usize::MAX - 1);
    } else {
        crate::platform::guest_thread(next_guest_slot());
    }
}

pub(crate) fn spawn_guest(
    name: String,
    id: u32,
    entry: u32,
    argument: u32,
    stack_top: u32,
    done: Box<dyn FnOnce(u32) + Send>,
) -> bool {
    let Some(mut thread_mem) = memory_view() else {
        return false;
    };
    let mut new = Cpu::new();
    new.fpscr = divax_rt::vfp::FPSCR_VITA_INITIAL;
    new.r[0] = argument;
    new.r[13] = stack_top - 16;
    std::thread::Builder::new()
        .name(name.clone())
        .stack_size(guest_host_stack())
        .spawn(move || {
            pin_guest_thread(entry);
            init_thread_tls(
                &mut new,
                &mut thread_mem,
                id,
                (stack_top - 0x400, stack_top),
            );
            let status = match exec::run(&mut new, &mut thread_mem, entry) {
                Ok(()) => new.r[0],
                Err(Stop::ThreadExit { status }) => status,
                Err(stop) => {
                    eprintln!("[{name}] stopped: {stop}");
                    divax_native::ult::SCE_ULT_ERROR_STATE
                }
            };
            done(status);
        })
        .is_ok()
}

pub(crate) fn memory_view() -> Option<GuestMemory> {
    lock().memory.as_ref().map(GuestMemory::view)
}

/// Remember the guest memory so threads can be started. Called once at boot.
pub(crate) fn init(memory: &GuestMemory) {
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
    mem: &mut GuestMemory,
    timeout: u32,
    label: &str,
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
    let started = Instant::now();
    let mut reported = false;
    loop {
        if ready(&mut guard) {
            return Ok(guard);
        }
        let now = Instant::now();
        if let Some(deadline) = deadline
            && now >= deadline
        {
            drop(guard);
            let _ = mem.write_u32(timeout, 0);
            return Err(SCE_KERNEL_ERROR_WAIT_TIMEOUT);
        }
        let wait = match deadline {
            Some(deadline) => (deadline - now).min(Duration::from_millis(200)),
            None => Duration::from_millis(200),
        };
        guard = cv
            .wait_timeout(guard, wait)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        if !reported && started.elapsed() >= Duration::from_secs(3) {
            reported = true;
            eprintln!(
                "[native] {} has waited 3 s: kernel wait {}",
                std::thread::current().name().unwrap_or("?"),
                label
            );
        }
    }
}

// ---- semaphores ---------------------------------------------------------------------------

/// Semaphores are native (`divax_native::sync`); the import table points there.
pub use divax_native::sync::{create_sema, delete_sema, signal_sema, wait_sema};

// ---- threads --------------------------------------------------------------------------------

/// The platform's thread creation: a dormant thread named by the guest string at `name`, to run
/// `entry` on a stack of `stack_size` bytes. Its UID, or an error code.
pub(crate) fn thread_create(mem: &mut GuestMemory, name: u32, entry: u32, stack_size: u32) -> u32 {
    if stack_size < 0x1000 {
        return SCE_KERNEL_ERROR_ILLEGAL_STACK_SIZE;
    }
    let mut bytes = Vec::new();
    for at in name..name.saturating_add(32) {
        match mem.read_u8(at) {
            Some(0) | None => break,
            Some(byte) => bytes.push(byte),
        }
    }
    let name = String::from_utf8_lossy(&bytes).into_owned();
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
    uid
}

/// The platform's thread start: a host thread runs the guest thread's entry with a copy of the
/// argument block on its stack. 0, or an error code.
pub(crate) fn thread_start(mem: &mut GuestMemory, uid: u32, arg_size: u32, arg_ptr: u32) -> u32 {
    let (entry, stack_size, name, view) = {
        let mut k = lock();
        let memory = k.memory.as_ref().map(GuestMemory::view);
        let Some(thread) = k.threads.get_mut(&uid) else {
            return SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID;
        };
        if thread.run != Run::Dormant {
            return SCE_KERNEL_ERROR_NOT_DORMANT;
        }
        thread.run = Run::Running;
        (thread.entry, thread.stack_size, thread.name.clone(), memory)
    };
    let Some(mut thread_mem) = view else {
        return SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID;
    };
    let size = stack_size.next_multiple_of(0x1000);
    let Some(base) = crate::runtime::alloc_memblock_space(size) else {
        return 0x8002_710B; // SCE_KERNEL_ERROR_NO_MEMORY
    };
    let mut new = Cpu::new();
    new.fpscr = divax_rt::vfp::FPSCR_VITA_INITIAL;
    let mut sp = base + size;
    if arg_size > 0 && arg_ptr != 0 {
        let Some(bytes) = mem.read_bytes(arg_ptr, arg_size) else {
            return 0x8002_0003; // SCE_KERNEL_ERROR_ILLEGAL_ADDR
        };
        sp = (sp - arg_size) & !0xF;
        let _ = thread_mem.write_bytes(sp, &bytes);
        new.r[1] = sp;
    }
    new.r[0] = arg_size;
    new.r[13] = sp & !7;
    let spawned = std::thread::Builder::new()
        .name(format!("guest {name}"))
        .stack_size(guest_host_stack())
        .spawn(move || {
            pin_guest_thread(entry);
            divax_rt::system::set_thread_id(uid);
            init_thread_tls(&mut new, &mut thread_mem, uid, (base, base + size));
            let status = match exec::run(&mut new, &mut thread_mem, entry) {
                Ok(()) => new.r[0],
                Err(Stop::ThreadExit { status }) => status,
                Err(stop) => {
                    eprintln!("[thread {name} 0x{uid:x}] stopped: {stop}");
                    0x8002_8000
                }
            };
            if let Some(t) = lock().threads.get_mut(&uid) {
                t.run = Run::Done(status);
            }
            notify();
        });
    if spawned.is_ok() {
        0
    } else {
        // Not started: put it back to dormant so a wait on it does not hang forever.
        if let Some(t) = lock().threads.get_mut(&uid) {
            t.run = Run::Dormant;
        }
        notify();
        0x8002_8000
    }
}

/// The platform's wait for a thread's end (`timeout`: microseconds at the address, none if 0):
/// the exit status, also written to `status_out` if it is not 0; or an error code.
pub(crate) fn thread_wait_end(
    mem: &mut GuestMemory,
    uid: u32,
    status_out: u32,
    timeout: u32,
) -> u32 {
    let label = {
        let k = lock();
        let Some(t) = k.threads.get(&uid) else {
            return SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID;
        };
        let state = match t.run {
            Run::Dormant => "dormant",
            Run::Running => "running",
            Run::Done(_) => "done",
        };
        let running: Vec<String> = k
            .threads
            .iter()
            .filter(|(id, t)| **id != uid && matches!(t.run, Run::Running))
            .map(|(id, t)| format!("0x{id:x}:{}", t.name))
            .collect();
        format!(
            "thread end uid=0x{uid:x} target '{}' ({state}), other running: {}",
            t.name,
            running.join(", ")
        )
    };
    let result = wait_until(mem, timeout, &label, |k| {
        k.threads
            .get(&uid)
            .is_none_or(|t| matches!(t.run, Run::Done(_) | Run::Dormant))
    });
    match result {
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
    }
}

/// The platform's thread deletion: a thread that is not running. 0, or an error code.
pub(crate) fn thread_delete(uid: u32) -> u32 {
    let mut k = lock();
    match k.threads.get(&uid).map(|t| t.run) {
        None => SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID,
        Some(Run::Running) => SCE_KERNEL_ERROR_NOT_DORMANT,
        Some(_) => {
            k.threads.remove(&uid);
            0
        }
    }
}

/// Start the display queue thread: it runs the game's display callback once per queued entry,
/// in order, with the entry's copy of the callback data, on a guest thread of its own.
pub(crate) fn spawn_display_queue(callback: u32) -> std::sync::mpsc::Sender<u32> {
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
    let stack = crate::runtime::alloc_memblock_space(0x4000).unwrap_or(0);
    std::thread::Builder::new()
        .name("guest SceGxmDisplayQueue".into())
        .stack_size(guest_host_stack())
        .spawn(move || {
            crate::platform::guest_thread(1);
            divax_rt::system::set_thread_id(uid);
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
                    eprintln!("[SceGxmDisplayQueue] stopped: {stop}");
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
pub(crate) const PROCESS_ID: u32 = divax_native::system::PROCESS_ID;
/// `SCE_KERNEL_DEFAULT_PRIORITY_USER`.
const DEFAULT_PRIORITY: u32 = divax_native::syslib::DEFAULT_PRIORITY;

/// `SceKernelThreadInfo` of thread `uid` (0: the caller) to `info`: 0, or an error code.
pub(crate) fn thread_info_at(mem: &mut GuestMemory, uid: u32, info: u32) -> u32 {
    let uid = if uid == 0 { current() } else { uid };
    let found = {
        let k = lock();
        k.threads
            .get(&uid)
            .map(|t| (t.name.clone(), t.entry, t.stack_size, t.run))
    };
    let Some((name, entry, stack_size, run)) = found else {
        return SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID;
    };
    if info == 0 {
        return 0x8002_0006; // SCE_KERNEL_ERROR_ILLEGAL_ADDR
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
    0
}

thread_local! {
    /// This thread's TLS area (the kernel's 0x800 bytes, then the program's block).
    static TLS_AREA: Cell<u32> = const { Cell::new(0) };
}

/// The kernel's part of a thread's TLS area, below the program's (`SCE_KERNEL_TLS_SIZE`).
pub(crate) const KERNEL_TLS_SIZE: u32 = 0x800;
/// The per-process stack canary (`STACK_CHECK_GUARD`); also `__stack_chk_guard`.
pub(crate) const STACK_CHECK_GUARD: u32 = 0xC325_C2A7;

/// Give the calling host thread its guest TLS area, as the Vita kernel does for a new thread:
/// slots 1–3 and 6–9 (thread id, stack top and bottom, setjmp key, stack guard, priority,
/// affinity), then a copy of the program's TLS template; TPIDRURO points at the program's part.
pub(crate) fn init_thread_tls(cpu: &mut Cpu, mem: &mut GuestMemory, uid: u32, stack: (u32, u32)) {
    let (template, filesz, memsz) = crate::runtime::tls_template();
    let size = KERNEL_TLS_SIZE + memsz.next_multiple_of(16);
    let area = crate::runtime::driver_alloc(size);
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

/// Wait until every guest thread but the main one has ended, or until `deadline`. Returns how many
/// were still running.
pub(crate) fn wait_other_threads(deadline: Option<Instant>) -> usize {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_threads_are_created_dormant_and_deleted() {
        let mut mem = GuestMemory::new(0x1000).unwrap();
        mem.write_bytes(0x100, b"worker\0").unwrap();
        assert_eq!(
            thread_create(&mut mem, 0x100, 0x8100_0000, 0x100),
            SCE_KERNEL_ERROR_ILLEGAL_STACK_SIZE
        );
        let uid = thread_create(&mut mem, 0x100, 0x8100_0000, 0x4000);
        assert!(uid < 0x8000_0000);
        assert_eq!(lock().threads[&uid].name, "worker");
        // A dormant thread has nothing to wait for.
        assert_eq!(thread_wait_end(&mut mem, uid, 0, 0), 0);
        assert_eq!(thread_delete(uid), 0);
        assert_eq!(thread_delete(uid), SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID);
        assert_eq!(
            thread_wait_end(&mut mem, uid, 0, 0),
            SCE_KERNEL_ERROR_ILLEGAL_THREAD_ID
        );
    }
}
