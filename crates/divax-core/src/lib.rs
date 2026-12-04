//! Shared model for DivaX Native.
//!
//! Holds the pieces the launcher, the CLI and (from M1) the pipeline all agree on: where user data
//! lives, what the user configured, how a render resolution is derived from the display, and which
//! stages a recompilation goes through.

pub mod config;
pub mod display;
pub mod game;
pub mod paths;
pub mod progress;
pub mod toolchain;
pub mod resolution;

pub use config::{
    AudioSettings, GamepadLayout, GraphicsSettings, InputSettings, LibrarySettings, ResolutionMode,
    SaveSettings, Settings, SettingsError,
};
pub use display::DisplayInfo;
pub use paths::Paths;
pub use progress::Stage;
