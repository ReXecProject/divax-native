//! The one game DivaX Native installs, what an installation leaves on disk, and its save data.
//!
//! The launcher and `divaxctl install` agree on these: the installer writes [`Installed`] once
//! every stage has finished, and the launcher treats a game as installed only if that manifest
//! loads and its program exists.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::paths::Paths;

/// Hatsune Miku: Project DIVA X, the European release.
pub const TITLE_ID: &str = "PCSB01007";
/// Content IDs of European packages start with this service ID prefix.
pub const REGION_PREFIX: &str = "EP";
/// The application version the recompiler and the runtime are built and tested against.
pub const REQUIRED_VERSION: &str = "1.00";
/// The modules from `app0:sce_module` that run as guest code.
pub const GUEST_MODULES: &[&str] = &["libc", "libfios2"];

/// Install stages and their share of the whole, for one progress bar. `divaxctl install` reports
/// `@stage <index>` against this table.
pub const INSTALL_STAGES: &[(&str, f32)] = &[
    ("Checking the package", 1.0),
    ("Extracting", 22.0),
    ("Decrypting files", 18.0),
    ("Decrypting the program", 2.0),
    ("Recompiling", 7.0),
    ("Building (Rust)", 48.0),
    ("Finishing", 2.0),
    ("Shader cache", 6.0),
];

/// Overall progress, 0..1, with `stage` running and `fraction` of it done.
pub fn overall_progress(stage: usize, fraction: f32) -> f32 {
    let total: f32 = INSTALL_STAGES.iter().map(|s| s.1).sum();
    let before: f32 = INSTALL_STAGES.iter().take(stage).map(|s| s.1).sum();
    let here = INSTALL_STAGES.get(stage).map_or(0.0, |s| s.1);
    ((before + here * fraction.clamp(0.0, 1.0)) / total).clamp(0.0, 1.0)
}

/// Why a package is refused, in words for the user.
pub fn check_identity(
    title_id: &str,
    content_id: &str,
    version: &str,
    patch: bool,
) -> Result<(), String> {
    if title_id != TITLE_ID {
        return Err(format!(
            "This package is {title_id}; only the European release of Project DIVA X ({TITLE_ID}) is supported."
        ));
    }
    if !content_id.starts_with(REGION_PREFIX) {
        return Err(format!(
            "Not a European package ({content_id}); only EP… content IDs are accepted."
        ));
    }
    if patch {
        return Err("This is an update package; choose the full game package (v1.00).".into());
    }
    if version.trim_start_matches('0') != REQUIRED_VERSION.trim_start_matches('0') {
        return Err(format!(
            "Package version {version}; the supported version is {REQUIRED_VERSION}."
        ));
    }
    Ok(())
}

/// Where an installation lives. Nothing here belongs to the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// `Game/PCSB01007`.
    pub root: PathBuf,
    /// The package as extracted, still PFS-encrypted; removed once decrypted.
    pub raw: PathBuf,
    /// The decrypted application tree (`app0:`).
    pub app0: PathBuf,
    /// `eboot.elf` and `modules/<name>.elf`.
    pub exec: PathBuf,
    /// The recompiled program.
    pub bin: PathBuf,
    /// `install.toml`.
    pub manifest: PathBuf,
    /// The generated Rust workspace.
    pub workspace: PathBuf,
    /// The shader cache: the game's programs and the variants drawn with them.
    pub shaders: PathBuf,
}

impl Layout {
    pub fn new(paths: &Paths) -> Self {
        let root = paths.library.join(TITLE_ID);
        Self {
            raw: root.join("raw"),
            app0: root.join("app0"),
            exec: root.join("exec"),
            bin: root.join("bin"),
            manifest: root.join("install.toml"),
            workspace: paths.builds.join(TITLE_ID),
            shaders: root.join("shaders"),
            root,
        }
    }

    pub fn eboot(&self) -> PathBuf {
        self.exec.join("eboot.elf")
    }

    pub fn modules(&self) -> PathBuf {
        self.exec.join("modules")
    }

    /// The game as a macOS app (`bin/DivaX.app`): marked as a game, so macOS turns Game Mode on
    /// when it goes full screen.
    pub fn app(&self) -> PathBuf {
        self.bin.join("DivaX.app")
    }

    /// The game program: inside [`Layout::app`], or the bare `bin/divax` of an install made
    /// before the app existed (and on Linux and Windows, where there is no app bundle).
    pub fn program(&self) -> PathBuf {
        if !cfg!(target_os = "macos") {
            return self.bin.join(if cfg!(windows) { "divax.exe" } else { "divax" });
        }
        let program = self.app().join("Contents/MacOS/divax");
        let legacy = self.bin.join("divax");
        if !program.exists() && legacy.exists() {
            legacy
        } else {
            program
        }
    }
}

/// What a finished installation recorded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Installed {
    pub title: String,
    pub title_id: String,
    pub content_id: String,
    pub version: String,
    /// SHA-256 of the decrypted `eboot.elf`, hex.
    pub eboot_sha256: String,
    /// Functions the static recompiler translated.
    pub functions: u64,
    /// Seconds since the Unix epoch.
    pub installed_at: u64,
}

impl Installed {
    /// The manifest, if the game is installed and its program is present.
    pub fn load(layout: &Layout) -> Option<Self> {
        let text = fs::read_to_string(&layout.manifest).ok()?;
        let installed: Self = toml::from_str(&text).ok()?;
        layout.program().exists().then_some(installed)
    }

    pub fn save(&self, layout: &Layout) -> io::Result<()> {
        let text = toml::to_string_pretty(self).map_err(io::Error::other)?;
        fs::create_dir_all(&layout.root)?;
        fs::write(&layout.manifest, text)
    }
}

/// Seconds since the Unix epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

static UTC_OFFSET: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// Seconds east of UTC that [`format_time`] shows times in (0, UTC, until set).
pub fn set_utc_offset(seconds: i64) {
    UTC_OFFSET.store(seconds, std::sync::atomic::Ordering::Relaxed);
}

/// `YYYY-MM-DD HH:MM:SS` for a Unix time, in the zone [`set_utc_offset`] chose.
pub fn format_time(secs: u64) -> String {
    let secs = (secs as i64 + UTC_OFFSET.load(std::sync::atomic::Ordering::Relaxed)).max(0) as u64;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// The game's save data (`savedata0:`): `DivaX/Saves`.
pub fn save_dir(paths: &Paths) -> PathBuf {
    paths.saves.clone()
}

/// A save backup on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    pub path: PathBuf,
    /// Seconds since the Unix epoch, from the folder name.
    pub taken_at: u64,
    pub bytes: u64,
}

impl Backup {
    pub fn label(&self) -> String {
        format!(
            "{} · {:.1} KiB",
            format_time(self.taken_at),
            self.bytes as f64 / 1024.0
        )
    }
}

fn backup_root(paths: &Paths) -> PathBuf {
    paths.backups.join(TITLE_ID)
}

/// Copy a folder tree.
pub fn copy_tree(from: &Path, to: &Path) -> io::Result<u64> {
    let mut bytes = 0;
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            bytes += copy_tree(&entry.path(), &target)?;
        } else {
            bytes += fs::copy(entry.path(), &target)?;
        }
    }
    Ok(bytes)
}

/// Bytes in a folder tree; 0 if it does not exist.
pub fn tree_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return fs::metadata(path).map_or(0, |m| m.len());
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => tree_size(&e.path()),
            _ => e.metadata().map_or(0, |m| m.len()),
        })
        .sum()
}

/// Back the save data up into `Backups/PCSB01007/<unix time>`, then keep only the newest `keep`.
pub fn backup_saves(paths: &Paths, keep: u32) -> io::Result<Backup> {
    let from = save_dir(paths);
    if tree_size(&from) == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no save data yet; start the game and save once",
        ));
    }
    let mut taken_at = now();
    while backup_root(paths).join(taken_at.to_string()).exists() {
        taken_at += 1;
    }
    let path = backup_root(paths).join(taken_at.to_string());
    let bytes = copy_tree(&from, &path)?;
    let backup = Backup {
        path,
        taken_at,
        bytes,
    };
    if keep > 0 {
        for old in list_backups(paths).into_iter().skip(keep as usize) {
            fs::remove_dir_all(old.path)?;
        }
    }
    Ok(backup)
}

/// Backups, newest first.
pub fn list_backups(paths: &Paths) -> Vec<Backup> {
    let Ok(entries) = fs::read_dir(backup_root(paths)) else {
        return Vec::new();
    };
    let mut out: Vec<Backup> = entries
        .flatten()
        .filter_map(|e| {
            let taken_at = e.file_name().to_str()?.parse().ok()?;
            Some(Backup {
                bytes: tree_size(&e.path()),
                path: e.path(),
                taken_at,
            })
        })
        .collect();
    out.sort_by_key(|b| std::cmp::Reverse(b.taken_at));
    out
}

/// Put a backup back. The current saves are backed up first, so a restore can itself be undone.
pub fn restore_saves(paths: &Paths, backup: &Backup, keep: u32) -> io::Result<()> {
    if !backup.path.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "backup not found"));
    }
    let target = save_dir(paths);
    if target.exists() {
        backup_saves(paths, keep.max(2))?;
        fs::remove_dir_all(&target)?;
    }
    copy_tree(&backup.path, &target)?;
    Ok(())
}

/// Remove an installation. Saves and their backups stay unless `saves` is set.
pub fn uninstall(paths: &Paths, saves: bool) -> io::Result<()> {
    let layout = Layout::new(paths);
    for dir in [&layout.root, &layout.workspace] {
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
    }
    if saves {
        for dir in [save_dir(paths), backup_root(paths)] {
            if dir.exists() {
                fs::remove_dir_all(dir)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_european_base_game_is_accepted() {
        assert!(
            check_identity(
                "PCSB01007",
                "EP0177-PCSB01007_00-PJDX393MAJITENSI",
                "1.00",
                false
            )
            .is_ok()
        );
        assert!(check_identity("PCSB01007", "EP0177-PCSB01007_00-X", "01.00", false).is_ok());
        assert!(check_identity("PCSH00197", "HP0177-PCSH00197_00-X", "1.00", false).is_err());
        assert!(check_identity("PCSB01007", "UP0177-PCSB01007_00-X", "1.00", false).is_err());
        assert!(check_identity("PCSB01007", "EP0177-PCSB01007_00-X", "1.02", false).is_err());
        assert!(check_identity("PCSB01007", "EP0177-PCSB01007_00-X", "1.00", true).is_err());
    }

    #[test]
    fn times_format_as_utc() {
        assert_eq!(format_time(0), "1970-01-01 00:00:00");
        assert_eq!(format_time(1_796_300_000), "2026-12-03 12:13:20");
    }

    #[test]
    fn saves_back_up_restore_and_prune() {
        let root = std::env::temp_dir().join(format!("divax-saves-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = Paths::from_root(&root);
        let dir = save_dir(&paths).join("app_psp2_r/MAIN000");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SECURE.BIN"), b"one").unwrap();

        let first = backup_saves(&paths, 3).unwrap();
        fs::write(dir.join("SECURE.BIN"), b"two").unwrap();
        restore_saves(&paths, &first, 3).unwrap();
        assert_eq!(fs::read(dir.join("SECURE.BIN")).unwrap(), b"one");
        // The restore backed "two" up first.
        assert_eq!(list_backups(&paths).len(), 2);
        for _ in 0..4 {
            backup_saves(&paths, 3).unwrap();
        }
        assert_eq!(list_backups(&paths).len(), 3);

        uninstall(&paths, true).unwrap();
        assert!(!save_dir(&paths).exists());
        fs::remove_dir_all(&root).ok();
    }
}
