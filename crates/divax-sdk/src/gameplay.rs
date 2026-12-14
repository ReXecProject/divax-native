//! Gameplay events, timing judgement windows, and runtime state snapshots exposed to mods.

use serde::{Deserialize, Serialize};

/// Hit timing judgement matching Project DIVA-style rhythm timing windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Judgement {
    Cool,
    Good,
    Safe,
    Sad,
    Worst,
}

impl Judgement {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cool => "COOL",
            Self::Good => "GOOD",
            Self::Safe => "FINE",
            Self::Sad => "SAD",
            Self::Worst => "WORST",
        }
    }

    pub fn base_points(self) -> u64 {
        match self {
            Self::Cool => 500,
            Self::Good => 300,
            Self::Safe => 100,
            Self::Sad => 50,
            Self::Worst => 0,
        }
    }

    pub fn keeps_combo(self) -> bool {
        matches!(self, Self::Cool | Self::Good)
    }

    pub fn health_delta(self) -> f32 {
        match self {
            Self::Cool => 0.025,
            Self::Good => 0.015,
            Self::Safe => 0.0,
            Self::Sad => -0.04,
            Self::Worst => -0.08,
        }
    }

    pub fn color_rgb(self) -> [u8; 3] {
        match self {
            Self::Cool => [94, 240, 224],
            Self::Good => [252, 220, 96],
            Self::Safe => [130, 228, 130],
            Self::Sad => [136, 160, 240],
            Self::Worst => [244, 92, 92],
        }
    }
}

/// Evaluate hit timing error in seconds against timing windows.
pub fn judge_timing_error(abs_delta_secs: f64) -> Option<Judgement> {
    if abs_delta_secs <= 0.040 {
        Some(Judgement::Cool)
    } else if abs_delta_secs <= 0.080 {
        Some(Judgement::Good)
    } else if abs_delta_secs <= 0.120 {
        Some(Judgement::Safe)
    } else if abs_delta_secs <= 0.160 {
        Some(Judgement::Sad)
    } else if abs_delta_secs <= 0.210 {
        Some(Judgement::Worst)
    } else {
        None
    }
}

/// Events broadcast to loaded `DivaXMod` plugins.
#[derive(Debug, Clone)]
pub enum GameplayEvent {
    SongStarted { song_id: String, difficulty: String },
    SongEnded { song_id: String, score: u64, max_combo: u32 },
    NoteJudged { kind: String, judgement: Judgement, delta_ms: f64, combo: u32 },
    FrameTick { frame: u64, dt_secs: f32 },
    SceneEntered(String),
    SceneExited(String),
}

/// Read-only view of the active gameplay state for plugins.
#[derive(Debug, Clone, Default)]
pub struct GameplaySnapshot {
    pub active_song: Option<String>,
    pub elapsed_secs: f64,
    pub score: u64,
    pub combo: u32,
    pub health: f32,
    pub notes_remaining: usize,
}
