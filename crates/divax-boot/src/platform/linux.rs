//! Linux and Android (the same kernel): `CLOCK_MONOTONIC`, nice levels and absolute-deadline
//! sleeps. `CLOCK_MONOTONIC` is also the clock `VK_GOOGLE_display_timing` reports on.

use std::time::Duration;

fn monotonic() -> libc::timespec {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: writes the struct it is given.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t
}

/// `CLOCK_MONOTONIC` in ns: the clock the Vulkan renderer reports presented frames on.
pub fn present_clock_ns() -> u64 {
    let t = monotonic();
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

/// Ahead of ordinary threads, as far as this user may (`RLIMIT_NICE`; nothing changes without
/// it). The kernel's timers have no leeway to shrink as macOS's do.
pub fn frame_thread_priority() {
    // SAFETY: changes only the calling thread's nice level.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, -10);
    }
}

/// Sleep `wait`, to an absolute deadline so a signal does not stretch it.
pub fn sleep_precise(wait: Duration) {
    let now = monotonic();
    let ns = now.tv_nsec as u64 + wait.subsec_nanos() as u64;
    let deadline = libc::timespec {
        tv_sec: now.tv_sec + wait.as_secs() as libc::time_t + (ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (ns % 1_000_000_000) as _,
    };
    // SAFETY: sleeps the calling thread until the deadline; EINTR just ends it early, and the
    // caller spins the rest.
    unsafe {
        libc::clock_nanosleep(
            libc::CLOCK_MONOTONIC,
            libc::TIMER_ABSTIME,
            &deadline,
            std::ptr::null_mut(),
        )
    };
}

// ---- files ---------------------------------------------------------------------------------

/// Read at `offset` without moving the file's position (`pread`): several threads may read one
/// file at once.
pub fn read_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

/// Write at `offset` without moving the file's position (`pwrite`).
pub fn write_at(file: &std::fs::File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, buf, offset)
}

/// Make the calling thread a background one: lowest CPU priority, and the idle I/O class, so its
/// reads wait for the disk to be free of everyone else's (honoured by the BFQ scheduler, which
/// SD cards and USB sticks usually get; the reader also pauses itself while the game reads).
pub fn background_thread() {
    const IOPRIO_WHO_PROCESS: libc::c_long = 1;
    const IOPRIO_CLASS_IDLE: libc::c_long = 3;
    // SAFETY: changes only the calling thread's priorities.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 19);
        libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            0 as libc::c_long,
            IOPRIO_CLASS_IDLE << 13,
        );
    }
}

/// Memory the system can give without swapping (`MemAvailable`), in bytes.
pub fn available_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find(|l| l.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}
