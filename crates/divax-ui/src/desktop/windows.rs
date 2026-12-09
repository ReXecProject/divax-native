//! Windows: Explorer, and the system's file dialog (through PowerShell, which every Windows has).

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

/// `CREATE_NO_WINDOW`: PowerShell opens no console of its own.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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

/// The Open dialog. None when cancelled.
pub fn choose_file(prompt: &str, types: &[&str]) -> Option<PathBuf> {
    use std::os::windows::process::CommandExt;
    let quote = |s: &str| s.replace('\'', "''");
    let patterns: Vec<String> = types.iter().map(|t| format!("*.{t}")).collect();
    let filter = if patterns.is_empty() {
        "All files|*.*".to_string()
    } else {
        format!("{} ({})|{}|All files|*.*", quote(prompt), patterns.join(", "), patterns.join(";"))
    };
    // A topmost owner, so the dialog opens in front of the launcher; the path is written as UTF-8.
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         Add-Type -AssemblyName System.Windows.Forms; \
         $owner = New-Object System.Windows.Forms.Form -Property @{{TopMost = $true}}; \
         $d = New-Object System.Windows.Forms.OpenFileDialog; \
         $d.Title = '{}'; $d.Filter = '{}'; \
         $d.InitialDirectory = [Environment]::GetFolderPath('UserProfile'); \
         if ($d.ShowDialog($owner) -eq 'OK') {{ $d.FileName }}",
        quote(prompt),
        filter
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// The folder dialog. None when cancelled.
pub fn choose_folder(prompt: &str) -> Option<PathBuf> {
    use std::os::windows::process::CommandExt;
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         Add-Type -AssemblyName System.Windows.Forms; \
         $owner = New-Object System.Windows.Forms.Form -Property @{{TopMost = $true}}; \
         $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
         $d.Description = '{}'; \
         if ($d.ShowDialog($owner) -eq 'OK') {{ $d.SelectedPath }}",
        prompt.replace('\'', "''")
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!path.is_empty()).then(|| PathBuf::from(path))
}
