//! Query the primary iPhone/iPad display (`UIScreen.mainScreen`) for pixel size and ProMotion
//! refresh rate (60 Hz or 120 Hz).

use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_core_foundation::CGRect;

#[link(name = "UIKit", kind = "framework")]
unsafe extern "C" {}

/// Returns `(width_px, height_px, refresh_hz)` in landscape orientation.
pub fn primary() -> Option<(u32, u32, f32)> {
    let cls = AnyClass::get(c"UIScreen")?;
    // SAFETY: `mainScreen` returns the shared UIScreen singleton.
    unsafe {
        let screen: *mut AnyObject = msg_send![cls, mainScreen];
        if screen.is_null() {
            return None;
        }
        let bounds: CGRect = msg_send![screen, nativeBounds];
        let fps: isize = msg_send![screen, maximumFramesPerSecond];
        let w = bounds.size.width.round() as u32;
        let h = bounds.size.height.round() as u32;
        if w == 0 || h == 0 {
            return None;
        }
        let hz = if fps > 0 { fps as f32 } else { 60.0 };
        Some((w.max(h), w.min(h), hz))
    }
}

pub fn native_modes(width_px: u32, height_px: u32) -> Option<Vec<(u32, u32)>> {
    if width_px == 0 || height_px == 0 {
        return None;
    }
    Some(vec![(width_px, height_px)])
}
