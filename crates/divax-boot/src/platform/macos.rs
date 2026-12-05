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

unsafe extern "C" {
    fn setiopolicy_np(iotype: i32, scope: i32, policy: i32) -> i32;
    fn sysctlbyname(
        name: *const std::ffi::c_char,
        old: *mut std::ffi::c_void,
        old_len: *mut usize,
        new: *const std::ffi::c_void,
        new_len: usize,
    ) -> i32;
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

/// A quarter of the installed memory: macOS keeps no simple count of what it could free.
pub fn available_memory() -> Option<u64> {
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
    ok.then_some(bytes / 4)
}
