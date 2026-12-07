//! Where DivaX Native keeps its user data: one folder, `DivaX`.
//!
//! ```text
//! DivaX/
//!   Saves/         the game's save data (savedata0:)
//!   Backups/       save backups, one folder per backup
//!   Game/          the installed game and its native program
//!   Toolchain/     what the installer needs and downloads (Rust)
//!   Logs/          one log per install and per game session
//!   settings.toml  the launcher's settings
//!   keys.txt       the user's decryption keys
//!   .build/        the generated Rust workspace (kept for rebuilds)
//!   .vita/ux0/     the rest of the Vita's memory card (ux0:)
//! ```
//!
//! Overridable with `DIVAX_DATA_DIR`, which the test suite uses to avoid touching a real
//! installation. A data folder from before (`DivaXNative`, with `vita/ux0/user/00/savedata`) is
//! moved into this layout once, by [`Paths::migrate`].

use std::env;
use std::path::{Path, PathBuf};

/// Resolved locations for every directory the application writes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// Root of the user data folder.
    pub root: PathBuf,
    /// `settings.toml`.
    pub config: PathBuf,
    /// `keys.txt`.
    pub keys: PathBuf,
    /// The game's save data, mounted as `savedata0:`.
    pub saves: PathBuf,
    /// The rest of the Vita's memory card, mounted as `ux0:`.
    pub ux0: PathBuf,
    /// Downloaded components (the Rust toolchain).
    pub components: PathBuf,
    /// The installed game.
    pub library: PathBuf,
    /// Save backups.
    pub backups: PathBuf,
    /// Generated guest crates and their build output.
    pub builds: PathBuf,
    /// Logs, one file per run.
    pub logs: PathBuf,
}

impl Paths {
    /// Resolve the user's data folder, honouring `DIVAX_DATA_DIR`. The first time, a data folder
    /// in the old layout is moved in ([`Paths::migrate`]), and legacy single-game saves directly
    /// under `Saves/` are moved into `Saves/DivaX/`.
    pub fn resolve() -> Self {
        let paths = match env::var_os("DIVAX_DATA_DIR") {
            Some(dir) => Self::from_root(dir),
            None => {
                let paths = Self::from_root(default_root());
                // A data folder in the old layout moves in the first time anything looks.
                if let Err(e) = paths.migrate() {
                    eprintln!("could not move the old data folder: {e}");
                }
                paths
            }
        };
        if let Err(e) = crate::game::migrate_saves(&paths) {
            eprintln!("could not migrate legacy saves: {e}");
        }
        paths
    }

    /// Build every path from an explicit root, without touching the filesystem.
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            config: root.join("settings.toml"),
            keys: root.join("keys.txt"),
            saves: root.join("Saves"),
            ux0: root.join(".vita/ux0"),
            components: root.join("Toolchain"),
            library: root.join("Game"),
            backups: root.join("Backups"),
            builds: root.join(".build"),
            logs: root.join("Logs"),
            root,
        }
    }

    /// Create every directory, idempotently.
    pub fn ensure(&self) -> std::io::Result<()> {
        for dir in [
            &self.root,
            &self.saves,
            &self.components,
            &self.library,
            &self.backups,
            &self.builds,
            &self.logs,
        ] {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }

    /// Move a data folder in the old layout (`DivaXNative/`) into this one, once: only when this
    /// root does not exist yet. Everything is renamed, not copied, so saves never exist twice.
    /// Returns whether anything was moved.
    pub fn migrate(&self) -> std::io::Result<bool> {
        if env::var_os("DIVAX_DATA_DIR").is_some() || self.root.exists() {
            return Ok(false);
        }
        let Some(old) = self.root.parent().map(|p| p.join(OLD_ROOT_NAME)) else {
            return Ok(false);
        };
        migrate_from(&old, self)
    }

    /// Root as a `Path`, for display purposes.
    pub fn display_root(&self) -> &Path {
        &self.root
    }
}

/// The data folder's name before the `DivaX` layout.
const OLD_ROOT_NAME: &str = "DivaXNative";

/// Move `old` (the layout before `DivaX/`) into `new`. `new.root` must not exist.
fn migrate_from(old: &Path, new: &Paths) -> std::io::Result<bool> {
    use std::fs;
    if !old.is_dir() {
        return Ok(false);
    }
    fs::create_dir_all(&new.root)?;
    let mv = |from: PathBuf, to: &Path| -> std::io::Result<()> {
        if from.exists() && !to.exists() {
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&from, to)?;
        }
        Ok(())
    };
    // The game's saves: `savedata/<app>/` becomes `Saves/` itself.
    let savedata = old.join("vita/ux0/user/00/savedata");
    if let Some(app) = only_dir(&savedata) {
        mv(app, &new.saves)?;
    } else {
        mv(savedata, &new.saves)?;
    }
    // Backups held the `savedata/` folder; now they hold what `Saves/` holds.
    if let Ok(titles) = fs::read_dir(old.join("backups")) {
        for title in titles.flatten() {
            for backup in fs::read_dir(title.path())?.flatten() {
                let to = new.backups.join(title.file_name()).join(backup.file_name());
                match only_dir(&backup.path()) {
                    Some(app) => mv(app, &to)?,
                    None => mv(backup.path(), &to)?,
                }
            }
        }
    }
    mv(old.join("vita/ux0"), &new.ux0)?;
    mv(old.join("library"), &new.library)?;
    mv(old.join("builds"), &new.builds)?;
    mv(old.join("components"), &new.components)?;
    mv(old.join("logs"), &new.logs)?;
    mv(old.join("keys.txt"), &new.keys)?;
    // Settings name files by their full path: the old root becomes the new one.
    if let Ok(text) = fs::read_to_string(old.join("config.toml")) {
        let (from, to) = (old.to_string_lossy(), new.root.to_string_lossy());
        let mut text = text.replace(from.as_ref(), to.as_ref());
        // TOML strings hold a Windows path's backslashes doubled.
        let escaped = |p: &str| p.replace('\\', "\\\\");
        if from.contains('\\') {
            text = text.replace(&escaped(&from), &escaped(&to));
        }
        fs::write(&new.config, text)?;
        fs::remove_file(old.join("config.toml"))?;
    }
    remove_empty(old);
    Ok(true)
}

/// The single folder inside `dir` (ignoring `.DS_Store`), if that is all it holds.
fn only_dir(dir: &Path) -> Option<PathBuf> {
    let entries: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_name() != ".DS_Store")
        .collect();
    match entries.as_slice() {
        [one] if one.path().is_dir() => Some(one.path()),
        _ => None,
    }
}

/// Remove `dir` and its folders if nothing but empty folders and `.DS_Store` files remain.
fn remove_empty(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut empty = true;
    for e in entries.flatten() {
        let path = e.path();
        if e.file_name() == ".DS_Store" {
            let _ = std::fs::remove_file(&path);
        } else if !(path.is_dir() && remove_empty(&path)) {
            empty = false;
        }
    }
    empty && std::fs::remove_dir(dir).is_ok()
}

fn default_root() -> PathBuf {
    if cfg!(target_os = "macos")
        && let Some(home) = env::var_os("HOME")
    {
        return PathBuf::from(home).join("Library/Application Support/DivaX");
    }
    if cfg!(target_os = "windows")
        && let Some(appdata) = env::var_os("LOCALAPPDATA")
    {
        return PathBuf::from(appdata).join("DivaX");
    }
    if let Some(data_home) = env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(data_home).join("divax");
    }
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home).join(".local/share/divax");
    }
    PathBuf::from("divax-data")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_directory_sits_under_the_root() {
        let paths = Paths::from_root("/tmp/divax-test");
        for dir in [
            &paths.components,
            &paths.library,
            &paths.backups,
            &paths.builds,
            &paths.logs,
        ] {
            assert!(dir.starts_with(&paths.root), "{dir:?} escapes the root");
        }
        assert_eq!(paths.config, PathBuf::from("/tmp/divax-test/settings.toml"));
        assert_eq!(paths.saves, PathBuf::from("/tmp/divax-test/Saves"));
    }

    #[test]
    fn the_old_layout_moves_in_with_saves_and_backups_flattened() {
        let base = std::env::temp_dir().join(format!("divax-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let old = base.join("DivaXNative");
        let put = |p: &str, text: &str| {
            let f = old.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, text).unwrap();
        };
        put(
            "vita/ux0/user/00/savedata/app_psp2_r/MAIN000/data.bin",
            "save",
        );
        put("vita/ux0/user/00/savedata/.DS_Store", "");
        put(
            "backups/PCSB01007/100/app_psp2_r/MAIN000/data.bin",
            "old save",
        );
        put("library/PCSB01007/install.toml", "x");
        put("keys.txt", "k");
        put(
            "config.toml",
            &format!(
                "keys-file = {}\n",
                crate::toolchain::toml_string(&old.join("keys.txt").display().to_string())
            ),
        );
        let new = Paths::from_root(base.join("DivaX"));
        assert!(migrate_from(&old, &new).unwrap());
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
        assert_eq!(read(new.saves.join("MAIN000/data.bin")), "save");
        assert_eq!(
            read(new.backups.join("PCSB01007/100/MAIN000/data.bin")),
            "old save"
        );
        assert_eq!(read(new.library.join("PCSB01007/install.toml")), "x");
        assert_eq!(read(new.keys.clone()), "k");
        let config: toml::Value = read(new.config.clone()).parse().unwrap();
        assert_eq!(config["keys-file"].as_str().map(PathBuf::from), Some(new.keys.clone()));
        assert!(!old.exists(), "the old folder is left behind");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn ensure_creates_directories() {
        let root = std::env::temp_dir().join(format!("divax-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::from_root(&root);
        paths.ensure().expect("ensure");
        for dir in [&paths.components, &paths.library, &paths.backups] {
            assert!(dir.is_dir(), "{dir:?} was not created");
        }
        std::fs::remove_dir_all(&root).ok();
    }
}
