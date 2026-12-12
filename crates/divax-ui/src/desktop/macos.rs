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

fn run_script(script: String) -> Option<PathBuf> {
    let out = Command::new("osascript").args(["-e", &script]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// An existing `.divaxsave` to open, through AppleScript.
pub fn choose_save_file(prompt: &str) -> Option<PathBuf> {
    run_script(format!(
        "POSIX path of (choose file with prompt \"{}\")",
        prompt.replace('"', "'")
    ))
}

/// Where to write a new `.divaxsave`, through AppleScript.
pub fn save_file_destination(prompt: &str, file_name: &str) -> Option<PathBuf> {
    run_script(format!(
        "POSIX path of (choose file name with prompt \"{}\" default name \"{}\")",
        prompt.replace('"', "'"),
        file_name.replace('"', "'")
    ))
    .map(|mut p| {
        if p.extension().is_none() {
            p.set_extension("divaxsave");
        }
        p
    })
}
