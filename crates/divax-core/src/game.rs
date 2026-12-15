//! Supported games, what an installation leaves on disk, and per-game save data.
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

/// Supported PS Vita games sharing the DivaX core runtime.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum GameId {
    /// Hatsune Miku: Project DIVA X (EU, PCSB01007).
    #[default]
    DivaX,
    /// Hatsune Miku: Project DIVA F 2nd (EU, PCSB00554).
    DivaF2nd,
    /// Hatsune Miku: Project DIVA f (EU, PCSB00419).
    DivaF,
}

/// Static metadata for a supported game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GameSpec {
    pub id: GameId,
    /// Short CLI/config identifier (`divax`, `divaf2nd`).
    pub slug: &'static str,
    /// PlayStation Vita title ID (`PCSB01007`, `PCSB00554`).
    pub title_id: &'static str,
    /// Content ID service prefix (`EP` for European releases).
    pub region_prefix: &'static str,
    /// Supported base application version.
    pub required_version: &'static str,
    /// Full display name.
    pub title: &'static str,
    /// Short label for window titles and badges.
    pub short_title: &'static str,
    /// Folder name under `Saves/` (`Saves/DivaX`, `Saves/DivaF2nd`).
    pub save_dir_name: &'static str,
    /// Bundled modules from `app0:sce_module` that run as guest code.
    pub guest_modules: &'static [&'static str],
    /// Whether this game has hand-written native engine function overrides in `divax-native`.
    pub has_native_overrides: bool,
}

/// All games supported by this build, in display order.
pub const GAMES: &[GameSpec] = &[
    GameSpec {
        id: GameId::DivaX,
        slug: "divax",
        title_id: "PCSB01007",
        region_prefix: "EP",
        required_version: "1.00",
        title: "Project DIVA X",
        short_title: "DivaX",
        save_dir_name: "DivaX",
        guest_modules: &["libc", "libfios2"],
        has_native_overrides: true,
    },
    GameSpec {
        id: GameId::DivaF2nd,
        slug: "divaf2nd",
        title_id: "PCSB00554",
        region_prefix: "EP",
        required_version: "1.00",
        title: "Project DIVA F 2nd",
        short_title: "Diva F 2nd",
        save_dir_name: "DivaF2nd",
        guest_modules: &["libc", "libfios2"],
        has_native_overrides: false,
    },
    GameSpec {
        id: GameId::DivaF,
        slug: "divaf",
        title_id: "PCSB00419",
        region_prefix: "EP",
        required_version: "1.00",
        title: "Project DIVA f",
        short_title: "Diva f",
        save_dir_name: "DivaF",
        guest_modules: &["libc", "libfios2"],
        has_native_overrides: false,
    },
];

impl GameId {
    /// All supported game IDs in display order.
    pub const ALL: &'static [GameId] = &[GameId::DivaX, GameId::DivaF2nd, GameId::DivaF];

    /// Static specification for this game.
    pub fn spec(self) -> &'static GameSpec {
        match self {
            GameId::DivaX => &GAMES[0],
            GameId::DivaF2nd => &GAMES[1],
            GameId::DivaF => &GAMES[2],
        }
    }

    /// Position in [`GAMES`] / [`GameId::ALL`].
    pub fn index(self) -> usize {
        match self {
            GameId::DivaX => 0,
            GameId::DivaF2nd => 1,
            GameId::DivaF => 2,
        }
    }

    /// Game from its position in [`GAMES`].
    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    /// Parse a slug, title ID, or short alias (case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "divax" | "diva-x" | "x" | "pcsb01007" => Some(Self::DivaX),
            "divaf2nd" | "diva-f2nd" | "diva-f-2nd" | "f2nd" | "pcsb00554" => Some(Self::DivaF2nd),
            "divaf" | "diva-f" | "f" | "pcsb00419" => Some(Self::DivaF),
            _ => None,
        }
    }

    /// Look up a supported game by PS Vita title ID.
    pub fn from_title_id(title_id: &str) -> Option<Self> {
        GAMES
            .iter()
            .find(|g| g.title_id.eq_ignore_ascii_case(title_id))
            .map(|g| g.id)
    }
}

/// Hatsune Miku: Project DIVA X, the European release (legacy constant).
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
    ("Checking the files", 1.0),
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

/// Identify and validate a package against all supported games.
pub fn check_identity(
    title_id: &str,
    content_id: &str,
    version: &str,
    patch: bool,
) -> Result<GameId, String> {
    let Some(game) = GameId::from_title_id(title_id) else {
        let supported: Vec<String> = GAMES
            .iter()
            .map(|g| format!("{} ({})", g.title, g.title_id))
            .collect();
        return Err(format!(
            "This package is {title_id}; supported European releases are {}.",
            supported.join(", ")
        ));
    };
    check_identity_for(game, title_id, content_id, version, patch)?;
    Ok(game)
}

/// Validate a package against a specific supported game.
pub fn check_identity_for(
    game: GameId,
    title_id: &str,
    content_id: &str,
    version: &str,
    patch: bool,
) -> Result<(), String> {
    let spec = game.spec();
    if title_id != spec.title_id {
        return Err(format!(
            "This package is {title_id}; {} requires {}.",
            spec.title, spec.title_id
        ));
    }
    if !content_id.starts_with(spec.region_prefix) {
        return Err(format!(
            "Not a European package ({content_id}); only {}… content IDs are accepted.",
            spec.region_prefix
        ));
    }
    if patch {
        return Err(format!(
            "This is an update package; choose the full game package (v{}).",
            spec.required_version
        ));
    }
    if version.trim_start_matches('0') != spec.required_version.trim_start_matches('0') {
        return Err(format!(
            "Package version {version}; the supported version is {}.",
            spec.required_version
        ));
    }
    Ok(())
}

/// Where an installation lives. Nothing here belongs to the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// Which game this layout belongs to.
    pub game: GameId,
    /// `Game/<TITLE_ID>`.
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
    /// Layout for the default game (`DivaX`).
    pub fn new(paths: &Paths) -> Self {
        Self::for_game(paths, GameId::DivaX)
    }

    /// Layout for a specific supported game in the default library.
    pub fn for_game(paths: &Paths, game: GameId) -> Self {
        Self::for_game_in(paths, game, &paths.library)
    }

    /// Layout for a specific game inside a custom install root (`<library_root>/<TITLE_ID>`).
    pub fn for_game_in(paths: &Paths, game: GameId, library_root: &Path) -> Self {
        Self::for_root(paths, game, library_root.join(game.spec().title_id))
    }

    /// Layout for a game whose installation folder is already known (`.../<TITLE_ID>`).
    pub fn for_root(paths: &Paths, game: GameId, root: PathBuf) -> Self {
        let title_id = game.spec().title_id;
        Self {
            game,
            raw: root.join("raw"),
            app0: root.join("app0"),
            exec: root.join("exec"),
            bin: root.join("bin"),
            manifest: root.join("install.toml"),
            workspace: paths.builds.join(title_id),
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

    /// The game as a macOS app (`bin/DivaX.app` or `bin/DivaF2nd.app`): marked as a game, so macOS
    /// turns Game Mode on when it goes full screen.
    pub fn app(&self) -> PathBuf {
        self.bin
            .join(format!("{}.app", self.game.spec().save_dir_name))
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

/// Move legacy single-game saves directly inside `Saves/` (e.g. `MAIN000`, `sce_sys`) into
/// `Saves/DivaX/` once so DivaX and Diva F 2nd keep separate save folders side by side.
pub fn migrate_saves(paths: &Paths) -> io::Result<bool> {
    if !paths.saves.is_dir() {
        return Ok(false);
    }
    let known: Vec<&str> = GAMES.iter().map(|g| g.save_dir_name).collect();
    let legacy: Vec<_> = fs::read_dir(&paths.saves)?
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name != ".DS_Store" && !known.iter().any(|k| *k == name.as_ref())
        })
        .collect();
    if legacy.is_empty() {
        return Ok(false);
    }
    let divax_saves = paths.saves.join(GameId::DivaX.spec().save_dir_name);
    fs::create_dir_all(&divax_saves)?;
    let mut moved = false;
    for entry in legacy {
        let target = divax_saves.join(entry.file_name());
        if !target.exists() {
            fs::rename(entry.path(), &target)?;
            moved = true;
        }
    }
    Ok(moved)
}

/// The default game's save data (`savedata0:`): `DivaX/Saves/DivaX`.
pub fn save_dir(paths: &Paths) -> PathBuf {
    save_dir_for(paths, GameId::DivaX)
}

/// Save data (`savedata0:`) for a specific game: `Saves/DivaX` or `Saves/DivaF2nd`.
pub fn save_dir_for(paths: &Paths, game: GameId) -> PathBuf {
    paths.saves.join(game.spec().save_dir_name)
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

fn backup_root(paths: &Paths, game: GameId) -> PathBuf {
    paths.backups.join(game.spec().title_id)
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

/// Back the save data up into `Backups/<TITLE_ID>/<unix time>`, then keep only the newest `keep`.
pub fn backup_saves_for(paths: &Paths, game: GameId, keep: u32) -> io::Result<Backup> {
    let _ = migrate_saves(paths);
    let from = save_dir_for(paths, game);
    if tree_size(&from) == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no save data yet; start the game and save once",
        ));
    }
    let root = backup_root(paths, game);
    let mut taken_at = now();
    while root.join(taken_at.to_string()).exists() {
        taken_at += 1;
    }
    let path = root.join(taken_at.to_string());
    let bytes = copy_tree(&from, &path)?;
    let backup = Backup {
        path,
        taken_at,
        bytes,
    };
    if keep > 0 {
        for old in list_backups_for(paths, game)
            .into_iter()
            .skip(keep as usize)
        {
            fs::remove_dir_all(old.path)?;
        }
    }
    Ok(backup)
}

/// Back up DivaX saves (legacy helper).
pub fn backup_saves(paths: &Paths, keep: u32) -> io::Result<Backup> {
    backup_saves_for(paths, GameId::DivaX, keep)
}

/// Backups for a specific game, newest first.
pub fn list_backups_for(paths: &Paths, game: GameId) -> Vec<Backup> {
    let Ok(entries) = fs::read_dir(backup_root(paths, game)) else {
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

/// Backups for DivaX, newest first (legacy helper).
pub fn list_backups(paths: &Paths) -> Vec<Backup> {
    list_backups_for(paths, GameId::DivaX)
}

/// Put a backup back for `game`. The current saves are backed up first, so a restore can itself be
/// undone.
pub fn restore_saves_for(
    paths: &Paths,
    game: GameId,
    backup: &Backup,
    keep: u32,
) -> io::Result<()> {
    if !backup.path.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "backup not found"));
    }
    let target = save_dir_for(paths, game);
    if target.exists() {
        backup_saves_for(paths, game, keep.max(2))?;
        fs::remove_dir_all(&target)?;
    }
    copy_tree(&backup.path, &target)?;
    Ok(())
}

/// Put a backup back for DivaX (legacy helper).
pub fn restore_saves(paths: &Paths, backup: &Backup, keep: u32) -> io::Result<()> {
    restore_saves_for(paths, GameId::DivaX, backup, keep)
}

/// Remove a game's installation. Saves and their backups stay unless `saves` is set.
pub fn uninstall_game(paths: &Paths, game: GameId, saves: bool) -> io::Result<()> {
    uninstall_layout(paths, &Layout::for_game(paths, game), saves)
}

/// Remove an installation at a known layout (which may be on a custom or external folder).
pub fn uninstall_layout(paths: &Paths, layout: &Layout, saves: bool) -> io::Result<()> {
    for dir in [&layout.root, &layout.workspace] {
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
    }
    if saves {
        for dir in [save_dir_for(paths, layout.game), backup_root(paths, layout.game)] {
            if dir.exists() {
                fs::remove_dir_all(dir)?;
            }
        }
    }
    Ok(())
}

/// Remove DivaX installation (legacy helper).
pub fn uninstall(paths: &Paths, saves: bool) -> io::Result<()> {
    uninstall_game(paths, GameId::DivaX, saves)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_european_base_games_are_accepted() {
        assert_eq!(
            check_identity(
                "PCSB01007",
                "EP0177-PCSB01007_00-SAMPLECONTENTID0",
                "1.00",
                false
            ),
            Ok(GameId::DivaX)
        );
        assert_eq!(
            check_identity(
                "PCSB00554",
                "EP0177-PCSB00554_00-SAMPLECONTENTID1",
                "1.00",
                false
            ),
            Ok(GameId::DivaF2nd)
        );
        assert_eq!(
            check_identity("PCSB01007", "EP0177-PCSB01007_00-X", "01.00", false),
            Ok(GameId::DivaX)
        );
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
    fn saves_are_isolated_per_game_and_legacy_migrates() {
        let root = std::env::temp_dir().join(format!("divax-saves-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = Paths::from_root(&root);
        // Legacy flat layout inside Saves/
        let legacy = paths.saves.join("MAIN000");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("SECURE.BIN"), b"one").unwrap();

        assert!(migrate_saves(&paths).unwrap());
        assert!(!legacy.exists());
        assert_eq!(
            fs::read(save_dir_for(&paths, GameId::DivaX).join("MAIN000/SECURE.BIN")).unwrap(),
            b"one"
        );
        // Idempotent second call
        assert!(!migrate_saves(&paths).unwrap());

        // Diva F 2nd gets its own folder under Saves/DivaF2nd
        let f2 = save_dir_for(&paths, GameId::DivaF2nd).join("MAIN000");
        fs::create_dir_all(&f2).unwrap();
        fs::write(f2.join("SECURE.BIN"), b"f2").unwrap();

        let first = backup_saves_for(&paths, GameId::DivaX, 3).unwrap();
        fs::write(
            save_dir_for(&paths, GameId::DivaX).join("MAIN000/SECURE.BIN"),
            b"two",
        )
        .unwrap();
        restore_saves_for(&paths, GameId::DivaX, &first, 3).unwrap();
        assert_eq!(
            fs::read(save_dir_for(&paths, GameId::DivaX).join("MAIN000/SECURE.BIN")).unwrap(),
            b"one"
        );
        assert_eq!(list_backups_for(&paths, GameId::DivaX).len(), 2);
        assert!(list_backups_for(&paths, GameId::DivaF2nd).is_empty());

        for _ in 0..4 {
            backup_saves_for(&paths, GameId::DivaX, 3).unwrap();
        }
        assert_eq!(list_backups_for(&paths, GameId::DivaX).len(), 3);

        uninstall_game(&paths, GameId::DivaX, true).unwrap();
        assert!(!save_dir_for(&paths, GameId::DivaX).exists());
        assert!(save_dir_for(&paths, GameId::DivaF2nd).exists());
        fs::remove_dir_all(&root).ok();
    }
}
