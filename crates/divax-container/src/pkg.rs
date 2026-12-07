//! The PKG container.
//!
//! Everything in a PKG is big-endian — unlike the rest of Sony's Vita formats — because the format
//! descends from the PS3 installer. The layout:
//!
//! ```text
//! 0x000  header            192 bytes: magic \x7fPKG, sizes, data offset, content id, IV
//! 0x0C0  extended header    64 bytes: data_type2, whose low 3 bits pick the package key
//! 0x100  info table         16-byte records, advanced by 8 + size
//! ...    param.sfo          stored in the clear, located by info record type 14
//! ...    data region        AES-128-CTR from `data_offset`: file table, names, file bodies
//! ```
//!
//! Offsets inside the data region are relative to `data_offset`, and the CTR counter starts at the
//! region's first block, so a file at region offset `o` decrypts with the counter at `o / 16`.
//!
//! Extraction streams one file at a time: a 2.5 GB package must not become a 2.5 GB allocation.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use aes::Aes128;
use aes::cipher::{BlockEncrypt, KeyInit, KeyIvInit, StreamCipher, StreamCipherSeek};
use ctr::Ctr128BE;

use crate::keys::pkg_vita_key;
use crate::sfo::{self, AppInfo, Sfo};
use crate::{Error, Result};

const PKG_MAGIC: u32 = 0x7F50_4B47;
const EXT_MAGIC: u32 = 0x7F65_7874;

const HEADER_SIZE: usize = 0xC0;
const EXT_HEADER_SIZE: usize = 0x40;
const ENTRY_SIZE: usize = 0x20;
/// `data_type2` inside the extended header (`6I`, `Q`, `4I`, `2Q`): word 8, at byte 36.
const DATA_TYPE2_OFFSET: usize = HEADER_SIZE + 36;

const CONTENT_TYPE_APP: u32 = 0x15;
const CONTENT_TYPE_DLC: u32 = 0x16;
const CONTENT_TYPE_THEME: u32 = 0x1F;

const DIR_ENTRY_TYPES: [u32; 2] = [4, 18];

const CHUNK: usize = 1 << 20;

/// What kind of package this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    App,
    Patch,
    Dlc,
    Theme,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Patch => "patch",
            Self::Dlc => "dlc",
            Self::Theme => "theme",
        }
    }
}

/// The identity a package carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkgInfo {
    pub kind: Kind,
    pub title_id: String,
    pub content_id: String,
    pub title: String,
    pub app_version: String,
    /// Package key revision the extended header asks for.
    pub key_type: u8,
    /// Size the header claims for the whole file.
    pub total_size: u64,
}

impl PkgInfo {
    /// A one-line identification, for logs and the CLI.
    pub fn summary(&self) -> String {
        format!(
            "{} · {} · {} · v{} · {} · key rev {}",
            self.kind.as_str(),
            self.title_id,
            self.content_id,
            self.app_version,
            self.title,
            self.key_type
        )
    }
}

/// One entry in the package's file table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Path inside the package, `/`-separated.
    pub name: String,
    /// Offset inside the data region.
    pub offset: u64,
    /// Plaintext size.
    pub size: u64,
    pub is_dir: bool,
}

struct Header {
    content_type: u32,
    file_count: u32,
    total_size: u64,
    data_offset: u64,
    items_offset: u64,
    sfo_offset: u64,
    sfo_size: u64,
    main_key: [u8; 16],
    iv: [u8; 16],
    key_type: u8,
}

/// An opened package.
pub struct Pkg {
    path: PathBuf,
    file: BufReader<File>,
    header: Header,
    info: PkgInfo,
    sfo: Sfo,
    entries: Vec<Entry>,
}

/// What an extraction produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractReport {
    pub files: usize,
    pub dirs: usize,
    pub bytes: u64,
    pub skipped: usize,
}

/// What a verification pass found.
///
/// At this layer the members are still PFS-encrypted, so their contents are ciphertext by design:
/// what can be checked is that every entry decrypts to exactly its recorded length and that the PFS
/// databases are where and what they claim to be. Proving the payload needs the PFS stage, whose
/// per-sector ICVs and header signature are the real oracle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyReport {
    pub files: usize,
    pub bytes: u64,
    /// The tree holds a complete PFS image, i.e. it needs the PFS stage next.
    pub pfs_image: bool,
    /// Problems that mean the package did not decrypt coherently.
    pub problems: Vec<String>,
}

impl Pkg {
    /// Open a package and read its identity and file table. No licence is needed for this layer.
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|error| Error::io(path, error))?;
        let size = file
            .metadata()
            .map_err(|error| Error::io(path, error))?
            .len();
        if size < (HEADER_SIZE + EXT_HEADER_SIZE) as u64 {
            return Err(Error::Pkg(format!(
                "{}: {} bytes — too short for a PKG",
                path.display(),
                size
            )));
        }
        let mut file = BufReader::with_capacity(1 << 20, file);

        let head = read_at(&mut file, 0, HEADER_SIZE + EXT_HEADER_SIZE, path)?;
        let mut header = parse_header(&head, size, path)?;
        resolve_info_table(&mut file, &mut header, path)?;

        let kind = match header.content_type {
            CONTENT_TYPE_APP | CONTENT_TYPE_DLC => Kind::App,
            CONTENT_TYPE_THEME => Kind::Theme,
            other => {
                return Err(Error::Pkg(format!(
                    "unsupported content type 0x{other:X} (only Vita app/DLC/theme)"
                )));
            }
        };

        let sfo_bytes = read_at(&mut file, header.sfo_offset, header.sfo_size as usize, path)?;
        let sfo = sfo::parse(&sfo_bytes)?;
        let app = AppInfo::from_sfo(&sfo);
        let kind = if matches!(kind, Kind::App) && app.category == "gp" {
            Kind::Patch
        } else {
            kind
        };

        let content_id = read_at(&mut file, 48, 48, path)?;
        let content_id = String::from_utf8_lossy(&content_id)
            .trim_end_matches('\0')
            .to_string();
        let content_id = if content_id.is_empty() {
            app.content_id.clone()
        } else {
            content_id
        };

        let entries = read_entries(&mut file, &header, path)?;
        if entries.is_empty() {
            return Err(Error::Pkg(
                "the file table is empty — wrong key revision or length field".into(),
            ));
        }

        let info = PkgInfo {
            kind,
            title_id: app.title_id,
            content_id,
            title: app.title,
            app_version: app.app_version,
            key_type: header.key_type,
            total_size: header.total_size,
        };

        Ok(Self {
            path: path.to_path_buf(),
            file,
            header,
            info,
            sfo,
            entries,
        })
    }

    pub fn info(&self) -> &PkgInfo {
        &self.info
    }

    pub fn sfo(&self) -> &Sfo {
        &self.sfo
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Decrypt one entry's bytes into memory. For small files and header inspection only.
    pub fn read_entry(&mut self, entry: &Entry) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(entry.size as usize);
        if entry.size == 0 {
            return Ok(out);
        }
        self.stream_entry(entry, &mut |chunk| {
            out.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(out)
    }

    /// Stream one entry, decrypting it chunk by chunk.
    fn stream_entry(
        &mut self,
        entry: &Entry,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let aligned = entry.offset & !15;
        let skip = (entry.offset - aligned) as usize;
        let mut cipher =
            Ctr128BE::<Aes128>::new((&self.header.main_key).into(), (&self.header.iv).into());
        cipher.seek(aligned);
        self.file
            .seek(SeekFrom::Start(self.header.data_offset + aligned))
            .map_err(|error| Error::io(&self.path, error))?;

        let mut buffer = vec![0u8; CHUNK];
        let mut remaining = entry.size + skip as u64;
        let mut first = true;
        while remaining > 0 {
            let want = remaining.min(CHUNK as u64) as usize;
            self.file
                .read_exact(&mut buffer[..want])
                .map_err(|error| Error::io(&self.path, error))?;
            cipher.apply_keystream(&mut buffer[..want]);
            let slice = if first && skip > 0 {
                &buffer[skip..want]
            } else {
                &buffer[..want]
            };
            sink(slice)?;
            remaining -= want as u64;
            first = false;
        }
        Ok(())
    }

    /// Extract the tree. `only` limits extraction to entries whose path starts with it.
    pub fn extract(
        &mut self,
        out_dir: &Path,
        licence: Option<&[u8]>,
        only: Option<&str>,
        mut progress: impl FnMut(&Entry, u64),
    ) -> Result<ExtractReport> {
        std::fs::create_dir_all(out_dir).map_err(|error| Error::io(out_dir, error))?;
        let mut report = ExtractReport::default();

        for entry in self.entries.clone() {
            if let Some(prefix) = only
                && !entry.name.starts_with(prefix)
            {
                report.skipped += 1;
                continue;
            }
            let destination = safe_join(out_dir, &entry.name)?;
            if entry.is_dir {
                std::fs::create_dir_all(&destination)
                    .map_err(|error| Error::io(&destination, error))?;
                report.dirs += 1;
                continue;
            }
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent).map_err(|error| Error::io(parent, error))?;
            }
            let mut file =
                File::create(&destination).map_err(|error| Error::io(&destination, error))?;
            let mut written = 0u64;
            self.stream_entry(&entry, &mut |chunk| {
                file.write_all(chunk)
                    .map_err(|error| Error::io(&destination, error))?;
                written += chunk.len() as u64;
                Ok(())
            })?;
            report.files += 1;
            report.bytes += written;
            progress(&entry, written);
        }

        if let Some(raw) = licence {
            let package_dir = out_dir.join("sce_sys").join("package");
            std::fs::create_dir_all(&package_dir)
                .map_err(|error| Error::io(&package_dir, error))?;
            let work = package_dir.join("work.bin");
            std::fs::write(&work, raw).map_err(|error| Error::io(&work, error))?;
            report.files += 1;
        }

        Ok(report)
    }

    /// Walk every entry, decrypt it, and check it looks like what its name says.
    ///
    /// This is the cheapest proof that the key revision, the counter offsets and the file table are
    /// all right: a wrong key does not produce a `SCE\0` SELF header or an `SCENGPFS` database.
    pub fn verify(&mut self) -> Result<VerifyReport> {
        let mut report = VerifyReport::default();
        let mut files_db = false;
        let mut unicv_db = false;
        let mut total = 0u64;

        for entry in self.entries.clone() {
            if entry.is_dir {
                continue;
            }
            report.files += 1;
            total += entry.size;
            if entry.size == 0 {
                continue;
            }

            let mut head = Vec::with_capacity(16);
            let mut streamed = 0u64;
            self.stream_entry(&entry, &mut |chunk| {
                if head.len() < 16 {
                    let take = chunk.len().min(16 - head.len());
                    head.extend_from_slice(&chunk[..take]);
                }
                streamed += chunk.len() as u64;
                Ok(())
            })?;
            if streamed != entry.size {
                report.problems.push(format!(
                    "{}: read {} bytes, expected {}",
                    entry.name, streamed, entry.size
                ));
            }

            match entry.name.as_str() {
                "sce_pfs/files.db" => {
                    files_db = head.starts_with(b"SCENGPFS");
                    if !files_db {
                        report
                            .problems
                            .push("sce_pfs/files.db: no SCENGPFS signature".into());
                    }
                }
                "sce_pfs/unicv.db" => {
                    unicv_db = head.starts_with(b"SCEIRODB");
                    if !unicv_db {
                        report
                            .problems
                            .push("sce_pfs/unicv.db: no SCEIRODB signature".into());
                    }
                }
                _ => {}
            }
        }

        report.bytes = total;
        report.pfs_image = files_db && unicv_db;
        if report.files == 0 {
            report.problems.push("the package contains no files".into());
        }
        Ok(report)
    }
}

/// Read a package's identity from its plaintext header and SFO. Needs no keys, so the launcher can
/// check region and version before asking for anything else.
pub fn identify(path: &Path) -> Result<PkgInfo> {
    let file = File::open(path).map_err(|error| Error::io(path, error))?;
    let size = file
        .metadata()
        .map_err(|error| Error::io(path, error))?
        .len();
    if size < (HEADER_SIZE + EXT_HEADER_SIZE) as u64 {
        return Err(Error::Pkg(format!(
            "{}: {} bytes — too short for a PKG",
            path.display(),
            size
        )));
    }
    let mut file = BufReader::with_capacity(1 << 16, file);
    let head = read_at(&mut file, 0, HEADER_SIZE + EXT_HEADER_SIZE, path)?;
    let mut header = parse_header_with(&head, size, path, false)?;
    resolve_info_table(&mut file, &mut header, path)?;
    let sfo_bytes = read_at(&mut file, header.sfo_offset, header.sfo_size as usize, path)?;
    let app = AppInfo::from_sfo(&sfo::parse(&sfo_bytes)?);
    let kind = match header.content_type {
        CONTENT_TYPE_APP | CONTENT_TYPE_DLC if app.category == "gp" => Kind::Patch,
        CONTENT_TYPE_APP | CONTENT_TYPE_DLC => Kind::App,
        CONTENT_TYPE_THEME => Kind::Theme,
        other => {
            return Err(Error::Pkg(format!(
                "unsupported content type 0x{other:X} (only Vita app/DLC/theme)"
            )));
        }
    };
    let content_id = read_at(&mut file, 48, 48, path)?;
    let content_id = String::from_utf8_lossy(&content_id)
        .trim_end_matches('\0')
        .to_string();
    Ok(PkgInfo {
        kind,
        title_id: app.title_id,
        content_id: if content_id.is_empty() {
            app.content_id
        } else {
            content_id
        },
        title: app.title,
        app_version: app.app_version,
        key_type: header.key_type,
        total_size: header.total_size,
    })
}

/// Read a package's identity without extracting anything.
pub fn peek(path: &Path) -> Result<PkgInfo> {
    Ok(Pkg::open(path)?.info().clone())
}

fn parse_header(head: &[u8], file_size: u64, path: &Path) -> Result<Header> {
    parse_header_with(head, file_size, path, true)
}

/// Parse the header; without `keyed` the main key is left zero, enough to read the plaintext
/// identity (content ID, info table, SFO) when no key file has been supplied.
fn parse_header_with(head: &[u8], file_size: u64, path: &Path, keyed: bool) -> Result<Header> {
    let be32 = |offset: usize| {
        u32::from_be_bytes([
            head[offset],
            head[offset + 1],
            head[offset + 2],
            head[offset + 3],
        ])
    };
    let be64 = |offset: usize| {
        u64::from_be_bytes([
            head[offset],
            head[offset + 1],
            head[offset + 2],
            head[offset + 3],
            head[offset + 4],
            head[offset + 5],
            head[offset + 6],
            head[offset + 7],
        ])
    };

    let magic = be32(0);
    if magic != PKG_MAGIC {
        return Err(Error::Pkg(format!(
            "{}: bad PKG signature (0x{magic:08X})",
            path.display()
        )));
    }
    let total_size = be64(24);
    if file_size < total_size {
        return Err(Error::Pkg(format!(
            "{}: the file is {file_size} bytes, the header says {total_size} — the download may be incomplete",
            path.display()
        )));
    }
    let data_offset = be64(32);
    if data_offset >= file_size {
        return Err(Error::Pkg("the data region lies outside the file".into()));
    }

    let ext_magic = be32(HEADER_SIZE);
    if ext_magic != EXT_MAGIC {
        return Err(Error::Pkg(format!(
            "bad extended header signature (0x{ext_magic:08X})"
        )));
    }
    // The field is big-endian, so the revision lives in its last byte.
    let key_type = head[DATA_TYPE2_OFFSET + 3] & 7;
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&head[112..128]);
    let main_key = if keyed {
        let Some(pkg_key) = pkg_vita_key(key_type) else {
            return Err(Error::Pkg(format!(
                "no key for package key revision {key_type} — provide a key file (keys.txt or DIVAX_KEYS_FILE)"
            )));
        };
        derive_main_key(pkg_key, &iv)
    } else {
        [0; 16]
    };

    Ok(Header {
        content_type: 0,
        file_count: be32(20),
        total_size,
        data_offset,
        items_offset: 0,
        sfo_offset: 0,
        sfo_size: 0,
        main_key,
        iv,
        key_type,
    })
}

/// Walk the info table for the content type, the file-table offset and the SFO's location.
fn resolve_info_table(file: &mut BufReader<File>, header: &mut Header, path: &Path) -> Result<()> {
    let head = read_at(file, 0, HEADER_SIZE, path)?;
    let be32 = |offset: usize| {
        u32::from_be_bytes([
            head[offset],
            head[offset + 1],
            head[offset + 2],
            head[offset + 3],
        ])
    };
    let info_offset = be32(8) as u64;
    let info_count = be32(12);

    let mut position = info_offset;
    for _ in 0..info_count {
        let record = read_at(file, position, 16, path)?;
        let block_type = u32::from_be_bytes([record[0], record[1], record[2], record[3]]);
        let block_size = u32::from_be_bytes([record[4], record[5], record[6], record[7]]);
        let value = u32::from_be_bytes([record[8], record[9], record[10], record[11]]);
        let value2 = u32::from_be_bytes([record[12], record[13], record[14], record[15]]);
        match block_type {
            2 => header.content_type = value,
            13 => header.items_offset = value as u64,
            14 => {
                header.sfo_offset = value as u64;
                header.sfo_size = value2 as u64;
            }
            _ => {}
        }
        position += 8 + block_size as u64;
    }

    if header.sfo_offset == 0 || header.sfo_size == 0 {
        return Err(Error::Pkg("no param.sfo record in the info table".into()));
    }
    Ok(())
}

fn derive_main_key(package_key: &[u8; 16], iv: &[u8; 16]) -> [u8; 16] {
    let cipher = Aes128::new_from_slice(package_key).expect("an AES-128 key is 16 bytes");
    let mut block = *iv;
    cipher.encrypt_block((&mut block).into());
    block
}

fn read_entries(file: &mut BufReader<File>, header: &Header, path: &Path) -> Result<Vec<Entry>> {
    let table_size = header.file_count as usize * ENTRY_SIZE;
    if table_size == 0 {
        return Ok(Vec::new());
    }
    let aligned = header.items_offset & !15;
    let skip = (header.items_offset - aligned) as usize;
    let mut raw = vec![0u8; skip + table_size];
    file.seek(SeekFrom::Start(header.data_offset + aligned))
        .map_err(|error| Error::io(path, error))?;
    file.read_exact(&mut raw)
        .map_err(|error| Error::io(path, error))?;
    let mut cipher = Ctr128BE::<Aes128>::new((&header.main_key).into(), (&header.iv).into());
    cipher.seek(aligned);
    cipher.apply_keystream(&mut raw);
    let table = &raw[skip..];

    let mut entries = Vec::with_capacity(header.file_count as usize);
    for index in 0..header.file_count as usize {
        let at = index * ENTRY_SIZE;
        let name_offset =
            u32::from_be_bytes([table[at], table[at + 1], table[at + 2], table[at + 3]]) as u64;
        let name_size =
            u32::from_be_bytes([table[at + 4], table[at + 5], table[at + 6], table[at + 7]]) as u64;
        let file_offset = u64::from_be_bytes([
            table[at + 8],
            table[at + 9],
            table[at + 10],
            table[at + 11],
            table[at + 12],
            table[at + 13],
            table[at + 14],
            table[at + 15],
        ]);
        let file_size = u64::from_be_bytes([
            table[at + 16],
            table[at + 17],
            table[at + 18],
            table[at + 19],
            table[at + 20],
            table[at + 21],
            table[at + 22],
            table[at + 23],
        ]);
        let file_type = u32::from_be_bytes([
            table[at + 24],
            table[at + 25],
            table[at + 26],
            table[at + 27],
        ]);

        let name = read_name(file, header, name_offset, name_size, path)?;
        if name.is_empty() || name == "." || name == ".." || name.starts_with('/') {
            return Err(Error::Pkg(format!("entry {index}: invalid name {name:?}")));
        }
        if name
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        {
            return Err(Error::Pkg(format!("entry {index}: unsafe path {name:?}")));
        }
        entries.push(Entry {
            name,
            offset: file_offset,
            size: file_size,
            is_dir: DIR_ENTRY_TYPES.contains(&(file_type & 0xFF)),
        });
    }
    Ok(entries)
}

fn read_name(
    file: &mut BufReader<File>,
    header: &Header,
    offset: u64,
    size: u64,
    path: &Path,
) -> Result<String> {
    if size == 0 {
        return Ok(String::new());
    }
    let aligned = offset & !15;
    let skip = (offset - aligned) as usize;
    let mut raw = vec![0u8; skip + size as usize];
    file.seek(SeekFrom::Start(header.data_offset + aligned))
        .map_err(|error| Error::io(path, error))?;
    file.read_exact(&mut raw)
        .map_err(|error| Error::io(path, error))?;
    let mut cipher = Ctr128BE::<Aes128>::new((&header.main_key).into(), (&header.iv).into());
    cipher.seek(aligned);
    cipher.apply_keystream(&mut raw);
    Ok(String::from_utf8_lossy(&raw[skip..]).into_owned())
}

fn read_at(file: &mut BufReader<File>, offset: u64, len: usize, path: &Path) -> Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut buffer = vec![0u8; len];
    file.seek(SeekFrom::Start(offset))
        .map_err(|error| Error::io(path, error))?;
    file.read_exact(&mut buffer)
        .map_err(|error| Error::io(path, error))?;
    Ok(buffer)
}

fn safe_join(root: &Path, name: &str) -> Result<PathBuf> {
    let mut out = root.to_path_buf();
    for part in name.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(Error::Pkg(format!("unsafe path component {name:?}")));
        }
        out.push(part);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sfo::Value;

    const IV: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E,
        0x0F,
    ];

    /// Build a byte-exact package the way the installer would: header, info table, plaintext SFO,
    /// then one CTR-encrypted data region holding the file table, the names and the bodies.
    fn build_package(files: &[(&str, &[u8])], key_type: u8) -> Vec<u8> {
        let sfo = sfo::build(&[
            ("APP_VER", Value::Text("01.00".into())),
            ("CATEGORY", Value::Text("gd".into())),
            ("TITLE_ID", Value::Text("PCSB01007".into())),
            ("TITLE", Value::Text("Self Test DIVA".into())),
        ]);
        let pad = |bytes: &[u8]| {
            let mut out = bytes.to_vec();
            out.resize(bytes.len().div_ceil(16) * 16, 0);
            out
        };

        let table_size = files.len() * ENTRY_SIZE;
        let mut cursor = table_size;
        let mut name_offsets = Vec::new();
        for (name, _) in files {
            name_offsets.push(cursor);
            cursor += pad(name.as_bytes()).len();
        }
        let mut data_offsets = Vec::new();
        for (_, body) in files {
            data_offsets.push(cursor);
            cursor += pad(body).len();
        }
        let mut region = vec![0u8; cursor];
        for (index, (name, body)) in files.iter().enumerate() {
            let at = index * ENTRY_SIZE;
            region[at..at + 4].copy_from_slice(&(name_offsets[index] as u32).to_be_bytes());
            region[at + 4..at + 8].copy_from_slice(&(name.len() as u32).to_be_bytes());
            region[at + 8..at + 16].copy_from_slice(&(data_offsets[index] as u64).to_be_bytes());
            region[at + 16..at + 24].copy_from_slice(&(body.len() as u64).to_be_bytes());
            region[at + 24..at + 28].copy_from_slice(&1u32.to_be_bytes());
            let name_at = name_offsets[index];
            region[name_at..name_at + name.len()].copy_from_slice(name.as_bytes());
            let data_at = data_offsets[index];
            region[data_at..data_at + body.len()].copy_from_slice(body);
        }

        let package_key = pkg_vita_key(key_type).expect("test key type");
        let main_key = derive_main_key(package_key, &IV);
        let mut cipher = Ctr128BE::<Aes128>::new((&main_key).into(), (&IV).into());
        cipher.apply_keystream(&mut region);

        let info_offset = 0x100u64;
        let info_count = 3u32;
        let sfo_offset = info_offset + info_count as u64 * 16;
        let sfo_padded = pad(&sfo);
        let data_offset = sfo_offset + sfo_padded.len() as u64;
        let total_size = data_offset + region.len() as u64;

        let mut out = vec![0u8; data_offset as usize];
        out[0..4].copy_from_slice(&PKG_MAGIC.to_be_bytes());
        out[4..6].copy_from_slice(&1u16.to_be_bytes());
        out[8..12].copy_from_slice(&(info_offset as u32).to_be_bytes());
        out[12..16].copy_from_slice(&info_count.to_be_bytes());
        out[16..20].copy_from_slice(&(HEADER_SIZE as u32).to_be_bytes());
        out[20..24].copy_from_slice(&(files.len() as u32).to_be_bytes());
        out[24..32].copy_from_slice(&total_size.to_be_bytes());
        out[32..40].copy_from_slice(&data_offset.to_be_bytes());
        out[40..48].copy_from_slice(&(region.len() as u64).to_be_bytes());
        let content_id = b"EP0177-PCSB01007_00-SELFTEST";
        out[48..48 + content_id.len()].copy_from_slice(content_id);
        out[112..128].copy_from_slice(&IV);
        out[HEADER_SIZE..HEADER_SIZE + 4].copy_from_slice(&EXT_MAGIC.to_be_bytes());
        out[HEADER_SIZE + 4..HEADER_SIZE + 8].copy_from_slice(&1u32.to_be_bytes());
        out[HEADER_SIZE + 8..HEADER_SIZE + 12]
            .copy_from_slice(&(EXT_HEADER_SIZE as u32).to_be_bytes());
        let data_type2 = 0xC000_0000u32 | u32::from(key_type);
        out[DATA_TYPE2_OFFSET..DATA_TYPE2_OFFSET + 4].copy_from_slice(&data_type2.to_be_bytes());

        let record = |block_type: u32, value: u32, value2: u32| {
            let mut bytes = Vec::with_capacity(16);
            bytes.extend_from_slice(&block_type.to_be_bytes());
            bytes.extend_from_slice(&8u32.to_be_bytes());
            bytes.extend_from_slice(&value.to_be_bytes());
            bytes.extend_from_slice(&value2.to_be_bytes());
            bytes
        };
        let table = [
            record(2, CONTENT_TYPE_APP, 0),
            record(13, 0, 0),
            record(14, sfo_offset as u32, sfo.len() as u32),
        ]
        .concat();
        out[info_offset as usize..info_offset as usize + table.len()].copy_from_slice(&table);
        out[sfo_offset as usize..sfo_offset as usize + sfo.len()].copy_from_slice(&sfo);

        out.extend_from_slice(&region);
        out
    }

    fn write_temp(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("divax-pkg-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).expect("cannot write the temporary package");
        path
    }

    #[test]
    fn reads_identity_and_extracts_the_tree() {
        let files: [(&str, &[u8]); 3] = [
            ("eboot.bin", b"SCE\0fake-self-for-test"),
            ("sce_pfs/files.db", b"SCENGPFSfake"),
            ("sce_pfs/unicv.db", b"SCEIRODBfake"),
        ];
        let path = write_temp("ok.pkg", &build_package(&files, 3));
        let mut package = Pkg::open(&path).expect("should open");

        assert_eq!(package.info().title_id, "PCSB01007");
        assert_eq!(package.info().title, "Self Test DIVA");
        assert_eq!(package.info().app_version, "1.00");
        assert_eq!(package.info().kind, Kind::App);
        assert_eq!(package.info().key_type, 3);
        assert_eq!(package.entries().len(), 3);

        let report = package.verify().expect("should verify");
        assert_eq!(report.files, 3);
        assert!(report.pfs_image);
        assert!(report.problems.is_empty(), "{:?}", report.problems);

        let out = std::env::temp_dir().join(format!("divax-pkg-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let licence = crate::rif::build("EP0177-PCSB01007_00-SELFTEST", [0x5A; 16]);
        let extracted = package
            .extract(&out, Some(&licence), None, |_, _| {})
            .expect("should extract");
        assert_eq!(extracted.files, 4, "three entries + work.bin");
        for (name, body) in files {
            let got = std::fs::read(out.join(name)).expect("file should be readable");
            assert_eq!(got, body, "{name}");
        }
        assert!(out.join("sce_sys/package/work.bin").is_file());

        std::fs::remove_dir_all(&out).ok();
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn only_extracts_the_requested_prefix() {
        let files: [(&str, &[u8]); 2] =
            [("eboot.bin", b"SCE\0x"), ("rom/data.psarc", b"psarc-bytes")];
        let path = write_temp("only.pkg", &build_package(&files, 2));
        let mut package = Pkg::open(&path).expect("should open");
        let out = std::env::temp_dir().join(format!("divax-pkg-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);

        let report = package
            .extract(&out, None, Some("rom/"), |_, _| {})
            .expect("should extract");
        assert_eq!(report.files, 1);
        assert_eq!(report.skipped, 1);
        assert!(!out.join("eboot.bin").exists());
        assert!(out.join("rom/data.psarc").is_file());

        std::fs::remove_dir_all(&out).ok();
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn refuses_an_unknown_key_revision() {
        let files: [(&str, &[u8]); 1] = [("eboot.bin", b"SCE\0x")];
        let mut bytes = build_package(&files, 2);
        bytes[DATA_TYPE2_OFFSET + 3] = 1; // revision 1 never shipped
        let path = write_temp("badkey.pkg", &bytes);
        assert!(matches!(Pkg::open(&path), Err(Error::Pkg(_))));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn refuses_a_truncated_package() {
        let files: [(&str, &[u8]); 1] = [("eboot.bin", b"SCE\0x")];
        let bytes = build_package(&files, 4);
        let path = write_temp("short.pkg", &bytes[..bytes.len() / 2]);
        assert!(matches!(Pkg::open(&path), Err(Error::Pkg(_))));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn refuses_a_foreign_file() {
        let path = write_temp("notapkg.pkg", b"this is not a package at all");
        assert!(matches!(Pkg::open(&path), Err(Error::Pkg(_))));
        std::fs::remove_file(&path).ok();
    }
}
