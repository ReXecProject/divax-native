//! User settings, persisted as TOML.
//!
//! Unknown keys are ignored and missing ones take their default, so a settings file written by a
//! newer build still opens in an older one instead of resetting everything the user configured.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::display::DisplayInfo;
use crate::game::GameId;
use crate::resolution;

/// Everything the launcher persists.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Settings {
    pub graphics: GraphicsSettings,
    pub audio: AudioSettings,
    pub input: InputSettings,
    pub saves: SaveSettings,
    pub library: LibrarySettings,
}

/// How the picture fills a screen of another shape (`divax_gfx::screen::Fit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScreenFit {
    /// Black bars around the picture.
    Original,
    /// A blurred, darkened copy of the picture fills the bars.
    #[default]
    Ambient,
    /// The picture fills the screen; the edges that do not fit are cut off.
    Zoom,
    /// The picture is stretched to the screen.
    Stretch,
}

/// How the render scale is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResolutionMode {
    /// Derive the scale from the display.
    Auto,
    /// Use [`GraphicsSettings::scale`].
    Fixed,
}

/// Graphics options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct GraphicsSettings {
    pub resolution: ResolutionMode,
    /// Manual render scale fallback, used when `resolution` is `Fixed` and no explicit resolution is set.
    pub scale: u32,
    /// Upper bound for the automatic scale.
    pub max_scale: u32,
    /// Target window/render width when `resolution` is `Fixed`.
    pub target_width: u32,
    /// Target window/render height when `resolution` is `Fixed`.
    pub target_height: u32,
    /// Frame rate during songs: 60, 120 or 0 (unlimited). Menus and movies always run at 60.
    pub target_fps: u32,
    pub vsync: bool,
    /// Fill the shader cache while installing (install stage 7).
    pub shader_precompile: bool,
    pub anisotropy: bool,
    pub fps_overlay: bool,
    /// Open the game window full screen (F11 / ⌘F toggles it while playing).
    pub fullscreen: bool,
    /// How the picture fills a screen of another shape (a phone, an ultrawide monitor).
    pub screen_fit: ScreenFit,
}

impl Default for GraphicsSettings {
    fn default() -> Self {
        Self {
            resolution: ResolutionMode::Auto,
            scale: 2,
            max_scale: 8,
            target_width: 1920,
            target_height: 1080,
            target_fps: 60,
            vsync: true,
            shader_precompile: true,
            anisotropy: true,
            fps_overlay: false,
            fullscreen: false,
            screen_fit: ScreenFit::Ambient,
        }
    }
}

/// Audio options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct AudioSettings {
    /// Output device name; empty means the system default.
    pub device: String,
    /// Buffer size in frames.
    pub buffer_frames: u32,
    /// `auto`, `48000` or `44100`.
    pub sample_rate: String,
    pub muted: bool,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            device: String::new(),
            buffer_frames: 1024,
            sample_rate: String::from("auto"),
            muted: false,
        }
    }
}

/// Controller layout used when remapping physical buttons to PlayStation controls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GamepadLayout {
    /// Detect Sony / Xbox / Nintendo Switch automatically from device metadata.
    #[default]
    Auto,
    /// PlayStation DualSense / DualShock (Cross = bottom, Circle = right, Square = left, Triangle = top).
    PlayStation,
    /// Xbox controller (A = bottom -> Cross, B = right -> Circle, X = left -> Square, Y = top -> Triangle).
    Xbox,
    /// Nintendo Switch controller with Nintendo face labels (swaps A/B and X/Y to match PlayStation positions).
    Switch,
}

impl GamepadLayout {
    /// Parse a user-supplied layout name (`auto`, `ps`/`playstation`/`dualsense`, `xbox`, `switch`/`nintendo`).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "ps" | "playstation" | "dualsense" | "dualshock" => Some(Self::PlayStation),
            "xbox" => Some(Self::Xbox),
            "switch" | "nintendo" => Some(Self::Switch),
            _ => None,
        }
    }
}

/// Input options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct InputSettings {
    /// Stick deadzone, 0.0–1.0.
    pub deadzone: f32,
    /// Treat mouse movement as the right stick.
    pub mouse_as_stick: bool,
    /// Map the pointer to both touch panels.
    pub touch_enabled: bool,
    /// Controllers (and the phone, for its touch controls) vibrate as buttons are pressed.
    pub rumble: bool,
    /// How strongly, 0.0–1.0.
    pub rumble_strength: f32,
    /// Gamepad button remapping profile.
    pub gamepad_layout: GamepadLayout,
    /// Keys the player rebound: action id → key (see [`crate::bindings`]).
    pub keyboard: std::collections::BTreeMap<String, String>,
    /// Gamepad inputs the player rebound: action id → input.
    pub gamepad: std::collections::BTreeMap<String, String>,
}

impl Default for InputSettings {
    fn default() -> Self {
        Self {
            deadzone: 0.15,
            mouse_as_stick: false,
            touch_enabled: true,
            rumble: true,
            rumble_strength: 1.0,
            gamepad_layout: GamepadLayout::Auto,
            keyboard: Default::default(),
            gamepad: Default::default(),
        }
    }
}

/// Save backup options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct SaveSettings {
    /// Snapshot before every launch.
    pub auto_backup: bool,
    /// Recent snapshots kept per title.
    pub keep_recent: u32,
    /// Daily snapshots kept per title.
    pub keep_daily: u32,
    /// Refuse an archive whose hashes do not match instead of restoring what is readable.
    pub verify_on_restore: bool,
}

impl Default for SaveSettings {
    fn default() -> Self {
        Self {
            auto_backup: true,
            keep_recent: 10,
            keep_daily: 30,
            verify_on_restore: true,
        }
    }
}

/// Remembered package and licence paths for one game.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct GameLibraryFiles {
    pub pkg: String,
    pub license: String,
}

/// Library options.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct LibrarySettings {
    /// Extra location the library scans for packages; empty means only the data folder.
    pub extra_scan_dir: String,
    /// Folders the library never scans.
    pub ignored_dirs: Vec<String>,
    /// The user's own key file (`key = value` lines) for PKG and SELF decryption.
    pub keys_file: String,
    /// Active game selected in the launcher.
    pub selected_game: GameId,
    /// Last package and licence picked (legacy DivaX fallback).
    pub last_pkg: String,
    pub last_license: String,
    /// Per-game remembered package and licence paths, keyed by `GameSpec::slug`.
    pub games: std::collections::BTreeMap<String, GameLibraryFiles>,
}

impl LibrarySettings {
    /// Last chosen `.pkg` path for `game`.
    pub fn pkg_for(&self, game: GameId) -> &str {
        if let Some(entry) = self.games.get(game.spec().slug)
            && !entry.pkg.is_empty()
        {
            return &entry.pkg;
        }
        if game == GameId::DivaX {
            return &self.last_pkg;
        }
        ""
    }

    /// Last chosen licence (`work.bin`/`.rif`) path for `game`.
    pub fn license_for(&self, game: GameId) -> &str {
        if let Some(entry) = self.games.get(game.spec().slug)
            && !entry.license.is_empty()
        {
            return &entry.license;
        }
        if game == GameId::DivaX {
            return &self.last_license;
        }
        ""
    }

    /// Remember the `.pkg` path for `game`.
    pub fn set_pkg_for(&mut self, game: GameId, path: String) {
        if game == GameId::DivaX {
            self.last_pkg = path.clone();
        }
        self.games.entry(game.spec().slug.to_string()).or_default().pkg = path;
    }

    /// Remember the licence path for `game`.
    pub fn set_license_for(&mut self, game: GameId, path: String) {
        if game == GameId::DivaX {
            self.last_license = path.clone();
        }
        self.games
            .entry(game.spec().slug.to_string())
            .or_default()
            .license = path;
    }
}

/// A settings file that exists but cannot be read or parsed.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot parse the settings file: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("cannot write the settings file: {0}")]
    Serialise(#[from] toml::ser::Error),
}

impl Settings {
    /// Read settings, falling back to defaults when the file does not exist yet.
    pub fn load(path: &Path) -> Result<Self, SettingsError> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(SettingsError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }

    /// Write settings atomically: a crash leaves the previous file intact.
    pub fn save(&self, path: &Path) -> Result<(), SettingsError> {
        let io_error = |source: std::io::Error| SettingsError::Io {
            path: path.display().to_string(),
            source,
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        let text = toml::to_string_pretty(self)?;
        let temporary = path.with_extension("toml.tmp");
        fs::write(&temporary, text).map_err(io_error)?;
        fs::rename(&temporary, path).map_err(io_error)?;
        Ok(())
    }

    /// Render scale in effect for `display`.
    pub fn effective_scale(&self, display: &DisplayInfo) -> u32 {
        match self.graphics.resolution {
            ResolutionMode::Auto => {
                resolution::auto_scale(display, self.graphics.max_scale.min(resolution::MAX_SCALE))
            }
            ResolutionMode::Fixed => {
                if self.graphics.target_width > 0 && self.graphics.target_height > 0 {
                    resolution::scale_for_resolution(
                        self.graphics.target_width,
                        self.graphics.target_height,
                    )
                } else {
                    self.graphics
                        .scale
                        .clamp(resolution::MIN_SCALE, resolution::MAX_SCALE)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(width_px: u32, height_px: u32) -> DisplayInfo {
        DisplayInfo {
            width_px,
            height_px,
            scale_factor: 1.0,
        }
    }

    #[test]
    fn defaults_are_sane() {
        let settings = Settings::default();
        assert_eq!(settings.graphics.resolution, ResolutionMode::Auto);
        assert_eq!(settings.graphics.target_fps, 60);
        assert!(settings.graphics.shader_precompile);
        assert!(settings.saves.verify_on_restore);
    }

    #[test]
    fn missing_file_yields_defaults() {
        let path = std::env::temp_dir().join("divax-settings-absent.toml");
        let _ = std::fs::remove_file(&path);
        let settings = Settings::load(&path).expect("defaults");
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn round_trips_through_toml() {
        let mut settings = Settings::default();
        settings.graphics.resolution = ResolutionMode::Fixed;
        settings.graphics.scale = 4;
        settings.graphics.vsync = false;
        settings.saves.keep_recent = 3;

        let text = toml::to_string_pretty(&settings).expect("serialise");
        let parsed: Settings = toml::from_str(&text).expect("parse");
        assert_eq!(parsed, settings);
    }

    #[test]
    fn partial_file_keeps_defaults_for_missing_keys() {
        let parsed: Settings = toml::from_str("[graphics]\ntarget-fps = 30\n").expect("parse");
        assert_eq!(parsed.graphics.target_fps, 30);
        assert_eq!(parsed.graphics.scale, Settings::default().graphics.scale);
        assert!(parsed.graphics.vsync);
    }

    #[test]
    fn auto_scale_follows_the_display() {
        let settings = Settings::default();
        assert_eq!(settings.effective_scale(&display(3024, 1964)), 3);
        assert_eq!(settings.effective_scale(&display(1280, 720)), 1);
    }

    #[test]
    fn fixed_scale_ignores_the_display_and_is_clamped() {
        let mut settings = Settings::default();
        settings.graphics.resolution = ResolutionMode::Fixed;
        settings.graphics.target_width = 0;
        settings.graphics.target_height = 0;
        settings.graphics.scale = 42;
        assert_eq!(
            settings.effective_scale(&display(1280, 720)),
            resolution::MAX_SCALE
        );

        settings.graphics.scale = 2;
        assert_eq!(settings.effective_scale(&display(1280, 720)), 2);

        settings.graphics.target_width = 3840;
        settings.graphics.target_height = 2160;
        assert_eq!(settings.effective_scale(&display(1280, 720)), 4);
    }

    #[test]
    fn legacy_low_end_and_fsr_keys_are_ignored_cleanly() {
        let parsed: Settings =
            toml::from_str("[graphics]\nlow-end = true\nfsr = true\ntarget-fps = 120\n")
                .expect("parse");
        assert_eq!(parsed.graphics.target_fps, 120);
    }

    #[test]
    fn save_is_atomic_and_reloadable() {
        let root = std::env::temp_dir().join(format!("divax-settings-{}", std::process::id()));
        let path = root.join("nested/config.toml");
        let _ = std::fs::remove_dir_all(&root);

        let mut settings = Settings::default();
        settings.graphics.scale = 5;
        settings.save(&path).expect("save");
        assert_eq!(Settings::load(&path).expect("load"), settings);
        assert!(!path.with_extension("toml.tmp").exists());

        std::fs::remove_dir_all(&root).ok();
    }
}
