use std::path::{Path, PathBuf};
use std::process::ExitStatus;

pub fn open(_path: &Path) -> std::io::Result<ExitStatus> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "desktop open unavailable on iOS",
    ))
}

pub fn reveal(_path: &Path) -> std::io::Result<ExitStatus> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "desktop reveal unavailable on iOS",
    ))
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
