//! Windows: the performance counter, MMCSS ("Games") for the frame thread, high-resolution
//! waitable timers, and background threads with low I/O priority.

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Duration;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
#[cfg(not(target_vendor = "uwp"))]
use windows_sys::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, GetCurrentThread, INFINITE,
    SetThreadPriority, SetWaitableTimer, THREAD_MODE_BACKGROUND_BEGIN, THREAD_PRIORITY_HIGHEST,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};

fn frequency() -> u64 {
    static F: OnceLock<u64> = OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: writes the value it is given.
        unsafe { QueryPerformanceFrequency(&mut f) };
        (f as u64).max(1)
    })
}

/// The performance counter in ns: what DXGI's frame statistics (present times) count.
pub fn present_clock_ns() -> u64 {
    let mut t = 0i64;
    // SAFETY: writes the value it is given.
    unsafe { QueryPerformanceCounter(&mut t) };
    (u128::from(t as u64) * 1_000_000_000 / u128::from(frequency())) as u64
}

/// The frame thread joins the "Games" multimedia class (MMCSS lifts it above ordinary threads
/// while it runs), with the highest normal priority where MMCSS is not available.
pub fn frame_thread_priority() {
    #[cfg(target_vendor = "uwp")]
    {
        // UWP / Xbox One does not expose `avrt.dll`; boost thread priority directly.
        // SAFETY: sets the calling thread's own priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    }
    #[cfg(not(target_vendor = "uwp"))]
    {
        let name: Vec<u16> = "Games\0".encode_utf16().collect();
        let mut index = 0u32;
        // SAFETY: a NUL-terminated name, and the calling thread's handle.
        unsafe {
            if AvSetMmThreadCharacteristicsW(name.as_ptr(), &mut index).is_null() {
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
        }
    }
}

thread_local! {
    /// This thread's high-resolution timer (Windows 10 1803 and newer), made on first use.
    static TIMER: Cell<HANDLE> = const { Cell::new(std::ptr::null_mut()) };
}

/// Sleep `wait` on a high-resolution waitable timer: ordinary sleeps round up to the 15.6 ms
/// system tick (or 1 ms with `timeBeginPeriod`), too coarse to pace frames.
pub fn sleep_precise(wait: Duration) {
    let timer = TIMER.with(|t| {
        if t.get().is_null() {
            // SAFETY: no name, no attributes; the handle lives as long as the thread.
            let h = unsafe {
                CreateWaitableTimerExW(
                    std::ptr::null(),
                    std::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            };
            t.set(h);
        }
        t.get()
    });
    if timer.is_null() {
        std::thread::sleep(wait);
        return;
    }
    // Negative: relative, in 100 ns units.
    let due = -((wait.as_nanos() / 100).max(1) as i64);
    // SAFETY: a timer of this thread; no completion routine.
    unsafe {
        if SetWaitableTimer(timer, &due, 0, None, std::ptr::null(), 0) != 0 {
            WaitForSingleObject(timer, INFINITE);
        } else {
            std::thread::sleep(wait);
        }
    }
}

// ---- files ---------------------------------------------------------------------------------

/// Read at `offset`. Windows moves the handle's position too, but DivaX keeps each file's
/// position itself, so several threads may read one file at once.
pub fn read_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

/// Write at `offset` (the handle's own position is not used).
pub fn write_at(file: &std::fs::File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, buf, offset)
}

/// Make the calling thread a background one: background mode lowers its CPU, I/O and memory
/// priority, so its reads wait for the game's.
pub fn background_thread() {
    // SAFETY: the calling thread's own priority.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}

/// Physical memory free now, in bytes.
pub fn available_memory() -> Option<u64> {
    #[cfg(target_vendor = "uwp")]
    {
        // GlobalMemoryStatusEx is not in the UWP AppContainer API family; stay conservative for
        // Xbox One (prefetch stays bounded so UWP Game/App memory limits are respected).
        Some(1 << 30)
    }
    #[cfg(not(target_vendor = "uwp"))]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: a zeroed struct with its length set, as the call wants.
        unsafe {
            let mut m: MEMORYSTATUSEX = std::mem::zeroed();
            m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            (GlobalMemoryStatusEx(&mut m) != 0).then_some(m.ullAvailPhys)
        }
    }
}
