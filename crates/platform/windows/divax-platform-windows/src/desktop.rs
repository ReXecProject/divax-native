//! Windows: Explorer and PowerShell WinForms file/folder dialogs.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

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

fn run_dialog(script: String) -> Option<PathBuf> {
    #[cfg(not(target_vendor = "uwp"))]
    {
        use std::os::windows::process::CommandExt;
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
    #[cfg(target_vendor = "uwp")]
    {
        let _ = script;
        None
    }
}

/// The folder dialog. None when cancelled.
pub fn choose_folder(prompt: &str) -> Option<PathBuf> {
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         Add-Type -AssemblyName System.Windows.Forms; \
         $owner = New-Object System.Windows.Forms.Form -Property @{{TopMost = $true}}; \
         $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
         $d.Description = '{}'; \
         if ($d.ShowDialog($owner) -eq 'OK') {{ $d.SelectedPath }}",
        prompt.replace('\'', "''")
    );
    run_dialog(script)
}

/// Choose an existing file.
pub fn choose_file(prompt: &str, extensions: &[&str]) -> Option<PathBuf> {
    let filter = if extensions.is_empty() {
        "All files (*.*)|*.*".to_string()
    } else {
        let exts = extensions
            .iter()
            .map(|e| format!("*.{e}"))
            .collect::<Vec<_>>()
            .join(";");
        format!("Supported files ({exts})|{exts}|All files (*.*)|*.*")
    };
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         Add-Type -AssemblyName System.Windows.Forms; \
         $owner = New-Object System.Windows.Forms.Form -Property @{{TopMost = $true}}; \
         $d = New-Object System.Windows.Forms.OpenFileDialog; \
         $d.Title = '{}'; \
         $d.Filter = '{}'; \
         if ($d.ShowDialog($owner) -eq 'OK') {{ $d.FileName }}",
        prompt.replace('\'', "''"),
        filter.replace('\'', "''")
    );
    run_dialog(script)
}

/// An existing `.divaxsave` to open. None when cancelled.
pub fn choose_save_file(prompt: &str) -> Option<PathBuf> {
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         Add-Type -AssemblyName System.Windows.Forms; \
         $owner = New-Object System.Windows.Forms.Form -Property @{{TopMost = $true}}; \
         $d = New-Object System.Windows.Forms.OpenFileDialog; \
         $d.Title = '{}'; \
         $d.Filter = 'DivaX save (*.divaxsave)|*.divaxsave'; \
         if ($d.ShowDialog($owner) -eq 'OK') {{ $d.FileName }}",
        prompt.replace('\'', "''")
    );
    run_dialog(script)
}

/// Where to write a new `.divaxsave`. None when cancelled.
pub fn save_file_destination(prompt: &str, file_name: &str) -> Option<PathBuf> {
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         Add-Type -AssemblyName System.Windows.Forms; \
         $owner = New-Object System.Windows.Forms.Form -Property @{{TopMost = $true}}; \
         $d = New-Object System.Windows.Forms.SaveFileDialog; \
         $d.Title = '{}'; \
         $d.Filter = 'DivaX save (*.divaxsave)|*.divaxsave'; \
         $d.DefaultExt = 'divaxsave'; \
         $d.FileName = '{}'; \
         if ($d.ShowDialog($owner) -eq 'OK') {{ $d.FileName }}",
        prompt.replace('\'', "''"),
        file_name.replace('\'', "''")
    );
    run_dialog(script)
}
