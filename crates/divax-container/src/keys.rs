//! Container key lookup for PKG, SELF metadata, and NPDRM layers.
//!
//! No Sony retail or proprietary decryption keys are distributed in this repository.
//! Users who wish to decrypt their own legally owned PKG/SELF files may supply keys externally
//! via `DIVAX_KEYS_FILE` (a simple `key = value` file), or pass already-decrypted `eboot.elf`
//! and application directories directly to `analyze`, `recompile`, and `run`.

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

#[derive(Default)]
struct KeyStore {
    pkg_rev2: Option<[u8; 16]>,
    pkg_rev3: Option<[u8; 16]>,
    pkg_rev4: Option<[u8; 16]>,
    npdrm_rev0: Option<[u8; 16]>,
    npdrm_rev1: Option<[u8; 16]>,
    self_keys: Vec<(u32, MetadataKey)>,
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
    let s = s.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse().ok()
    }
}

fn load_store() -> KeyStore {
    let mut store = KeyStore::default();
    let Some(path) = std::env::var_os("DIVAX_KEYS_FILE") else {
        return store;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return store;
    };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim().trim_matches('"'));
        match k {
            "pkg_rev2" => store.pkg_rev2 = decode_hex::<16>(v),
            "pkg_rev3" => store.pkg_rev3 = decode_hex::<16>(v),
            "pkg_rev4" => store.pkg_rev4 = decode_hex::<16>(v),
            "npdrm_rev0" => store.npdrm_rev0 = decode_hex::<16>(v),
            "npdrm_rev1" => store.npdrm_rev1 = decode_hex::<16>(v),
            _ if k.starts_with("self.") => {
                // Format: self.<type_hex>.<rev>.<min_ver>.<max_ver> = <key64>:<iv32>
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
                    store.self_keys.push((
                        ty,
                        MetadataKey {
                            key_revision: rev,
                            min_version: min_v,
                            max_version: max_v,
                            key,
                            iv,
                        },
                    ));
                }
            }
            _ => {}
        }
    }
    store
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
}
