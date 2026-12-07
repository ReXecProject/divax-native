//! Windows: what the launcher carries inside its own `.exe`, as the macOS app and the AppImage
//! carry it beside theirs: the installer (`divaxctl.exe`) and the runtime source with every crate
//! it uses (`share/divax/runtime`, with `vendor/`). `scripts/bundle-windows.ps1` packs it as a
//! `.tar.gz` and builds the launcher with `DIVAX_PAYLOAD` naming it.
//!
//! On start, the payload is unpacked once into `DivaX/App/<stamp>`; the installer finds the
//! runtime there (`share/divax` beside it, [`divax_core::toolchain::bundle_share`]). A launcher
//! built without a payload (from source) carries nothing and uses the workspace's own files.

use std::path::{Path, PathBuf};

#[cfg(divax_payload)]
static PAYLOAD: &[u8] = include_bytes!(env!("DIVAX_PAYLOAD"));
#[cfg(not(divax_payload))]
static PAYLOAD: &[u8] = &[];

/// Names what the payload holds: a new launcher unpacks again.
const STAMP: &str = match option_env!("DIVAX_PAYLOAD_STAMP") {
    Some(s) => s,
    None => "none",
};

/// The folder the payload is unpacked into (unpacking it the first time), if there is one.
pub fn unpacked(root: &Path) -> Option<PathBuf> {
    if PAYLOAD.is_empty() {
        return None;
    }
    let apps = root.join("App");
    let dir = apps.join(STAMP);
    if dir.join("STAMP").is_file() {
        return Some(dir);
    }
    let partial = apps.join(format!("{STAMP}.partial"));
    let _ = std::fs::remove_dir_all(&partial);
    let unpacked = std::fs::create_dir_all(&partial).and_then(|()| {
        let gz = flate2::read::GzDecoder::new(PAYLOAD);
        tar::Archive::new(gz).unpack(&partial)?;
        std::fs::write(partial.join("STAMP"), STAMP)?;
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::rename(&partial, &dir)
    });
    if let Err(e) = unpacked {
        eprintln!("[launcher] cannot unpack the installer into {}: {e}", dir.display());
        let _ = std::fs::remove_dir_all(&partial);
        return None;
    }
    // Older payloads are of no further use.
    if let Ok(entries) = std::fs::read_dir(&apps) {
        for entry in entries.flatten() {
            if entry.file_name() != STAMP {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    Some(dir)
}
