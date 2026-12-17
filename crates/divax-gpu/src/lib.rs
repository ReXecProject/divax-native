//! The GPU renderer of the operating system DivaX runs on, behind one API, so the game window
//! needs no per-OS code:
//!
//! | OS      | Backend                                 |
//! | ------- | --------------------------------------- |
//! | macOS   | `divax-metal` (`crates/platform/macos`) |
//! | Linux   | `divax-vulkan` (`crates/platform/linux`) |
//! | Windows | `divax-d3d12` (`crates/platform/windows`) |
//! | others  | none: `other.rs`, the software renderer is used |
//!
//! Each backend has `Renderer`, `Outcome`, `WindowLayer`, `on_presented`, `present_latency` and
//! `stay_awake`; [`attach`] makes a `WindowLayer` from any window.

use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

pub use divax_engine::Overlay;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use divax_metal::{Outcome, Renderer, WindowLayer, on_presented, present_latency, stay_awake};
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use divax_vulkan::{Outcome, Renderer, WindowLayer, frame_stats, on_presented, present_latency, stay_awake};
#[cfg(target_os = "android")]
pub use divax_vulkan::WarmRenderer;
#[cfg(windows)]
pub use divax_d3d12::{
    Outcome, Renderer, WindowLayer, on_presented, present_latency, reset_context, stay_awake,
};

#[cfg(not(windows))]
pub fn reset_context() {}
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux", target_os = "android", windows)))]
mod other;
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux", target_os = "android", windows)))]
pub use other::{Outcome, Renderer, WindowLayer, on_presented, present_latency, stay_awake};

/// The last frame's waits in ms, where the backend measures them: for the GPU to finish a frame
/// in flight, and for a swapchain image.
pub fn last_waits() -> Option<(f32, f32)> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        Some(divax_vulkan::last_waits())
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        Some(divax_metal::last_waits())
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    {
        None
    }
}

/// Pause/resume taking drawables from the window layer (iOS background).
pub fn set_present_paused(paused: bool) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    divax_metal::set_present_paused(paused);
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    let _ = paused;
}

/// The name of the GPU API in use, for messages.
pub const API: &str = if cfg!(any(target_os = "macos", target_os = "ios")) {
    "Metal"
} else if cfg!(any(target_os = "linux", target_os = "android")) {
    "Vulkan"
} else if cfg!(windows) {
    "Direct3D 12"
} else {
    "none"
};

/// The name of the active GPU API after probing (accounts for Direct3D 11 fallback on Windows
/// and OpenGL ES 3.0 fallback on Android).
pub fn api_name() -> &'static str {
    #[cfg(windows)]
    {
        divax_d3d12::api_name()
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        divax_vulkan::api_name()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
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
    #[cfg(target_os = "macos")]
    {
        let _ = window.display_handle();
        let handle = window.window_handle().map_err(|e| e.to_string())?;
        let raw_window_handle::RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return Err("not an AppKit window".into());
        };
        // SAFETY: the caller keeps the window (and so its view) alive, on the main thread.
        unsafe { WindowLayer::attach(handle.ns_view) }.ok_or_else(|| "no Metal device".into())
    }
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
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        // SAFETY: the caller keeps the window alive.
        unsafe { WindowLayer::attach(window) }
    }
}
