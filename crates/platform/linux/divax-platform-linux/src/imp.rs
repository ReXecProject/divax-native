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

/// One logical CPU per physical core (the first SMT sibling of each), in order:
/// an SMT sibling shares the core's execution units, so spreading guest threads
/// over siblings would have them contend exactly when the game is busiest.
/// Falls back to every other logical CPU when no topology is readable.
pub fn physical_cores() -> &'static [usize] {
    static CORES: std::sync::OnceLock<Vec<usize>> = std::sync::OnceLock::new();
    CORES.get_or_init(|| {
        let mut seen: std::collections::BTreeMap<(String, String), usize> =
            std::collections::BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu") {
            for entry in entries.flatten() {
                let Some(cpu) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| n.strip_prefix("cpu"))
                    .and_then(|n| n.parse::<usize>().ok())
                else {
                    continue;
                };
                let topo = entry.path().join("topology");
                let core = std::fs::read_to_string(topo.join("core_id")).unwrap_or_default();
                let pkg =
                    std::fs::read_to_string(topo.join("physical_package_id")).unwrap_or_default();
                seen.entry((pkg.trim().to_string(), core.trim().to_string()))
                    .and_modify(|cur| *cur = (*cur).min(cpu))
                    .or_insert(cpu);
            }
        }
        let mut cores: Vec<usize> = seen.into_values().collect();
        cores.sort_unstable();
        if cores.is_empty() {
            let n = std::thread::available_parallelism().map_or(1, |n| n.get());
            cores = (0..n).step_by(2).collect();
            if cores.is_empty() {
                cores.push(0);
            }
        }
        cores
    })
}

/// Place a guest thread on its own physical core (by `index`, around the guest cores)
/// with the frame thread's priority: a guest main thread migrating between
/// cores, or sharing execution units with a busy sibling, paces its frames
/// unevenly in a way the host's 60 FPS lock then faithfully reproduces.
///
/// The last physical core is reserved for the render thread and the one before it for the audio
/// device/sound threads, so guest work never preempts frame presentation or the mixer.
pub fn guest_thread(index: usize) {
    frame_thread_priority();
    let cores = physical_cores();
    if cores.is_empty() {
        return;
    }
    let guest = if cores.len() > 2 {
        &cores[..cores.len() - 2]
    } else {
        &cores[..1]
    };
    pin_cpu(guest[index % guest.len()]);
}

/// Pin the calling thread to a physical core (see `physical_cores`); `usize::MAX` selects the
/// last core (render), `usize::MAX - 1` the second-to-last (audio).
pub fn pin_to(index: usize) {
    let cores = physical_cores();
    if cores.is_empty() {
        return;
    }
    let cpu = if index == usize::MAX {
        *cores.last().expect("checked above")
    } else if index == usize::MAX - 1 {
        cores[cores.len().saturating_sub(2)]
    } else {
        cores[index % cores.len()]
    };
    pin_cpu(cpu);
}

fn pin_cpu(cpu: usize) {
    // SAFETY: sets only the calling thread's affinity mask (pid 0 = self).
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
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
        // Archives are unpacked in reading bursts through scattered slices:
        // the kernel's normal readahead window hides cold-read latency there,
        // where FADV_RANDOM would serialize every slice's miss.
        let advice = if sequential {
            libc::POSIX_FADV_SEQUENTIAL
        } else {
            libc::POSIX_FADV_NORMAL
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

/// Total physical memory (`MemTotal`), in bytes.
pub fn total_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

/// Memory the system can give without swapping (`MemAvailable`), in bytes.
pub fn available_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find(|l| l.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

/// Default per-user data directory (`$XDG_DATA_HOME/divax` or `~/.local/share/divax`).
pub fn default_data_dir() -> std::path::PathBuf {
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        return std::path::PathBuf::from(data_home).join("divax");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return std::path::PathBuf::from(home).join(".local/share/divax");
    }
    std::path::PathBuf::from("divax-data")
}
