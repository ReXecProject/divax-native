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

/// Guest-thread placement: the scheduler keeps guest threads spread on Windows,
/// and MMCSS is a per-thread class, not a placement tool. Priority only, as
/// `frame_thread_priority` does. (Pinning by physical core needs
/// `GetLogicalProcessorInformationEx` core mapping; left to the scheduler.)
pub fn guest_thread(_index: usize) {
    frame_thread_priority();
}

/// Placement is the scheduler's on Windows (see `guest_thread`).
pub fn pin_to(_index: usize) {}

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

/// Detect whether `path` resides on NVMe, SSD (no seek penalty), or HDD.
pub fn storage_kind(path: &std::path::Path) -> StorageKind {
    #[cfg(target_vendor = "uwp")]
    {
        let _ = path;
        StorageKind::Hdd
    }
    #[cfg(not(target_vendor = "uwp"))]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};

        #[repr(C)]
        struct StoragePropertyQuery {
            property_id: u32,
            query_type: u32,
            additional_parameters: [u8; 1],
        }
        #[repr(C)]
        struct DeviceSeekPenaltyDescriptor {
            version: u32,
            size: u32,
            incurs_seek_penalty: u8,
        }
        #[repr(C)]
        struct StorageAdapterDescriptor {
            version: u32,
            size: u32,
            max_transfer_length: u32,
            max_physical_pages: u32,
            alignment_mask: u32,
            adapter_uses_pio: u8,
            adapter_scans_down: u8,
            command_queueing: u8,
            accelerated_transfer: u8,
            bus_type: u8,
            bus_major_version: u16,
            bus_minor_version: u16,
            srb_type: u8,
            address_type: u8,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateFileW(
                lp_file_name: *const u16,
                dw_desired_access: u32,
                dw_share_mode: u32,
                lp_security_attributes: *const core::ffi::c_void,
                dw_creation_disposition: u32,
                dw_flags_and_attributes: u32,
                h_template_file: HANDLE,
            ) -> HANDLE;
            fn DeviceIoControl(
                h_device: HANDLE,
                dw_io_control_code: u32,
                lp_in_buffer: *const core::ffi::c_void,
                n_in_buffer_size: u32,
                lp_out_buffer: *mut core::ffi::c_void,
                n_out_buffer_size: u32,
                lp_bytes_returned: *mut u32,
                lp_overlapped: *mut core::ffi::c_void,
            ) -> i32;
        }
        const FILE_SHARE_READ_WRITE: u32 = 1 | 2;
        const OPEN_EXISTING: u32 = 3;
        const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002d_1400;
        const BUS_TYPE_NVME: u8 = 17;

        let Ok(canon) = std::fs::canonicalize(path) else {
            return StorageKind::Ssd;
        };
        let Some(drive) = canon
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .chars()
            .next()
            .filter(|c| c.is_ascii_alphabetic())
        else {
            return StorageKind::Ssd;
        };
        let volume: Vec<u16> = format!(r"\\.\{drive}:")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: queries storage metadata on a valid volume path with 0 desired access.
        let handle = unsafe {
            CreateFileW(
                volume.as_ptr(),
                0,
                FILE_SHARE_READ_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return StorageKind::Ssd;
        }
        let mut kind = StorageKind::Ssd;
        let mut bytes = 0u32;
        let adapter_query = StoragePropertyQuery {
            property_id: 1, // StorageAdapterProperty
            query_type: 0,  // PropertyStandardQuery
            additional_parameters: [0],
        };
        let mut adapter_desc: StorageAdapterDescriptor = unsafe { std::mem::zeroed() };
        // SAFETY: querying `StorageAdapterProperty` on the opened volume handle.
        if unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&raw const adapter_query).cast(),
                std::mem::size_of::<StoragePropertyQuery>() as u32,
                (&raw mut adapter_desc).cast(),
                std::mem::size_of::<StorageAdapterDescriptor>() as u32,
                &mut bytes,
                std::ptr::null_mut(),
            )
        } != 0
            && adapter_desc.bus_type == BUS_TYPE_NVME
        {
            kind = StorageKind::Nvme;
        } else {
            let seek_query = StoragePropertyQuery {
                property_id: 7, // StorageDeviceSeekPenaltyProperty
                query_type: 0,
                additional_parameters: [0],
            };
            let mut seek_desc: DeviceSeekPenaltyDescriptor = unsafe { std::mem::zeroed() };
            // SAFETY: querying `StorageDeviceSeekPenaltyProperty` on the opened volume handle.
            if unsafe {
                DeviceIoControl(
                    handle,
                    IOCTL_STORAGE_QUERY_PROPERTY,
                    (&raw const seek_query).cast(),
                    std::mem::size_of::<StoragePropertyQuery>() as u32,
                    (&raw mut seek_desc).cast(),
                    std::mem::size_of::<DeviceSeekPenaltyDescriptor>() as u32,
                    &mut bytes,
                    std::ptr::null_mut(),
                )
            } != 0
            {
                kind = if seek_desc.incurs_seek_penalty == 0 {
                    StorageKind::Ssd
                } else {
                    StorageKind::Hdd
                };
            }
        }
        // SAFETY: closes handle opened above.
        unsafe { CloseHandle(handle) };
        kind
    }
}

/// Open a read-only asset file with Windows caching flags (`FILE_FLAG_SEQUENTIAL_SCAN` or
/// `FILE_FLAG_RANDOM_ACCESS`).
pub fn open_readonly_fast(path: &std::path::Path, sequential: bool) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_RANDOM_ACCESS: u32 = 0x1000_0000;
    const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(if sequential {
            FILE_FLAG_SEQUENTIAL_SCAN
        } else {
            FILE_FLAG_RANDOM_ACCESS
        })
        .open(path)
}

/// Page-cache read-ahead hint (handled synchronously via `read_at` fallback on Windows).
pub fn advise_file_read(_file: &std::fs::File, _offset: u64, _len: u64, _random: bool) -> bool {
    false
}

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

/// Total physical memory installed on this system, in bytes.
pub fn total_memory() -> Option<u64> {
    #[cfg(target_vendor = "uwp")]
    {
        None
    }
    #[cfg(not(target_vendor = "uwp"))]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: a zeroed struct with its length set.
        unsafe {
            let mut m: MEMORYSTATUSEX = std::mem::zeroed();
            m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            (GlobalMemoryStatusEx(&mut m) != 0).then_some(m.ullTotalPhys)
        }
    }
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

/// Logical CPU indices for thread pinning (Windows leaves core placement to the scheduler).
pub fn physical_cores() -> &'static [usize] {
    static CORES: OnceLock<Vec<usize>> = OnceLock::new();
    CORES.get_or_init(|| {
        let n = std::thread::available_parallelism().map_or(1, |n| n.get());
        (0..n).collect()
    })
}

/// Default per-user data directory (`%LOCALAPPDATA%\DivaX`).
pub fn default_data_dir() -> std::path::PathBuf {
    if let Some(appdata) = std::env::var_os("LOCALAPPDATA") {
        return std::path::PathBuf::from(appdata).join("DivaX");
    }
    std::path::PathBuf::from("divax-data")
}
