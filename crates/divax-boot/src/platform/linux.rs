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
/// it). On Linux, also tighten timer slack to 1 µs so `clock_nanosleep` wakes on schedule.
pub fn frame_thread_priority() {
    // SAFETY: changes only the calling thread's nice level and timer slack.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, -10);
        #[cfg(target_os = "linux")]
        libc::prctl(libc::PR_SET_TIMERSLACK, 1, 0, 0, 0);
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

/// Underlying storage medium used to tune read-ahead and concurrency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageKind {
    Nvme,
    Ssd,
    Hdd,
}

impl StorageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StorageKind::Nvme => "NVMe",
            StorageKind::Ssd => "SSD",
            StorageKind::Hdd => "HDD",
        }
    }
}

/// Detect whether `path` resides on NVMe, SATA/USB SSD, or spinning disk via `/sys/dev/block`.
pub fn storage_kind(path: &std::path::Path) -> StorageKind {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return StorageKind::Ssd;
    };
    let dev = meta.dev();
    let major = libc::major(dev);
    let minor = libc::minor(dev);
    let block_dir = std::path::PathBuf::from(format!("/sys/dev/block/{major}:{minor}"));
    let Ok(canonical) = std::fs::canonicalize(&block_dir) else {
        return StorageKind::Ssd;
    };
    // Partition sysfs paths end at `.../nvme0n1/nvme0n1p2` or `.../sda/sda2`; check both leaf
    // and parent directory, plus `slaves/` for dm-crypt / LVM volumes.
    let mut dirs = vec![canonical.clone()];
    if let Some(parent) = canonical.parent() {
        dirs.push(parent.to_path_buf());
    }
    if let Ok(slaves) = std::fs::read_dir(canonical.join("slaves")) {
        for s in slaves.flatten() {
            if let Ok(target) = std::fs::canonicalize(s.path()) {
                dirs.push(target.clone());
                if let Some(p) = target.parent() {
                    dirs.push(p.to_path_buf());
                }
            }
        }
    }
    let is_nvme = dirs.iter().any(|d| {
        d.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("nvme"))
    });
    if is_nvme {
        return StorageKind::Nvme;
    }
    for d in &dirs {
        if let Ok(rot) = std::fs::read_to_string(d.join("queue/rotational")) {
            return if rot.trim() == "0" {
                StorageKind::Ssd
            } else {
                StorageKind::Hdd
            };
        }
    }
    StorageKind::Ssd
}

/// Open a read-only asset file with Linux page-cache hints (`POSIX_FADV_SEQUENTIAL` for
/// streaming media, `POSIX_FADV_RANDOM` for scattered archives).
pub fn open_readonly_fast(path: &std::path::Path, sequential: bool) -> std::io::Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::File::open(path)?;
    #[cfg(target_os = "linux")]
    {
        let advice = if sequential {
            libc::POSIX_FADV_SEQUENTIAL
        } else {
            libc::POSIX_FADV_RANDOM
        };
        // SAFETY: valid file descriptor from `File::open`.
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, advice) };
    }
    let _ = sequential;
    Ok(file)
}

/// Ask the kernel to asynchronously populate (`POSIX_FADV_WILLNEED`) or mark random (`RANDOM`)
/// a file range. Returns `true` when the kernel handles the prefetch hint directly.
pub fn advise_file_read(file: &std::fs::File, offset: u64, len: u64, random: bool) -> bool {
    use std::os::unix::io::AsRawFd;
    #[cfg(target_os = "linux")]
    {
        let advice = if random {
            libc::POSIX_FADV_RANDOM
        } else {
            libc::POSIX_FADV_WILLNEED
        };
        // SAFETY: valid descriptor; kernel bounds-checks `offset`/`len`.
        unsafe { libc::posix_fadvise(file.as_raw_fd(), offset as i64, len as i64, advice) == 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, offset, len, random);
        false
    }
}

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
