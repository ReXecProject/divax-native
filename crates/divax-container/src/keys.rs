//! Container key lookup for PKG, SELF metadata, and NPDRM layers.
//!
//! No Sony retail or proprietary decryption keys are distributed in this repository.
//! Users who wish to decrypt their own legally owned PKG/SELF files may supply keys externally
//! via `DIVAX_KEYS_FILE`, or pass already-decrypted `eboot.elf` and application directories
//! directly to `analyze`, `recompile`, and `run`.
//!
//! `DIVAX_KEYS_FILE` may name a file or a folder, in any of the layouts keys are commonly kept in
//! ([`KeySet::from_path`]):
//!
//! - DivaX's own `key = value` file: `pkg_rev2 = <hex>`, `npdrm_rev0 = <hex>`,
//!   `self.<type>.<rev>.<min>.<max> = <key>:<iv>`.
//! - C arrays, as in Vita3K's `pkg.h` or pkg2zip: `pkg_vita_2[] = { 0x.., ... }`.
//! - Key registrations, as in Vita3K's `sce_utils.cpp` (`register_keys(KeyType::METADATA,
//!   SceType::SELF, rev, "key", "iv", min, max, SelfType::APP)`, retail `case 0` only) or a
//!   sceutils `keys.py` (`SCE_KEYS.register(KeyType.METADATA, SceType.SELF, ...)`).
//! - Raw 16-byte files named `gpkg-key-<rev>`, as in wargio/vitakeys (package keys only).
//!
//! Several sources merge: package keys from one, SELF keys from another.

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

/// The SELF types by the names key registrations use.
const SELF_TYPES: &[(&str, u32)] = &[
    ("NONE", 0),
    ("KERNEL", 7),
    ("APP", 8),
    ("BOOT", 9),
    ("SECURE", 0xB),
    ("USER", 0xD),
];

/// The most files, and the largest file, a folder search reads.
const MAX_FILES: usize = 4000;
const MAX_FILE_BYTES: u64 = 4 << 20;

impl KeySet {
    /// Keys from a file or a folder, in any of the layouts in the module documentation. A file
    /// that does not hold every kind of key is completed from the files around it (its folder,
    /// or the Vita3K checkout it is part of).
    pub fn from_path(path: &std::path::Path) -> std::io::Result<Self> {
        let mut keys = Self::default();
        if path.is_dir() {
            keys.read_dir(path, 0, &mut 0);
            return Ok(keys);
        }
        keys.read_file(path)?;
        if !keys.is_complete() {
            for dir in path.ancestors().skip(1).take(6) {
                if dir.join("vita3k/packages/src/sce_utils.cpp").is_file() {
                    keys.read_dir(&dir.join("vita3k/packages"), 0, &mut 0);
                    break;
                }
            }
        }
        // Its own folder too (not the folders inside): a key folder kept as several files.
        if !keys.is_complete()
            && let Some(dir) = path.parent()
        {
            keys.read_dir(dir, 6, &mut 0);
        }
        Ok(keys)
    }

    /// Keys from one file only, without looking around it.
    pub fn from_file(path: &std::path::Path) -> std::io::Result<Self> {
        let mut keys = Self::default();
        keys.read_file(path)?;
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

    fn read_dir(&mut self, dir: &std::path::Path, depth: usize, seen: &mut usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            if *seen >= MAX_FILES {
                return;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            if path.is_dir() {
                if depth < 6 {
                    self.read_dir(&path, depth + 1, seen);
                }
                continue;
            }
            *seen += 1;
            let _ = self.read_file(&path);
        }
    }

    fn read_file(&mut self, path: &std::path::Path) -> std::io::Result<()> {
        let size = std::fs::metadata(path)?.len();
        if size > MAX_FILE_BYTES {
            return Ok(());
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // wargio/vitakeys: one raw key per file.
        if let Some(rev) = name.strip_prefix("gpkg-key-")
            && let Ok(rev) = rev.parse::<u64>()
        {
            if let Ok(bytes) = <[u8; 16]>::try_from(std::fs::read(path)?.as_slice()) {
                self.set_pkg(rev, bytes);
            }
            return Ok(());
        }
        let bytes = std::fs::read(path)?;
        if let Ok(text) = std::str::from_utf8(&bytes) {
            self.read_text(text);
        }
        Ok(())
    }

    /// Every layout of key text this knows.
    pub fn read_text(&mut self, text: &str) {
        self.read_key_values(text);
        self.read_c_arrays(text);
        self.read_registrations(text);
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

    /// `pkg_vita_<rev>[] = { 0x.., ... }` (Vita3K's `pkg.h`, pkg2zip).
    fn read_c_arrays(&mut self, text: &str) {
        let mut rest = text;
        while let Some(at) = rest.find("pkg_vita_") {
            rest = &rest[at + "pkg_vita_".len()..];
            let Some(rev) = rest.chars().next().and_then(|c| c.to_digit(10)) else {
                continue;
            };
            let (Some(open), Some(close)) = (rest.find('{'), rest.find('}')) else {
                break;
            };
            // The array must follow its name: `pkg_vita_2[] = {`.
            if open > close || rest[..open].contains(';') {
                continue;
            }
            let bytes: Vec<u8> = rest[open + 1..close]
                .split(',')
                .filter_map(|b| parse_u64(b).and_then(|v| u8::try_from(v).ok()))
                .collect();
            if let Ok(key) = <[u8; 16]>::try_from(bytes.as_slice()) {
                self.set_pkg(u64::from(rev), key);
            }
        }
    }

    /// `register_keys(...)` (Vita3K) and `.register(...)` (sceutils) calls for SELF keys.
    fn read_registrations(&mut self, text: &str) {
        // Vita3K registers retail keys under `case 0:` and prototype keys under `case 1:`.
        let text = match (text.find("case 0:"), text.find("case 1:")) {
            (Some(retail), Some(proto)) if retail < proto && text.contains("register_keys(") => {
                &text[..proto]
            }
            _ => text,
        };
        for call in ["register_keys(", ".register("] {
            let mut rest = text;
            while let Some(at) = rest.find(call) {
                rest = &rest[at + call.len()..];
                let Some(end) = rest.find(')') else {
                    break;
                };
                self.read_registration(&rest[..end]);
            }
        }
    }

    fn read_registration(&mut self, args: &str) {
        let args: Vec<&str> = args
            .split(',')
            .map(|a| a.split("//").next().unwrap_or("").trim())
            .filter(|a| !a.is_empty())
            .collect();
        // Positional first; sceutils may name the last three.
        let named = |name: &str, index: usize| -> Option<&str> {
            args.iter()
                .find_map(|a| {
                    a.split_once('=')
                        .filter(|(k, _)| k.trim() == name)
                        .map(|(_, v)| v.trim())
                })
                .or_else(|| args.get(index).copied().filter(|a| !a.contains('=')))
        };
        let (Some(kind), Some(sce), Some(rev), Some(key), Some(iv)) = (
            named("keytype", 0),
            named("scetype", 1),
            named("keyrev", 2),
            named("key", 3),
            named("iv", 4),
        ) else {
            return;
        };
        if !sce.ends_with("SELF") {
            return;
        }
        let Some(rev) = parse_u64(rev) else {
            return;
        };
        let min = named("minver", 5).and_then(parse_u64).unwrap_or(0);
        let max = named("maxver", 6).and_then(parse_u64).unwrap_or(u64::MAX);
        let self_type = named("selftype", 7)
            .and_then(|t| {
                let name = t.rsplit(['.', ':']).next()?;
                SELF_TYPES.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
            })
            .unwrap_or(0);
        if kind.ends_with("NPDRM") {
            if let Some(key) = decode_hex::<16>(unquote(key)) {
                self.set_npdrm(rev, key);
            }
        } else if kind.ends_with("METADATA")
            && let (Some(key), Some(iv)) = (
                decode_hex::<32>(unquote(key)),
                decode_hex::<16>(unquote(iv)),
            )
        {
            self.add_self(
                self_type,
                MetadataKey {
                    key_revision: rev as u8,
                    min_version: min,
                    max_version: max,
                    key,
                    iv,
                },
            );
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

/// Add the keys at `from` (any layout [`KeySet::from_path`] reads) to the DivaX key file `to`,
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

fn unquote(s: &str) -> &str {
    s.trim_matches(|c| c == '"' || c == '\'')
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
    fn reads_c_arrays() {
        let bytes = (0..16)
            .map(|i| format!("0x{i:02X}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut keys = KeySet::default();
        keys.read_text(&format!(
            "static const uint8_t pkg_psp_key[] = {{ 0x01 }};\n\
             const uint8_t pkg_vita_2[] = {{ {bytes} }};\n\
             const uint8_t pkg_vita_4[] = {{ {bytes} }};\n"
        ));
        assert_eq!(keys.package_revisions(), [2, 4]);
        assert_eq!(keys.pkg_rev2.unwrap()[15], 15);
    }

    #[test]
    fn reads_vita3k_registrations_but_not_prototype_keys() {
        let call = |kind: &str, rev: u8, key: &str, ty: &str| {
            format!(
                "SCE_KEYS.register_keys(\n KeyType::{kind},\n SceType::SELF,\n {rev},\n \"{key}\",\n \"{}\",\n 0x00000000000,\n 0x36300000000ULL,\n SelfType::{ty});\n",
                fake(0x22, 16)
            )
        };
        let text = format!(
            "switch (type) {{\n case 0:\n{}{}{}  break;\n case 1:\n{}}}",
            call("METADATA", 0, &fake(0x11, 32), "APP"),
            call("METADATA", 1, &fake(0x12, 32), "KERNEL"),
            call("NPDRM", 0, &fake(0x13, 16), "APP"),
            call("METADATA", 5, &fake(0x14, 32), "APP"),
        );
        let mut keys = KeySet::default();
        keys.read_text(&text);
        assert_eq!(keys.self_key_count(), 2);
        assert_eq!(keys.self_keys[0].0, 8);
        assert_eq!(keys.self_keys[1].0, 7);
        assert_eq!(keys.self_keys[0].1.max_version, 0x363_0000_0000);
        assert_eq!(keys.npdrm_rev0, Some([0x13; 16]));
        assert!(keys.decrypts_programs());
    }

    #[test]
    fn reads_sceutils_registrations_with_named_arguments() {
        let mut keys = KeySet::default();
        keys.read_text(&format!(
            "SCE_KEYS.register(KeyType.METADATA, SceType.SELF, 0, '{}', '{}', minver=0x01000000000, maxver=0x03650000000, selftype=SelfType.APP)\n\
             SCE_KEYS.register(KeyType.NPDRM, SceType.SELF, 1, '{}', '{}', selftype=SelfType.APP)\n\
             SCE_KEYS.register(KeyType.METADATA, SceType.SPKG, 0, '{}', '{}')\n",
            fake(0x31, 32),
            fake(0x32, 16),
            fake(0x33, 16),
            fake(0x34, 16),
            fake(0x35, 32),
            fake(0x36, 16),
        ));
        assert_eq!(keys.self_key_count(), 1);
        let (ty, key) = &keys.self_keys[0];
        assert_eq!(
            (*ty, key.min_version, key.max_version),
            (8, 0x01000000000, 0x03650000000)
        );
        assert_eq!(keys.npdrm_rev1, Some([0x33; 16]));
    }

    #[test]
    fn reads_a_key_folder_and_merges_sources() {
        let dir = scratch("folder");
        std::fs::write(dir.join("gpkg-key-2"), [0x41u8; 16]).unwrap();
        std::fs::write(dir.join("gpkg-key-3"), [0x42u8; 15]).unwrap(); // wrong size: ignored
        std::fs::write(dir.join("index-key-100"), [0u8; 32]).unwrap();
        let packages = KeySet::from_path(&dir).unwrap();
        assert_eq!(packages.package_revisions(), [2]);
        assert!(!packages.is_complete());

        let file = dir.join("keys.txt");
        std::fs::write(
            &file,
            format!(
                "npdrm_rev0 = {}\nself.0x8.0.0x0.0xffffffffffffffff = {}:{}\n",
                fake(0x51, 16),
                fake(0x52, 32),
                fake(0x53, 16)
            ),
        )
        .unwrap();
        // A file that is not complete is completed from its folder.
        let all = KeySet::from_path(&file).unwrap();
        assert!(all.is_complete());
        // Written out and read back, nothing is lost.
        let mut again = KeySet::default();
        again.read_text(&all.to_text());
        assert_eq!(again.to_text(), all.to_text());
        let mut merged = KeySet::from_file(&file).unwrap();
        merged.merge(&packages);
        merged.merge(&packages);
        assert_eq!(merged.to_text(), all.to_text());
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
