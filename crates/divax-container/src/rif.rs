//! RIF / `work.bin` licences.
//!
//! A RIF is Sony's fixed 512-byte `SceNpDrmLicense`: it names the content and carries the 16-byte
//! per-title key (`klicensee`) that PFS and NPDRM SELF decryption derive their keys from.
//!
//! The key is used in memory and never written anywhere but the extracted tree's own
//! `sce_sys/package/work.bin`, which is where a Vita would keep it too.

use crate::{Error, Result};

/// `sizeof(SceNpDrmLicense)`.
pub const RIF_SIZE: usize = 512;

const OFFSET_CONTENT_ID: usize = 16; // 48 bytes
const OFFSET_KEY_TABLE: usize = 64; // 16 bytes, unused here
const OFFSET_KEY: usize = 80; // 16 bytes — the klicensee
const CONTENT_ID_LEN: usize = 48;

/// What a licence file tells us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Licence {
    /// Content id, e.g. `EP0177-PCSB01007_00-PJDX...`.
    pub content_id: String,
    /// Title id taken from the content id, e.g. `PCSB01007`.
    pub title_id: String,
    /// The 16-byte per-title key.
    pub klicensee: [u8; 16],
    /// Account id the licence was issued to.
    pub aid: u64,
    /// Start of the validity window (Sony epoch), 0 when unrestricted.
    pub start_time: u64,
    /// End of the validity window (Sony epoch), 0 when unrestricted.
    pub expiration_time: u64,
}

impl Licence {
    /// Parse a 512-byte RIF.
    pub fn parse(raw: &[u8]) -> Result<Self> {
        if raw.len() != RIF_SIZE {
            return Err(Error::Rif(format!(
                "{} bayt, {RIF_SIZE} bekleniyordu",
                raw.len()
            )));
        }
        let mut klicensee = [0u8; 16];
        klicensee.copy_from_slice(&raw[OFFSET_KEY..OFFSET_KEY + 16]);

        let content_id =
            String::from_utf8_lossy(&raw[OFFSET_CONTENT_ID..OFFSET_CONTENT_ID + CONTENT_ID_LEN])
                .trim_end_matches('\0')
                .to_string();

        let title_id = content_id.get(7..16).unwrap_or_default().to_string();
        let read_u64 = |offset: usize| {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&raw[offset..offset + 8]);
            u64::from_le_bytes(bytes)
        };

        if klicensee.iter().all(|byte| *byte == 0) {
            return Err(Error::Rif("klicensee tamamen sıfır".into()));
        }
        if title_id.is_empty() {
            return Err(Error::Rif("içerik kimliği eksik".into()));
        }

        Ok(Self {
            content_id,
            title_id,
            klicensee,
            aid: read_u64(8),
            start_time: read_u64(OFFSET_KEY_TABLE + 16),
            expiration_time: read_u64(OFFSET_KEY_TABLE + 24),
        })
    }

    /// Read and parse a licence file.
    pub fn read(path: &std::path::Path) -> Result<Self> {
        let raw = std::fs::read(path).map_err(|error| Error::io(path, error))?;
        Self::parse(&raw)
    }
}

/// Build a 512-byte RIF carrying `klicensee`. Unsigned: only for tests and synthetic packages.
pub fn build(content_id: &str, klicensee: [u8; 16]) -> Vec<u8> {
    let mut out = vec![0u8; RIF_SIZE];
    out[0..2].copy_from_slice(&1u16.to_le_bytes());
    out[2..4].copy_from_slice(&1u16.to_le_bytes());
    out[8..16].copy_from_slice(&0xF00D_F00D_F00D_F00Du64.to_le_bytes());
    let id = content_id.as_bytes();
    let take = id.len().min(CONTENT_ID_LEN);
    out[OFFSET_CONTENT_ID..OFFSET_CONTENT_ID + take].copy_from_slice(&id[..take]);
    out[OFFSET_KEY..OFFSET_KEY + 16].copy_from_slice(&klicensee);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_a_built_licence() {
        let key = [0x11; 16];
        let raw = build("EP0177-PCSB01007_00-TEST", key);
        let licence = Licence::parse(&raw).expect("parse");
        assert_eq!(licence.klicensee, key);
        assert_eq!(licence.title_id, "PCSB01007");
        assert!(licence.content_id.starts_with("EP0177-PCSB01007"));
    }

    #[test]
    fn rejects_a_wrong_size() {
        assert!(matches!(Licence::parse(&[0u8; 100]), Err(Error::Rif(_))));
    }

    #[test]
    fn rejects_an_all_zero_key() {
        let mut raw = build("EP0177-PCSB01007_00-TEST", [0u8; 16]);
        raw[OFFSET_KEY] = 0;
        assert!(matches!(Licence::parse(&raw), Err(Error::Rif(_))));
    }
}
