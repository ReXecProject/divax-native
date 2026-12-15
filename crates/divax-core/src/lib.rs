//! Shared model for DivaX Native.
//!
//! Holds the pieces the launcher, the installer and the game all agree on: where user data lives
//! (`paths`), what the user configured (`config`), how the render resolution follows the window
//! (`resolution`), the install stages and save backups (`game`), and what compiling the game needs
//! on this Mac (`toolchain`).

pub mod bindings;
pub mod config;
pub mod display;
pub mod game;
pub mod library;
pub mod paths;
pub mod resolution;
pub mod sfo;
pub mod toolchain;

pub use config::{
    AudioSettings, GamepadLayout, GraphicsSettings, InputSettings, LibrarySettings, SaveSettings,
    Settings, SettingsError,
};
pub use display::DisplayInfo;
pub use game::{GAMES, GameId, GameSpec};
pub use paths::Paths;
