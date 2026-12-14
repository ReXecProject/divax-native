//! Mod manifest (`mod.toml`) definitions and validation.

use crate::audio::AudioFormat;
use crate::{Result, SdkError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Category of mod package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModKind {
    Song,
    Plugin,
    Scene,
    AssetPack,
    Overhaul,
}

impl ModKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Song => "Song",
            Self::Plugin => "Plugin",
            Self::Scene => "Scene",
            Self::AssetPack => "Assets",
            Self::Overhaul => "Overhaul",
        }
    }
}

/// Declarative `mod.toml` descriptor placed in `<Mods>/<mod-dir>/mod.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModManifest {
    pub id: String,
    pub name: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "default_author")]
    pub author: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_kind")]
    pub kind: ModKind,
    /// Relative path to a compiled Rust `cdylib` implementing `DivaXMod` (`declare_mod!`).
    #[serde(default)]
    pub library: Option<String>,
    /// Relative directory merged over `app0:` when the mod is enabled.
    #[serde(default)]
    pub vfs_root: Option<String>,
    /// Relative directory containing one or more `<song>/song.toml` packs.
    #[serde(default)]
    pub songs_dir: Option<String>,
    #[serde(default)]
    pub min_sdk_version: Option<u32>,
}

fn default_version() -> String {
    "1.0.0".into()
}

fn default_author() -> String {
    "Community".into()
}

fn default_kind() -> ModKind {
    ModKind::AssetPack
}

impl ModManifest {
    pub fn parse_toml(text: &str) -> Result<Self> {
        let m: Self = toml::from_str(text)?;
        if m.id.trim().is_empty() || m.name.trim().is_empty() {
            return Err(SdkError::Manifest("mod id and name must not be empty".into()));
        }
        Ok(m)
    }

    pub fn from_dir(dir: &Path) -> Result<Self> {
        let mod_toml = dir.join("mod.toml");
        if mod_toml.is_file() {
            let text = std::fs::read_to_string(&mod_toml)?;
            return Self::parse_toml(&text);
        }
        let song_toml = dir.join("song.toml");
        if song_toml.is_file() {
            let text = std::fs::read_to_string(&song_toml)?;
            let song = crate::song::SongManifest::parse_toml(&text)?;
            return Ok(Self {
                id: song.id.clone(),
                name: song.title.clone(),
                version: "1.0.0".into(),
                author: if song.artist.is_empty() {
                    if song.charter.is_empty() {
                        default_author()
                    } else {
                        song.charter
                    }
                } else {
                    song.artist
                },
                description: format!("Custom song ({:.0} BPM)", song.bpm),
                kind: ModKind::Song,
                library: None,
                vfs_root: None,
                songs_dir: Some(".".into()),
                min_sdk_version: Some(crate::DIVAX_SDK_ABI_VERSION),
            });
        }
        Err(SdkError::Manifest(format!(
            "{} contains neither mod.toml nor song.toml",
            dir.display()
        )))
    }
}

/// Summary metadata for a discovered mod (used by both runtime and launcher UI).
#[derive(Debug, Clone)]
pub struct ModEntryInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub kind: ModKind,
    pub dir: PathBuf,
    pub enabled: bool,
    pub priority: usize,
    pub audio_formats: Vec<AudioFormat>,
    pub song_count: usize,
    pub has_library: bool,
    pub has_vfs: bool,
}
