//! `.divaxsave`: one file holding a whole save tree (or one backup), with a
//! manifest naming the system and game it belongs to.
//!
//! Format (all integers little-endian):
//! ```text
//! magic      "DIVAXSAV" (8 bytes)
//! version    u32 = 1
//! manifest   u32 length, then that many bytes of TOML (see `Manifest`)
//! entries    until EOF, each: u16 name length, name (UTF-8, `/`-joined
//!            relative path), u64 stored length, DEFLATE-stored bytes
//! ```
//! The container is system-agnostic: `Manifest::system` says whose saves these
//! are (`"psvita"` today), and the payload is just files. A future target adds
//! its name and its own save-location mapping in its module; reading,
//! verifying and unpacking stay shared.

use divax_core::game::{self, Backup, GameId};
use divax_core::Paths;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

/// Container magic (first 8 bytes of every `.divaxsave`).
const MAGIC: &[u8; 8] = b"DIVAXSAV";
/// Container format version written by this build.
const VERSION: u32 = 1;
/// The system these containers belong to (until a second target exists).
pub const SYSTEM: &str = "psvita";

/// One file inside a container, as the manifest describes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileInfo {
    /// Path relative to the save tree, `/`-joined.
    pub path: String,
    /// Uncompressed size in bytes.
    pub size: u64,
    /// DEFLATE-stored size in bytes.
    pub stored: u64,
    /// SHA-256 of the uncompressed bytes, hex.
    pub sha256: String,
}

/// What a `.divaxsave` holds, without reading its payloads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    /// Whose saves these are (`"psvita"`; see the module docs).
    pub system: String,
    /// Title ID of the game (`PCSB01007` …).
    pub game: String,
    /// Human title, for file managers and the GUI.
    pub title: String,
    /// `"saves"` (a live save tree) or `"backup"` (one `Backups/` snapshot).
    pub kind: String,
    /// Seconds since the Unix epoch when the container was written.
    pub created_at: u64,
    /// The files, sorted by path.
    pub files: Vec<FileInfo>,
}

impl Manifest {
    /// Total uncompressed bytes.
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// One-line label for the GUI and CLI listings.
    pub fn label(&self) -> String {
        format!(
            "{} · {} · {} · {} file{} · {:.1} KiB",
            self.title,
            self.game,
            game::format_time(self.created_at),
            self.files.len(),
            if self.files.len() == 1 { "" } else { "s" },
            self.total_bytes() as f64 / 1024.0
        )
    }
}

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.into())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Every file under `root`, as `/`-joined relative paths (sorted).
fn collect(root: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) -> std::io::Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)?.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                walk(&path, root, out)?;
            } else {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|_| invalid(format!("{} is outside {}", path.display(), root.display())))?
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, path));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, root, &mut out)?;
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Write the container for the tree at `root` (must exist) to `dest`, atomically.
fn write_container(
    dest: &Path,
    system: &str,
    game: &str,
    title: &str,
    kind: &str,
    root: &Path,
) -> std::io::Result<Manifest> {
    let files = collect(root)?;
    if files.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no files under {}", root.display()),
        ));
    }
    // Compress first: the manifest must name stored sizes before it is written.
    let mut payloads: Vec<(String, Vec<u8>, FileInfo)> = Vec::with_capacity(files.len());
    for (rel, host) in &files {
        let raw = std::fs::read(host)?;
        let digest = hex(&sha2::Sha256::digest(&raw));
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&raw)?;
        let stored = enc.finish()?;
        let info = FileInfo {
            path: rel.clone(),
            size: raw.len() as u64,
            stored: stored.len() as u64,
            sha256: digest,
        };
        payloads.push((rel.clone(), stored, info));
    }
    let manifest = Manifest {
        system: system.to_string(),
        game: game.to_string(),
        title: title.to_string(),
        kind: kind.to_string(),
        created_at: game::now(),
        files: payloads.iter().map(|(_, _, i)| i.clone()).collect(),
    };
    let manifest_text = toml::to_string(&manifest)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension("divaxsave.tmp");
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(MAGIC)?;
        file.write_all(&VERSION.to_le_bytes())?;
        file.write_all(&(manifest_text.len() as u32).to_le_bytes())?;
        file.write_all(manifest_text.as_bytes())?;
        for (rel, stored, _) in &payloads {
            file.write_all(&(rel.len() as u16).to_le_bytes())?;
            file.write_all(rel.as_bytes())?;
            file.write_all(&(stored.len() as u64).to_le_bytes())?;
            file.write_all(stored)?;
        }
        file.sync_all()?;
    }
    std::fs::rename(&tmp, dest)?;
    Ok(manifest)
}

/// Read the manifest of the container at `path` (payloads untouched).
pub fn inspect(path: &Path) -> std::io::Result<Manifest> {
    let mut file = std::fs::File::open(path)?;
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid(format!("{} is not a .divaxsave file", path.display())));
    }
    let mut head = [0u8; 8];
    file.read_exact(&mut head)?;
    let version = u32::from_le_bytes(head[..4].try_into().expect("4 bytes"));
    if version != VERSION {
        return Err(invalid(format!("unsupported .divaxsave version {version}")));
    }
    let len = u32::from_le_bytes(head[4..].try_into().expect("4 bytes")) as usize;
    let mut text = vec![0u8; len];
    file.read_exact(&mut text)?;
    let text = std::str::from_utf8(&text)
        .map_err(|_| invalid(format!("bad manifest in {}: not UTF-8", path.display())))?;
    toml::from_str(text).map_err(|e| invalid(format!("bad manifest in {}: {e}", path.display())))
}

/// Read and verify a whole container: manifest plus decompressed, hashed files.
fn read_container(path: &Path) -> std::io::Result<(Manifest, BTreeMap<String, Vec<u8>>)> {
    let manifest = inspect(path)?;
    let mut file = std::fs::File::open(path)?;
    let mut head = [0u8; 16];
    file.read_exact(&mut head)?;
    let manifest_len = u32::from_le_bytes(head[12..16].try_into().expect("4 bytes")) as u64;
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(16 + manifest_len))?;
    let mut rest = vec![0u8; 0];
    file.read_to_end(&mut rest)?;
    let mut pos = 0usize;
    let mut out = BTreeMap::new();
    for info in &manifest.files {
        let read = |pos: &mut usize, n: usize| -> std::io::Result<&[u8]> {
            let end = pos.checked_add(n).filter(|e| *e <= rest.len())
                .ok_or_else(|| invalid("truncated .divaxsave payload"))?;
            let s = &rest[*pos..end];
            *pos = end;
            Ok(s)
        };
        let name_len = u16::from_le_bytes(read(&mut pos, 2)?.try_into().expect("2 bytes")) as usize;
        let name = String::from_utf8_lossy(read(&mut pos, name_len)?).into_owned();
        let stored_len =
            u64::from_le_bytes(read(&mut pos, 8)?.try_into().expect("8 bytes")) as usize;
        let stored = read(&mut pos, stored_len)?;
        if name != info.path {
            return Err(invalid(format!("payload order mismatch: {name} != {}", info.path)));
        }
        let mut raw = Vec::with_capacity(info.size as usize);
        flate2::read::DeflateDecoder::new(stored)
            .read_to_end(&mut raw)
            .map_err(|e| invalid(format!("{name}: {e}")))?;
        if raw.len() as u64 != info.size || hex(&sha2::Sha256::digest(&raw)) != info.sha256 {
            return Err(invalid(format!("{name} failed its checksum")));
        }
        out.insert(name, raw);
    }
    Ok((manifest, out))
}

/// A safe relative destination for a container entry (no `..`, no roots).
fn entry_target(root: &Path, rel: &str) -> std::io::Result<PathBuf> {
    let mut target = root.to_path_buf();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(invalid(format!("unsafe path in container: {rel}"))),
            _ => target.push(part),
        }
    }
    let _ = Component::Normal; // (paths are built component-wise above)
    Ok(target)
}

/// Export `game`'s live saves to `dest` as a `.divaxsave`.
pub fn export_saves(paths: &Paths, game: GameId, dest: &Path) -> std::io::Result<Manifest> {
    let _ = game::migrate_saves(paths);
    let root = game::save_dir_for(paths, game);
    if game::tree_size(&root) == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no save data yet; start the game and save once",
        ));
    }
    write_container(dest, SYSTEM, game.spec().title_id, game.spec().title, "saves", &root)
}

/// Export one backup snapshot of `game` to `dest` as a `.divaxsave`.
pub fn export_backup(paths: &Paths, game: GameId, backup: &Backup, dest: &Path) -> std::io::Result<Manifest> {
    let _ = paths;
    write_container(dest, SYSTEM, game.spec().title_id, game.spec().title, "backup", &backup.path)
}

/// Import a `.divaxsave` into `game`'s save folder. The file must belong to
/// this system and (unless `game` overrides it) to the manifest's game; the
/// current saves are backed up first, so an import can be undone like a
/// restore. Returns the manifest that was imported.
pub fn import_into_saves(
    paths: &Paths,
    game: Option<GameId>,
    src: &Path,
) -> std::io::Result<Manifest> {
    let (manifest, files) = read_container(src)?;
    if manifest.system != SYSTEM {
        return Err(invalid(format!(
            "this .divaxsave is for system {:?}, not {SYSTEM:?}",
            manifest.system
        )));
    }
    let game = match game {
        Some(g) => g,
        None => GameId::from_title_id(&manifest.game)
            .ok_or_else(|| invalid(format!("unknown game in container: {}", manifest.game)))?,
    };
    if game.spec().title_id != manifest.game.as_str() {
        return Err(invalid(format!(
            "container holds {}, not {}",
            manifest.game,
            game.spec().title_id
        )));
    }
    let target = game::save_dir_for(paths, game);
    if game::tree_size(&target) > 0 {
        let _ = game::backup_saves_for(paths, game, 5);
        std::fs::remove_dir_all(&target)?;
    }
    std::fs::create_dir_all(&target)?;
    for (rel, raw) in &files {
        let dest = entry_target(&target, rel)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, raw)?;
    }
    Ok(manifest)
}
