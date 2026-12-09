//! macOS: Finder and the system's file dialog.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// Open a folder, file or web address with its default app.
pub fn open(path: &Path) -> std::io::Result<ExitStatus> {
    Command::new("open").arg(path).status()
}

/// Show a file selected in its folder.
pub fn reveal(path: &Path) -> std::io::Result<ExitStatus> {
    Command::new("open").arg("-R").arg(path).status()
}


/// The macOS folder dialog, through AppleScript.
pub fn choose_folder(prompt: &str) -> Option<PathBuf> {
    let script = format!(
        "POSIX path of (choose folder with prompt \"{}\")",
        prompt.replace('"', "'")
    );
    let out = Command::new("osascript").args(["-e", &script]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!path.is_empty()).then(|| PathBuf::from(path))
}
