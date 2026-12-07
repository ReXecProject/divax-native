//! The primary display, as far as the launcher needs it.
//!
//! Only the pixel size matters here: it decides the automatic render scale. Windowing, refresh rate
//! and colour handling belong to the game window.

/// Pixel dimensions of the primary display.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayInfo {
    /// Width in physical pixels.
    pub width_px: u32,
    /// Height in physical pixels.
    pub height_px: u32,
    /// Backing scale factor (2.0 on a Retina display).
    pub scale_factor: f32,
}

impl DisplayInfo {
    /// Assume a common desktop panel when the platform lookup is unavailable.
    pub fn fallback() -> Self {
        Self {
            width_px: 1920,
            height_px: 1080,
            scale_factor: 1.0,
        }
    }

    /// Query the primary display, if the platform can answer.
    pub fn primary() -> Option<Self> {
        platform::primary()
    }

    /// The primary display, or [`DisplayInfo::fallback`].
    pub fn primary_or_fallback() -> Self {
        Self::primary().unwrap_or_else(Self::fallback)
    }

    /// Human-readable size for the status bar.
    pub fn describe(&self) -> String {
        if self.scale_factor >= 1.5 {
            format!(
                "{} × {} px (@{:.0}x)",
                self.width_px, self.height_px, self.scale_factor
            )
        } else {
            format!("{} × {} px", self.width_px, self.height_px)
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;

    use super::DisplayInfo;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
        fn CGDisplayModeGetWidth(mode: *mut c_void) -> usize;
        fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
        fn CGDisplayModeGetPixelHeight(mode: *mut c_void) -> usize;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: *const c_void);
    }

    /// Read the current display mode.
    ///
    /// The *point* size is what the user sees in Display settings; the *pixel* size is what the GPU
    /// actually has. A Retina panel reports half the width in points, so the pixel width is what the
    /// render scale has to be measured against — reading points would pick 1× on every Mac laptop.
    pub fn primary() -> Option<DisplayInfo> {
        // SAFETY: CGDisplayCopyDisplayMode returns a +1 reference that is released below; every
        // other call is a read-only query on that mode.
        unsafe {
            let display = CGMainDisplayID();
            let mode = CGDisplayCopyDisplayMode(display);
            if mode.is_null() {
                return None;
            }
            let point_width = CGDisplayModeGetWidth(mode) as u32;
            let pixel_width = CGDisplayModeGetPixelWidth(mode) as u32;
            let pixel_height = CGDisplayModeGetPixelHeight(mode) as u32;
            CFRelease(mode.cast_const().cast());

            if pixel_width == 0 || pixel_height == 0 {
                return None;
            }
            let scale_factor = if point_width > 0 {
                pixel_width as f32 / point_width as f32
            } else {
                1.0
            };
            Some(DisplayInfo {
                width_px: pixel_width,
                height_px: pixel_height,
                scale_factor,
            })
        }
    }
}

#[cfg(all(target_os = "windows", not(target_vendor = "uwp")))]
mod platform {
    use super::DisplayInfo;

    const SM_CXSCREEN: i32 = 0;
    const SM_CYSCREEN: i32 = 1;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetSystemMetrics(index: i32) -> i32;
    }

    pub fn primary() -> Option<DisplayInfo> {
        // SAFETY: GetSystemMetrics is a read-only query for two constant metrics.
        let (width, height) =
            unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        if width <= 0 || height <= 0 {
            return None;
        }
        Some(DisplayInfo {
            width_px: width as u32,
            height_px: height as u32,
            scale_factor: 1.0,
        })
    }
}

#[cfg(all(target_os = "windows", target_vendor = "uwp"))]
mod platform {
    use super::DisplayInfo;

    /// Xbox One UWP targets 1080p TV output (2× PS Vita resolution) without linking `user32.dll`.
    pub fn primary() -> Option<DisplayInfo> {
        Some(DisplayInfo {
            width_px: 1920,
            height_px: 1080,
            scale_factor: 1.0,
        })
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    use super::DisplayInfo;

    /// Linux: no display-server query yet, so the caller falls back to a sensible default.
    pub fn primary() -> Option<DisplayInfo> {
        None
    }
}
