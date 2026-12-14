//! Windows primary display detection (`user32` on desktop, 1080p on Xbox One UWP).

/// Primary display `(width_px, height_px, scale_factor)`.
pub fn primary() -> Option<(u32, u32, f32)> {
    #[cfg(target_vendor = "uwp")]
    {
        Some((1920, 1080, 1.0))
    }
    #[cfg(not(target_vendor = "uwp"))]
    {
        const SM_CXSCREEN: i32 = 0;
        const SM_CYSCREEN: i32 = 1;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetSystemMetrics(index: i32) -> i32;
        }
        // SAFETY: read-only query for two constant screen metrics.
        let (width, height) =
            unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        if width <= 0 || height <= 0 {
            return None;
        }
        Some((width as u32, height as u32, 1.0))
    }
}

/// Optional platform-queried display modes; `None` uses the standard bounded mode list.
pub fn native_modes(_width_px: u32, _height_px: u32) -> Option<Vec<(u32, u32)>> {
    None
}
