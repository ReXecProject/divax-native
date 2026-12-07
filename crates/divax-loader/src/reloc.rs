//! SCE relocations (`PT_SCE_RELA`, program header type 0x6000_0000) for `ET_SCE_RELEXEC` modules.
//!
//! The entry formats are those of vita-toolchain's `sce-elf.h`; the semantics follow Vita3K's
//! `kernel/src/relocation.cpp` (GPL-2.0+), which is the reference this module is checked against.
//! Entries are a compact stream: formats 0–2 set up a patch segment, symbol segment, type and
//! addend, and the later formats reuse that state and only add offsets.

use crate::{Elf32, Error, Result};

/// Relocation codes (the ARM ELF `R_ARM_*` numbers the SCE format reuses).
mod code {
    pub const NONE: u32 = 0;
    pub const ABS32: u32 = 2;
    pub const REL32: u32 = 3;
    pub const ABS8: u32 = 8;
    pub const THM_CALL: u32 = 10;
    pub const CALL: u32 = 28;
    pub const JUMP24: u32 = 29;
    pub const TARGET1: u32 = 38;
    pub const V4BX: u32 = 40;
    pub const TARGET2: u32 = 41;
    pub const PREL31: u32 = 42;
    pub const MOVW_ABS_NC: u32 = 43;
    pub const MOVT_ABS: u32 = 44;
    pub const THM_MOVW_ABS_NC: u32 = 47;
    pub const THM_MOVT_ABS: u32 = 48;
    pub const RBASE: u32 = 255;
}

/// Where a segment of the module was placed.
#[derive(Debug, Clone, Copy)]
pub struct Placement {
    /// Program header index; relocation entries name segments by it.
    pub index: u8,
    /// Where the segment is loaded.
    pub load: u32,
    /// Its linked address (`p_vaddr`).
    pub vaddr: u32,
    /// `p_memsz`.
    pub size: u32,
}

/// Memory the relocations are applied to, addressed by guest address.
pub trait Patchable {
    fn read_u32(&self, address: u32) -> Option<u32>;
    fn write_u32(&mut self, address: u32, value: u32) -> Option<()>;
    fn write_u8(&mut self, address: u32, value: u8) -> Option<()>;
    /// Told every absolute address a relocation produces, before it is written: the complete list
    /// of addresses the module takes, code pointers included.
    fn target(&mut self, _value: u32) {}
}

/// What applying a relocation stream did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Applied {
    /// Individual patches written.
    pub patches: usize,
    /// Patches whose word was different afterwards.
    pub changed: usize,
    /// Patches with a code this module does not implement (left alone, as Vita3K does).
    pub unhandled: usize,
}

/// The relocation streams of an ELF: the file bytes of every `PT_SCE_RELA` header.
pub fn streams(elf: &Elf32) -> Vec<&[u8]> {
    elf.segments
        .iter()
        .filter(|header| header.kind == 0x6000_0000)
        .filter_map(|header| {
            elf.bytes()
                .get(header.offset..header.offset + header.filesz)
        })
        .collect()
}

/// Every loadable segment placed at its linked address.
pub fn preferred_placements(elf: &Elf32) -> Vec<Placement> {
    elf.segments
        .iter()
        .enumerate()
        .filter(|(_, s)| s.is_load())
        .map(|(index, s)| Placement {
            index: index as u8,
            load: s.vaddr,
            vaddr: s.vaddr,
            size: s.memsz as u32,
        })
        .collect()
}

/// The module's loadable segments as one patchable image at their linked addresses (zero-filled
/// past `filesz`).
pub struct Image {
    pub segments: Vec<(u32, Vec<u8>)>,
}

impl Image {
    pub fn from_elf(elf: &Elf32) -> Self {
        Self::from_elf_shifted(elf, 0)
    }

    /// The same image with every segment placed `shift` bytes above its linked address.
    pub fn from_elf_shifted(elf: &Elf32, shift: u32) -> Self {
        let segments = elf
            .loads()
            .map(|s| {
                let mut bytes = vec![0u8; s.memsz];
                bytes[..s.filesz].copy_from_slice(&elf.bytes()[s.offset..s.offset + s.filesz]);
                (s.vaddr.wrapping_add(shift), bytes)
            })
            .collect();
        Self { segments }
    }

    fn slot(&self, address: u32, len: u32) -> Option<(usize, usize)> {
        self.segments
            .iter()
            .enumerate()
            .find_map(|(i, (base, bytes))| {
                let off = address.checked_sub(*base)? as usize;
                (off + len as usize <= bytes.len()).then_some((i, off))
            })
    }
}

impl Patchable for Image {
    fn read_u32(&self, address: u32) -> Option<u32> {
        let (i, o) = self.slot(address, 4)?;
        let b = &self.segments[i].1[o..o + 4];
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn write_u32(&mut self, address: u32, value: u32) -> Option<()> {
        let (i, o) = self.slot(address, 4)?;
        self.segments[i].1[o..o + 4].copy_from_slice(&value.to_le_bytes());
        Some(())
    }
    fn write_u8(&mut self, address: u32, value: u8) -> Option<()> {
        let (i, o) = self.slot(address, 1)?;
        self.segments[i].1[o] = value;
        Some(())
    }
}

/// Bind an imported variable: `references` is the relocation data after the variable's size
/// header. Its entries use the variable-import spellings of formats 1 and 2 (Vita3K's
/// `EntryFormat1Alt` / `EntryFormat2Alt`): a patch segment, a code, an addend and an offset, with
/// the symbol always the variable's address `symbol`.
pub fn apply_variable(
    references: &[u8],
    placements: &[Placement],
    symbol: u32,
    memory: &mut dyn Patchable,
) -> Result<Applied> {
    let word = |at: usize| -> Result<u32> {
        references
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .ok_or_else(|| Error::Format("variable relocation truncated".into()))
    };
    let mut applied = Applied::default();
    let mut at = 0usize;
    while at < references.len() {
        let w0 = word(at)?;
        let (format, patchseg, code) = (w0 & 0xF, (w0 >> 4) & 0xF, (w0 >> 8) & 0xFF);
        let (offset, addend, len) = match format {
            1 => (word(at + 4)?, w0 >> 16, 8),
            2 => (word(at + 4)?, word(at + 8)?, 12),
            other => {
                return Err(Error::Format(format!("variable relocation format {other}")));
            }
        };
        if let Some(segment) = placements.iter().find(|p| u32::from(p.index) == patchseg) {
            let p = segment.load.wrapping_add(offset);
            patch(memory, code, symbol, addend, p, &mut applied)?;
        }
        at += len;
    }
    Ok(applied)
}

/// The words [`apply_variable`] would patch for one variable import, at their linked addresses.
pub fn variable_patches(references: &[u8], placements: &[Placement]) -> Vec<u32> {
    let word = |at: usize| {
        let b = references.get(at..at + 4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let mut patches = Vec::new();
    let mut at = 0usize;
    while let Some(w0) = word(at) {
        let len = match w0 & 0xF {
            1 => 8,
            2 => 12,
            _ => break,
        };
        let segment = placements
            .iter()
            .find(|p| u32::from(p.index) == (w0 >> 4) & 0xF);
        if let (Some(p), Some(offset)) = (segment, word(at + 4)) {
            patches.push(p.load.wrapping_add(offset));
        }
        at += len;
    }
    patches
}

/// Apply one relocation stream.
pub fn apply(
    stream: &[u8],
    placements: &[Placement],
    memory: &mut dyn Patchable,
) -> Result<Applied> {
    let segment = |index: u32| {
        placements
            .iter()
            .find(|p| u32::from(p.index) == index)
            .ok_or_else(|| Error::Format(format!("relocation names segment {index}")))
    };
    let symbol = |index: u32| -> Result<u32> {
        if index == 0xF {
            Ok(0)
        } else {
            Ok(segment(index)?.load)
        }
    };
    let word = |at: usize| -> Result<u32> {
        stream
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .ok_or_else(|| Error::Format("relocation entry truncated".into()))
    };

    let mut applied = Applied::default();
    // State carried between entries (initialised by formats 0, 1 and 2).
    let (mut g_addr, mut g_offset, mut g_patchseg) = (0u32, 0u32, 0u32);
    let (mut g_saddr, mut g_addend, mut g_type, mut g_type2) = (0u32, 0u32, 0u32, 0u32);

    let mut at = 0usize;
    while at < stream.len() {
        let w0 = word(at)?;
        let format = w0 & 0xF;
        let bits = |lo: u32, len: u32| (w0 >> lo) & ((1u32 << len) - 1);
        match format {
            0 => {
                let (symseg, code, patchseg, code2, dist2) = (
                    bits(4, 4),
                    bits(8, 8),
                    bits(16, 4),
                    bits(20, 8),
                    bits(28, 4),
                );
                let addend = word(at + 4)?;
                let offset = word(at + 8)?;
                let s = symbol(symseg)?;
                let base = segment(patchseg)?.load;
                let p = base.wrapping_add(offset);
                patch(memory, code, s, addend, p, &mut applied)?;
                if code2 != 0 {
                    let p2 = p.wrapping_add(dist2 * 2);
                    patch(memory, code2, s, addend, p2, &mut applied)?;
                }
                (g_addr, g_offset, g_patchseg) = (base, offset, patchseg);
                (g_saddr, g_addend, g_type, g_type2) = (s, addend, code, code2);
                at += 12;
            }
            1 => {
                let (symseg, code, patchseg) = (bits(4, 4), bits(8, 8), bits(16, 4));
                let w1 = word(at + 4)?;
                let offset = bits(20, 12) | ((w1 & 0x3FF) << 12);
                let addend = w1 >> 10;
                let s = symbol(symseg)?;
                let base = segment(patchseg)?.load;
                patch(
                    memory,
                    code,
                    s,
                    addend,
                    base.wrapping_add(offset),
                    &mut applied,
                )?;
                (g_addr, g_offset, g_patchseg) = (base, offset, patchseg);
                (g_saddr, g_addend, g_type, g_type2) = (s, addend, code, 0);
                at += 8;
            }
            2 => {
                let (symseg, code, offset) = (bits(4, 4), bits(8, 8), bits(16, 16));
                let addend = word(at + 4)?;
                g_offset = g_offset.wrapping_add(offset);
                g_saddr = symbol(symseg)?;
                (g_addend, g_type, g_type2) = (addend, code, 0);
                let p = g_addr.wrapping_add(g_offset);
                patch(memory, g_type, g_saddr, g_addend, p, &mut applied)?;
                at += 8;
            }
            3 => {
                let (symseg, mode, offset, dist2) =
                    (bits(4, 4), bits(8, 1), bits(9, 18), bits(27, 5));
                let addend = word(at + 4)? & 0x3F_FFFF;
                (g_type, g_type2) = if mode == 1 {
                    (code::THM_MOVW_ABS_NC, code::THM_MOVT_ABS)
                } else {
                    (code::MOVW_ABS_NC, code::MOVT_ABS)
                };
                g_offset = g_offset.wrapping_add(offset);
                (g_saddr, g_addend) = (symbol(symseg)?, addend);
                let p = g_addr.wrapping_add(g_offset);
                patch(memory, g_type, g_saddr, g_addend, p, &mut applied)?;
                patch(
                    memory,
                    g_type2,
                    g_saddr,
                    g_addend,
                    p.wrapping_add(dist2),
                    &mut applied,
                )?;
                at += 8;
            }
            4 => {
                let (offset, dist2) = (bits(4, 23), bits(27, 5));
                g_offset = g_offset.wrapping_add(offset);
                let p = g_addr.wrapping_add(g_offset);
                patch(memory, g_type, g_saddr, g_addend, p, &mut applied)?;
                patch(
                    memory,
                    g_type2,
                    g_saddr,
                    g_addend,
                    p.wrapping_add(dist2),
                    &mut applied,
                )?;
                at += 4;
            }
            5 => {
                let (dist1, dist2, dist3, dist4) =
                    (bits(4, 9), bits(13, 5), bits(18, 9), bits(27, 5));
                g_offset = g_offset.wrapping_add(dist1);
                let p = g_addr.wrapping_add(g_offset);
                patch(memory, g_type, g_saddr, g_addend, p, &mut applied)?;
                patch(
                    memory,
                    g_type2,
                    g_saddr,
                    g_addend,
                    p.wrapping_add(dist2),
                    &mut applied,
                )?;
                g_offset = g_offset.wrapping_add(dist3);
                let p2 = g_addr.wrapping_add(g_offset);
                patch(memory, g_type, g_saddr, g_addend, p2, &mut applied)?;
                patch(
                    memory,
                    g_type2,
                    g_saddr,
                    g_addend,
                    p2.wrapping_add(dist4),
                    &mut applied,
                )?;
                at += 4;
            }
            6..=9 => {
                // Absolute words whose current value is an address in some segment's linked range:
                // rebase them to where that segment was loaded.
                let offsets: Vec<u32> = if format == 6 {
                    vec![bits(4, 28)]
                } else {
                    let (width, mask) = match format {
                        7 => (7, 0x7F),
                        8 => (4, 0x0F),
                        _ => (2, 0x03),
                    };
                    let mut packed = bits(4, 28);
                    let mut list = Vec::new();
                    loop {
                        list.push((packed & mask) * 4);
                        packed >>= width;
                        if packed == 0 {
                            break;
                        }
                    }
                    list
                };
                let base = segment(g_patchseg)?.load;
                for offset in offsets {
                    g_offset = g_offset.wrapping_add(offset);
                    let p = g_addr.wrapping_add(g_offset);
                    let original =
                        memory
                            .read_u32(base.wrapping_add(g_offset))
                            .ok_or_else(|| {
                                Error::Format(format!("relocation at {p:#x} outside memory"))
                            })?;
                    let (load, vaddr) = placements
                        .iter()
                        .rev()
                        .find(|s| original >= s.vaddr && original < s.vaddr.wrapping_add(s.size))
                        .map(|s| (s.load, s.vaddr))
                        .unwrap_or((g_saddr, 0));
                    g_saddr = load;
                    (g_type, g_type2) = (code::ABS32, 0);
                    patch(
                        memory,
                        code::ABS32,
                        load,
                        original.wrapping_sub(vaddr),
                        p,
                        &mut applied,
                    )?;
                }
                at += 4;
            }
            _ => return Err(Error::Format(format!("unknown relocation format {format}"))),
        }
    }
    Ok(applied)
}

/// One patch: `relocate_entry` in Vita3K.
fn patch(
    memory: &mut dyn Patchable,
    code: u32,
    symbol: u32,
    addend: u32,
    at: u32,
    applied: &mut Applied,
) -> Result<()> {
    let outside = || Error::Format(format!("relocation at {at:#x} outside memory"));
    let old = memory.read_u32(at).ok_or_else(outside)?;
    let value = symbol.wrapping_add(addend);
    if matches!(
        code,
        code::ABS32 | code::TARGET1 | code::MOVT_ABS | code::THM_MOVT_ABS
    ) {
        memory.target(value);
    }
    let new = match code {
        code::NONE | code::V4BX | code::RBASE => return Ok(()),
        code::ABS32 | code::TARGET1 => value,
        code::ABS8 => {
            memory.write_u8(at, value as u8).ok_or_else(outside)?;
            applied.patches += 1;
            applied.changed += usize::from(old as u8 != value as u8);
            return Ok(());
        }
        code::REL32 | code::TARGET2 => value.wrapping_sub(at),
        code::PREL31 => value.wrapping_sub(at) & 0x7FFF_FFFF,
        code::THM_CALL => thumb_call(old, value.wrapping_sub(at)),
        code::CALL | code::JUMP24 => {
            (old & 0xFF00_0000) | ((value.wrapping_sub(at) >> 2) & 0x00FF_FFFF)
        }
        code::MOVW_ABS_NC => arm_mov(old, value as u16),
        code::MOVT_ABS => arm_mov(old, (value >> 16) as u16),
        code::THM_MOVW_ABS_NC => thumb_mov(old, value as u16),
        code::THM_MOVT_ABS => thumb_mov(old, (value >> 16) as u16),
        _ => {
            applied.unhandled += 1;
            return Ok(());
        }
    };
    memory.write_u32(at, new).ok_or_else(outside)?;
    applied.patches += 1;
    applied.changed += usize::from(old != new);
    Ok(())
}

/// ARM MOVW/MOVT: imm4 in bits 19..16, imm12 in bits 11..0.
fn arm_mov(old: u32, imm: u16) -> u32 {
    let imm = u32::from(imm);
    (old & !0x000F_0FFF) | ((imm >> 12) << 16) | (imm & 0xFFF)
}

/// Thumb MOVW/MOVT as a little-endian word of two halfwords: the first (low 16 bits) holds imm4
/// in bits 3..0 and i in bit 10; the second (high 16 bits) holds imm3 in bits 14..12 and imm8 in
/// bits 7..0.
fn thumb_mov(old: u32, imm: u16) -> u32 {
    let imm = u32::from(imm);
    let upper = (old & 0xFFFF & !0x040F) | ((imm >> 12) & 0xF) | (((imm >> 11) & 1) << 10);
    let lower = ((old >> 16) & !0x70FF) | (((imm >> 8) & 0x7) << 12) | (imm & 0xFF);
    upper | (lower << 16)
}

/// Thumb BL as written by Vita3K's `write_thumb_call`: imm11, imm10, S, and J1/J2.
fn thumb_call(old: u32, offset: u32) -> u32 {
    let mut upper = old & 0xFFFF;
    let mut lower = old >> 16;
    let sign = (offset >> 24) & 1;
    lower = (lower & !0x07FF) | ((offset >> 1) & 0x07FF);
    upper = (upper & !0x03FF) | ((offset >> 12) & 0x03FF);
    upper = (upper & !0x0400) | (sign << 10);
    let j2 = (sign ^ ((!offset) >> 22)) & 1;
    let j1 = (sign ^ ((!offset) >> 23)) & 1;
    lower = (lower & !0x0800) | (j2 << 11);
    lower = (lower & !0x2000) | (j1 << 13);
    upper | (lower << 16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumb_mov_round_trips_the_immediate() {
        // movw r0, #0xd928 (f64d 1028) and movt r0, #0x8165 (f2c8 1065) from the game's text.
        let movw = 0xf64d | (0x1028 << 16);
        assert_eq!(thumb_mov(movw, 0xd928), movw);
        let movt = 0xf2c8 | (0x1065 << 16);
        assert_eq!(thumb_mov(movt, 0x8165), movt);
        assert_ne!(thumb_mov(movt, 0x8166), movt);
    }
}
