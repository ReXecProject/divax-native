//! Virtual file system overlays, in-memory virtual files, and guest text/byte patchers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// An in-memory file injected into the virtual file system.
#[derive(Debug, Clone)]
pub struct VirtualFile {
    pub guest_path: String,
    pub bytes: Vec<u8>,
}

/// A binary or text replacement applied when reading guest read-only assets.
#[derive(Debug, Clone)]
pub enum VfsPatch {
    Exact { from: Vec<u8>, to: Vec<u8> },
    LengthPreservingText { from: String, to: String },
}

/// Resolution result for a guest `app0:` path lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VfsOverride {
    Disk(PathBuf),
    Bytes(Vec<u8>),
}

/// Normalizes a Vita guest path (`app0:/foo\bar` -> `foo/bar`).
pub fn normalize_guest_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_dev = trimmed
        .strip_prefix("app0:")
        .or_else(|| trimmed.strip_prefix("APP0:"))
        .unwrap_or(trimmed);
    without_dev
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_string()
}

/// Holds prioritized mod asset roots, virtual files, and active byte/text patchers.
#[derive(Debug, Default, Clone)]
pub struct VfsOverlay {
    /// Ordered highest priority first.
    roots: Vec<PathBuf>,
    virtual_files: HashMap<String, Vec<u8>>,
    patches: Vec<VfsPatch>,
    cross_save_menu_patch: bool,
}

impl VfsOverlay {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enable_cross_save_menu_patch(&mut self, enabled: bool) {
        self.cross_save_menu_patch = enabled;
    }

    pub fn push_root(&mut self, dir: impl Into<PathBuf>) {
        let dir = dir.into();
        if dir.is_dir() {
            self.roots.push(dir);
        }
    }

    pub fn insert_virtual_file(&mut self, guest_path: &str, bytes: Vec<u8>) {
        self.virtual_files
            .insert(normalize_guest_path(guest_path), bytes);
    }

    pub fn add_patch(&mut self, patch: VfsPatch) {
        self.patches.push(patch);
    }

    /// Resolve a guest path (`app0:...` or relative path) to an overlay file or virtual buffer.
    pub fn resolve(&self, guest_path: &str) -> Option<VfsOverride> {
        let norm = normalize_guest_path(guest_path);
        if norm.is_empty() {
            return None;
        }
        if let Some(bytes) = self.virtual_files.get(&norm) {
            return Some(VfsOverride::Bytes(bytes.clone()));
        }
        for root in &self.roots {
            let candidate = safe_join(root, &norm)?;
            if candidate.is_file() {
                return Some(VfsOverride::Disk(candidate));
            }
        }
        None
    }

    /// Apply registered patches (including the built-in Cross-Save -> Custom Song menu label
    /// rewrite) to bytes read from a guest file.
    pub fn patch_bytes(&self, guest_path: &str, data: &mut Vec<u8>) -> usize {
        let mut count = 0usize;
        if self.cross_save_menu_patch && should_patch_menu_strings(guest_path) {
            count += apply_cross_save_text_patch(data);
        }
        for patch in &self.patches {
            match patch {
                VfsPatch::Exact { from, to } => {
                    count += replace_all_exact(data, from, to);
                }
                VfsPatch::LengthPreservingText { from, to } => {
                    count += replace_length_preserving(data, from.as_bytes(), to.as_bytes());
                }
            }
        }
        count
    }
}

fn safe_join(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(seg) => out.push(seg),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

fn should_patch_menu_strings(guest_path: &str) -> bool {
    let lower = normalize_guest_path(guest_path).to_ascii_lowercase();
    lower.ends_with(".str")
        || lower.ends_with(".txt")
        || lower.ends_with(".farc")
        || lower.ends_with(".bin")
        || lower.ends_with(".xml")
        || lower.ends_with(".json")
        || lower.ends_with(".toml")
        || lower.contains("menu")
        || lower.contains("lang")
        || lower.contains("str")
}

/// Rewrites Cross-Save menu labels into Custom Song labels while preserving exact byte length
/// so binary string tables keep valid offsets.
pub fn apply_cross_save_text_patch(data: &mut Vec<u8>) -> usize {
    let mut edits = 0usize;
    // UTF-8 / ASCII pairs padded with spaces when needed to preserve byte length.
    const PAIRS: [(&[u8], &[u8]); 5] = [
        (b"Cross-Save", b"CustomSong"),
        (b"CROSS-SAVE", b"CUSTOMSONG"),
        (b"Cross Save", b"CustomSong"),
        (b"CROSS SAVE", b"CUSTOMSONG"),
        (b"cross-save", b"customsong"),
    ];
    for (from, to) in PAIRS {
        edits += replace_length_preserving(data, from, to);
    }
    // UTF-16LE "Cross-Save" -> "CustomSong"
    let from_u16 = to_utf16le("Cross-Save");
    let to_u16 = to_utf16le("CustomSong");
    edits += replace_length_preserving(data, &from_u16, &to_u16);
    edits
}

fn to_utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|c| c.to_le_bytes()).collect()
}

fn replace_length_preserving(data: &mut [u8], from: &[u8], to: &[u8]) -> usize {
    if from.is_empty() || from.len() != to.len() || data.len() < from.len() {
        return 0;
    }
    let mut count = 0usize;
    let mut i = 0;
    while i + from.len() <= data.len() {
        if &data[i..i + from.len()] == from {
            data[i..i + from.len()].copy_from_slice(to);
            count += 1;
            i += from.len();
        } else {
            i += 1;
        }
    }
    count
}

fn replace_all_exact(data: &mut Vec<u8>, from: &[u8], to: &[u8]) -> usize {
    if from.is_empty() || data.len() < from.len() {
        return 0;
    }
    if from.len() == to.len() {
        return replace_length_preserving(data, from, to);
    }
    let mut count = 0usize;
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if i + from.len() <= data.len() && &data[i..i + from.len()] == from {
            out.extend_from_slice(to);
            i += from.len();
            count += 1;
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    if count > 0 {
        *data = out;
    }
    count
}
