//! Linux: `xdg-open`, and the desktop's file dialog through zenity (GNOME and most others) or
//! kdialog (KDE), whichever is installed: no toolkit linked into the launcher.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

/// Open a folder, file or web address with its default app.
pub fn open(path: &Path) -> std::io::Result<ExitStatus> {
    Command::new("xdg-open")
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|mut child| {
            // xdg-open returns once the app is started; reaped on a thread of its own.
            std::thread::spawn(move || child.wait());
            ExitStatus::default()
        })
}

/// Show a file in its folder (file managers differ in selecting it; the folder opens).
pub fn reveal(path: &Path) -> std::io::Result<ExitStatus> {
    open(path.parent().unwrap_or(path))
}


/// A folder dialog: zenity, else kdialog. None when cancelled or when neither is installed.
pub fn choose_folder(prompt: &str) -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let mut zenity = Command::new("zenity");
    zenity.args(["--file-selection", "--directory", "--title", prompt]);
    let mut kdialog = Command::new("kdialog");
    kdialog.args(["--title", prompt, "--getexistingdirectory", &home]);
    for mut dialog in [zenity, kdialog] {
        match dialog.stderr(Stdio::null()).output() {
            Ok(out) => {
                if !out.status.success() {
                    return None;
                }
                let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
                return (!path.is_empty()).then(|| PathBuf::from(path));
            }
            Err(_) => continue,
        }
    }
    None
}
