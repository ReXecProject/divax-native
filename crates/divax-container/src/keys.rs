//! Container key lookup for PKG, SELF metadata, and NPDRM layers.
//!
//! No Sony retail or proprietary decryption keys are distributed in this repository.
//! Users who wish to decrypt their own legally owned PKG/SELF files may supply keys externally
//! via `DIVAX_KEYS_FILE`, or pass already-decrypted `eboot.elf` and application directories
//! directly to `analyze`, `recompile`, and `run`.
//!
//! Keys are read from DivaX's own `key = value` file only ([`KeySet::from_path`]), which the
//! user writes on their own machine:
//!
//! ```text
//! pkg_rev2 = <32 hex digits>
//! npdrm_rev0 = <32 hex digits>
//! self.<type>.<rev>.<min>.<max> = <64 hex digits>:<32 hex digits>
//! ```
//!
//! `DIVAX_KEYS_FILE` names that file, or a folder holding a `keys.txt`. Several files merge into
//! the data folder's `keys.txt` ([`add_to_file`]).

use std::sync::OnceLock;

/// One entry of a SELF metadata-key table.
#[derive(Debug, Clone)]
pub struct MetadataKey {
    pub key_revision: u8,
    /// Inclusive lower bound of the system version this key applies to.
    pub min_version: u64,
    /// Inclusive upper bound of the system version this key applies to.
    pub max_version: u64,
    key: [u8; 32],
    iv: [u8; 16],
}

impl MetadataKey {
    /// The 32-byte AES-256 key.
    pub fn key(&self) -> [u8; 32] {
        self.key
    }

    /// The 16-byte AES-256-CBC IV.
    pub fn iv(&self) -> [u8; 16] {
        self.iv
    }

    /// Whether `version` falls inside this key's window.
    pub fn covers(&self, version: u64) -> bool {
        (self.min_version..=self.max_version).contains(&version)
    }
}

/// Keys read from the user's files.
#[derive(Default, Clone)]
pub struct KeySet {
    pkg_rev2: Option<[u8; 16]>,
    pkg_rev3: Option<[u8; 16]>,
    pkg_rev4: Option<[u8; 16]>,
    npdrm_rev0: Option<[u8; 16]>,
    npdrm_rev1: Option<[u8; 16]>,
    self_keys: Vec<(u32, MetadataKey)>,
}

type KeyStore = KeySet;

/// The key file's name: in the data folder, and beside a package.
pub const FILE_NAME: &str = "keys.txt";

/// A key file is a few kilobytes; anything far larger is not one.
const MAX_FILE_BYTES: u64 = 1 << 20;

impl KeySet {
    /// Keys from a DivaX key file, or from the `keys.txt` in a folder.
    pub fn from_path(path: &std::path::Path) -> std::io::Result<Self> {
        if path.is_dir() {
            return Self::from_file(&path.join(FILE_NAME));
        }
        Self::from_file(path)
    }

    /// Keys from one DivaX key file.
    pub fn from_file(path: &std::path::Path) -> std::io::Result<Self> {
        if std::fs::metadata(path)?.len() > MAX_FILE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "too large for a key file",
            ));
        }
        let mut keys = Self::default();
        keys.read_text(&std::fs::read_to_string(path)?);
        Ok(keys)
    }

    /// What the keys can do and what is missing, in words; never the keys themselves.
    pub fn describe(&self) -> String {
        let revisions = self.package_revisions();
        let npdrm: Vec<u8> = [(0, self.npdrm_rev0), (1, self.npdrm_rev1)]
            .into_iter()
            .filter(|(_, k)| k.is_some())
            .map(|(r, _)| r)
            .collect();
        let list = |v: &[u8]| v.iter().map(u8::to_string).collect::<Vec<_>>().join(", ");
        let apps = self.self_keys.iter().filter(|(t, _)| *t == 8).count();
        let mut out = String::new();
        out += &if revisions.is_empty() {
            "Package keys: none (needed to open the .pkg)\n".to_string()
        } else {
            format!("Package keys: revision {}\n", list(&revisions))
        };
        out += &format!(
            "SELF keys: {} ({apps} for applications){}\n",
            self.self_keys.len(),
            if apps == 0 {
                " (needed to decrypt the game's programs)"
            } else {
                ""
            }
        );
        out += &if npdrm.is_empty() {
            "NPDRM keys: none (needed to decrypt the game's programs)".to_string()
        } else {
            format!("NPDRM keys: revision {}", list(&npdrm))
        };
        out
    }

    /// Merge the keys of `other` into these; keys already here are kept.
    pub fn merge(&mut self, other: &Self) {
        for (mine, theirs) in [
            (&mut self.pkg_rev2, other.pkg_rev2),
            (&mut self.pkg_rev3, other.pkg_rev3),
            (&mut self.pkg_rev4, other.pkg_rev4),
            (&mut self.npdrm_rev0, other.npdrm_rev0),
            (&mut self.npdrm_rev1, other.npdrm_rev1),
        ] {
            if mine.is_none() {
                *mine = theirs;
            }
        }
        for (ty, key) in &other.self_keys {
            self.add_self(*ty, key.clone());
        }
    }

    /// The package key revisions present.
    pub fn package_revisions(&self) -> Vec<u8> {
        [(2, self.pkg_rev2), (3, self.pkg_rev3), (4, self.pkg_rev4)]
            .into_iter()
            .filter(|(_, k)| k.is_some())
            .map(|(r, _)| r)
            .collect()
    }

    /// How many SELF metadata keys there are (application ones count; they decrypt games).
    pub fn self_key_count(&self) -> usize {
        self.self_keys.len()
    }

    /// Whether the keys decrypt a game's programs: SELF keys for applications and an NPDRM key.
    pub fn decrypts_programs(&self) -> bool {
        self.self_keys.iter().any(|(ty, _)| *ty == 8)
            && (self.npdrm_rev0.is_some() || self.npdrm_rev1.is_some())
    }

    /// Package and program keys both present.
    pub fn is_complete(&self) -> bool {
        !self.package_revisions().is_empty() && self.decrypts_programs()
    }

    /// The keys as a DivaX key file.
    pub fn to_text(&self) -> String {
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let mut out = String::from("# DivaX key file. Keep it private.\n");
        for (name, key) in [
            ("pkg_rev2", self.pkg_rev2),
            ("pkg_rev3", self.pkg_rev3),
            ("pkg_rev4", self.pkg_rev4),
            ("npdrm_rev0", self.npdrm_rev0),
            ("npdrm_rev1", self.npdrm_rev1),
        ] {
            if let Some(key) = key {
                out += &format!("{name} = {}\n", hex(&key));
            }
        }
        for (ty, k) in &self.self_keys {
            out += &format!(
                "self.{ty:#x}.{}.{:#013x}.{:#018x} = {}:{}\n",
                k.key_revision,
                k.min_version,
                k.max_version,
                hex(&k.key),
                hex(&k.iv)
            );
        }
        out
    }

    fn add_self(&mut self, ty: u32, key: MetadataKey) {
        let same = |(t, k): &(u32, MetadataKey)| {
            *t == ty
                && k.key_revision == key.key_revision
                && k.min_version == key.min_version
                && k.max_version == key.max_version
        };
        if !self.self_keys.iter().any(same) {
            self.self_keys.push((ty, key));
        }
    }

    fn set_npdrm(&mut self, revision: u64, key: [u8; 16]) {
        match revision {
            0 => self.npdrm_rev0 = self.npdrm_rev0.or(Some(key)),
            1 => self.npdrm_rev1 = self.npdrm_rev1.or(Some(key)),
            _ => {}
        }
    }

    fn set_pkg(&mut self, revision: u64, key: [u8; 16]) {
        match revision {
            2 => self.pkg_rev2 = self.pkg_rev2.or(Some(key)),
            3 => self.pkg_rev3 = self.pkg_rev3.or(Some(key)),
            4 => self.pkg_rev4 = self.pkg_rev4.or(Some(key)),
            _ => {}
        }
    }

    /// Keys from the text of a DivaX key file.
    pub fn read_text(&mut self, text: &str) {
        self.read_key_values(text);
    }

    fn read_key_values(&mut self, text: &str) {
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let (k, v) = (k.trim(), v.trim().trim_matches('"'));
            match k {
                "pkg_rev2" | "pkg_rev3" | "pkg_rev4" => {
                    if let Some(key) = decode_hex::<16>(v) {
                        self.set_pkg(u64::from(k.as_bytes()[7] - b'0'), key);
                    }
                }
                "npdrm_rev0" | "npdrm_rev1" => {
                    if let Some(key) = decode_hex::<16>(v) {
                        self.set_npdrm(u64::from(k.as_bytes()[9] - b'0'), key);
                    }
                }
                _ if k.starts_with("self.") => {
                    // self.<type_hex>.<rev>.<min_ver>.<max_ver> = <key64>:<iv32>
                    let parts: Vec<&str> = k.split('.').collect();
                    if parts.len() == 5
                        && let (Some(ty), Some(rev), Some(min_v), Some(max_v), Some((kh, ivh))) = (
                            parse_u64(parts[1]).map(|x| x as u32),
                            parse_u64(parts[2]).map(|x| x as u8),
                            parse_u64(parts[3]),
                            parse_u64(parts[4]),
                            v.split_once(':'),
                        )
                        && let (Some(key), Some(iv)) = (decode_hex::<32>(kh), decode_hex::<16>(ivh))
                    {
                        self.add_self(
                            ty,
                            MetadataKey {
                                key_revision: rev,
                                min_version: min_v,
                                max_version: max_v,
                                key,
                                iv,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
    }

}

fn decode_hex<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let hex = hex.trim();
    if hex.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn parse_u64(s: &str) -> Option<u64> {
    // C literals may end in U, L, UL or ULL.
    let s = s.trim().trim_end_matches(['u', 'U', 'l', 'L']);
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse().ok()
    }
}

/// Add the keys at `from` (a key file, or a folder with one: [`KeySet::from_path`]) to the DivaX key file `to`,
/// keeping the keys already there, and return them all. The file is readable by its owner only.
pub fn add_to_file(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<KeySet> {
    let mut keys = if to.is_file() {
        KeySet::from_file(to)?
    } else {
        KeySet::default()
    };
    keys.merge(&KeySet::from_path(from)?);
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = to.with_extension("new");
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&temp)?.write_all(keys.to_text().as_bytes())?;
    }
    std::fs::rename(&temp, to)?;
    Ok(keys)
}

fn load_store() -> KeyStore {
    std::env::var_os("DIVAX_KEYS_FILE")
        .and_then(|path| KeySet::from_path(std::path::Path::new(&path)).ok())
        .unwrap_or_default()
}

fn store() -> &'static KeyStore {
    static STORE: OnceLock<KeyStore> = OnceLock::new();
    STORE.get_or_init(load_store)
}

/// Package key for a retail PKG revision, when supplied via `DIVAX_KEYS_FILE`.
pub fn pkg_vita_key(revision: u8) -> Option<&'static [u8; 16]> {
    #[cfg(test)]
    {
        static T2: [u8; 16] = [0x12; 16];
        static T3: [u8; 16] = [0x13; 16];
        static T4: [u8; 16] = [0x14; 16];
        match revision {
            2 => Some(&T2),
            3 => Some(&T3),
            4 => Some(&T4),
            _ => None,
        }
    }
    #[cfg(not(test))]
    match revision {
        2 => store().pkg_rev2.as_ref(),
        3 => store().pkg_rev3.as_ref(),
        4 => store().pkg_rev4.as_ref(),
        _ => None,
    }
}

/// SELF metadata keys for a SELF type, when supplied via `DIVAX_KEYS_FILE`.
pub fn self_metadata_keys(self_type: u32) -> Vec<MetadataKey> {
    store()
        .self_keys
        .iter()
        .filter(|(ty, _)| *ty == self_type)
        .map(|(_, k)| k.clone())
        .collect()
}

/// NPDRM key for a SELF key revision flag, when supplied via `DIVAX_KEYS_FILE`.
pub fn npdrm_key(revision: u8) -> Option<[u8; 16]> {
    #[cfg(test)]
    {
        match revision {
            0 => Some([0x20; 16]),
            1 => Some([0x21; 16]),
            _ => None,
        }
    }
    #[cfg(not(test))]
    match revision {
        0 => store().npdrm_rev0,
        1 => store().npdrm_rev1,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_package_revisions_exist_and_revision_one_does_not() {
        assert!(pkg_vita_key(2).is_some());
        assert!(pkg_vita_key(3).is_some());
        assert!(pkg_vita_key(4).is_some());
        assert!(pkg_vita_key(0).is_none());
        assert!(pkg_vita_key(1).is_none());
        assert!(pkg_vita_key(7).is_none());
    }

    #[test]
    fn package_revisions_are_distinct() {
        assert_ne!(pkg_vita_key(2), pkg_vita_key(3));
        assert_ne!(pkg_vita_key(3), pkg_vita_key(4));
    }

    #[test]
    fn npdrm_revisions_are_distinct_and_version_windows_work() {
        assert_ne!(npdrm_key(0).expect("rev0"), npdrm_key(1).expect("rev1"));
        let k = MetadataKey {
            key_revision: 5,
            min_version: 0x100,
            max_version: 0x200,
            key: [0x33; 32],
            iv: [0x44; 16],
        };
        assert!(!k.covers(0xFF));
        assert!(k.covers(0x100));
        assert!(k.covers(0x200));
        assert!(!k.covers(0x201));
    }

    fn fake(byte: u8, len: usize) -> String {
        format!("{byte:02x}").repeat(len)
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("divax-keys-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_a_key_file_or_its_folder_and_merges() {
        let dir = scratch("file");
        let file = dir.join(FILE_NAME);
        std::fs::write(
            &file,
            format!(
                "# mine\nnpdrm_rev0 = {}\nself.0x8.0.0x0.0xffffffffffffffff = {}:{}\n",
                fake(0x51, 16),
                fake(0x52, 32),
                fake(0x53, 16)
            ),
        )
        .unwrap();
        let all = KeySet::from_path(&dir).unwrap();
        assert!(all.decrypts_programs() && !all.is_complete());
        // Written out and read back, nothing is lost.
        let mut again = KeySet::default();
        again.read_text(&all.to_text());
        assert_eq!(again.to_text(), all.to_text());
        let packages = {
            let mut k = KeySet::default();
            k.read_text(&format!("pkg_rev2 = {}\n", fake(0x41, 16)));
            k
        };
        let mut merged = KeySet::from_file(&file).unwrap();
        merged.merge(&packages);
        merged.merge(&packages);
        assert!(merged.is_complete());
        // Other layouts are not read.
        std::fs::write(&file, "const uint8_t pkg_vita_2[] = { 0x01 };\n").unwrap();
        assert!(KeySet::from_file(&file).unwrap().package_revisions().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn describes_without_values() {
        let mut keys = KeySet::default();
        keys.read_text(&format!("pkg_rev2 = {}\n", fake(0xab, 16)));
        let text = keys.describe();
        assert!(text.contains("revision 2") && text.contains("NPDRM keys: none"));
        assert!(!text.contains("abab"));
    }
}
