//! Xbox One UWP diagnostic logging: writes to `LocalFolder\Logs\xbone.log` and
//! `OutputDebugStringW` so logs can be inspected both via Xbox Device Portal File Explorer and a
//! debugger.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
use windows::core::PCWSTR;

static LOG_FILE: OnceLock<Mutex<File>> = OnceLock::new();

/// Initialize file logging inside `<data_dir>/Logs/xbone.log` and install a panic hook.
pub fn init(data_dir: &Path) {
    let logs = data_dir.join("Logs");
    let _ = std::fs::create_dir_all(&logs);
    if let Ok(file) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(logs.join("xbone.log"))
    {
        let _ = LOG_FILE.set(Mutex::new(file));
    }
    line("[xbone] logger initialized");
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        line(&format!("[xbone] PANIC: {info}"));
        prev(info);
    }));
}

/// Write one diagnostic line to `xbone.log` and the Windows debug output stream.
pub fn line(msg: &str) {
    if let Some(lock) = LOG_FILE.get()
        && let Ok(mut f) = lock.lock()
    {
        let _ = writeln!(f, "{msg}");
        let _ = f.flush();
    }
    let wide: Vec<u16> = msg.encode_utf16().chain([b'\n' as u16, 0]).collect();
    // SAFETY: NUL-terminated UTF-16 buffer.
    unsafe { OutputDebugStringW(PCWSTR(wide.as_ptr())) };
}
