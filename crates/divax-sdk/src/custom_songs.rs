//! In-game Custom Songs browser (`CustomSongsScene`) and playable rhythm stage
//! (`CustomGameplayScene`), replacing the unplayable Vita Cross-Save menu.

use crate::audio::{decode_file, AudioClip, AudioPlayer};
use crate::canvas::{Canvas2D, Color};
use crate::gameplay::{judge_timing_error, Judgement};
use crate::scene::{Scene, SceneAction, SceneInput};
use crate::song::{Chart, LoadedSong, Note, NoteKind};
use std::sync::Arc;

const BG_PANEL: Color = Color::rgba(14, 18, 28, 232);
const BG_CARD: Color = Color::rgba(26, 33, 48, 240);
const BG_CARD_SEL: Color = Color::rgba(36, 62, 84, 248);
const ACCENT: Color = Color::rgb(57, 197, 187);
const TEXT: Color = Color::rgb(240, 244, 250);
const MUTED: Color = Color::rgb(156, 168, 188);
const BORDER: Color = Color::rgba(92, 118, 148, 180);

/// Interactive song selection menu rendered inside the game window when opening
/// the replaced "Custom Song" menu item (or pressing `F6`).
pub struct CustomSongsScene {
    songs: Vec<LoadedSong>,
    selected_song: usize,
    selected_diff: usize,
    status: String,
    preview_playing_idx: Option<usize>,
}

impl CustomSongsScene {
    pub fn new(songs: Vec<LoadedSong>) -> Self {
        let status = if songs.is_empty() {
            "NO CUSTOM SONGS FOUND IN MODS FOLDER".into()
        } else {
            "SELECT A CUSTOM SONG AND PRESS CONFIRM / ENTER".into()
        };
        Self {
            songs,
            selected_song: 0,
            selected_diff: 0,
            status,
            preview_playing_idx: None,
        }
    }

    pub fn selected_song(&self) -> Option<&LoadedSong> {
        self.songs.get(self.selected_song)
    }

    pub fn selected_chart(&self) -> Option<&Chart> {
        let song = self.selected_song()?;
        song.charts
            .get(self.selected_diff.min(song.charts.len().saturating_sub(1)))
    }

    fn start_preview(&mut self, audio: &AudioPlayer) {
        if let Some(song) = self.songs.get(self.selected_song) {
            match decode_file(&song.audio_path) {
                Ok(clip) => {
                    let clip = Arc::new(clip);
                    let start = song.manifest.preview_start_secs.max(0.0);
                    audio.play(clip, true);
                    audio.seek_secs(start);
                    self.preview_playing_idx = Some(self.selected_song);
                    self.status = format!(
                        "PREVIEW: {} [{} {} HZ]",
                        song.manifest.title,
                        song.audio_format.label(),
                        song.manifest.bpm.round()
                    );
                }
                Err(err) => {
                    audio.stop();
                    self.status = format!("AUDIO DECODE ERROR: {err}");
                }
            }
        }
    }
}

impl Scene for CustomSongsScene {
    fn id(&self) -> &str {
        "custom-songs"
    }

    fn on_enter(&mut self, audio: &AudioPlayer) {
        if !self.songs.is_empty() {
            self.start_preview(audio);
        }
    }

    fn on_exit(&mut self, audio: &AudioPlayer) {
        audio.stop();
    }

    fn update(&mut self, input: &SceneInput, audio: &AudioPlayer) -> SceneAction {
        if input.cancel {
            audio.stop();
            return SceneAction::Pop;
        }
        if self.songs.is_empty() {
            return SceneAction::None;
        }

        let mut moved = false;
        if input.up {
            self.selected_song = if self.selected_song == 0 {
                self.songs.len() - 1
            } else {
                self.selected_song - 1
            };
            self.selected_diff = 0;
            moved = true;
        } else if input.down {
            self.selected_song = (self.selected_song + 1) % self.songs.len();
            self.selected_diff = 0;
            moved = true;
        }

        if let Some(song) = self.songs.get(self.selected_song) {
            if !song.charts.is_empty() {
                if input.left {
                    self.selected_diff = if self.selected_diff == 0 {
                        song.charts.len() - 1
                    } else {
                        self.selected_diff - 1
                    };
                } else if input.right {
                    self.selected_diff = (self.selected_diff + 1) % song.charts.len();
                }
            }
        }

        if moved {
            self.start_preview(audio);
        }

        if input.confirm || input.cross {
            if let Some(song) = self.songs.get(self.selected_song).cloned() {
                let diff_idx = self
                    .selected_diff
                    .min(song.charts.len().saturating_sub(1));
                if let Some(chart) = song.charts.get(diff_idx).cloned() {
                    match decode_file(&song.audio_path) {
                        Ok(clip) => {
                            return SceneAction::Push(Box::new(CustomGameplayScene::new(
                                song,
                                chart,
                                Arc::new(clip),
                            )));
                        }
                        Err(err) => {
                            self.status = format!("FAILED TO LOAD TRACK: {err}");
                        }
                    }
                }
            }
        }

        SceneAction::None
    }

    fn render(&self, canvas: &mut Canvas2D) {
        let w = canvas.width as i32;
        let h = canvas.height as i32;
        canvas.clear(BG_PANEL);

        canvas.fill_rect(24, 20, w - 48, 58, BG_CARD);
        canvas.stroke_rect(24, 20, w - 48, 58, 2, ACCENT);
        canvas.draw_text(40, 34, "CUSTOM SONGS", 2, TEXT);
        canvas.draw_text(40, 56, "WAV / FLAC / OPUS MOD TRACKS", 1, ACCENT);
        canvas.draw_text((w - 280).max(40), 42, "ESC / CIRCLE: BACK", 1, MUTED);

        if self.songs.is_empty() {
            canvas.fill_rect(40, 110, w - 80, 140, BG_CARD);
            canvas.stroke_rect(40, 110, w - 80, 140, 2, BORDER);
            canvas.draw_text(60, 134, "NO CUSTOM SONGS INSTALLED YET.", 2, TEXT);
            canvas.draw_text(
                60,
                168,
                "ADD A MOD WITH SONG.TOML + WAV/FLAC/OPUS IN DIVAX/MODS/",
                1,
                MUTED,
            );
            canvas.draw_text(
                60,
                190,
                "OR USE MODS -> IMPORT SONG IN THE LAUNCHER.",
                1,
                ACCENT,
            );
        } else {
            let list_top = 96;
            let row_h = 68;
            let visible = ((h - 176) / (row_h + 10)).max(1) as usize;
            let start = self
                .selected_song
                .saturating_sub(visible / 2)
                .min(self.songs.len().saturating_sub(visible));

            for (slot, idx) in (start..(start + visible).min(self.songs.len())).enumerate() {
                let song = &self.songs[idx];
                let y = list_top + (slot as i32) * (row_h + 10);
                let selected = idx == self.selected_song;
                canvas.fill_rect(
                    28,
                    y,
                    w - 56,
                    row_h,
                    if selected { BG_CARD_SEL } else { BG_CARD },
                );
                canvas.stroke_rect(
                    28,
                    y,
                    w - 56,
                    row_h,
                    if selected { 2 } else { 1 },
                    if selected { ACCENT } else { BORDER },
                );

                canvas.draw_text(44, y + 12, &song.manifest.title, 2, TEXT);
                let meta = format!(
                    "{}  |  {:.0} BPM  |  {}",
                    song.manifest.artist,
                    song.manifest.bpm,
                    song.audio_format.label()
                );
                canvas.draw_text(44, y + 36, &meta, 1, MUTED);

                if selected {
                    let diff_idx = self
                        .selected_diff
                        .min(song.charts.len().saturating_sub(1));
                    if let Some(chart) = song.charts.get(diff_idx) {
                        let diff_label =
                            format!("< {}  LV.{:.1}  {} NOTES >", chart.difficulty.label(), chart.level, chart.notes.len());
                        canvas.draw_text((w - 340).max(44), y + 26, &diff_label, 1, ACCENT);
                    }
                }
            }
        }

        canvas.fill_rect(24, h - 46, w - 48, 30, BG_CARD);
        canvas.draw_text(36, h - 35, &self.status, 1, MUTED);
    }
}

#[derive(Debug, Clone)]
struct LiveNote {
    note: Note,
    judged: Option<Judgement>,
}

/// Playable rhythm stage synchronized to `AudioPlayer`'s 48 kHz stereo audio clock.
pub struct CustomGameplayScene {
    song: LoadedSong,
    chart: Chart,
    clip: Arc<AudioClip>,
    notes: Vec<LiveNote>,
    pub score: u64,
    pub combo: u32,
    pub max_combo: u32,
    pub health: f32,
    pub last_judgement: Option<(Judgement, f64)>,
    pub elapsed_secs: f64,
    duration_secs: f64,
    finished: bool,
}

impl CustomGameplayScene {
    pub fn new(song: LoadedSong, chart: Chart, clip: Arc<AudioClip>) -> Self {
        let duration_secs = clip.duration_secs().max(1.0);
        let notes = chart
            .notes
            .iter()
            .cloned()
            .map(|note| LiveNote { note, judged: None })
            .collect();
        Self {
            song,
            chart,
            clip,
            notes,
            score: 0,
            combo: 0,
            max_combo: 0,
            health: 0.5,
            last_judgement: None,
            elapsed_secs: 0.0,
            duration_secs,
            finished: false,
        }
    }

    pub fn try_hit_note(&mut self, kind: NoteKind, at_secs: f64) -> Option<(Judgement, f64)> {
        let mut best: Option<(usize, f64, Judgement)> = None;
        for (idx, item) in self.notes.iter().enumerate() {
            if item.judged.is_some() || !matches_kind(item.note.kind, kind) {
                continue;
            }
            let delta = (at_secs - (item.note.time_secs + self.chart.offset_secs)).abs();
            if let Some(j) = judge_timing_error(delta) {
                if best.is_none_or(|(_, d, _)| delta < d) {
                    best = Some((idx, delta, j));
                }
            }
        }
        let (idx, delta, judgement) = best?;
        self.apply_judgement(idx, judgement, delta);
        Some((judgement, delta))
    }

    fn apply_judgement(&mut self, idx: usize, judgement: Judgement, delta_secs: f64) {
        self.notes[idx].judged = Some(judgement);
        if judgement.keeps_combo() {
            self.combo += 1;
            self.max_combo = self.max_combo.max(self.combo);
        } else {
            self.combo = 0;
        }
        let bonus = u64::from(self.combo.min(50)) * 10;
        if judgement != Judgement::Worst {
            self.score += judgement.base_points() + bonus;
        }
        self.health = (self.health + judgement.health_delta()).clamp(0.0, 1.0);
        self.last_judgement = Some((judgement, delta_secs * 1000.0));
    }

    fn sweep_misses(&mut self, at_secs: f64) {
        for idx in 0..self.notes.len() {
            if self.notes[idx].judged.is_none()
                && at_secs - (self.notes[idx].note.time_secs + self.chart.offset_secs) > 0.210
            {
                self.apply_judgement(idx, Judgement::Worst, 0.220);
            }
        }
    }
}

fn matches_kind(target: NoteKind, pressed: NoteKind) -> bool {
    match (target, pressed) {
        (NoteKind::Triangle | NoteKind::RushTriangle, NoteKind::Triangle) => true,
        (NoteKind::Circle | NoteKind::RushCircle, NoteKind::Circle) => true,
        (NoteKind::Cross | NoteKind::RushCross, NoteKind::Cross) => true,
        (NoteKind::Square | NoteKind::RushSquare, NoteKind::Square) => true,
        (NoteKind::Star | NoteKind::DoubleStar, NoteKind::Star) => true,
        _ => target == pressed,
    }
}

impl Scene for CustomGameplayScene {
    fn id(&self) -> &str {
        "custom-gameplay"
    }

    fn on_enter(&mut self, audio: &AudioPlayer) {
        audio.play(self.clip.clone(), false);
        self.elapsed_secs = 0.0;
    }

    fn on_exit(&mut self, audio: &AudioPlayer) {
        audio.stop();
    }

    fn update(&mut self, input: &SceneInput, audio: &AudioPlayer) -> SceneAction {
        if input.cancel {
            audio.stop();
            return SceneAction::Pop;
        }

        self.elapsed_secs = if audio.is_playing() {
            audio.position_secs()
        } else {
            self.elapsed_secs + f64::from(input.dt_secs.max(0.0))
        };

        if self.finished {
            if input.confirm || input.cross {
                return SceneAction::Pop;
            }
            return SceneAction::None;
        }

        if input.triangle {
            self.try_hit_note(NoteKind::Triangle, self.elapsed_secs);
        }
        if input.circle {
            self.try_hit_note(NoteKind::Circle, self.elapsed_secs);
        }
        if input.cross {
            self.try_hit_note(NoteKind::Cross, self.elapsed_secs);
        }
        if input.square {
            self.try_hit_note(NoteKind::Square, self.elapsed_secs);
        }
        if input.star {
            self.try_hit_note(NoteKind::Star, self.elapsed_secs);
        }

        self.sweep_misses(self.elapsed_secs);

        if self.elapsed_secs >= self.duration_secs && !audio.is_playing() {
            self.finished = true;
        }
        SceneAction::None
    }

    fn render(&self, canvas: &mut Canvas2D) {
        let w = canvas.width as i32;
        let h = canvas.height as i32;
        canvas.clear(Color::rgba(10, 12, 20, 224));

        // Top HUD bar.
        canvas.fill_rect(0, 0, w, 54, BG_CARD);
        canvas.draw_text(
            20,
            12,
            &format!("{}  [{}]", self.song.manifest.title, self.chart.difficulty.label()),
            1,
            TEXT,
        );
        canvas.draw_text(
            20,
            30,
            &format!("SCORE: {:07}   COMBO: {}   MAX: {}", self.score, self.combo, self.max_combo),
            1,
            ACCENT,
        );
        canvas.draw_progress_bar(
            (w - 240).max(20),
            16,
            210,
            18,
            self.health,
            Color::rgb(28, 32, 44),
            ACCENT,
            BORDER,
        );

        // Playfield notes arriving onto targets within [-0.25s, +1.5s].
        let approach = 1.35f64;
        for item in &self.notes {
            if item.judged.is_some() {
                continue;
            }
            let dt = (item.note.time_secs + self.chart.offset_secs) - self.elapsed_secs;
            if !(-0.22..=approach).contains(&dt) {
                continue;
            }
            let tx = (item.note.lane_x.clamp(0.12, 0.88) * w as f32) as i32;
            let ty = ((0.18 + item.note.lane_y.clamp(0.05, 0.90) * 0.68) * h as f32) as i32;
            let [r, g, b] = item.note.kind.color_rgb();
            let target_color = Color::rgb(r, g, b);

            // Target circle.
            canvas.stroke_circle(tx, ty, 24, 3, target_color);
            canvas.draw_text(tx - 4, ty - 4, item.note.kind.short_glyph(), 1, TEXT);

            // Approaching fly-in icon.
            let frac = (dt / approach).clamp(-0.2, 1.0) as f32;
            let fx = tx - (frac * 180.0).round() as i32;
            let fy = ty + ((frac * 40.0).sin() * 26.0).round() as i32;
            canvas.fill_circle(fx, fy, 16, Color::rgba(r, g, b, 230));
            canvas.stroke_circle(fx, fy, 18, 2, TEXT);
            canvas.draw_text(fx - 4, fy - 4, item.note.kind.short_glyph(), 1, BG_PANEL);
        }

        if let Some((j, delta_ms)) = self.last_judgement {
            let [r, g, b] = j.color_rgb();
            let msg = format!("{} ({:.0}MS)", j.label(), delta_ms);
            canvas.draw_text(w / 2 - 70, h - 92, &msg, 2, Color::rgb(r, g, b));
        }

        // Song timeline bar.
        let frac = (self.elapsed_secs / self.duration_secs.max(0.001)) as f32;
        canvas.draw_progress_bar(
            24,
            h - 36,
            w - 48,
            14,
            frac,
            BG_CARD,
            ACCENT,
            BORDER,
        );

        if self.finished {
            canvas.fill_rect(w / 2 - 190, h / 2 - 70, 380, 140, BG_CARD_SEL);
            canvas.stroke_rect(w / 2 - 190, h / 2 - 70, 380, 140, 2, ACCENT);
            canvas.draw_text(w / 2 - 110, h / 2 - 44, "STAGE CLEAR!", 2, TEXT);
            canvas.draw_text(
                w / 2 - 140,
                h / 2 - 8,
                &format!("FINAL SCORE: {}   MAX COMBO: {}", self.score, self.max_combo),
                1,
                ACCENT,
            );
            canvas.draw_text(w / 2 - 120, h / 2 + 28, "PRESS ENTER OR ESC TO RETURN", 1, MUTED);
        }
    }
}
