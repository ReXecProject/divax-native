//! A reader for the ELF32 ARM executables a decrypted SELF contains.
//!
//! Only what the recompiler needs is modelled: the entry, the program headers and a byte view of link
//! addresses. There is no section table, no symbol table and no dynamic loader — Sony's executables
//! carry none of those, and a SELF's program headers are the whole truth about what is mapped.

use std::path::Path;

use crate::{Error, Result};

/// `PT_LOAD`: a mapped segment.
pub const PT_LOAD: u32 = 1;
/// `EM_ARM`: the machine every Vita executable is built for.
pub const EM_ARM: u16 = 40;

const ELF_HEADER_SIZE: usize = 0x34;
const PROGRAM_HEADER_SIZE: usize = 0x20;

/// One program header. `offset`, `filesz` and `memsz` are in bytes; `vaddr` is the link address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub kind: u32,
    pub offset: usize,
    pub vaddr: u32,
    pub filesz: usize,
    pub memsz: usize,
    pub flags: u32,
}

impl Segment {
    /// First link address past the segment's zero-fill (`memsz`, not `filesz`).
    pub fn end(&self) -> u32 {
        self.vaddr.saturating_add(self.memsz as u32)
    }

    /// First link address past the file-backed part.
    pub fn file_end(&self) -> u32 {
        self.vaddr.saturating_add(self.filesz as u32)
    }

    pub fn is_load(&self) -> bool {
        self.kind == PT_LOAD
    }

    /// Whether `address` is inside the mapped range, zero-filled tail included.
    pub fn contains(&self, address: u32) -> bool {
        self.vaddr <= address && address < self.end()
    }

    fn file_backs(&self, address: u32, len: usize) -> bool {
        address >= self.vaddr && (address - self.vaddr) as usize + len <= self.filesz
    }
}

/// A parsed ELF32 ARM executable, with its bytes kept so link addresses can be read directly.
#[derive(Debug)]
pub struct Elf32 {
    bytes: Vec<u8>,
    /// The raw `e_entry`. Vita executables store the module-info *offset* here, not a link address:
    /// the high two bits select the program header and the rest is the offset into that segment.
    pub entry: u32,
    pub segments: Vec<Segment>,
}

impl Elf32 {
    /// Read and parse an executable from disk.
    pub fn open(path: &Path) -> Result<Self> {
        Self::parse(std::fs::read(path)?)
    }

    pub fn parse(bytes: Vec<u8>) -> Result<Self> {
        if bytes.len() < ELF_HEADER_SIZE {
            return Err(Error::Truncated("ELF header shorter than 0x34 bytes"));
        }
        if &bytes[..4] != b"\x7fELF" {
            return Err(Error::NotElf("magic is not 7f 45 4c 46"));
        }
        if bytes[4] != 1 {
            return Err(Error::NotElf("ELF class is not 32-bit"));
        }
        if bytes[5] != 1 {
            return Err(Error::NotElf("not little-endian"));
        }
        let machine = u16_at(&bytes, 18).ok_or(Error::Truncated("e_machine"))?;
        if machine != EM_ARM {
            return Err(Error::Format(format!(
                "machine {machine}, expected ARM (40)"
            )));
        }
        let entry = u32_at(&bytes, 24).ok_or(Error::Truncated("e_entry"))?;
        let phoff = u32_at(&bytes, 28).ok_or(Error::Truncated("e_phoff"))? as usize;
        let phentsize = u16_at(&bytes, 42).ok_or(Error::Truncated("e_phentsize"))? as usize;
        let phnum = u16_at(&bytes, 44).ok_or(Error::Truncated("e_phnum"))? as usize;
        if phnum == 0 {
            return Err(Error::Format("no program headers".into()));
        }
        if phentsize < PROGRAM_HEADER_SIZE {
            return Err(Error::Format(format!(
                "program header is {phentsize} bytes, needs at least {PROGRAM_HEADER_SIZE}"
            )));
        }
        if phoff + phnum * phentsize > bytes.len() {
            return Err(Error::Truncated(
                "program header table lies outside the file",
            ));
        }

        let mut segments = Vec::with_capacity(phnum);
        for index in 0..phnum {
            let at = phoff + index * phentsize;
            let kind = u32_at(&bytes, at).ok_or(Error::Truncated("p_type"))?;
            let offset = u32_at(&bytes, at + 4).ok_or(Error::Truncated("p_offset"))? as usize;
            let vaddr = u32_at(&bytes, at + 8).ok_or(Error::Truncated("p_vaddr"))?;
            let filesz = u32_at(&bytes, at + 16).ok_or(Error::Truncated("p_filesz"))? as usize;
            let memsz = u32_at(&bytes, at + 20).ok_or(Error::Truncated("p_memsz"))? as usize;
            let flags = u32_at(&bytes, at + 24).ok_or(Error::Truncated("p_flags"))?;
            if kind == PT_LOAD && offset + filesz > bytes.len() {
                return Err(Error::Truncated("loadable segment lies outside the file"));
            }
            segments.push(Segment {
                kind,
                offset,
                vaddr,
                filesz,
                memsz,
                flags,
            });
        }

        Ok(Self {
            bytes,
            entry,
            segments,
        })
    }

    /// The mapped segments, in program-header order.
    pub fn loads(&self) -> impl Iterator<Item = &Segment> {
        self.segments.iter().filter(|segment| segment.is_load())
    }

    /// The segment a link address falls inside.
    pub fn segment_of(&self, address: u32) -> Option<&Segment> {
        self.loads().find(|segment| segment.contains(address))
    }

    /// The segment that holds the module info `e_entry` points at.
    pub fn module_info_segment(&self) -> Option<&Segment> {
        self.segments.get((self.entry >> 30) as usize)
    }

    /// The module info's link address, or `None` when `e_entry` names a segment that isn't there.
    pub fn module_info_address(&self) -> Option<u32> {
        let segment = self.module_info_segment()?;
        Some(segment.vaddr.wrapping_add(self.entry & 0x3fff_ffff))
    }

    /// The first loadable segment's file-backed range: the `.text` the analyser walks.
    pub fn text(&self) -> Option<(u32, u32)> {
        let text = self.loads().next()?;
        Some((text.vaddr, text.file_end()))
    }

    /// `len` file-backed bytes at a link address.
    pub fn read(&self, address: u32, len: usize) -> Option<&[u8]> {
        let segment = self
            .loads()
            .find(|segment| segment.file_backs(address, len))?;
        let start = segment.offset + (address - segment.vaddr) as usize;
        Some(&self.bytes[start..start + len])
    }

    pub fn u8(&self, address: u32) -> Option<u8> {
        self.read(address, 1).map(|raw| raw[0])
    }

    pub fn u16(&self, address: u32) -> Option<u16> {
        let raw = self.read(address, 2)?;
        Some(u16::from_le_bytes([raw[0], raw[1]]))
    }

    pub fn u32(&self, address: u32) -> Option<u32> {
        let raw = self.read(address, 4)?;
        Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }

    /// A NUL-terminated ASCII string at a link address.
    pub fn cstr(&self, address: u32) -> Option<String> {
        let segment = self.loads().find(|segment| segment.contains(address))?;
        if !segment.file_backs(address, 1) {
            return None;
        }
        let start = segment.offset + (address - segment.vaddr) as usize;
        let end = segment.offset + segment.filesz;
        let slice = &self.bytes[start..end];
        let length = slice.iter().position(|byte| *byte == 0)?;
        Some(String::from_utf8_lossy(&slice[..length]).into_owned())
    }

    /// The whole file image, for checksumming.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    let raw = bytes.get(at..at + 2)?;
    Some(u16::from_le_bytes([raw[0], raw[1]]))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let raw = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal ELF32 ARM with two PT_LOADs: text at 0x8100_0000 and data at 0x8140_0000.
    pub(crate) fn sample_elf() -> Vec<u8> {
        let mut bytes = vec![0u8; 0x300];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 1;
        bytes[5] = 1;
        bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
        bytes[18..20].copy_from_slice(&EM_ARM.to_le_bytes());
        bytes[24..28].copy_from_slice(&0x40u32.to_le_bytes()); // entry: segment 0, offset 0x40
        bytes[28..32].copy_from_slice(&(ELF_HEADER_SIZE as u32).to_le_bytes());
        bytes[40..42].copy_from_slice(&(ELF_HEADER_SIZE as u16).to_le_bytes());
        bytes[42..44].copy_from_slice(&(PROGRAM_HEADER_SIZE as u16).to_le_bytes());
        bytes[44..46].copy_from_slice(&2u16.to_le_bytes());
        let phdrs = ELF_HEADER_SIZE;
        for (index, (vaddr, filesz)) in [(0x8100_0000u32, 0x100usize), (0x8140_0000, 0x80)]
            .into_iter()
            .enumerate()
        {
            let at = phdrs + index * PROGRAM_HEADER_SIZE;
            bytes[at..at + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&((0x100 + index * 0x100) as u32).to_le_bytes());
            bytes[at + 8..at + 12].copy_from_slice(&vaddr.to_le_bytes());
            bytes[at + 16..at + 20].copy_from_slice(&(filesz as u32).to_le_bytes());
            bytes[at + 20..at + 24].copy_from_slice(&(filesz as u32).to_le_bytes());
            bytes[at + 24..at + 28].copy_from_slice(&5u32.to_le_bytes());
        }
        // text segment 0 starts at file offset 0x100, so 0x8100_0040 is bytes[0x140].
        bytes[0x140..0x144].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        bytes[0x150..0x156].copy_from_slice(b"eboot\0");
        bytes
    }

    #[test]
    fn parses_segments_and_resolves_link_addresses() {
        let elf = Elf32::parse(sample_elf()).expect("should parse");
        assert_eq!(elf.entry, 0x40);
        assert_eq!(elf.loads().count(), 2);
        assert_eq!(elf.module_info_address(), Some(0x8100_0040));
        assert_eq!(elf.text(), Some((0x8100_0000, 0x8100_0100)));
        assert_eq!(elf.u32(0x8100_0040), Some(0xdead_beef));
        assert_eq!(elf.cstr(0x8100_0050).as_deref(), Some("eboot"));
        assert!(
            elf.u32(0x8100_0100).is_none(),
            "must not read outside a segment"
        );
    }

    #[test]
    fn refuses_a_file_that_is_not_elf() {
        let mut bytes = sample_elf();
        bytes[0] = 0;
        assert!(matches!(Elf32::parse(bytes), Err(Error::NotElf(_))));
    }

    #[test]
    fn refuses_a_truncated_header() {
        assert!(matches!(
            Elf32::parse(vec![0u8; 4]),
            Err(Error::Truncated(_))
        ));
    }

    #[test]
    fn refuses_one_that_is_not_arm() {
        let mut bytes = sample_elf();
        bytes[18..20].copy_from_slice(&3u16.to_le_bytes());
        assert!(matches!(Elf32::parse(bytes), Err(Error::Format(_))));
    }
}
