//! Where DivaX Native keeps its user data.
//!
//! One folder per user, holding the settings file, downloaded components, the game library, builds
//! and save backups. Overridable with `DIVAX_DATA_DIR`, which the test suite uses to avoid touching
//! a real installation.

use std::env;
use std::path::{Path, PathBuf};

/// Resolved locations for every directory the application writes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// Root of the user data folder.
    pub root: PathBuf,
    /// `config.toml`.
    pub config: PathBuf,
    /// Downloaded and verified components (toolchain, KosmicKrisp ICD, loaders).
    pub components: PathBuf,
    /// Imported packages and the packs built from them.
    pub library: PathBuf,
    /// `.dvxsave` archives.
    pub backups: PathBuf,
    /// Generated guest crates and their build output.
    pub builds: PathBuf,
    /// Logs, one file per run.
    pub logs: PathBuf,
}

impl Paths {
    /// Resolve the user's data folder, honouring `DIVAX_DATA_DIR`.
    pub fn resolve() -> Self {
        match env::var_os("DIVAX_DATA_DIR") {
            Some(dir) => Self::from_root(dir),
            None => Self::from_root(default_root()),
        }
    }

    /// Build every path from an explicit root, without touching the filesystem.
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            config: root.join("config.toml"),
            components: root.join("components"),
            library: root.join("library"),
            backups: root.join("backups"),
            builds: root.join("builds"),
            logs: root.join("logs"),
            root,
        }
    }

    /// Create every directory, idempotently.
    pub fn ensure(&self) -> std::io::Result<()> {
        for dir in [
            &self.root,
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

    /// Root as a `Path`, for display purposes.
    pub fn display_root(&self) -> &Path {
        &self.root
    }
}

fn default_root() -> PathBuf {
    if cfg!(target_os = "macos")
        && let Some(home) = env::var_os("HOME")
    {
        return PathBuf::from(home).join("Library/Application Support/DivaXNative");
    }
    if cfg!(target_os = "windows")
        && let Some(appdata) = env::var_os("LOCALAPPDATA")
    {
        return PathBuf::from(appdata).join("DivaXNative");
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
        assert_eq!(paths.config, PathBuf::from("/tmp/divax-test/config.toml"));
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
