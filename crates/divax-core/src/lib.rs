//! Shared model for DivaX Native.
//!
//! Holds the pieces the launcher, the installer and the game all agree on: where user data lives
//! (`paths`), what the user configured (`config`), how a render resolution is derived from the
//! display (`resolution`), the install stages and save backups (`game`), and what compiling the
//! game needs on this Mac (`toolchain`).

pub mod bindings;
pub mod config;
pub mod display;
pub mod game;
pub mod paths;
pub mod resolution;
pub mod toolchain;

pub use config::{
    AudioSettings, GameLibraryFiles, GamepadLayout, GraphicsSettings, InputSettings,
    LibrarySettings, ResolutionMode, SaveSettings, Settings, SettingsError,
};
pub use display::DisplayInfo;
pub use game::{GAMES, GameId, GameSpec};
pub use paths::Paths;
