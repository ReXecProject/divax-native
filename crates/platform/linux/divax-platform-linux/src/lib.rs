//! Linux and Android platform services for `divax-boot` (the same kernel):
//! `CLOCK_MONOTONIC`, nice levels and absolute-deadline sleeps, file read-ahead
//! advice and storage probing. On other hosts this crate is a portable stub
//! with the same API, so the workspace still builds there.

#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod desktop;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod display;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod process;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use imp::*;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub use stub::*;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod stub {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    pub mod display {
        pub fn primary() -> Option<(u32, u32, f32)> {
            None
        }
        pub fn native_modes(_width_px: u32, _height_px: u32) -> Option<Vec<(u32, u32)>> {
            None
        }
    }

    pub mod desktop {
        use std::path::{Path, PathBuf};
        use std::process::ExitStatus;
        pub fn open(_path: &Path) -> std::io::Result<ExitStatus> {
            Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "linux stub"))
        }
        pub fn reveal(_path: &Path) -> std::io::Result<ExitStatus> {
            Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "linux stub"))
        }
        pub fn choose_folder(_prompt: &str) -> Option<PathBuf> {
            None
        }
        pub fn choose_file(_prompt: &str, _extensions: &[&str]) -> Option<PathBuf> {
            None
        }
        pub fn choose_save_file(_prompt: &str) -> Option<PathBuf> {
            None
        }
        pub fn save_file_destination(_prompt: &str, _file_name: &str) -> Option<PathBuf> {
            None
        }
    }

    pub mod process {
        use std::process::{Child, Command};
        pub fn new_process_group(_command: &mut Command) {}
        pub fn hide_console(_command: &mut Command) {}
        pub fn stop_tree(_child: &Child) {}
    }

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

    pub fn present_clock_ns() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
    }

    pub fn frame_thread_priority() {}

    pub fn guest_thread(_index: usize) {}

    pub fn pin_to(_index: usize) {}

    pub fn sleep_precise(wait: Duration) {
        std::thread::sleep(wait);
    }

    pub fn storage_kind(_path: &Path) -> StorageKind {
        StorageKind::Ssd
    }

    pub fn open_readonly_fast(path: &Path, _sequential: bool) -> std::io::Result<std::fs::File> {
        std::fs::File::open(path)
    }

    pub fn advise_file_read(_file: &std::fs::File, _offset: u64, _len: u64, _random: bool) -> bool {
        false
    }

    pub fn read_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        let mut f = file.try_clone()?;
        f.seek(SeekFrom::Start(offset))?;
        f.read(buf)
    }

    pub fn write_at(file: &std::fs::File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
        let mut f = file.try_clone()?;
        f.seek(SeekFrom::Start(offset))?;
        f.write(buf)
    }

    pub fn background_thread() {}

    pub fn total_memory() -> Option<u64> {
        None
    }

    pub fn available_memory() -> Option<u64> {
        None
    }

    pub fn physical_cores() -> &'static [usize] {
        &[0]
    }

    pub fn default_data_dir() -> PathBuf {
        PathBuf::from("divax-data")
    }
}
