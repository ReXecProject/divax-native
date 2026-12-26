//! macOS: the mach clock, QoS classes and the time-constraint policy.

use std::sync::OnceLock;
use std::time::Duration;

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> i32;
    fn mach_wait_until(deadline: u64) -> i32;
    fn pthread_self() -> usize;
    fn pthread_mach_thread_np(thread: usize) -> u32;
    fn thread_policy_set(thread: u32, flavor: u32, info: *const u32, count: u32) -> i32;
    fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
}

fn timebase() -> (u64, u64) {
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    *TIMEBASE.get_or_init(|| {
        let mut tb = Timebase { numer: 1, denom: 1 };
        // SAFETY: writes the struct it is given.
        unsafe { mach_timebase_info(&mut tb) };
        (u64::from(tb.numer.max(1)), u64::from(tb.denom.max(1)))
    })
}

/// The mach clock (`mach_absolute_time`) in ns: what `CACurrentMediaTime`, and so Metal's
/// presented times, count.
pub fn present_clock_ns() -> u64 {
    let (numer, denom) = timebase();
    // SAFETY: a plain clock read.
    (u128::from(unsafe { mach_absolute_time() }) * u128::from(numer) / u128::from(denom)) as u64
}

/// The user-interactive class: at the default class macOS lets sleeps run up to ~7 ms long
/// (timer leeway), so frames came 10–24 ms apart at 60 fps.
pub fn frame_thread_priority() {
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    // SAFETY: plain libSystem call on the current thread.
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

/// Guest-thread placement: macOS owns placement (no affinity API), so this is
/// the QoS bump only — the scheduler spreads guest threads over performance
/// cores itself on Apple silicon.
pub fn guest_thread(_index: usize) {
    frame_thread_priority();
}

/// Placement is the scheduler's on macOS (no affinity API).
pub fn pin_to(_index: usize) {}

/// Sleep `wait` under the time-constraint policy, whose wakeups the kernel does not defer; the
/// thread goes back to the standard policy for the frame's work.
pub fn sleep_precise(wait: Duration) {
    const THREAD_STANDARD_POLICY: u32 = 1;
    const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
    let (numer, denom) = timebase();
    let ticks = |ns: u64| ns * denom / numer;
    // SAFETY: libSystem calls on the current thread with valid arguments.
    unsafe {
        let thread = pthread_mach_thread_np(pthread_self());
        // period, computation, constraint, preemptible
        let rt = [0, ticks(1_000_000) as u32, ticks(2_000_000) as u32, 1];
        let realtime = thread_policy_set(thread, THREAD_TIME_CONSTRAINT_POLICY, rt.as_ptr(), 4) == 0;
        mach_wait_until(mach_absolute_time() + ticks(wait.as_nanos() as u64));
        if realtime {
            thread_policy_set(thread, THREAD_STANDARD_POLICY, std::ptr::null(), 0);
        }
    }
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

/// Apple Silicon Macs ship unified NVMe SSDs; Intel Macs default to SSD.
pub fn storage_kind(_path: &std::path::Path) -> StorageKind {
    if cfg!(target_arch = "aarch64") {
        StorageKind::Nvme
    } else {
        StorageKind::Ssd
    }
}

#[repr(C)]
struct Radvisory {
    ra_offset: i64,
    ra_count: i32,
}

unsafe extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn setiopolicy_np(iotype: i32, scope: i32, policy: i32) -> i32;
    fn sysctlbyname(
        name: *const std::ffi::c_char,
        old: *mut std::ffi::c_void,
        old_len: *mut usize,
        new: *const std::ffi::c_void,
        new_len: usize,
    ) -> i32;
}

/// Open a read-only asset file with macOS read-ahead toggled for sequential vs random access.
pub fn open_readonly_fast(path: &std::path::Path, sequential: bool) -> std::io::Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    const F_RDAHEAD: i32 = 45;
    let file = std::fs::File::open(path)?;
    // SAFETY: `F_RDAHEAD` takes a `c_int` flag (1 enable / 0 disable) on a valid fd.
    unsafe { fcntl(file.as_raw_fd(), F_RDAHEAD, i32::from(sequential)) };
    Ok(file)
}

/// Ask macOS (`F_RDADVISE`) to asynchronously stage `[offset, offset + len)` into the UBC page
/// cache without copying into userspace.
pub fn advise_file_read(file: &std::fs::File, offset: u64, len: u64, random: bool) -> bool {
    use std::os::unix::io::AsRawFd;
    const F_RDADVISE: i32 = 44;
    if random {
        return false;
    }
    let adv = Radvisory {
        ra_offset: offset as i64,
        ra_count: len.min(i32::MAX as u64) as i32,
    };
    // SAFETY: `F_RDADVISE` reads `Radvisory` from pointer on a valid fd.
    unsafe { fcntl(file.as_raw_fd(), F_RDADVISE, &adv) == 0 }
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

/// Make the calling thread a background one: the background QoS class, and throttled disk I/O,
/// which macOS holds back while other I/O is waiting.
pub fn background_thread() {
    const QOS_CLASS_BACKGROUND: u32 = 0x09;
    const IOPOL_TYPE_DISK: i32 = 0;
    const IOPOL_SCOPE_THREAD: i32 = 1;
    const IOPOL_THROTTLE: i32 = 3;
    // SAFETY: libSystem calls on the current thread.
    unsafe {
        pthread_set_qos_class_self_np(QOS_CLASS_BACKGROUND, 0);
        setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_THREAD, IOPOL_THROTTLE);
    }
}

/// Total physical memory installed on this Mac, in bytes.
pub fn total_memory() -> Option<u64> {
    let mut bytes = 0u64;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: writes at most `len` bytes into `bytes`.
    let ok = unsafe {
        sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &mut len,
            std::ptr::null(),
            0,
        )
    } == 0;
    ok.then_some(bytes)
}

/// A quarter of the installed memory: macOS keeps no simple count of what it could free.
pub fn available_memory() -> Option<u64> {
    total_memory().map(|b| b / 4)
}

/// Logical CPU indices for thread pinning (macOS leaves scheduling to the kernel).
pub fn physical_cores() -> &'static [usize] {
    static CORES: OnceLock<Vec<usize>> = OnceLock::new();
    CORES.get_or_init(|| {
        let n = std::thread::available_parallelism().map_or(1, |n| n.get());
        (0..n).collect()
    })
}

/// Default per-user data directory (`~/Library/Application Support/DivaX`).
pub fn default_data_dir() -> std::path::PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        return std::path::PathBuf::from(home).join("Library/Application Support/DivaX");
    }
    std::path::PathBuf::from("divax-data")
}

// ---- macOS / KosmicKrisp quirks ------------------------------------------------------------

#[repr(C)]
struct Rlimit {
    rlim_cur: u64,
    rlim_max: u64,
}

unsafe extern "C" {
    fn getrlimit(resource: i32, rlim: *mut Rlimit) -> i32;
    fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
}

/// Raise the soft open-file limit (`RLIMIT_NOFILE`) from macOS's GUI LaunchServices default of
/// `256` up to `8192` (capped by `rlim_max`). Without this, titles with many prefetched files
/// (such as Project DIVA f's 265-file `read-profile.txt`) hit `EMFILE` (`errno=24`), failing
/// `dlopen` for `libvulkan.dylib` and `libobjc-trampolines.dylib`.
pub fn raise_nofile_limit() {
    const RLIMIT_NOFILE: i32 = 8;
    const TARGET: u64 = 8192;
    let mut lim = Rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: valid pointer to `Rlimit` for `RLIMIT_NOFILE`.
    if unsafe { getrlimit(RLIMIT_NOFILE, &mut lim) } != 0 {
        return;
    }
    let want = TARGET.min(lim.rlim_max);
    if lim.rlim_cur < want {
        lim.rlim_cur = want;
        // SAFETY: valid pointer to `Rlimit` with `rlim_cur <= rlim_max`.
        let _ = unsafe { setrlimit(RLIMIT_NOFILE, &lim) };
    }
}

/// Default for `DIVAX_SHADER_FAST` on macOS (KosmicKrisp Vulkan-on-Metal translation).
///
/// Skipping `h16` half-precision range clamping and NaN/Inf sanitization (`fast_f16 = true`)
/// causes sparkling/shimmering static ("fireflies") on character lighting shaders translated
/// through KosmicKrisp. Returning `false` keeps `h16` sanitization active on macOS while
/// leaving Windows and Linux Vulkan defaults untouched.
pub const fn kosmickrisp_fast_f16_default() -> bool {
    false
}

/// Default for `DIVAX_SHADER_INVARIANT` on macOS (KosmicKrisp Vulkan-on-Metal translation).
///
/// Project DIVA f / F 2nd / X draw characters in two passes using different vertex shaders
/// with `LESS_OR_EQUAL` depth testing. Without SPIR-V `Invariant` + `NoContraction`, Apple's
/// Metal compiler fuses different `a * b + c` sequences into `fma`, causing 1-ULP depth
/// mismatches (black/white speckled z-fighting hatches). Returning `true` keeps vertex
/// position math bit-exact across passes on macOS while leaving Windows/Linux untouched.
pub const fn kosmickrisp_invariant_vertex_default() -> bool {
    true
}
