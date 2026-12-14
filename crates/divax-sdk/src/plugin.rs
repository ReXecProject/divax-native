//! Rust plugin ABI and [`DivaXMod`] trait for deep gameplay, scene, VFS, and audio hooks.

use crate::audio::AudioPlayer;
use crate::gameplay::{GameplayEvent, GameplaySnapshot};
use crate::scene::{SceneInput, SceneManager};
use crate::song::LoadedSong;
use crate::vfs::VfsOverlay;

/// ABI version checked when loading dynamic Rust mod libraries (`.dylib` / `.so` / `.dll`).
pub const DIVAX_SDK_ABI_VERSION: u32 = 1;

/// Symbol name returning [`DIVAX_SDK_ABI_VERSION`].
pub const ABI_VERSION_SYMBOL: &[u8] = b"divax_sdk_abi_version\0";

/// Symbol name constructing a boxed [`DivaXMod`] trait object.
pub const CREATE_MOD_SYMBOL: &[u8] = b"divax_sdk_create_mod\0";

/// Runtime services passed into mod lifecycle and event hooks.
pub struct ModContext<'a> {
    pub vfs: &'a mut VfsOverlay,
    pub audio: &'a AudioPlayer,
    pub songs: &'a [LoadedSong],
    pub scenes: &'a mut SceneManager,
    pub gameplay: &'a GameplaySnapshot,
}

/// Deep engine extension trait implemented by native Rust mod plugins (`cdylib`).
pub trait DivaXMod: Send + Sync {
    fn name(&self) -> &str;

    fn on_init(&mut self, _ctx: &mut ModContext<'_>) {}

    fn on_frame(&mut self, _dt_secs: f32, _ctx: &mut ModContext<'_>) {}

    /// Return `true` to consume the input event before it reaches default scene/game handling.
    fn on_input(&mut self, _input: &SceneInput, _ctx: &mut ModContext<'_>) -> bool {
        false
    }

    /// Return `Some(bytes)` to override a guest `app0:` file dynamically.
    fn on_vfs_open(&mut self, _guest_path: &str) -> Option<Vec<u8>> {
        None
    }

    /// Mix or transform 48 kHz stereo `f32` audio buffers before host output.
    fn on_audio_mix(&mut self, _stereo_48k: &mut [[f32; 2]]) {}

    fn on_gameplay_event(&mut self, _event: &GameplayEvent, _ctx: &mut ModContext<'_>) {}

    fn on_shutdown(&mut self) {}
}

/// Export a [`DivaXMod`] implementation from a Rust `cdylib` crate.
///
/// ```ignore
/// struct MyMod;
/// impl divax_sdk::DivaXMod for MyMod {
///     fn name(&self) -> &str { "MyMod" }
/// }
/// divax_sdk::declare_mod!(MyMod::default);
/// ```
#[macro_export]
macro_rules! declare_mod {
    ($ctor:path) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn divax_sdk_abi_version() -> u32 {
            $crate::DIVAX_SDK_ABI_VERSION
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn divax_sdk_create_mod() -> *mut dyn $crate::DivaXMod {
            let instance: Box<dyn $crate::DivaXMod> = Box::new($ctor());
            Box::into_raw(instance)
        }
    };
}
