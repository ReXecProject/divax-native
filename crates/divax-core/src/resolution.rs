//! Render resolution derived from the display.
//!
//! The Vita renders at 960 × 544. We render the same 16:9-ish frame at an integer multiple of that,
//! which is what keeps the game's own 2D elements — lyrics, notes, the HUD — sharp: a non-integer
//! factor would resample text that was already pixel-aligned on the handheld.
//!
//! `Auto` picks the largest integer scale whose frame still fits the window or display, so the
//! game never renders more pixels than it can show (a 1080p window renders at 2×, allowing the
//! 8-pixel shortfall of 1088 against 1080), capped at the user's ceiling. While playing, the
//! window lowers it further when frames do not fit the frame-rate budget. A manual choice is clamped the same way, and the runtime lowers it further when
//! frame time exceeds the budget (dynamic resolution, M5).

use crate::display::DisplayInfo;

/// Width the Vita presents its frame at.
pub const VITA_WIDTH: u32 = 960;
/// Height the Vita presents its frame at.
pub const VITA_HEIGHT: u32 = 544;
/// Smallest render scale offered.
pub const MIN_SCALE: u32 = 1;
/// Largest render scale offered (6× is 5760 × 3264).
pub const MAX_SCALE: u32 = 6;

/// Largest integer scale of the Vita frame that fits `display` (pixels), bounded by `max_scale`.
/// A frame a few pixels larger than the display (1088 against 1080) still counts as fitting.
pub fn auto_scale(display: &DisplayInfo, max_scale: u32) -> u32 {
    let ceiling = max_scale.clamp(MIN_SCALE, MAX_SCALE);
    let fits = |have: u32, unit: u32| (have + unit / 64) / unit;
    fits(display.width_px, VITA_WIDTH)
        .min(fits(display.height_px, VITA_HEIGHT))
        .clamp(MIN_SCALE, ceiling)
}

/// Logical window size for the Vita frame on a screen of `screen` logical points: the largest size
/// with the Vita's aspect that takes at most `share` of the screen in each direction.
pub fn window_size(screen: (f64, f64), share: f64) -> (f64, f64) {
    let (sw, sh) = (screen.0 * share, screen.1 * share);
    let aspect = f64::from(VITA_WIDTH) / f64::from(VITA_HEIGHT);
    let (w, h) = if sw / sh > aspect {
        (sh * aspect, sh)
    } else {
        (sw, sw / aspect)
    };
    if w < f64::from(VITA_WIDTH) / 2.0 {
        (f64::from(VITA_WIDTH), f64::from(VITA_HEIGHT))
    } else {
        (w.round(), h.round())
    }
}

/// Framebuffer size for a scale, in pixels.
pub fn render_size(scale: u32) -> (u32, u32) {
    let scale = scale.clamp(MIN_SCALE, MAX_SCALE);
    (VITA_WIDTH * scale, VITA_HEIGHT * scale)
}

/// One line describing the current choice, for the settings screen.
pub fn describe(scale: u32) -> String {
    let (width, height) = render_size(scale);
    format!("{width} × {height} · {scale}x (Vita {VITA_WIDTH} × {VITA_HEIGHT})")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(width_px: u32, height_px: u32) -> DisplayInfo {
        DisplayInfo {
            width_px,
            height_px,
            scale_factor: 1.0,
        }
    }

    #[test]
    fn picks_the_largest_scale_that_fits() {
        assert_eq!(auto_scale(&display(960, 544), MAX_SCALE), 1);
        assert_eq!(auto_scale(&display(1920, 1080), MAX_SCALE), 2);
        assert_eq!(auto_scale(&display(2560, 1600), MAX_SCALE), 2);
        assert_eq!(auto_scale(&display(2816, 1762), MAX_SCALE), 2);
        assert_eq!(auto_scale(&display(3024, 1964), MAX_SCALE), 3);
        assert_eq!(auto_scale(&display(3840, 2160), MAX_SCALE), 3);
        assert_eq!(auto_scale(&display(6016, 3384), MAX_SCALE), 6);
    }

    #[test]
    fn windows_keep_the_aspect_and_fit_the_screen() {
        assert_eq!(window_size((1512.0, 982.0), 0.8), (1210.0, 685.0));
        assert_eq!(window_size((1920.0, 1080.0), 0.8), (1525.0, 864.0));
        assert_eq!(window_size((800.0, 600.0), 0.1), (960.0, 544.0));
    }

    #[test]
    fn never_exceeds_the_ceiling() {
        assert_eq!(auto_scale(&display(7680, 4320), 2), 2);
        assert_eq!(auto_scale(&display(7680, 4320), 1), 1);
    }

    #[test]
    fn always_returns_a_usable_scale() {
        assert_eq!(auto_scale(&display(640, 480), MAX_SCALE), MIN_SCALE);
        assert_eq!(auto_scale(&display(1280, 720), 4), 1);
        assert_eq!(auto_scale(&display(0, 0), MAX_SCALE), MIN_SCALE);
        assert_eq!(auto_scale(&display(5000, 5000), 0), MIN_SCALE);
    }

    #[test]
    fn render_size_tracks_the_scale() {
        assert_eq!(render_size(1), (960, 544));
        assert_eq!(render_size(3), (2880, 1632));
        assert_eq!(render_size(9), (5760, 3264), "clamped to MAX_SCALE");
    }
}
