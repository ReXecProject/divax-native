//! Windows: Explorer. The file dialog is not there yet.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// Open a folder, file or web address with its default app.
pub fn open(path: &Path) -> std::io::Result<ExitStatus> {
    Command::new("explorer").arg(path).status()
}

/// Show a file selected in its folder.
pub fn reveal(path: &Path) -> std::io::Result<ExitStatus> {
    Command::new("explorer")
        .arg(format!("/select,{}", path.display()))
        .status()
}

/// No file dialog yet: the paths are typed in the settings.
pub fn choose_file(_prompt: &str, _types: &[&str]) -> Option<PathBuf> {
    None
}
