//! PFS — the protected file system inside an extracted Vita game.
//!
//! After the PKG layer is gone, the tree is still a PFS image:
//!
//! - `sce_pfs/files.db` is a hash-tree-protected B-tree naming every file and directory;
//! - `sce_pfs/unicv.db` holds one HMAC-SHA1 per 32 KiB sector, but **no filenames** — only a page
//!   position per table, which is the salt its keys are derived from;
//! - the file bodies sit next to them, each 32 KiB sector AES-128-CBC-encrypted.
//!
//! Every key comes from the title's klicensee, never stored anywhere. The CBC key is not the derived
//! key itself but that key through one more fixed AES-ECB *decrypt* — the step the Vita's F00D
//! secure processor used to perform in hardware, and which needs no console to reproduce.
//!
//! Because `unicv.db` has no names, tables are matched to files the way the reference tools do it:
//! for each table, derive the secret its position implies, HMAC that file's first sector, and find
//! the file whose first sector hashes to the stored value. A wrong klicensee therefore fails the
//! files.db header check first, and a mismatch anywhere else fails a per-sector ICV.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use aes::Aes128;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use hmac::{Hmac, Mac};
use sha1::Sha1;

use crate::{Error, Result};

type HmacSha1 = Hmac<Sha1>;

/// Fixed key material from psvpfsparser's `PfsKeys.cpp`; see `THIRD_PARTY.md` in the Nativ checkout.
const HMAC_KEY0: [u8; 20] = [
    0xE4, 0x62, 0x25, 0x8B, 0x1F, 0x31, 0x21, 0x56, 0x07, 0x45, 0xDB, 0x62, 0xB1, 0x43, 0x67, 0x23,
    0xD2, 0xBF, 0x80, 0xFE,
];
const HMAC_KEY1: [u8; 20] = [
    0xAF, 0xE6, 0x56, 0xBB, 0x3C, 0x17, 0x25, 0x6A, 0x3C, 0x80, 0x9F, 0x6E, 0x9B, 0xF1, 0x9F, 0xDD,
    0x5A, 0x38, 0x85, 0x43,
];
const IV0: [u8; 16] = [
    0x74, 0xD2, 0x0C, 0xC3, 0x98, 0x81, 0xC2, 0x13, 0xEE, 0x77, 0x0B, 0x10, 0x10, 0xE4, 0xBE, 0xA7,
];
/// The F00D "native" key wrap: one AES-128-ECB decrypt under this constant.
const CONTRACT_KEY0: [u8; 16] = [
    0xE1, 0x22, 0x13, 0xB4, 0x80, 0x16, 0xB0, 0xE9, 0x9A, 0xB8, 0x1F, 0x8E, 0xC0, 0x2A, 0xD4, 0xA2,
];

const PAGE_SIZE: usize = 0x400;
/// Sector size for PFS file bodies.
pub const FILE_SECTOR_SIZE: usize = 0x8000;
const SIG_SIZE: usize = 0x14;
const MAX_FILES_IN_BLOCK: usize = 9;
const HASHES_OFFSET: usize = 824;
const FILES_DB_MAGIC: &[u8; 8] = b"SCENGPFS";
const UNICV_MAGIC: &[u8; 8] = b"SCEIRODB";
const IFTBL_MAGIC: &[u8; 8] = b"SCEIFTBL";

// files.db attribute bits.
const ATTR_RO: u32 = 0x0001;
const ATTR_SYS1: u32 = 0x0002;
const ATTR_SYS2: u32 = 0x0004;
const ATTR_AC: u32 = 0x1000;
const ATTR_NENC: u32 = 0x4000;
const ATTR_DIR: u32 = 0x8000;

const FT_NORMAL_FILE: u32 = ATTR_RO;
const FT_NORMAL_DIR: u32 = ATTR_DIR;
const FT_SYS_DIR: u32 = ATTR_DIR | ATTR_SYS1 | ATTR_SYS2;
const FT_UNENC_SYS_RW: u32 = ATTR_NENC | ATTR_SYS1 | ATTR_SYS2;
const FT_ENC_SYS_RW: u32 = ATTR_SYS1 | ATTR_SYS2;
const FT_UNENC_SYS_RO: u32 = ATTR_NENC | ATTR_SYS1 | ATTR_SYS2 | ATTR_RO;
const FT_ENC_SYS_RO: u32 = ATTR_SYS1 | ATTR_SYS2 | ATTR_RO;
const FT_ACID_DIR: u32 = ATTR_DIR | ATTR_AC | ATTR_SYS2;

/// How a PFS member is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberKind {
    Dir,
    /// AES-CBC encrypted, with an ICV per sector.
    Encrypted,
    /// Stored in the clear, but still covered by the per-sector ICV.
    Unencrypted,
}

/// One file or directory named by `files.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PfsEntry {
    /// Path relative to the content root, `/`-separated.
    pub path: String,
    pub kind: MemberKind,
    pub size: u64,
}

/// A parsed `files.db`.
#[derive(Debug, Clone)]
pub struct FilesDb {
    pub version: u32,
    pub files_salt: u32,
    pub image_spec: u16,
    pub entries: Vec<PfsEntry>,
}

/// One per-file table in `unicv.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnicvTable {
    /// Page position that doubles as the key salt.
    pub icv_salt: u32,
    pub version: u32,
    pub num_sectors: u32,
    pub signatures: Vec<[u8; 20]>,
    pub dbseed: Option<[u8; 20]>,
}

/// What a tree decryption did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PfsReport {
    pub decrypted: usize,
    pub copied: usize,
    pub empty: usize,
    pub dirs: usize,
    pub bytes: u64,
}

fn hmac(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut mac = <HmacSha1 as Mac>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// The F00D key wrap: AES-128-ECB decrypt under one fixed constant.
fn f00d_unwrap(key: &[u8; 16]) -> [u8; 16] {
    let cipher = Aes128::new_from_slice(&CONTRACT_KEY0).expect("16 bytes");
    let mut block = *key;
    cipher.decrypt_block((&mut block).into());
    block
}

/// AES-128-CBC with ciphertext stealing. `encrypt == false` decrypts.
fn cbc_cts(key: &[u8; 16], iv: &[u8; 16], data: &[u8], encrypt: bool) -> Vec<u8> {
    let cipher = Aes128::new_from_slice(key).expect("16 bytes");
    let full = data.len() & !15;
    let mut out = Vec::with_capacity(data.len());
    let mut chain = *iv;

    for chunk in data[..full].chunks(16) {
        let mut block = [0u8; 16];
        block.copy_from_slice(chunk);
        if encrypt {
            let mut work = block;
            for i in 0..16 {
                work[i] ^= chain[i];
            }
            cipher.encrypt_block((&mut work).into());
            out.extend_from_slice(&work);
            chain = work;
        } else {
            let mut work = block;
            cipher.decrypt_block((&mut work).into());
            for i in 0..16 {
                work[i] ^= chain[i];
            }
            out.extend_from_slice(&work);
            chain = block;
        }
    }

    let tail = data.len() - full;
    if tail > 0 {
        let mut mask = chain;
        cipher.encrypt_block((&mut mask).into());
        for i in 0..tail {
            out.push(data[full + i] ^ mask[i]);
        }
    }
    out
}

fn salt_message(files_salt: u32, icv_salt: u32) -> Vec<u8> {
    if files_salt == 0 {
        icv_salt.to_le_bytes().to_vec()
    } else {
        let mut message = Vec::with_capacity(8);
        message.extend_from_slice(&files_salt.to_le_bytes());
        message.extend_from_slice(&icv_salt.to_le_bytes());
        message
    }
}

/// The 20-byte `secret` every ICV in this image is keyed by.
fn derive_secret(klicensee: &[u8; 16], files_salt: u32, icv_salt: u32) -> [u8; 20] {
    let combo = hmac(&HMAC_KEY1, &salt_message(files_salt, icv_salt));
    let drv_key = f00d_unwrap(klicensee);
    let derived = cbc_cts(&drv_key, &IV0, &combo, true);
    let mut secret = [0u8; 20];
    secret.copy_from_slice(&derived[..20]);
    secret
}

/// The file-body decryption key and the CBC IV tweak key.
fn derive_file_keys(
    klicensee: &[u8; 16],
    files_salt: u32,
    icv_salt: u32,
    dbseed: Option<&[u8; 20]>,
) -> ([u8; 16], [u8; 16]) {
    let material = match dbseed {
        Some(seed) => hmac(&HMAC_KEY0, seed)[..16].to_vec(),
        None => hmac(&HMAC_KEY0, &salt_message(files_salt, icv_salt))[..16].to_vec(),
    };
    let mut tweak = [0u8; 16];
    tweak.copy_from_slice(&material);
    (*klicensee, tweak)
}

fn le_u32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

fn le_u64(data: &[u8], at: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data[at..at + 8]);
    u64::from_le_bytes(bytes)
}

fn classify(kind: u32) -> Result<MemberKind> {
    match kind {
        FT_NORMAL_DIR | FT_SYS_DIR | FT_ACID_DIR => Ok(MemberKind::Dir),
        FT_ENC_SYS_RW | FT_ENC_SYS_RO | FT_NORMAL_FILE => Ok(MemberKind::Encrypted),
        FT_UNENC_SYS_RW | FT_UNENC_SYS_RO => Ok(MemberKind::Unencrypted),
        other => Err(Error::Pfs(format!("unknown file type 0x{other:04X}"))),
    }
}

/// B-tree order for a 1 KiB page, as psvpfsparser computes it.
fn tree_order() -> u32 {
    let node_size = |index: u32| 0x6C * index as i64 - 0x38;
    let mut index = 1u32;
    while PAGE_SIZE as i64 > node_size(index) {
        index += 1;
    }
    if (PAGE_SIZE as i64) < node_size(index) {
        index -= 1;
    }
    index
}

struct Block {
    page: u32,
    parent: u32,
    btype: u32,
    n_files: u32,
    raw: Vec<u8>,
}

impl Block {
    fn files(&self) -> Vec<(u32, String)> {
        let mut out = Vec::new();
        let mut at = 16;
        for _ in 0..self.n_files as usize {
            let index = le_u32(&self.raw, at);
            let name = String::from_utf8_lossy(&self.raw[at + 4..at + 72])
                .trim_end_matches('\0')
                .to_string();
            out.push((index, name));
            at += 72;
        }
        out
    }

    fn infos(&self) -> Vec<(u32, u32, u64)> {
        let mut out = Vec::new();
        let mut at = 16 + MAX_FILES_IN_BLOCK * 72;
        for _ in 0..=MAX_FILES_IN_BLOCK {
            let index = le_u32(&self.raw, at);
            let kind = u32::from(u16::from_le_bytes([self.raw[at + 4], self.raw[at + 5]]));
            let size = le_u32(&self.raw, at + 8) as u64;
            out.push((index, kind, size));
            at += 16;
        }
        out
    }

    fn hash_slots(&self) -> Vec<[u8; 20]> {
        (0..=MAX_FILES_IN_BLOCK)
            .map(|slot| {
                let mut hash = [0u8; 20];
                let at = HASHES_OFFSET + slot * SIG_SIZE;
                hash.copy_from_slice(&self.raw[at..at + SIG_SIZE]);
                hash
            })
            .collect()
    }

    fn icv(&self, secret: &[u8; 20], version: u32, order: u32) -> [u8; 20] {
        if version == 5 {
            let size = (0x6C * order as usize).saturating_sub(0x3C);
            return hmac(secret, &self.raw[4..4 + size.min(PAGE_SIZE - 4)]);
        }
        let entries = self.n_files as usize + usize::from(self.btype > 0);
        let mut icv = [0u8; 20];
        for slot in self.hash_slots().iter().take(entries) {
            let mut message = Vec::with_capacity(40);
            message.extend_from_slice(&icv);
            message.extend_from_slice(slot);
            icv = hmac(secret, &message);
        }
        icv
    }
}

/// Parse and verify `sce_pfs/files.db`.
pub fn parse_files_db(data: &[u8], klicensee: &[u8; 16]) -> Result<FilesDb> {
    if data.len() < PAGE_SIZE {
        return Err(Error::Pfs("files.db is shorter than a page".into()));
    }
    if &data[..8] != FILES_DB_MAGIC {
        return Err(Error::Pfs("files.db: bad signature".into()));
    }
    let version = le_u32(data, 8);
    let image_spec = u16::from_le_bytes([data[12], data[13]]);
    let key_id = u16::from_le_bytes([data[14], data[15]]);
    let page_size = le_u32(data, 16);
    let bt_order = le_u32(data, 20);
    let root_page = le_u32(data, 24);
    let files_salt = le_u32(data, 28);
    let unk6 = le_u64(data, 32);
    let tail_size = le_u64(data, 40);

    if !(3..=5).contains(&version) {
        return Err(Error::Pfs(format!(
            "files.db: unexpected version {version}"
        )));
    }
    if !matches!(image_spec, 1 | 4) {
        return Err(Error::Pfs(format!(
            "files.db: unsupported image_spec {image_spec} (gamedata/acid_dir)"
        )));
    }
    if key_id != 0 {
        return Err(Error::Pfs("files.db: unexpected key_id".into()));
    }
    if page_size != PAGE_SIZE as u32 || bt_order != 0xA {
        return Err(Error::Pfs(
            "files.db: unexpected page size or tree layout".into(),
        ));
    }
    if unk6 != u64::MAX {
        return Err(Error::Pfs("files.db: unexpected header field".into()));
    }
    if data[608..PAGE_SIZE].iter().any(|b| *b != 0) {
        return Err(Error::Pfs("files.db: header padding is not zero".into()));
    }
    if tail_size != (data.len() - PAGE_SIZE) as u64 {
        return Err(Error::Pfs(
            "files.db: the header's tailSize does not match the file size".into(),
        ));
    }

    let mut root_icv = [0u8; 20];
    root_icv.copy_from_slice(&data[56..76]);
    let mut header_icv = [0u8; 20];
    header_icv.copy_from_slice(&data[76..96]);

    let secret = derive_secret(klicensee, files_salt, 0);
    let mut signed = data[..0x160].to_vec();
    signed[76..96].fill(0);
    signed[96..352].fill(0);
    if hmac(&secret, &signed) != header_icv {
        return Err(Error::Pfs(
            "files.db: invalid header signature — the klicensee may be wrong".into(),
        ));
    }

    // Pages.
    let mut blocks: HashMap<u32, Block> = HashMap::new();
    let mut position = PAGE_SIZE;
    while position < data.len() {
        let page = &data[position..position + PAGE_SIZE];
        let parent = le_u32(page, 0);
        let btype = le_u32(page, 4);
        let n_files = le_u32(page, 8);
        if btype > 1 {
            return Err(Error::Pfs(format!(
                "files.db: invalid block type {btype} at {position}"
            )));
        }
        if n_files as usize > MAX_FILES_IN_BLOCK {
            return Err(Error::Pfs(
                "files.db: file count exceeds the block limit".into(),
            ));
        }
        let page_number = (position - PAGE_SIZE) / PAGE_SIZE;
        blocks.insert(
            page_number as u32,
            Block {
                page: page_number as u32,
                parent,
                btype,
                n_files,
                raw: page.to_vec(),
            },
        );
        position += PAGE_SIZE;
    }

    let order = tree_order();

    // Hash-tree walk: every child's ICV must appear in its parent's table.
    let mut children_of: HashMap<u32, Vec<u32>> = HashMap::new();
    for block in blocks.values() {
        children_of
            .entry(block.parent)
            .or_default()
            .push(block.page);
    }
    let mut pending = vec![root_page];
    let mut visited = 0usize;
    while let Some(page) = pending.pop() {
        visited += 1;
        if visited > blocks.len() + 1 {
            return Err(Error::Pfs("files.db: the tree has a cycle".into()));
        }
        let Some(parent) = blocks.get(&page) else {
            return Err(Error::Pfs(format!(
                "files.db: page {page} is not in the tree"
            )));
        };
        let slots = parent.hash_slots();
        let usable = parent.n_files as usize + usize::from(parent.btype > 0);
        for child_page in children_of.get(&page).cloned().unwrap_or_default() {
            let child = &blocks[&child_page];
            let icv = child.icv(&secret, version, order);
            if !slots[..usable].contains(&icv) {
                return Err(Error::Pfs(format!(
                    "files.db: tree digest mismatch at page {child_page} (wrong klicensee or a bad dump)"
                )));
            }
            pending.push(child_page);
        }
    }

    let root = blocks
        .get(&root_page)
        .ok_or_else(|| Error::Pfs("files.db: root page not found".into()))?;
    if root.icv(&secret, version, order) != root_icv {
        return Err(Error::Pfs(
            "files.db: invalid root digest — the klicensee may be wrong".into(),
        ));
    }

    // Flatten the leaves: an inner node's info slots are child links, not files.
    let mut has_children = std::collections::HashSet::new();
    for block in blocks.values() {
        has_children.insert(block.parent);
    }
    let mut flat: HashMap<u32, (u32, String, u32, u64)> = HashMap::new();
    for block in blocks.values() {
        if has_children.contains(&block.page) {
            continue;
        }
        let files = block.files();
        let infos = block.infos();
        for (index, (parent_index, name)) in files.iter().enumerate() {
            let (idx, kind, size) = infos[index];
            if idx == u32::MAX {
                continue;
            }
            flat.insert(idx, (*parent_index, name.clone(), kind, size));
        }
    }

    let mut entries = Vec::with_capacity(flat.len());
    for (idx, (_, name, kind, size)) in flat.iter() {
        let mut parts = Vec::new();
        let mut current = *idx;
        let mut seen = std::collections::HashSet::new();
        loop {
            if current == 0 {
                break;
            }
            if !seen.insert(current) {
                return Err(Error::Pfs("files.db: circular directory chain".into()));
            }
            let Some((parent_index, part_name, _, _)) = flat.get(&current) else {
                return Err(Error::Pfs(format!(
                    "files.db: directory {current} is missing"
                )));
            };
            parts.push(part_name.clone());
            current = *parent_index;
        }
        parts.reverse();
        if parts.is_empty() {
            parts.push(name.clone());
        }
        entries.push(PfsEntry {
            path: parts.join("/"),
            kind: classify(*kind)?,
            size: *size,
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(FilesDb {
        version,
        files_salt,
        image_spec,
        entries,
    })
}

/// Parse `sce_pfs/unicv.db` into one table per file.
pub fn parse_unicv_db(data: &[u8]) -> Result<Vec<UnicvTable>> {
    if data.len() < PAGE_SIZE {
        return Err(Error::Pfs("unicv.db is shorter than a page".into()));
    }
    if &data[..8] != UNICV_MAGIC {
        return Err(Error::Pfs("unicv.db: bad signature".into()));
    }
    let block_size = le_u32(data, 12);
    let unk2 = le_u32(data, 16);
    let unk3 = le_u32(data, 20);
    let data_size = le_u64(data, 24);
    if block_size != PAGE_SIZE as u32 || unk2 != u32::MAX || unk3 != u32::MAX {
        return Err(Error::Pfs("unicv.db: unexpected header fields".into()));
    }
    if data.len() as u64 != data_size + PAGE_SIZE as u64 {
        return Err(Error::Pfs(
            "unicv.db: dataSize does not match the file size".into(),
        ));
    }
    if !data_size.is_multiple_of(PAGE_SIZE as u64) {
        return Err(Error::Pfs(
            "unicv.db: the data region is not whole pages".into(),
        ));
    }

    let bin_tree_max = (PAGE_SIZE - 16) / SIG_SIZE;
    let mut tables = Vec::new();
    let mut position = PAGE_SIZE;
    while position < data.len() {
        let page = &data[position..position + PAGE_SIZE];
        if page.iter().all(|b| *b == 0) {
            position += PAGE_SIZE;
            continue;
        }
        if &page[..8] != IFTBL_MAGIC {
            return Err(Error::Pfs(format!(
                "unicv.db: expected SCEIFTBL at {position}"
            )));
        }
        let version = le_u32(page, 8);
        let page_size = le_u32(page, 12);
        let bt_max = le_u32(page, 16);
        let num_sectors = le_u32(page, 20);
        let sector_size = le_u32(page, 24);
        if page_size != PAGE_SIZE as u32
            || bt_max as usize != bin_tree_max
            || sector_size as usize != FILE_SECTOR_SIZE
        {
            return Err(Error::Pfs("unicv.db: unexpected SCEIFTBL fields".into()));
        }
        if !matches!(version, 1 | 2) {
            return Err(Error::Pfs(format!(
                "unicv.db: unexpected table version {version}"
            )));
        }
        // `padding` is four zero bytes; `data1` and `dbseed` that follow are real key material.
        if page[28..32].iter().any(|b| *b != 0) || page[72..PAGE_SIZE].iter().any(|b| *b != 0) {
            return Err(Error::Pfs("unicv.db: table padding is not zero".into()));
        }
        let mut dbseed = [0u8; 20];
        dbseed.copy_from_slice(&page[52..72]);

        let icv_salt = (position / PAGE_SIZE) as u32;
        position += PAGE_SIZE;

        let mut signatures = Vec::with_capacity(num_sectors as usize);
        let mut remaining = num_sectors as usize;
        while remaining > 0 {
            let table_page = &data[position..position + PAGE_SIZE];
            let bin_tree_size = le_u32(table_page, 0);
            let sig_size = le_u32(table_page, 4);
            let count = le_u32(table_page, 8) as usize;
            let padding = le_u32(table_page, 12);
            let expected = remaining.min(bin_tree_max);
            if sig_size as usize != SIG_SIZE
                || padding != 0
                || bin_tree_size as usize != bin_tree_max * SIG_SIZE + 16
                || count != expected
            {
                return Err(Error::Pfs("unicv.db: bad signature table header".into()));
            }
            let mut at = 16;
            for _ in 0..count {
                let mut signature = [0u8; 20];
                signature.copy_from_slice(&table_page[at..at + SIG_SIZE]);
                signatures.push(signature);
                at += SIG_SIZE;
            }
            if table_page[at..].iter().any(|b| *b != 0) {
                return Err(Error::Pfs(
                    "unicv.db: signature table padding is not zero".into(),
                ));
            }
            position += PAGE_SIZE;
            remaining -= count;
        }

        tables.push(UnicvTable {
            icv_salt,
            version,
            num_sectors,
            signatures,
            dbseed: (version == 2).then_some(dbseed),
        });
    }
    Ok(tables)
}

/// Decrypt (or copy) one PFS member, verifying every sector's ICV on the way.
fn decrypt_member(
    content: &[u8],
    table: &UnicvTable,
    klicensee: &[u8; 16],
    files_salt: u32,
) -> Result<Vec<u8>> {
    let (dec_key, tweak_key) =
        derive_file_keys(klicensee, files_salt, table.icv_salt, table.dbseed.as_ref());
    let secret = derive_secret(klicensee, files_salt, table.icv_salt);
    let drv_key = f00d_unwrap(&dec_key);

    let sectors = content.len().div_ceil(FILE_SECTOR_SIZE);
    if sectors != table.num_sectors as usize {
        return Err(Error::Pfs(format!(
            "unicv.db: the table says {} sectors, the file has {sectors}",
            table.num_sectors
        )));
    }

    let mut out = Vec::with_capacity(content.len());
    for (index, chunk) in content.chunks(FILE_SECTOR_SIZE).enumerate() {
        let sector_key = hmac(&secret, &(index as u32).to_le_bytes());
        if hmac(&sector_key, chunk) != table.signatures[index] {
            return Err(Error::Pfs(format!(
                "ICV mismatch at sector {index} — wrong klicensee or corrupt data"
            )));
        }
        let mut iv = [0u8; 16];
        let tweak = (FILE_SECTOR_SIZE as u64 * index as u64).to_le_bytes();
        iv[..8].copy_from_slice(&tweak);
        for i in 0..16 {
            iv[i] ^= tweak_key[i];
        }
        out.extend_from_slice(&cbc_cts(&drv_key, &iv, chunk, false));
    }
    Ok(out)
}

/// Decrypt a whole PFS image into `out_dir`.
///
/// `root` is a tree holding `sce_pfs/{files.db,unicv.db}` and the encrypted members beside them —
/// exactly what the PKG layer produces.
pub fn decrypt_tree(root: &Path, out_dir: &Path, klicensee: &[u8; 16]) -> Result<PfsReport> {
    let files_db_path = root.join("sce_pfs").join("files.db");
    let unicv_path = root.join("sce_pfs").join("unicv.db");
    let files_db = fs::read(&files_db_path).map_err(|error| Error::io(&files_db_path, error))?;
    let unicv = fs::read(&unicv_path).map_err(|error| Error::io(&unicv_path, error))?;

    let db = parse_files_db(&files_db, klicensee)?;
    let tables = parse_unicv_db(&unicv)?;

    let mut real: Vec<(String, PathBuf)> = Vec::new();
    collect_files(root, root, &mut real)?;
    let mut first_sectors: Vec<(String, Vec<u8>)> = Vec::new();
    for (relative, absolute) in &real {
        let bytes = fs::read(absolute).map_err(|error| Error::io(absolute, error))?;
        let head = bytes[..bytes.len().min(FILE_SECTOR_SIZE)].to_vec();
        first_sectors.push((relative.clone(), head));
    }

    // Match tables to files by hashing each candidate's first sector.
    let mut unmatched: Vec<usize> = (0..first_sectors.len()).collect();
    let mut by_path: HashMap<String, &UnicvTable> = HashMap::new();
    for table in &tables {
        if table.num_sectors == 0 || table.signatures.is_empty() {
            continue;
        }
        let secret = derive_secret(klicensee, db.files_salt, table.icv_salt);
        let signature_key = hmac(&secret, &0u32.to_le_bytes());
        let target = table.signatures[0];
        let Some(position) = unmatched
            .iter()
            .position(|&index| hmac(&signature_key, &first_sectors[index].1) == target)
        else {
            return Err(Error::Pfs(format!(
                "unicv.db: no file matches the table at {} — the klicensee may be wrong",
                table.icv_salt
            )));
        };
        let index = unmatched.remove(position);
        by_path.insert(first_sectors[index].0.clone(), table);
    }

    fs::create_dir_all(out_dir).map_err(|error| Error::io(out_dir, error))?;
    let mut report = PfsReport::default();

    for entry in &db.entries {
        let destination = safe_join(out_dir, &entry.path)?;
        match entry.kind {
            MemberKind::Dir => {
                fs::create_dir_all(&destination).map_err(|error| Error::io(&destination, error))?;
                report.dirs += 1;
            }
            MemberKind::Encrypted | MemberKind::Unencrypted => {
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent).map_err(|error| Error::io(parent, error))?;
                }
                if entry.size == 0 {
                    fs::write(&destination, b"").map_err(|error| Error::io(&destination, error))?;
                    report.empty += 1;
                    continue;
                }
                let source = real
                    .iter()
                    .find(|(relative, _)| *relative == entry.path)
                    .map(|(_, absolute)| absolute.clone())
                    .ok_or_else(|| {
                        Error::Pfs(format!(
                            "files.db lists {} but the file is not on disk",
                            entry.path
                        ))
                    })?;
                let content = fs::read(&source).map_err(|error| Error::io(&source, error))?;
                let table = by_path.get(&entry.path).ok_or_else(|| {
                    Error::Pfs(format!("no unicv.db table matched {}", entry.path))
                })?;

                let plain = if entry.kind == MemberKind::Encrypted {
                    decrypt_member(&content, table, klicensee, db.files_salt)?
                } else {
                    verify_unencrypted(&content, table, klicensee, db.files_salt)?;
                    content
                };
                let take = (entry.size as usize).min(plain.len());
                fs::write(&destination, &plain[..take])
                    .map_err(|error| Error::io(&destination, error))?;
                report.bytes += take as u64;
                if entry.kind == MemberKind::Encrypted {
                    report.decrypted += 1;
                } else {
                    report.copied += 1;
                }
            }
        }
    }

    Ok(report)
}

/// Verify the ICVs of a member that is stored in the clear.
fn verify_unencrypted(
    content: &[u8],
    table: &UnicvTable,
    klicensee: &[u8; 16],
    files_salt: u32,
) -> Result<()> {
    let secret = derive_secret(klicensee, files_salt, table.icv_salt);
    let sectors = content.len().div_ceil(FILE_SECTOR_SIZE);
    if sectors != table.num_sectors as usize {
        return Err(Error::Pfs("unicv.db: sector count mismatch".into()));
    }
    for (index, chunk) in content.chunks(FILE_SECTOR_SIZE).enumerate() {
        let sector_key = hmac(&secret, &(index as u32).to_le_bytes());
        if hmac(&sector_key, chunk) != table.signatures[index] {
            return Err(Error::Pfs(format!(
                "ICV mismatch at sector {index} (unencrypted member)"
            )));
        }
    }
    Ok(())
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let entries = fs::read_dir(dir).map_err(|error| Error::io(dir, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| Error::io(dir, error))?;
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .map_err(|_| Error::Pfs("path escapes the root".into()))?
            .to_string_lossy()
            .replace('\\', "/");
        if entry
            .file_type()
            .map_err(|error| Error::io(&path, error))?
            .is_dir()
        {
            if relative == "sce_pfs" || relative == "sce_sys/package" {
                continue;
            }
            collect_files(root, &path, out)?;
        } else {
            out.push((relative, path));
        }
    }
    Ok(())
}

fn safe_join(root: &Path, name: &str) -> Result<PathBuf> {
    let mut out = root.to_path_buf();
    for part in name.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(Error::Pfs(format!("unsafe path component {name:?}")));
        }
        out.push(part);
    }
    Ok(out)
}

/// True when a directory looks like an extracted-but-still-PFS tree.
pub fn is_pfs_image(root: &Path) -> bool {
    root.join("sce_pfs").join("files.db").is_file()
        && root.join("sce_pfs").join("unicv.db").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cbc_cts_round_trips_at_every_length() {
        let key = [7u8; 16];
        let iv = [3u8; 16];
        for length in [0usize, 1, 5, 15, 16, 17, 31, 32, 33, 100] {
            let plain: Vec<u8> = (0..length).map(|i| (i * 7 + 1) as u8).collect();
            let encrypted = cbc_cts(&key, &iv, &plain, true);
            assert_eq!(encrypted.len(), plain.len(), "length {length}");
            let decrypted = cbc_cts(&key, &iv, &encrypted, false);
            assert_eq!(decrypted, plain, "length {length}");
        }
    }

    #[test]
    fn tree_order_matches_the_reference() {
        assert_eq!(tree_order(), 10);
    }

    #[test]
    fn f00d_wrap_is_a_permutation() {
        let first = f00d_unwrap(&[1u8; 16]);
        let second = f00d_unwrap(&[2u8; 16]);
        assert_ne!(first, second);
        assert_ne!(first, [1u8; 16]);
    }

    #[test]
    fn salts_change_the_derived_secret() {
        let key = [9u8; 16];
        assert_ne!(derive_secret(&key, 0, 1), derive_secret(&key, 0, 2));
        assert_ne!(derive_secret(&key, 0x10, 1), derive_secret(&key, 0x20, 1));
    }

    #[test]
    fn rejects_a_files_db_without_the_magic() {
        let data = vec![0u8; PAGE_SIZE];
        assert!(matches!(
            parse_files_db(&data, &[0u8; 16]),
            Err(Error::Pfs(_))
        ));
    }

    #[test]
    fn rejects_a_unicv_db_without_the_magic() {
        let data = vec![0u8; PAGE_SIZE];
        assert!(matches!(parse_unicv_db(&data), Err(Error::Pfs(_))));
    }
}
