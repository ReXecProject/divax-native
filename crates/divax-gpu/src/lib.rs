//! The GPU renderer of the operating system DivaX runs on, behind one API, so the game window
//! needs no per-OS code:
//!
//! | OS      | Backend                                 |
//! | ------- | --------------------------------------- |
//! | macOS   | `divax-metal` (`crates/platform/macos`) |
//! | Linux   | `divax-vulkan` (`crates/platform/linux`) |
//! | Windows | `divax-d3d12` (`crates/platform/windows`): device, swapchain and shaders; the draw path is written on Windows, until then the software renderer is used |
//! | others  | none: `other.rs`, the software renderer is used |
//!
//! Each backend has `Renderer`, `Outcome`, `WindowLayer`, `on_presented`, `present_latency` and
//! `stay_awake`; [`attach`] makes a `WindowLayer` from any window.

use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

#[cfg(target_os = "macos")]
pub use divax_metal::{Outcome, Renderer, WindowLayer, on_presented, present_latency, stay_awake};
#[cfg(target_os = "linux")]
pub use divax_vulkan::{Outcome, Renderer, WindowLayer, on_presented, present_latency, stay_awake};
#[cfg(windows)]
pub use divax_d3d12::{Outcome, Renderer, WindowLayer, on_presented, present_latency, stay_awake};
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod other;
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub use other::{Outcome, Renderer, WindowLayer, on_presented, present_latency, stay_awake};

/// The last frame's waits in ms, where the backend measures them: for the GPU to finish a frame
/// in flight, and for a swapchain image.
pub fn last_waits() -> Option<(f32, f32)> {
    #[cfg(target_os = "linux")]
    {
        Some(divax_vulkan::last_waits())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The name of the GPU API in use, for messages.
pub const API: &str = if cfg!(target_os = "macos") {
    "Metal"
} else if cfg!(target_os = "linux") {
    "Vulkan"
} else if cfg!(windows) {
    "Direct3D 12"
} else {
    "none"
};

/// Whether this platform has a GPU renderer at all.
pub const AVAILABLE: bool = cfg!(any(target_os = "macos", target_os = "linux"));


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
    #[cfg(not(target_os = "macos"))]
    {
        // SAFETY: the caller keeps the window alive.
        unsafe { WindowLayer::attach(window) }
    }
}
