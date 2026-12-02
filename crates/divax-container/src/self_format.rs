//! SELF header probing.
//!
//! A Vita executable on disk is a SELF: a plaintext header region, an unencrypted copy of the ELF
//! header and program headers, an encrypted metadata block holding per-segment keys, and then the
//! segment payloads (each encrypted, optionally deflated).
//!
//! M1 only needs the probe — is this really a SELF, is it NPDRM-wrapped (so it needs the title's
//! key), and how big is the ELF inside — because that is what `verify` reports about `eboot.bin`.
//! Unwrapping a SELF to an ELF is M2's job, next to the loader that consumes it.
//!
//! Layouts (`SceHeader`, `SceSelfHeader`, `SceAppInfo`, `Elf32_Ehdr`) follow the field-by-field
//! agreement between vitasdk's `self.h`, Vita3K's `sce_types.h` and TeamMolecule's sceutils.

use crate::Result;

/// Bytes every SELF starts with.
pub const SELF_MAGIC: &[u8; 4] = b"SCE\0";
/// Header region size; a SELF's own header is padded to this.
pub const HEADER_REGION: usize = 0x1000;
/// Size of `SceHeader`.
const SCE_HEADER_SIZE: usize = 32;

/// SELF type from `SceAppInfo`, which decides whether the title's key is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfKind {
    /// Signed, segments unencrypted.
    Plain,
    /// NPDRM-wrapped: decrypting it needs the title's klicensee.
    NpDrm,
    /// Some other SELF type (secure, boot); treated as plain until the loader looks closer.
    Other(u32),
}

/// What the header says about a SELF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfHeader {
    pub kind: SelfKind,
    /// `header_length` from `SceHeader`, in bytes.
    pub header_len: u64,
    /// Size of the ELF this SELF wraps.
    pub elf_size: u64,
    /// SCE header version; retail Vita SELF uses 3.
    pub version: u32,
    /// Key revision, which selects the metadata key.
    pub key_revision: u8,
    /// System version the SELF was signed for.
    pub sys_version: u32,
    /// Number of program headers in the wrapped ELF (0 if its header cannot be read).
    pub segments: u32,
}

/// Probe a buffer that should start with a SELF.
///
/// `Ok(None)` means "not a SELF at all" — a plain ELF, or something else — which is not an error.
pub fn probe(raw: &[u8]) -> Result<Option<SelfHeader>> {
    if raw.len() < HEADER_REGION || &raw[..4] != SELF_MAGIC {
        return Ok(None);
    }

    let u32_at = |offset: usize| {
        u32::from_le_bytes([
            raw[offset],
            raw[offset + 1],
            raw[offset + 2],
            raw[offset + 3],
        ])
    };
    let u64_at = |offset: usize| {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&raw[offset..offset + 8]);
        u64::from_le_bytes(bytes)
    };

    // SceHeader: magic, version, platform(u8), keyrev(u8), scetype(u16), metadata_offset(u32),
    // header_length(u64), elf_filesize(u64).
    let version = u32_at(4);
    let key_revision = raw[9];
    let sce_type = u16::from_le_bytes([raw[10], raw[11]]);
    if sce_type != 1 {
        return Err(crate::Error::Pkg(format!(
            "SCE türü {sce_type}, SELF (1) bekleniyordu"
        )));
    }
    let header_len = u64_at(16);
    let elf_size = u64_at(24);

    // SceSelfHeader follows at 32: file_len, _, self_off, appinfo_off, elf_off, phdr_off, ...
    let appinfo_offset = u64_at(SCE_HEADER_SIZE + 8 * 3) as usize;
    let elf_offset = u64_at(SCE_HEADER_SIZE + 8 * 4) as usize;

    // SceAppInfo: auth_id(u64), vendor_id(u32), self_type(u32), sys_version(u64), _.
    let (self_type, sys_version) = if appinfo_offset + 24 <= raw.len() {
        (u32_at(appinfo_offset + 12), u32_at(appinfo_offset + 16))
    } else {
        (0, 0)
    };

    let kind = match self_type {
        0x0008 => SelfKind::NpDrm,
        0x0007 | 0x0009 | 0x000D => SelfKind::Plain,
        other => SelfKind::Other(other),
    };

    // e_phnum sits at offset 44 of Elf32_Ehdr; the ELF header itself is stored in the clear.
    let segments = if elf_offset + 52 <= raw.len() && &raw[elf_offset..elf_offset + 4] == b"\x7fELF"
    {
        u16::from_le_bytes([raw[elf_offset + 44], raw[elf_offset + 45]]) as u32
    } else {
        0
    };

    Ok(Some(SelfHeader {
        kind,
        header_len,
        elf_size,
        version,
        key_revision,
        sys_version,
        segments,
    }))
}

/// True when the buffer starts with an ELF magic.
pub fn is_elf(raw: &[u8]) -> bool {
    raw.len() >= 4 && &raw[..4] == b"\x7fELF"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_self() -> Vec<u8> {
        let mut raw = vec![0u8; HEADER_REGION];
        raw[..4].copy_from_slice(SELF_MAGIC);
        raw[4..8].copy_from_slice(&3u32.to_le_bytes());
        raw[9] = 2; // key revision
        raw[10..12].copy_from_slice(&1u16.to_le_bytes()); // sce_type = SELF
        raw[16..24].copy_from_slice(&0x1000u64.to_le_bytes()); // header_length
        raw[24..32].copy_from_slice(&0x8000u64.to_le_bytes()); // elf_filesize
        raw[SCE_HEADER_SIZE + 8 * 3..SCE_HEADER_SIZE + 8 * 4]
            .copy_from_slice(&0x100u64.to_le_bytes()); // appinfo
        raw[SCE_HEADER_SIZE + 8 * 4..SCE_HEADER_SIZE + 8 * 5]
            .copy_from_slice(&0x200u64.to_le_bytes()); // elf header

        let elf_at = 0x200;
        raw[elf_at..elf_at + 4].copy_from_slice(b"\x7fELF");
        raw[elf_at + 44..elf_at + 46].copy_from_slice(&3u16.to_le_bytes());

        raw[0x100 + 12..0x100 + 16].copy_from_slice(&8u32.to_le_bytes()); // NPDRM APP
        raw[0x100 + 16..0x100 + 20].copy_from_slice(&0x0350_0000u32.to_le_bytes());
        raw
    }

    #[test]
    fn ignores_non_self_buffers() {
        assert_eq!(probe(&[0u8; HEADER_REGION]).expect("ok"), None);
        assert_eq!(probe(b"short").expect("ok"), None);
        assert_eq!(probe(b"\x7fELF and more").expect("ok"), None);
    }

    #[test]
    fn reads_a_minimal_npdrm_header() {
        let header = probe(&minimal_self()).expect("ok").expect("a self");
        assert_eq!(header.version, 3);
        assert_eq!(header.key_revision, 2);
        assert_eq!(header.kind, SelfKind::NpDrm);
        assert_eq!(header.header_len, 0x1000);
        assert_eq!(header.elf_size, 0x8000);
        assert_eq!(header.sys_version, 0x0350_0000);
        assert_eq!(header.segments, 3);
    }

    #[test]
    fn rejects_a_non_self_sce_container() {
        let mut raw = minimal_self();
        raw[10..12].copy_from_slice(&3u16.to_le_bytes()); // SPKG
        assert!(probe(&raw).is_err());
    }
}
