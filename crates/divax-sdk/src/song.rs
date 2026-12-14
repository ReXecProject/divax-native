//! Custom song manifests (`song.toml`) and rhythm chart formats (`.toml` / `.json`).

use crate::audio::AudioFormat;
use crate::{Result, SdkError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Supported chart difficulties.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Difficulty {
    Easy,
    Normal,
    Hard,
    Extreme,
    ExtraExtreme,
}

impl Difficulty {
    pub fn label(self) -> &'static str {
        match self {
            Self::Easy => "EASY",
            Self::Normal => "NORMAL",
            Self::Hard => "HARD",
            Self::Extreme => "EXTREME",
            Self::ExtraExtreme => "EX EXTREME",
        }
    }
}

/// Interactive note types supported by custom charts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NoteKind {
    Triangle,
    Circle,
    Cross,
    Square,
    Star,
    DoubleStar,
    RushTriangle,
    RushCircle,
    RushCross,
    RushSquare,
}

impl NoteKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Triangle | Self::RushTriangle => "TRIANGLE",
            Self::Circle | Self::RushCircle => "CIRCLE",
            Self::Cross | Self::RushCross => "CROSS",
            Self::Square | Self::RushSquare => "SQUARE",
            Self::Star => "STAR",
            Self::DoubleStar => "DOUBLE STAR",
        }
    }

    pub fn short_glyph(self) -> &'static str {
        match self {
            Self::Triangle | Self::RushTriangle => "^",
            Self::Circle | Self::RushCircle => "O",
            Self::Cross | Self::RushCross => "X",
            Self::Square | Self::RushSquare => "[]",
            Self::Star => "*",
            Self::DoubleStar => "**",
        }
    }

    /// RGB accent colour for rendering the note in custom gameplay scenes.
    pub fn color_rgb(self) -> [u8; 3] {
        match self {
            Self::Triangle | Self::RushTriangle => [86, 224, 150],
            Self::Circle | Self::RushCircle => [246, 98, 122],
            Self::Cross | Self::RushCross => [96, 174, 248],
            Self::Square | Self::RushSquare => [236, 124, 226],
            Self::Star | Self::DoubleStar => [248, 212, 76],
        }
    }
}

/// A single rhythmic note in a custom chart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Note {
    /// Target hit time in seconds from the start of the audio track.
    pub time_secs: f64,
    pub kind: NoteKind,
    /// Normalized target screen position `0.0..=1.0`.
    #[serde(default = "default_half")]
    pub lane_x: f32,
    #[serde(default = "default_half")]
    pub lane_y: f32,
    #[serde(default)]
    pub hold_secs: f32,
    #[serde(default)]
    pub multi: bool,
}

fn default_half() -> f32 {
    0.5
}

fn default_one() -> f32 {
    1.0
}

fn default_preview_len() -> f64 {
    18.0
}

/// Chart file describing a single playable difficulty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chart {
    pub difficulty: Difficulty,
    #[serde(default = "default_one")]
    pub level: f32,
    #[serde(default)]
    pub offset_secs: f64,
    #[serde(default)]
    pub notes: Vec<Note>,
}

impl Chart {
    pub fn parse_toml(text: &str) -> Result<Self> {
        let mut chart: Self = toml::from_str(text)?;
        chart.normalize();
        Ok(chart)
    }

    pub fn parse_json(text: &str) -> Result<Self> {
        let mut chart: Self = serde_json::from_str(text)?;
        chart.normalize();
        Ok(chart)
    }

    pub fn load_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref()
        {
            Some("json") => Self::parse_json(&text),
            _ => Self::parse_toml(&text),
        }
    }

    pub fn normalize(&mut self) {
        self.notes.sort_by(|a, b| {
            a.time_secs
                .partial_cmp(&b.time_secs)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChartEntry {
    pub difficulty: Difficulty,
    pub path: String,
    #[serde(default)]
    pub level: Option<u32>,
}

/// Declarative `song.toml` descriptor for a custom track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SongManifest {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub charter: String,
    #[serde(default = "default_bpm")]
    pub bpm: f32,
    pub audio: String,
    #[serde(default)]
    pub preview_start_secs: f64,
    #[serde(default = "default_preview_len")]
    pub preview_length_secs: f64,
    #[serde(default)]
    pub background: Option<String>,
    #[serde(default)]
    pub charts: Vec<ChartEntry>,
}

fn default_bpm() -> f32 {
    120.0
}

impl SongManifest {
    pub fn parse_toml(text: &str) -> Result<Self> {
        let manifest: Self = toml::from_str(text)?;
        if manifest.id.trim().is_empty() || manifest.title.trim().is_empty() {
            return Err(SdkError::Manifest("song id and title must not be empty".into()));
        }
        if manifest.audio.trim().is_empty() {
            return Err(SdkError::Manifest("song audio path must not be empty".into()));
        }
        Ok(manifest)
    }
}

/// Validated custom song package discovered in a mod folder or standalone song folder.
#[derive(Debug, Clone)]
pub struct LoadedSong {
    pub mod_id: String,
    pub dir: PathBuf,
    pub manifest: SongManifest,
    pub audio_path: PathBuf,
    pub audio_format: AudioFormat,
    pub charts: Vec<Chart>,
}

/// Load and validate a custom song directory containing `song.toml`, an audio file (WAV/FLAC/Opus),
/// and one or more chart files.
pub fn load_song_dir(dir: &Path, mod_id: &str) -> Result<LoadedSong> {
    let manifest_path = dir.join("song.toml");
    let text = std::fs::read_to_string(&manifest_path)?;
    let manifest = SongManifest::parse_toml(&text)?;

    let audio_path = dir.join(&manifest.audio);
    if !audio_path.is_file() {
        return Err(SdkError::InvalidPath(format!(
            "audio file '{}' not found in {}",
            manifest.audio,
            dir.display()
        )));
    }
    let audio_format = AudioFormat::from_path(&audio_path).ok_or_else(|| {
        SdkError::Audio(format!(
            "unsupported custom audio format for '{}' (expected WAV, FLAC, or Opus/Ogg)",
            audio_path.display()
        ))
    })?;

    let mut charts = Vec::new();
    for entry in &manifest.charts {
        let chart_path = dir.join(&entry.path);
        if chart_path.is_file() {
            let mut chart = Chart::load_file(&chart_path)?;
            chart.difficulty = entry.difficulty;
            charts.push(chart);
        }
    }
    if charts.is_empty() {
        for ext in ["toml", "json"] {
            let fallback = dir.join(format!("chart.{ext}"));
            if fallback.is_file() {
                charts.push(Chart::load_file(&fallback)?);
                break;
            }
        }
    }
    if charts.is_empty() {
        return Err(SdkError::Manifest(format!(
            "song '{}' has no valid chart files",
            manifest.title
        )));
    }
    charts.sort_by_key(|c| c.difficulty);

    Ok(LoadedSong {
        mod_id: mod_id.to_string(),
        dir: dir.to_path_buf(),
        manifest,
        audio_path,
        audio_format,
        charts,
    })
}
