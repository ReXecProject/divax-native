//! The game as an Android NativeActivity (no Java): the activity loads the
//! game's library and calls [`main_with_game`] on its own thread. This crate
//! is only built for Android; the entry logic lives in `entry.rs` with the
//! touch controls it drives.

#[cfg(target_os = "android")]
mod entry;
#[cfg(any(target_os = "android", test))]
mod loading;
#[cfg(target_os = "android")]
use divax_input_core::touch_controls;

#[cfg(target_os = "android")]
pub use android_activity::AndroidApp;
#[cfg(target_os = "android")]
pub use entry::main_with_game;
