//! macOS primary display detection via CoreGraphics.

use std::ffi::c_void;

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

/// Primary display `(width_px, height_px, scale_factor)`.
///
/// Queries pixel width rather than point width so Retina panels report native GPU pixel dimensions.
pub fn primary() -> Option<(u32, u32, f32)> {
    // SAFETY: `CGDisplayCopyDisplayMode` returns a +1 reference released via `CFRelease`.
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
        Some((pixel_width, pixel_height, scale_factor))
    }
}

/// Optional platform-queried display modes; `None` uses the standard bounded mode list.
pub fn native_modes(_width_px: u32, _height_px: u32) -> Option<Vec<(u32, u32)>> {
    None
}
