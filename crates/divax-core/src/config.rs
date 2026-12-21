//! User settings, persisted as TOML.
//!
//! Unknown keys are ignored and missing ones take their default, so a settings file written by a
//! newer build still opens in an older one instead of resetting everything the user configured.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::game::GameId;

/// Everything the launcher persists.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Settings {
    pub graphics: GraphicsSettings,
    pub audio: AudioSettings,
    pub input: InputSettings,
    pub saves: SaveSettings,
    pub library: LibrarySettings,
    pub mods: ModsSettings,
}

/// Graphics options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct GraphicsSettings {
    /// Fixed 60 FPS target across all supported titles and phases (menus, selections,
    /// characters, loading, movies, and songs).
    pub target_fps: u32,
    pub vsync: bool,
    /// Fill the shader cache while installing (install stage 7).
    pub shader_precompile: bool,
    pub anisotropy: bool,
    pub fps_overlay: bool,
    /// Open the game window full screen (F11 / ⌘F toggles it while playing).
    pub fullscreen: bool,
    /// Render resolution as `WIDTHxHEIGHT` (one of [`crate::resolution::choices`]); empty: the
    /// window's, which is the monitor's own in full screen.
    pub resolution: String,
    /// Lower the internal resolution whenever frames cannot hold the 60 FPS target (in all
    /// supported games, menus and songs), and raise it back once there is headroom. Always on
    /// in the Android build.
    pub dynamic_resolution: bool,
}

impl GraphicsSettings {
    /// The render resolution chosen, if any.
    pub fn render_size(&self) -> Option<(u32, u32)> {
        crate::resolution::parse(&self.resolution)
    }

    /// Whether dynamic resolution is on: always on handhelds and consoles.
    pub fn dynamic_resolution_on(&self) -> bool {
        crate::resolution::DYNAMIC_ALWAYS || self.dynamic_resolution
    }
}

impl Default for GraphicsSettings {
    fn default() -> Self {
        Self {
            target_fps: 60,
            vsync: true,
            shader_precompile: true,
            anisotropy: true,
            fps_overlay: false,
            fullscreen: false,
            resolution: String::new(),
            dynamic_resolution: false,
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

/// Library options.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct LibrarySettings {
    /// Extra location the library scans for game folders; empty means only the data folder.
    pub extra_scan_dir: String,
    /// Folders the library never scans.
    pub ignored_dirs: Vec<String>,
    /// Active game selected in the launcher.
    pub selected_game: GameId,
    /// Folder new installations go into (for example a folder on an external disk); empty means
    /// `Game/` in the data folder.
    pub install_dir: String,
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
            Ok(text) => {
                let mut settings: Self = toml::from_str(&text)?;
                // Target FPS is locked strictly to 60 FPS across all games.
                settings.graphics.target_fps = 60;
                Ok(settings)
            }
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


}

/// Mod enable/disable state and priority ordering.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct ModsSettings {
    /// IDs of mods explicitly disabled by the player in the launcher.
    pub disabled: Vec<String>,
    /// Ordered list of mod IDs controlling priority (earlier entries win).
    pub order: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let settings = Settings::default();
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
        assert!(parsed.graphics.vsync);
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
        settings.graphics.target_fps = 120;
        settings.save(&path).expect("save");
        let loaded = Settings::load(&path).expect("load");
        assert_eq!(loaded.graphics.target_fps, 60);
        settings.graphics.target_fps = 60;
        assert_eq!(loaded, settings);
        assert!(!path.with_extension("toml.tmp").exists());

        std::fs::remove_dir_all(&root).ok();
    }
}
