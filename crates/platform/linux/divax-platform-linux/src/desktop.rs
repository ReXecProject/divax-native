//! Linux: `xdg-open` and zenity / kdialog file dialogs.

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
            std::thread::spawn(move || child.wait());
            ExitStatus::default()
        })
}

/// Show a file in its folder.
pub fn reveal(path: &Path) -> std::io::Result<ExitStatus> {
    open(path.parent().unwrap_or(path))
}

fn run_dialogs(dialogs: Vec<Command>) -> Option<PathBuf> {
    for mut dialog in dialogs {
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

/// A folder dialog: zenity, else kdialog. None when cancelled or when neither is installed.
pub fn choose_folder(prompt: &str) -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let mut zenity = Command::new("zenity");
    zenity.args(["--file-selection", "--directory", "--title", prompt]);
    let mut kdialog = Command::new("kdialog");
    kdialog.args(["--title", prompt, "--getexistingdirectory", &home]);
    run_dialogs(vec![zenity, kdialog])
}

/// Choose an existing file: zenity, else kdialog.
pub fn choose_file(prompt: &str, extensions: &[&str]) -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let mut zenity = Command::new("zenity");
    zenity.args(["--file-selection", "--title", prompt]);
    if !extensions.is_empty() {
        let globs: Vec<String> = extensions.iter().map(|e| format!("*.{e}")).collect();
        let filter = format!("--file-filter=Supported ({}) | {}", globs.join(", "), globs.join(" "));
        zenity.arg(filter);
    }
    zenity.arg(&home);

    let mut kdialog = Command::new("kdialog");
    let kfilter = if extensions.is_empty() {
        "*".to_string()
    } else {
        extensions
            .iter()
            .map(|e| format!("*.{e}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    kdialog.args(["--title", prompt, "--getopenfilename", &home, &kfilter]);
    run_dialogs(vec![zenity, kdialog])
}

/// An existing `.divaxsave` to open: zenity, else kdialog. None when cancelled.
pub fn choose_save_file(prompt: &str) -> Option<PathBuf> {
    choose_file(prompt, &["divaxsave"])
}

/// Where to write a new `.divaxsave`: zenity, else kdialog.
pub fn save_file_destination(prompt: &str, file_name: &str) -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let initial = Path::new(&home).join(file_name);
    let initial_text = initial.to_string_lossy().into_owned();
    let mut zenity = Command::new("zenity");
    zenity.args([
        "--file-selection",
        "--save",
        "--confirm-overwrite",
        "--title",
        prompt,
        "--filename",
        &initial_text,
    ]);
    let mut kdialog = Command::new("kdialog");
    kdialog.args([
        "--title",
        prompt,
        "--getsavefilename",
        &initial_text,
        "*.divaxsave",
    ]);
    run_dialogs(vec![zenity, kdialog]).map(|mut p| {
        if p.extension().is_none() {
            p.set_extension("divaxsave");
        }
        p
    })
}
