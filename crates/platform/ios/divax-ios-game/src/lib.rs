//! Native iOS UIKit + Metal runtime host for recompiled Project DIVA games.
//!
//! Uses shared on-screen touch controls ([`divax_input_core::touch_controls`]), Core Haptics
//! Taptic Engine feedback, `GCController` external pads, VideoToolbox H.264, `AVAudioSession` +
//! `RemoteIO`, and `divax-metal` with persistent `MTLBinaryArchive` pre-shader warming.

#[cfg(target_os = "ios")]
mod entry;
#[cfg(any(target_os = "ios", test))]
mod loading;

#[cfg(target_os = "ios")]
pub use entry::main_with_game;
