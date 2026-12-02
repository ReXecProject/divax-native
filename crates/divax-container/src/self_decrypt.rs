//! SELF → ELF.
//!
//! A SELF is: a plaintext header region, a *clear* copy of the ELF header and program headers, an
//! encrypted metadata block carrying one key/IV per segment, and the segment payloads — each
//! AES-128-CTR encrypted and optionally deflated. For an NPDRM executable (`eboot.bin`, a game's own
//! `.suprx`) the metadata block is wrapped twice: once under the title's klicensee, once under a
//! fixed key selected by the header's key revision.
//!
//! Decrypting one is therefore: unwrap the metadata, read each segment's key, decrypt and inflate
//! each segment into the position its program header gives, and — the part that makes this
//! checkable — compare the result against the SHA-256 the SELF carries about itself.
//!
//! Key selection: Sony's table is keyed by `(sys version, key revision)`. Real executables do not
//! always sit inside the window their header advertises, so when the windowed lookup finds nothing
//! we try the remaining candidates for that SELF type and accept the one whose metadata padding is
//! zero. A wrong key fails that check with probability 1 − 2⁻⁵⁰⁴.

use std::io::Read;
use std::path::Path;

use aes::cipher::{BlockDecrypt, KeyInit, KeyIvInit, StreamCipher};
use aes::{Aes128, Aes256};
use flate2::read::ZlibDecoder;
use sha2::{Digest, Sha256};

use crate::keys::{MetadataKey, npdrm_key, self_metadata_keys};
use crate::self_format::{HEADER_REGION, SELF_MAGIC, SelfKind};
use crate::{Error, Result};

const ELF_HEADER_SIZE: usize = 52;
const ELF_PROGRAM_HEADER_SIZE: usize = 32;
const SEGMENT_INFO_SIZE: usize = 32;
const METADATA_INFO_SIZE: usize = 64;
const METADATA_HEADER_SIZE: usize = 32;
const METADATA_SECTION_SIZE: usize = 48;

const SELF_HEADER_OFFSET: usize = 32;
const SELF_TYPE_APP: u32 = 0x0008;

const ENCRYPTION_NONE: u32 = 1;
const ENCRYPTION_AES128CTR: u32 = 3;
const COMPRESSION_NONE: u32 = 1;
const COMPRESSION_DEFLATE: u32 = 2;

/// A decrypted ELF plus what the SELF said about itself.
#[derive(Debug, Clone)]
pub struct DecryptedElf {
    pub bytes: Vec<u8>,
    /// Whether the SELF's own SHA-256 digest was present and matched.
    pub digest_verified: bool,
    pub segments: usize,
    pub compressed_segments: usize,
}

/// Decrypt a SELF into its ELF. `klicensee` is required only for NPDRM executables.
pub fn decrypt(raw: &[u8], klicensee: Option<&[u8; 16]>) -> Result<DecryptedElf> {
    if raw.len() < HEADER_REGION || &raw[..4] != SELF_MAGIC {
        return Err(Error::Pkg("SELF imzası yok".into()));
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

    let version = u32_at(4);
    if version != 3 {
        return Err(Error::Pkg(format!(
            "SELF başlık sürümü {version} (3 bekleniyordu)"
        )));
    }
    let key_revision = raw[9];
    let sce_type = u16::from_le_bytes([raw[10], raw[11]]);
    if sce_type != 1 {
        return Err(Error::Pkg(format!(
            "SCE türü {sce_type}, SELF bekleniyordu"
        )));
    }
    let metadata_offset = u32_at(12) as usize;
    let header_length = u64_at(16) as usize;
    let elf_size = u64_at(24) as usize;
    if header_length > raw.len() || metadata_offset + 48 > header_length {
        return Err(Error::Pkg("SELF başlık uzunluğu dosyayla uyuşmuyor".into()));
    }

    let appinfo_offset = u64_at(SELF_HEADER_OFFSET + 8 * 3) as usize;
    let elf_offset = u64_at(SELF_HEADER_OFFSET + 8 * 4) as usize;
    let phdr_offset = u64_at(SELF_HEADER_OFFSET + 8 * 5) as usize;
    let segment_info_offset = u64_at(SELF_HEADER_OFFSET + 8 * 7) as usize;
    let control_info_offset = u64_at(SELF_HEADER_OFFSET + 8 * 9) as usize;
    let control_info_length = u64_at(SELF_HEADER_OFFSET + 8 * 10) as usize;

    if appinfo_offset + 32 > raw.len() || elf_offset + ELF_HEADER_SIZE > raw.len() {
        return Err(Error::Pkg("SELF başlığı dosyanın dışına çıkıyor".into()));
    }
    let self_type = u32_at(appinfo_offset + 12);
    let sys_version = u64_at(appinfo_offset + 16);

    let expected_digest = read_digest(raw, control_info_offset, control_info_length)?;

    if &raw[elf_offset..elf_offset + 4] != b"\x7fELF" {
        return Err(Error::Pkg(
            "gömülü ELF başlığı bulunamadı — SELF düzeni beklenenden farklı".into(),
        ));
    }
    let program_headers = u16::from_le_bytes([raw[elf_offset + 44], raw[elf_offset + 45]]) as usize;
    let ph_entry_size = u16::from_le_bytes([raw[elf_offset + 42], raw[elf_offset + 43]]) as usize;
    if ph_entry_size != ELF_PROGRAM_HEADER_SIZE {
        return Err(Error::Pkg(format!(
            "ELF program başlığı boyutu {ph_entry_size} (32 bekleniyordu)"
        )));
    }

    let phdrs: Vec<[u32; 8]> = (0..program_headers)
        .map(|index| {
            let at = phdr_offset + index * ELF_PROGRAM_HEADER_SIZE;
            if at + ELF_PROGRAM_HEADER_SIZE > raw.len() {
                return Err(Error::Pkg("program başlığı dosyanın dışında".into()));
            }
            let mut fields = [0u32; 8];
            for (slot, field) in fields.iter_mut().enumerate() {
                *field = u32_at(at + slot * 4);
            }
            Ok(fields)
        })
        .collect::<Result<_>>()?;

    if segment_info_offset + program_headers * SEGMENT_INFO_SIZE > raw.len() {
        return Err(Error::Pkg("segment bilgileri dosyanın dışında".into()));
    }

    // Segment info: offset(u64), size(u64), compressed, _, plaintext, _.
    let seg_offset =
        |index: usize| u64_at(segment_info_offset + index * SEGMENT_INFO_SIZE) as usize;
    let seg_size =
        |index: usize| u64_at(segment_info_offset + index * SEGMENT_INFO_SIZE + 8) as usize;
    // SceSegmentInfo is offset(u64), size(u64), compressed(u32), _, plaintext(u32), _: the two
    // flags are words 4 and 6, i.e. bytes 16 and 24.
    let seg_compression =
        |index: usize| u32_at(segment_info_offset + index * SEGMENT_INFO_SIZE + 16);
    let seg_plaintext = |index: usize| u32_at(segment_info_offset + index * SEGMENT_INFO_SIZE + 24);

    const SECURE_BOOL_YES: u32 = 2;
    let any_encrypted = (0..program_headers).any(|index| seg_plaintext(index) != SECURE_BOOL_YES);

    let segments = if any_encrypted {
        read_segments(
            raw,
            metadata_offset,
            header_length,
            key_revision,
            sys_version,
            self_type,
            klicensee,
        )?
    } else {
        Vec::new()
    };
    if !segments.is_empty() && segments.len() != program_headers {
        return Err(Error::Pkg(format!(
            "metadata {} şifreli bölüm diyor, ELF'te {program_headers} program başlığı var",
            segments.len()
        )));
    }

    let mut out = vec![0u8; elf_size];
    out[..ELF_HEADER_SIZE].copy_from_slice(&raw[elf_offset..elf_offset + ELF_HEADER_SIZE]);
    let phdr_end = phdr_offset + program_headers * ELF_PROGRAM_HEADER_SIZE;
    if phdr_end > raw.len() {
        return Err(Error::Pkg("program başlıkları dosyanın dışında".into()));
    }
    let phdr_target = u32_at(elf_offset + 28) as usize;
    if phdr_target + program_headers * ELF_PROGRAM_HEADER_SIZE > out.len() {
        return Err(Error::Pkg(
            "program başlıkları çıktı ELF'ine sığmıyor".into(),
        ));
    }
    out[phdr_target..phdr_target + program_headers * ELF_PROGRAM_HEADER_SIZE]
        .copy_from_slice(&raw[phdr_offset..phdr_end]);

    let mut compressed_segments = 0usize;
    for index in 0..program_headers {
        let slot = if segments.is_empty() {
            index
        } else {
            segments[index].program_index as usize
        };
        if slot >= program_headers {
            return Err(Error::Pkg("segment indeksi aralık dışında".into()));
        }
        let p_offset = phdrs[slot][1] as usize;
        let p_filesz = phdrs[slot][4] as usize;
        if p_filesz == 0 {
            continue;
        }

        let offset = seg_offset(slot);
        let size = seg_size(slot);
        if offset + size > raw.len() {
            return Err(Error::Pkg("segment verisi dosyanın dışında".into()));
        }
        let mut data = raw[offset..offset + size].to_vec();

        if seg_plaintext(slot) != SECURE_BOOL_YES && !segments.is_empty() {
            let segment = &segments[index];
            let mut cipher =
                ctr::Ctr128BE::<Aes128>::new((&segment.key).into(), (&segment.iv).into());
            cipher.apply_keystream(&mut data);
        }

        let compression = seg_compression(slot);
        if compression == COMPRESSION_DEFLATE {
            compressed_segments += 1;
            data = inflate(&data)?;
        } else if compression != COMPRESSION_NONE {
            return Err(Error::Pkg(format!(
                "segment {slot}: bilinmeyen sıkıştırma {compression}"
            )));
        }

        if data.len() != p_filesz {
            return Err(Error::Pkg(format!(
                "segment {slot}: çözülen boyut {} , ELF p_filesz {p_filesz}",
                data.len()
            )));
        }
        if p_offset + p_filesz > out.len() {
            return Err(Error::Pkg("segment çıktı ELF'inin dışına taşıyor".into()));
        }
        out[p_offset..p_offset + p_filesz].copy_from_slice(&data);
    }

    let digest_verified = match expected_digest {
        Some(expected) => {
            let got: [u8; 32] = Sha256::digest(&out).into();
            if got != expected {
                return Err(Error::Pkg(
                    "çözülen ELF, SELF'in kendi SHA-256 özetiyle uyuşmuyor".into(),
                ));
            }
            true
        }
        None => false,
    };

    Ok(DecryptedElf {
        bytes: out,
        digest_verified,
        segments: program_headers,
        compressed_segments,
    })
}

/// Read a SELF and write its ELF.
pub fn decrypt_file(
    source: &Path,
    target: &Path,
    klicensee: Option<&[u8; 16]>,
) -> Result<DecryptedElf> {
    let raw = std::fs::read(source).map_err(|error| Error::io(source, error))?;
    let elf = decrypt(&raw, klicensee)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|error| Error::io(parent, error))?;
    }
    std::fs::write(target, &elf.bytes).map_err(|error| Error::io(target, error))?;
    Ok(elf)
}

struct Segment {
    program_index: u32,
    key: [u8; 16],
    iv: [u8; 16],
}

#[allow(clippy::too_many_arguments)]
fn read_segments(
    raw: &[u8],
    metadata_offset: usize,
    header_length: usize,
    key_revision: u8,
    sys_version: u64,
    self_type: u32,
    klicensee: Option<&[u8; 16]>,
) -> Result<Vec<Segment>> {
    let body = &raw[metadata_offset + 48..header_length];
    if body.len() < METADATA_INFO_SIZE {
        return Err(Error::Pkg("metadata bloğu çok kısa".into()));
    }

    let npdrm = self_type == SELF_TYPE_APP;
    let info = decrypt_metadata_info(body, key_revision, sys_version, self_type, klicensee, npdrm)?;

    let seg_key: [u8; 16] = info[..16].try_into().expect("16 bayt");
    let seg_iv: [u8; 16] = info[32..48].try_into().expect("16 bayt");
    let padding_zero = info[16..32].iter().all(|b| *b == 0) && info[48..64].iter().all(|b| *b == 0);
    if !padding_zero {
        return Err(Error::Pkg(
            "metadata dolgusu sıfır değil — SELF anahtarı uyuşmuyor".into(),
        ));
    }

    let rest = body[METADATA_INFO_SIZE..].to_vec();
    let rest = cbc_decrypt_128(&seg_key, &seg_iv, &rest);
    if rest.len() < METADATA_HEADER_SIZE {
        return Err(Error::Pkg("metadata başlığı eksik".into()));
    }
    let section_count = u32::from_le_bytes([rest[12], rest[13], rest[14], rest[15]]) as usize;
    let key_count = u32::from_le_bytes([rest[16], rest[17], rest[18], rest[19]]) as usize;

    let section_start = METADATA_HEADER_SIZE;
    let vault_start = section_start + section_count * METADATA_SECTION_SIZE;
    if vault_start + key_count * 16 > rest.len() {
        return Err(Error::Pkg("metadata bölümleri dosyanın dışında".into()));
    }

    let mut segments = Vec::new();
    for index in 0..section_count {
        let at = section_start + index * METADATA_SECTION_SIZE;
        let read_u32 = |offset: usize| {
            u32::from_le_bytes([
                rest[at + offset],
                rest[at + offset + 1],
                rest[at + offset + 2],
                rest[at + offset + 3],
            ])
        };
        let program_index = read_u32(20);
        let encryption = read_u32(32);
        if encryption != ENCRYPTION_AES128CTR && encryption != ENCRYPTION_NONE {
            continue;
        }
        let key_index = read_u32(36) as usize;
        let iv_index = read_u32(40) as usize;
        if key_index >= key_count || iv_index >= key_count {
            return Err(Error::Pkg("metadata anahtar indeksi aralık dışında".into()));
        }
        let mut key = [0u8; 16];
        key.copy_from_slice(&rest[vault_start + 16 * key_index..vault_start + 16 * key_index + 16]);
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&rest[vault_start + 16 * iv_index..vault_start + 16 * iv_index + 16]);
        segments.push(Segment {
            program_index,
            key,
            iv,
        });
    }
    Ok(segments)
}

/// Unwrap the metadata-info block, trying the advertised key first and then the rest of the table.
fn decrypt_metadata_info(
    body: &[u8],
    key_revision: u8,
    sys_version: u64,
    self_type: u32,
    klicensee: Option<&[u8; 16]>,
    npdrm: bool,
) -> Result<[u8; 64]> {
    let keys = self_metadata_keys(self_type);
    let mut candidates: Vec<&MetadataKey> = Vec::new();
    if let Some(key) = keys
        .iter()
        .find(|key| key.key_revision == key_revision && key.covers(sys_version))
    {
        candidates.push(key);
    }
    for key in &keys {
        if !candidates.iter().any(|c| std::ptr::eq(*c, key)) {
            candidates.push(key);
        }
    }

    let mut encrypted = body[..METADATA_INFO_SIZE].to_vec();
    if npdrm {
        let licence = klicensee.ok_or_else(|| {
            Error::Pkg("bu SELF NPDRM ile sarılmış; 16 baytlık klicensee gerekli".into())
        })?;
        let npdrm_revision = u8::from(key_revision >= 2);
        let key = npdrm_key(npdrm_revision)
            .ok_or_else(|| Error::Pkg("NPDRM anahtarı tanımlı değil".into()))?;
        let title_key = cbc_decrypt_128(&key, &[0u8; 16], licence);
        if title_key.len() < 16 {
            return Err(Error::Pkg("başlık anahtarı türetilemedi".into()));
        }
        let title_key: [u8; 16] = title_key[..16].try_into().expect("16 bayt");
        encrypted = cbc_decrypt_128(&title_key, &[0u8; 16], &encrypted);
    }

    let mut last_problem = String::from("metadata anahtarı bulunamadı");
    for candidate in candidates {
        let plain = cbc_decrypt_256(&candidate.key(), &candidate.iv(), &encrypted);
        if plain.len() < METADATA_INFO_SIZE {
            continue;
        }
        let padding_zero =
            plain[16..32].iter().all(|b| *b == 0) && plain[48..64].iter().all(|b| *b == 0);
        if padding_zero {
            let mut out = [0u8; 64];
            out.copy_from_slice(&plain[..64]);
            return Ok(out);
        }
        last_problem = format!(
            "metadata anahtarı (rev {}, sysver {sys_version:#x}) dolguyu doğrulamadı",
            candidate.key_revision
        );
    }
    Err(Error::Pkg(last_problem))
}

fn cbc_decrypt_128(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let cipher = Aes128::new_from_slice(key).expect("AES-128 anahtarı 16 bayt");
    cbc_decrypt_with(|block| cipher.decrypt_block(block.into()), iv, data)
}

fn cbc_decrypt_256(key: &[u8; 32], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let cipher = Aes256::new_from_slice(key).expect("AES-256 anahtarı 32 bayt");
    cbc_decrypt_with(|block| cipher.decrypt_block(block.into()), iv, data)
}

fn cbc_decrypt_with(
    mut decrypt_block: impl FnMut(&mut [u8; 16]),
    iv: &[u8; 16],
    data: &[u8],
) -> Vec<u8> {
    let trimmed = data.len() & !15;
    if trimmed == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(trimmed);
    let mut chain = *iv;
    for chunk in data[..trimmed].chunks(16) {
        let mut block = [0u8; 16];
        block.copy_from_slice(chunk);
        let mut plain = block;
        decrypt_block(&mut plain);
        for index in 0..16 {
            plain[index] ^= chain[index];
        }
        out.extend_from_slice(&plain);
        chain = block;
    }
    out
}

fn inflate(data: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = ZlibDecoder::new(data);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|error| Error::Pkg(format!("segment sıkıştırması açılamadı: {error}")))?;
    Ok(out)
}

/// The SHA-256 a SELF carries about the ELF it wraps, from its DIGEST_SHA256 control record.
fn read_digest(raw: &[u8], offset: usize, length: usize) -> Result<Option<[u8; 32]>> {
    let end = offset
        .checked_add(length)
        .ok_or_else(|| Error::Pkg("kontrol bilgisi konumu taştı".into()))?;
    if length == 0 || end > raw.len() {
        return Ok(None);
    }
    let mut at = offset;
    while at + 16 <= end {
        let record_type = u32::from_le_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]);
        let size =
            u32::from_le_bytes([raw[at + 4], raw[at + 5], raw[at + 6], raw[at + 7]]) as usize;
        let more = u64::from_le_bytes([
            raw[at + 8],
            raw[at + 9],
            raw[at + 10],
            raw[at + 11],
            raw[at + 12],
            raw[at + 13],
            raw[at + 14],
            raw[at + 15],
        ]);
        if size < 16 || at + size > end {
            break;
        }
        // type 4 is DIGEST_SHA256: a 20-byte hash of the header then a 32-byte hash of the file.
        if record_type == 4 && size >= 16 + 52 {
            let mut digest = [0u8; 32];
            digest.copy_from_slice(&raw[at + 16 + 20..at + 16 + 52]);
            return Ok(Some(digest));
        }
        if more == 0 {
            break;
        }
        at += size;
    }
    Ok(None)
}

/// Whether a buffer looks like a SELF we can decrypt (used by the CLI).
pub fn is_npdrm(raw: &[u8]) -> Option<SelfKind> {
    crate::self_format::probe(raw)
        .ok()
        .flatten()
        .map(|header| header.kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plaintext (non-NPDRM) SELF: clear ELF header and program headers, one uncompressed
    /// segment, and a DIGEST_SHA256 control record over the assembled ELF.
    fn build_plain_self(elf: &[u8], digest: [u8; 32]) -> Vec<u8> {
        let header_length = 0x1000usize;
        let mut out = vec![0u8; header_length + elf.len()];

        out[..4].copy_from_slice(SELF_MAGIC);
        out[4..8].copy_from_slice(&3u32.to_le_bytes());
        out[9] = 1;
        out[10..12].copy_from_slice(&1u16.to_le_bytes());
        out[12..16].copy_from_slice(&0x600u32.to_le_bytes());
        out[16..24].copy_from_slice(&(header_length as u64).to_le_bytes());
        out[24..32].copy_from_slice(&(elf.len() as u64).to_le_bytes());
        out[32..40].copy_from_slice(&((header_length + elf.len()) as u64).to_le_bytes());

        // Everything the header points at lives after the 0x78-byte SceHeader + SceSelfHeader.
        let appinfo = 0x120usize;
        let elf_header = 0x160usize;
        let phdr = 0x1A0usize;
        let seginfo = 0x200usize;
        let ctrl = 0x300usize;
        out[56..64].copy_from_slice(&(appinfo as u64).to_le_bytes());
        out[64..72].copy_from_slice(&(elf_header as u64).to_le_bytes());
        out[72..80].copy_from_slice(&(phdr as u64).to_le_bytes());
        out[88..96].copy_from_slice(&(seginfo as u64).to_le_bytes());
        out[104..112].copy_from_slice(&(ctrl as u64).to_le_bytes());
        out[112..120].copy_from_slice(&68u64.to_le_bytes());

        out[appinfo + 12..appinfo + 16].copy_from_slice(&0x0007u32.to_le_bytes()); // kernel SELF: plain
        out[appinfo + 16..appinfo + 24].copy_from_slice(&0x18000000000u64.to_le_bytes());

        // embedded ELF header + one program header
        let at = elf_header;
        out[at..at + 4].copy_from_slice(b"\x7fELF");
        out[at + 4] = 1; // 32-bit
        out[at + 5] = 1; // little-endian
        out[at + 16..at + 18].copy_from_slice(&2u16.to_le_bytes()); // e_type EXEC
        out[at + 18..at + 20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
        out[at + 28..at + 32].copy_from_slice(&0x34u32.to_le_bytes()); // e_phoff
        out[at + 40..at + 42].copy_from_slice(&52u16.to_le_bytes()); // e_ehsize
        out[at + 42..at + 44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
        out[at + 44..at + 46].copy_from_slice(&1u16.to_le_bytes()); // e_phnum

        // phdr[0]: PT_LOAD at vaddr 0x81000000, file offset 0, the whole ELF
        let elf_size = elf.len() as u32;
        out[phdr..phdr + 4].copy_from_slice(&1u32.to_le_bytes());
        out[phdr + 4..phdr + 8].copy_from_slice(&0u32.to_le_bytes());
        out[phdr + 8..phdr + 12].copy_from_slice(&0x8100_0000u32.to_le_bytes());
        out[phdr + 16..phdr + 20].copy_from_slice(&elf_size.to_le_bytes());
        out[phdr + 20..phdr + 24].copy_from_slice(&elf_size.to_le_bytes());

        // segment info[0]: data right after the header, plaintext (2), uncompressed (1)
        out[seginfo..seginfo + 8].copy_from_slice(&(header_length as u64).to_le_bytes());
        out[seginfo + 8..seginfo + 16].copy_from_slice(&(elf.len() as u64).to_le_bytes());
        out[seginfo + 16..seginfo + 20].copy_from_slice(&COMPRESSION_NONE.to_le_bytes());
        out[seginfo + 24..seginfo + 28].copy_from_slice(&2u32.to_le_bytes()); // plaintext

        // control info: DIGEST_SHA256 (type 4)
        out[ctrl..ctrl + 4].copy_from_slice(&4u32.to_le_bytes());
        out[ctrl + 4..ctrl + 8].copy_from_slice(&68u32.to_le_bytes());
        out[ctrl + 16..ctrl + 36].copy_from_slice(&[0u8; 20]);
        out[ctrl + 36..ctrl + 68].copy_from_slice(&digest);

        out[header_length..].copy_from_slice(elf);
        out
    }

    fn sample_elf() -> Vec<u8> {
        // A 128-byte "ELF" with the header fields the assembler reads.
        let mut elf = vec![0u8; 128];
        elf[..4].copy_from_slice(b"\x7fELF");
        elf[4] = 1;
        elf[5] = 1;
        elf[16..18].copy_from_slice(&2u16.to_le_bytes());
        elf[18..20].copy_from_slice(&40u16.to_le_bytes());
        elf[28..32].copy_from_slice(&0x34u32.to_le_bytes());
        elf[40..42].copy_from_slice(&52u16.to_le_bytes());
        elf[42..44].copy_from_slice(&32u16.to_le_bytes());
        elf[44..46].copy_from_slice(&1u16.to_le_bytes());
        // phdr[0]: one PT_LOAD covering the whole file, so the loader has a segment to map.
        elf[0x34..0x38].copy_from_slice(&1u32.to_le_bytes());
        elf[0x3C..0x40].copy_from_slice(&0x8100_0000u32.to_le_bytes());
        elf[0x40..0x44].copy_from_slice(&128u32.to_le_bytes());
        elf[0x44..0x48].copy_from_slice(&128u32.to_le_bytes());
        elf
    }

    #[test]
    fn decrypts_a_plain_self_and_verifies_its_digest() {
        let elf = sample_elf();
        let digest: [u8; 32] = Sha256::digest(&elf).into();
        let self_bytes = build_plain_self(&elf, digest);

        let out = decrypt(&self_bytes, None).expect("çözülmeli");
        assert!(out.digest_verified);
        assert_eq!(out.segments, 1);
        assert_eq!(out.compressed_segments, 0);
        assert_eq!(&out.bytes[..4], b"\x7fELF");
    }

    #[test]
    fn refuses_a_self_whose_digest_does_not_match() {
        let elf = sample_elf();
        let self_bytes = build_plain_self(&elf, [0xAB; 32]);
        assert!(matches!(decrypt(&self_bytes, None), Err(Error::Pkg(_))));
    }

    #[test]
    fn refuses_a_buffer_that_is_not_a_self() {
        assert!(decrypt(b"not a self at all", None).is_err());
        let mut raw = vec![0u8; HEADER_REGION];
        raw[..4].copy_from_slice(SELF_MAGIC);
        raw[4..8].copy_from_slice(&2u32.to_le_bytes()); // wrong version
        raw[10..12].copy_from_slice(&1u16.to_le_bytes());
        assert!(decrypt(&raw, None).is_err());
    }
}
