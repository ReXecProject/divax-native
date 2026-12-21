//! Install locations, connected disks, and finding games installed on them.
//!
//! Games can live in the default data folder, in a custom install folder chosen by the user, or
//! on a removable disk. When a disk is connected, its folders are scanned for `install.toml`
//! manifests so the launcher can show those games and start them straight from the disk.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::{LibrarySettings, Settings};
use crate::game::{GameId, Installed, Layout, GAMES};
use crate::paths::Paths;

/// A mounted disk that may hold game installations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Display name (volume label or mount folder name).
    pub name: String,
    /// Mount point.
    pub root: PathBuf,
}

/// One game installation found on a disk or in a configured folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    pub game: GameId,
    pub layout: Layout,
    pub installed: Installed,
    /// Name of the connected volume this install sits on, when it is on one.
    pub volume: Option<String>,
    /// Whether the installation lives on a connected disk outside the data folder.
    pub external: bool,
}

impl Install {
    /// Short location description for the UI.
    pub fn location_label(&self) -> String {
        match &self.volume {
            Some(name) => format!("external disk {name}"),
            None => self.layout.root.display().to_string(),
        }
    }
}

/// A connected disk and every supported game found on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub name: String,
    pub root: PathBuf,
    pub games: Vec<Install>,
}

/// The result of scanning the configured locations and all connected disks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryScan {
    /// The best installation per supported game, in [`GAMES`] order.
    pub games: Vec<Option<Install>>,
    /// Connected disks, including ones with no games.
    pub volumes: Vec<VolumeInfo>,
}

impl LibraryScan {
    /// The installation chosen for `game`.
    pub fn installed(&self, game: GameId) -> Option<&Install> {
        self.games.get(game.index()).and_then(|i| i.as_ref())
    }

    /// Every game found on a connected disk, in disk order.
    pub fn external_installs(&self) -> Vec<&Install> {
        self.volumes
            .iter()
            .flat_map(|v| v.games.iter())
            .collect()
    }
}

/// Expand a leading `~` (or `~/`, `~\`) into the user's home folder.
pub fn expand_tilde(text: &str) -> PathBuf {
    let text = text.trim();
    let home = std::env::var_os("HOME")
        .or_else(|| cfg!(windows).then(|| std::env::var_os("USERPROFILE")).flatten())
        .map(PathBuf::from);
    if text == "~" {
        if let Some(home) = home {
            return home;
        }
    }
    if let Some(home) = home {
        for prefix in ["~/", "~\\"] {
            if let Some(rest) = text.strip_prefix(prefix) {
                return home.join(rest);
            }
        }
    }
    PathBuf::from(text)
}

/// The folder new installations go into: the custom folder when set, else `Game/` in the data
/// folder.
pub fn install_root(paths: &Paths, library: &LibrarySettings) -> PathBuf {
    let raw = library.install_dir.trim();
    if raw.is_empty() {
        return paths.library.clone();
    }
    let path = expand_tilde(raw);
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|dir| dir.join(&path))
            .unwrap_or(path)
    }
}

/// The layout of `game` inside an explicit install root (`<root>/<TITLE_ID>`).
pub fn layout_in(paths: &Paths, game: GameId, root: &Path) -> Layout {
    Layout::for_game_in(paths, game, root)
}

/// Candidate local/config folders, in priority order.
fn local_roots(paths: &Paths, library: &LibrarySettings) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push = |path: PathBuf| {
        if !path.as_os_str().is_empty() && !roots.iter().any(|p: &PathBuf| p == &path) {
            roots.push(path);
        }
    };
    push(install_root(paths, library));
    let extra = library.extra_scan_dir.trim();
    if !extra.is_empty() {
        push(expand_tilde(extra));
    }
    push(paths.library.clone());
    roots
}

/// Marker file required on an external disk (at its root or inside `DivaX/`) for DivaX to
/// recognize it as a library disk and scan it for games.
pub const LIBRARY_MARKER: &str = ".divaxlibrary";

/// Whether `root` carries the `.divaxlibrary` marker file (either `<root>/.divaxlibrary` or
/// `<root>/DivaX/.divaxlibrary`).
pub fn has_library_marker(root: &Path) -> bool {
    root.join(LIBRARY_MARKER).exists() || root.join("DivaX").join(LIBRARY_MARKER).exists()
}

/// Ensure `<install_root>/.divaxlibrary` exists so the folder (and any external disk containing
/// it) is recognized as a DivaX library disk.
pub fn write_library_marker(install_root: &Path) -> std::io::Result<()> {
    fs::create_dir_all(install_root)?;
    let marker = install_root.join(LIBRARY_MARKER);
    if !marker.exists() {
        fs::write(&marker, "DivaX library\n")?;
    }
    Ok(())
}

/// Scan configured folders and connected disks. Local/configured installations take priority
/// over external ones when the same game exists in more than one place.
pub fn scan(paths: &Paths, library: &LibrarySettings) -> LibraryScan {
    scan_with_volumes(paths, library, mounted_volumes())
}

fn scan_with_volumes(paths: &Paths, library: &LibrarySettings, mounted: Vec<Volume>) -> LibraryScan {
    let roots = local_roots(paths, library);
    let mut games: Vec<Option<Install>> = vec![None; GAMES.len()];
    for spec in GAMES {
        let game = spec.id;
        for root in &roots {
            let layout = Layout::for_game_in(paths, game, root);
            if let Some(installed) = Installed::load(&layout) {
                games[game.index()] = Some(Install {
                    game,
                    layout,
                    installed,
                    volume: None,
                    external: false,
                });
                break;
            }
        }
    }

    let mut volumes = Vec::new();
    for volume in mounted {
        if !has_library_marker(&volume.root) {
            continue;
        }
        let mut found = scan_volume(paths, &volume.root);
        found.sort_by_key(|i| (i.game, i.layout.root.clone()));
        found.dedup_by(|a, b| a.game == b.game && a.layout.root == b.layout.root);
        for install in &found {
            if games[install.game.index()].is_none() {
                games[install.game.index()] = Some(install.clone());
            }
        }
        volumes.push(VolumeInfo {
            name: volume.name,
            root: volume.root,
            games: found,
        });
    }

    // Label configured installs that happen to be on a connected disk too.
    for slot in &mut games {
        let Some(install) = slot else {
            continue;
        };
        if let Some(volume) = volumes
            .iter()
            .find(|v| install.layout.root.starts_with(&v.root))
        {
            install.external = true;
            install.volume = Some(volume.name.clone());
        }
    }

    LibraryScan { games, volumes }
}

/// Find an installed game in configured folders first, then on connected disks.
pub fn find_installed(paths: &Paths, settings: &Settings, game: GameId) -> Option<Install> {
    for root in local_roots(paths, &settings.library) {
        let layout = Layout::for_game_in(paths, game, &root);
        if let Some(installed) = Installed::load(&layout) {
            let mut install = Install {
                game,
                layout,
                installed,
                volume: None,
                external: false,
            };
            if let Some(volume) = mounted_volumes()
                .into_iter()
                .find(|v| install.layout.root.starts_with(&v.root))
            {
                install.external = true;
                install.volume = Some(volume.name);
            }
            return Some(install);
        }
    }
    let scan = scan(paths, &settings.library);
    scan.installed(game).cloned()
}

/// Read an installation at exactly `dir`, if its manifest names a supported game and its
/// program is present.
fn read_installation(paths: &Paths, dir: &Path) -> Option<Install> {
    let text = fs::read_to_string(dir.join("install.toml")).ok()?;
    let installed: Installed = toml::from_str(&text).ok()?;
    let game = GameId::from_title_id(&installed.title_id).or_else(|| {
        dir.file_name()
            .and_then(|n| n.to_str())
            .and_then(GameId::parse)
    })?;
    let layout = Layout::for_root(paths, game, dir.to_path_buf());
    layout.program().exists().then_some(Install {
        game,
        layout,
        installed,
        volume: None,
        external: true,
    })
}

const SKIP_DIRS: &[&str] = &[
    "$RECYCLE.BIN",
    "System Volume Information",
    "lost+found",
    "Windows",
    "Program Files",
    "Program Files (x86)",
    "ProgramData",
    "AppData",
    "node_modules",
    "target",
    ".git",
];

/// Scan one disk for installed games. Conventional `DivaX` folders are checked first, then a
/// bounded search finds installations placed in other folders.
pub fn scan_volume(paths: &Paths, root: &Path) -> Vec<Install> {
    if !has_library_marker(root) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |install: Install| {
        if seen.insert(install.layout.root.clone()) {
            out.push(install);
        }
    };

    let conventional = [
        root.to_path_buf(),
        root.join("DivaX"),
        root.join("DivaX/Game"),
        root.join("DivaX/Games"),
        root.join("Game"),
        root.join("Games"),
        root.join("DivaX Games"),
    ];
    for base in &conventional {
        if let Some(install) = read_installation(paths, base) {
            add(install);
        }
        for game in GAMES {
            let dir = base.join(game.title_id);
            if let Some(install) = read_installation(paths, &dir) {
                add(install);
            }
        }
    }

    const MAX_DEPTH: usize = 4;
    const MAX_DIRS: usize = 2500;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if visited >= MAX_DIRS {
            break;
        }
        visited += 1;
        if let Some(install) = read_installation(paths, &dir) {
            add(install);
            continue;
        }
        if depth >= MAX_DEPTH {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.')
                || SKIP_DIRS
                    .iter()
                    .any(|skip| skip.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            stack.push((entry.path(), depth + 1));
        }
    }
    out
}

/// Mounted external disks and other non-system volumes.
pub fn mounted_volumes() -> Vec<Volume> {
    #[cfg(target_os = "linux")]
    {
        linux_volumes()
    }
    #[cfg(target_os = "macos")]
    {
        macos_volumes()
    }
    #[cfg(windows)]
    {
        windows_volumes()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
fn linux_volumes() -> Vec<Volume> {
    // fstypes that never hold user games.
    const VIRTUAL: &[&str] = &[
        "proc",
        "sysfs",
        "devtmpfs",
        "devpts",
        "tmpfs",
        "cgroup",
        "cgroup2",
        "pstore",
        "securityfs",
        "debugfs",
        "tracefs",
        "configfs",
        "fusectl",
        "mqueue",
        "hugetlbfs",
        "bpf",
        "autofs",
        "binfmt_misc",
        "rpc_pipefs",
        "nsfs",
        "overlay",
        "squashfs",
        "efivarfs",
        "ramfs",
        "fuse.gvfsd-fuse",
        "fuse.portal",
    ];
    let unescape = |text: &str| -> String {
        let bytes = text.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 3 < bytes.len() {
                if let Ok(v) = u8::from_str_radix(
                    std::str::from_utf8(&bytes[i + 1..i + 4]).unwrap_or(""),
                    8,
                ) {
                    out.push(v);
                    i += 4;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let Ok(text) = fs::read_to_string("/proc/mounts") else {
        return Vec::new();
    };
    let mut volumes: Vec<Volume> = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(device) = fields.next() else { continue };
        let Some(mount) = fields.next() else { continue };
        let Some(fstype) = fields.next() else { continue };
        if VIRTUAL.iter().any(|v| v.eq_ignore_ascii_case(fstype)) {
            continue;
        }
        let root = PathBuf::from(unescape(mount));
        if root == Path::new("/") || volumes.iter().any(|v| v.root == root) {
            continue;
        }
        let mount_text = root.to_string_lossy();
        if ["/snap", "/boot", "/sys", "/proc", "/dev", "/home", "/usr", "/var", "/opt", "/tmp"]
            .iter()
            .any(|prefix| mount_text == *prefix || mount_text.starts_with(&format!("{prefix}/")))
        {
            continue;
        }
        let removable_mount = mount_text.starts_with("/media/")
            || mount_text.starts_with("/run/media/")
            || mount_text.starts_with("/mnt/");
        let block_device = device.starts_with("/dev/");
        if !removable_mount && !block_device {
            continue;
        }
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| mount_text.into_owned());
        volumes.push(Volume { name, root });
    }
    volumes.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.root.cmp(&b.root)));
    volumes
}

#[cfg(target_os = "macos")]
fn macos_volumes() -> Vec<Volume> {
    let mut volumes = Vec::new();
    let Ok(entries) = fs::read_dir("/Volumes") else {
        return volumes;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "Macintosh HD" || !path.is_dir() {
            continue;
        }
        volumes.push(Volume {
            name,
            root: path,
        });
    }
    volumes.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.root.cmp(&b.root)));
    volumes
}

#[cfg(windows)]
fn windows_volumes() -> Vec<Volume> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalDriveStringsW(n_buffer_length: u32, lp_buffer: *mut u16) -> u32;
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
    }
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    let mut buffer = [0u16; 512];
    // SAFETY: writes at most `buffer.len()` UTF-16 units into the buffer.
    let len = unsafe { GetLogicalDriveStringsW(buffer.len() as u32, buffer.as_mut_ptr()) };
    if len == 0 {
        return Vec::new();
    }
    let system_drive = std::env::var("SystemDrive")
        .unwrap_or_else(|_| "C:".into())
        .to_ascii_uppercase();
    let mut volumes = Vec::new();
    let mut start = 0usize;
    for end in 0..len as usize {
        if buffer[end] == 0 {
            if end > start {
                let text = String::from_utf16_lossy(&buffer[start..end]);
                let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
                // SAFETY: `wide` is a null-terminated UTF-16 string.
                let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
                let drive = text.trim_end_matches('\\').to_ascii_uppercase();
                let include = matches!(kind, DRIVE_REMOVABLE | DRIVE_FIXED | DRIVE_REMOTE)
                    && drive != system_drive;
                if include {
                    volumes.push(Volume {
                        name: drive,
                        root: PathBuf::from(&text),
                    });
                }
            }
            start = end + 1;
        }
    }
    volumes.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.root.cmp(&b.root)));
    volumes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Settings;

    fn fake_install(paths: &Paths, root: &Path, game: GameId, with_program: bool) {
        let layout = Layout::for_root(paths, game, root.to_path_buf());
        fs::create_dir_all(&layout.bin).unwrap();
        if with_program {
            fs::write(layout.program(), b"program").unwrap();
        }
        Installed {
            title: game.spec().title.into(),
            title_id: game.spec().title_id.into(),
            ..Installed::default()
        }
        .save(&layout)
        .unwrap();
    }

    #[test]
    fn custom_install_root_is_used_and_found() {
        let base = std::env::temp_dir().join(format!("divax-library-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let paths = Paths::from_root(base.join("data"));
        paths.ensure().unwrap();
        let custom = base.join("external/DivaX");
        fake_install(
            &paths,
            &custom.join(GameId::DivaF2nd.spec().title_id),
            GameId::DivaF2nd,
            true,
        );
        let mut settings = Settings::default();
        settings.library.install_dir = custom.display().to_string();
        assert_eq!(install_root(&paths, &settings.library), custom);
        let scan = scan_with_volumes(&paths, &settings.library, Vec::new());
        let found = scan.installed(GameId::DivaF2nd).expect("custom install found");
        assert_eq!(found.layout.root, custom.join("PCSB00554"));
        assert!(scan.installed(GameId::DivaX).is_none());
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn volume_scan_finds_games_in_known_and_arbitrary_folders() {
        let base =
            std::env::temp_dir().join(format!("divax-volume-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let paths = Paths::from_root(base.join("data"));
        paths.ensure().unwrap();
        let disk = base.join("disk");
        fake_install(
            &paths,
            &disk.join("DivaX/PCSB01007"),
            GameId::DivaX,
            true,
        );
        fake_install(
            &paths,
            &disk.join("MyGames/PCSB00554"),
            GameId::DivaF2nd,
            true,
        );
        // A manifest without its program is not an installation.
        fake_install(&paths, &disk.join("Games/PCSB00419"), GameId::DivaF, false);
        // Without `.divaxlibrary`, external disks are ignored.
        assert!(scan_volume(&paths, &disk).is_empty());
        write_library_marker(&disk.join("DivaX")).unwrap();
        let found = scan_volume(&paths, &disk);
        let ids: Vec<GameId> = found.iter().map(|i| i.game).collect();
        assert!(ids.contains(&GameId::DivaX));
        assert!(ids.contains(&GameId::DivaF2nd));
        assert!(!ids.contains(&GameId::DivaF));
        fs::remove_dir_all(&base).ok();
    }
}
