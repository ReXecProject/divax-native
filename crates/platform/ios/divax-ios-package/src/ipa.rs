//! Pure-Rust `.ipa` (ZIP) archive writer preserving Unix executable permissions on the iOS
//! Mach-O binary (`0o100755`) so sideloaders and Xcode install cleanly.

use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

pub enum Source {
    Bytes(Vec<u8>),
    File(PathBuf),
}

pub struct Entry {
    pub name: String,
    pub source: Source,
    pub executable: bool,
}

pub fn write(dest: &Path, entries: &[Entry]) -> std::io::Result<()> {
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    let tmp = dest.with_extension("ipa.part");
    let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
    let mut offset = 0u64;
    struct Central {
        name: String,
        crc: u32,
        size: u32,
        offset: u32,
        exec: bool,
    }
    let mut central = Vec::with_capacity(entries.len());
    let mut buf = vec![0u8; 1 << 20];

    for entry in entries {
        let name_bytes = entry.name.as_bytes();
        let (size, crc) = match &entry.source {
            Source::Bytes(b) => (b.len() as u32, crc32fast::hash(b)),
            Source::File(p) => {
                let mut f = File::open(p)?;
                let mut hasher = crc32fast::Hasher::new();
                let mut total = 0u64;
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    total += n as u64;
                }
                (u32::try_from(total).map_err(|_| std::io::ErrorKind::InvalidData)?, hasher.finalize())
            }
        };

        let local_offset = u32::try_from(offset).map_err(|_| std::io::ErrorKind::InvalidData)?;
        // Local file header (30 bytes + filename).
        w.write_all(&0x0403_4b50u32.to_le_bytes())?;
        w.write_all(&20u16.to_le_bytes())?; // version needed: 2.0
        w.write_all(&0x0800u16.to_le_bytes())?; // UTF-8 filename flag
        w.write_all(&0u16.to_le_bytes())?; // method: stored
        w.write_all(&0u16.to_le_bytes())?; // time
        w.write_all(&0u16.to_le_bytes())?; // date
        w.write_all(&crc.to_le_bytes())?;
        w.write_all(&size.to_le_bytes())?;
        w.write_all(&size.to_le_bytes())?;
        w.write_all(&(name_bytes.len() as u16).to_le_bytes())?;
        w.write_all(&0u16.to_le_bytes())?; // extra len
        w.write_all(name_bytes)?;
        offset += 30 + name_bytes.len() as u64;

        match &entry.source {
            Source::Bytes(b) => w.write_all(b)?,
            Source::File(p) => {
                let mut f = File::open(p)?;
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    w.write_all(&buf[..n])?;
                }
            }
        }
        offset += u64::from(size);
        central.push(Central {
            name: entry.name.clone(),
            crc,
            size,
            offset: local_offset,
            exec: entry.executable,
        });
    }

    let cd_offset = u32::try_from(offset).map_err(|_| std::io::ErrorKind::InvalidData)?;
    let mut cd_size = 0u64;
    for c in &central {
        let name_bytes = c.name.as_bytes();
        let ext_attr: u32 = if c.exec { 0o100755 << 16 } else { 0o100644 << 16 };
        w.write_all(&0x0201_4b50u32.to_le_bytes())?;
        w.write_all(&((3u16 << 8) | 20u16).to_le_bytes())?; // UNIX creator, 2.0
        w.write_all(&20u16.to_le_bytes())?;
        w.write_all(&0x0800u16.to_le_bytes())?;
        w.write_all(&0u16.to_le_bytes())?;
        w.write_all(&0u16.to_le_bytes())?;
        w.write_all(&0u16.to_le_bytes())?;
        w.write_all(&c.crc.to_le_bytes())?;
        w.write_all(&c.size.to_le_bytes())?;
        w.write_all(&c.size.to_le_bytes())?;
        w.write_all(&(name_bytes.len() as u16).to_le_bytes())?;
        w.write_all(&0u16.to_le_bytes())?;
        w.write_all(&0u16.to_le_bytes())?;
        w.write_all(&0u16.to_le_bytes())?;
        w.write_all(&0u16.to_le_bytes())?;
        w.write_all(&ext_attr.to_le_bytes())?;
        w.write_all(&c.offset.to_le_bytes())?;
        w.write_all(name_bytes)?;
        cd_size += 46 + name_bytes.len() as u64;
    }

    let count = u16::try_from(central.len()).map_err(|_| std::io::ErrorKind::InvalidData)?;
    let cd_size_u32 = u32::try_from(cd_size).map_err(|_| std::io::ErrorKind::InvalidData)?;
    w.write_all(&0x0605_4b50u32.to_le_bytes())?;
    w.write_all(&0u16.to_le_bytes())?;
    w.write_all(&0u16.to_le_bytes())?;
    w.write_all(&count.to_le_bytes())?;
    w.write_all(&count.to_le_bytes())?;
    w.write_all(&cd_size_u32.to_le_bytes())?;
    w.write_all(&cd_offset.to_le_bytes())?;
    w.write_all(&0u16.to_le_bytes())?;
    w.flush()?;
    drop(w);
    std::fs::rename(&tmp, dest)?;
    Ok(())
}
