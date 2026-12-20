//! The GPU renderer of the operating system DivaX runs on, behind one API, so the game window
//! needs no per-OS code:
//!
//! | OS      | Backend                                 |
//! | ------- | --------------------------------------- |
//! | macOS   | `divax-vulkan` (KosmicKrisp) (`crates/platform/linux`) |
//! | Linux   | `divax-vulkan` (`crates/platform/linux`) |
//! | Windows | `divax-vulkan` (`crates/platform/linux`) |
//! | iOS     | `divax-metal` (`crates/platform/macos`) |
//! | others  | none: `other.rs`, the software renderer is used |
//!
//! Each backend has `Renderer`, `Outcome`, `WindowLayer`, `on_presented`, `present_latency` and
//! `stay_awake`; [`attach`] makes a `WindowLayer` from any window.

use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

pub use divax_engine::Overlay;

#[cfg(target_os = "ios")]
pub use divax_metal::{Outcome, Renderer, WindowLayer, on_presented, present_latency, stay_awake};
#[cfg(any(target_os = "linux", target_os = "android", windows, target_os = "macos"))]
pub use divax_vulkan::{
    Outcome, Renderer, WindowLayer, frame_stats, on_presented, present_latency, stay_awake,
    video_decode_supported,
};
#[cfg(target_os = "android")]
pub use divax_vulkan::WarmRenderer;
pub fn reset_context() {}

#[cfg(not(any(target_os = "linux", target_os = "android", windows, target_os = "macos")))]
/// Vulkan video decode is a renderer capability on Linux, Windows, macOS and Android.
pub fn video_decode_supported() -> bool {
    false
}
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux", target_os = "android", windows)))]
mod other;
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux", target_os = "android", windows)))]
pub use other::{Outcome, Renderer, WindowLayer, on_presented, present_latency, stay_awake};

/// The last frame's waits in ms, where the backend measures them: for the GPU to finish a frame
/// in flight, and for a swapchain image.
pub fn last_waits() -> Option<(f32, f32)> {
    #[cfg(any(target_os = "linux", target_os = "android", windows, target_os = "macos"))]
    {
        Some(divax_vulkan::last_waits())
    }
    #[cfg(target_os = "ios")]
    {
        Some(divax_metal::last_waits())
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        windows,
        target_os = "macos",
        target_os = "ios"
    )))]
    {
        None
    }
}

/// Pause/resume taking drawables from the window layer (iOS background).
pub fn set_present_paused(paused: bool) {
    #[cfg(target_os = "ios")]
    divax_metal::set_present_paused(paused);
    #[cfg(not(target_os = "ios"))]
    let _ = paused;
}

/// The name of the GPU API in use, for messages.
pub const API: &str = if cfg!(target_os = "ios") {
    "Metal"
} else if cfg!(any(target_os = "linux", target_os = "android", windows, target_os = "macos")) {
    "Vulkan"
} else {
    "none"
};

/// The name of the active GPU API after probing (accounts for the OpenGL ES 3.0 fallback
/// on Android).
pub fn api_name() -> &'static str {
    #[cfg(any(target_os = "linux", target_os = "android", windows, target_os = "macos"))]
    {
        divax_vulkan::api_name()
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", windows, target_os = "macos")))]
    {
        API
    }
}

/// Whether this platform has a GPU renderer at all.
pub const AVAILABLE: bool = cfg!(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    windows
));


/// Draw into `window`.
///
/// # Safety
/// `window` must outlive the layer; on macOS this must be the main thread.
pub unsafe fn attach(window: &(impl HasWindowHandle + HasDisplayHandle)) -> Result<WindowLayer, String> {
    #[cfg(target_os = "ios")]
    {
        let _ = window.display_handle();
        let handle = window.window_handle().map_err(|e| e.to_string())?;
        let raw_window_handle::RawWindowHandle::UiKit(handle) = handle.as_raw() else {
            return Err("not a UIKit window".into());
        };
        // SAFETY: the caller keeps the window (and so its view) alive, on the main thread.
        unsafe { WindowLayer::attach(handle.ui_view) }.ok_or_else(|| "no Metal device".into())
    }
    #[cfg(not(target_os = "ios"))]
    {
        // SAFETY: the caller keeps the window alive.
        unsafe { WindowLayer::attach(window) }
    }
}
