//! Render resolution derived from the display.
//!
//! The Vita renders at 960 × 544. We render the same 16:9-ish frame at an integer multiple of that,
//! which is what keeps the game's own 2D elements — lyrics, notes, the HUD — sharp: a non-integer
//! factor would resample text that was already pixel-aligned on the handheld.
//!
//! `Auto` picks the largest integer scale whose frame still fits the window or display, so the
//! game never renders more pixels than it can show (a 1080p window renders at 2×, allowing the
//! 8-pixel shortfall of 1088 against 1080), capped at the user's ceiling. While playing, the
//! window lowers it further when frames do not fit the frame-rate budget (dynamic resolution). A
//! manual choice is clamped the same way.

use crate::display::DisplayInfo;

/// Width the Vita presents its frame at.
pub const VITA_WIDTH: u32 = 960;
/// Height the Vita presents its frame at.
pub const VITA_HEIGHT: u32 = 544;
/// Smallest render scale offered.
pub const MIN_SCALE: u32 = 1;
/// Largest render scale offered (8× is 7680 × 4352, 8K).
pub const MAX_SCALE: u32 = 8;
/// Quarter-step denominator (`4` = `1.0x`, `5` = `1.25x`, `6` = `1.5x`, `7` = `1.75x`, `8` = `2.0x`).
pub const SCALE_SUBSTEPS: u32 = 4;
/// Smallest quarter-step render scale (`4` = `1.0x` = 960 × 544).
pub const MIN_SCALE_Q: u32 = MIN_SCALE * SCALE_SUBSTEPS;
/// Largest quarter-step render scale (`32` = `8.0x` = 7680 × 4352).
pub const MAX_SCALE_Q: u32 = MAX_SCALE * SCALE_SUBSTEPS;

/// Standard resolution presets: `(label, width, height, vita_scale)`.
pub const PRESETS: &[(&str, u32, u32, u32)] = &[
    ("720p", 1280, 720, 1),
    ("1080p", 1920, 1080, 2),
    ("2K", 2560, 1440, 3),
    ("4K", 3840, 2160, 4),
    ("8K", 7680, 4320, 8),
];

/// Largest integer scale of the Vita frame that fits `display` (pixels), bounded by `max_scale`.
/// Allows ~1.5% headroom so 1080p picks 2× (1088), 4K picks 4× (2176), and 8K picks 8× (4352).
pub fn auto_scale(display: &DisplayInfo, max_scale: u32) -> u32 {
    let ceiling = max_scale.clamp(MIN_SCALE, MAX_SCALE);
    let fits = |have: u32, unit: u32| (have + have / 64) / unit;
    fits(display.width_px, VITA_WIDTH)
        .min(fits(display.height_px, VITA_HEIGHT))
        .clamp(MIN_SCALE, ceiling)
}

/// Best integer Vita render scale (`1..=8`) for an explicit `(width, height)` target resolution.
pub fn scale_for_resolution(width: u32, height: u32) -> u32 {
    if let Some(&(_, _, _, scale)) = PRESETS
        .iter()
        .find(|&&(_, pw, ph, _)| pw == width && ph == height)
    {
        return scale;
    }
    let auto = auto_scale(
        &DisplayInfo {
            width_px: width,
            height_px: height,
            scale_factor: 1.0,
        },
        MAX_SCALE,
    );
    if width >= 2500 && height >= 1400 {
        auto.max(3)
    } else {
        auto
    }
}

/// Index into [`PRESETS`] if `(width, height)` matches one of the standard presets.
pub fn preset_index(width: u32, height: u32) -> Option<usize> {
    PRESETS
        .iter()
        .position(|&(_, pw, ph, _)| pw == width && ph == height)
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

/// Scale a framebuffer dimension by quarter-steps (`scale_q / 4`), rounded to the nearest pixel.
#[inline]
pub fn scale_dim(dim: u32, scale_q: u32) -> u32 {
    let q = scale_q.clamp(MIN_SCALE_Q, MAX_SCALE_Q);
    ((u64::from(dim) * u64::from(q) + 2) / 4).max(1) as u32
}

/// Scale a scissor/viewport origin coordinate by quarter-steps (`scale_q / 4`).
#[inline]
pub fn scale_coord(coord: u32, scale_q: u32) -> u32 {
    let q = scale_q.clamp(MIN_SCALE_Q, MAX_SCALE_Q);
    ((u64::from(coord) * u64::from(q)) / 4) as u32
}

/// Largest quarter-step Vita scale (`4..=max_scale*4`) that fits `display` (pixels), with ~1.5% headroom.
pub fn auto_scale_q(display: &DisplayInfo, max_scale: u32) -> u32 {
    let ceiling_q = max_scale.clamp(MIN_SCALE, MAX_SCALE) * SCALE_SUBSTEPS;
    let fits = |have: u32, unit: u32| (have + have / 64) / unit;
    fits(display.width_px, VITA_WIDTH / SCALE_SUBSTEPS)
        .min(fits(display.height_px, VITA_HEIGHT / SCALE_SUBSTEPS))
        .clamp(MIN_SCALE_Q, ceiling_q)
}

/// Format a quarter-step scale factor (e.g. `8 -> "2x"`, `7 -> "1.75x"`, `6 -> "1.5x"`).
pub fn format_scale_q(scale_q: u32) -> String {
    match scale_q % 4 {
        0 => format!("{}x", scale_q / 4),
        2 => format!("{}.5x", scale_q / 4),
        1 => format!("{}.25x", scale_q / 4),
        _ => format!("{}.75x", scale_q / 4),
    }
}

/// Framebuffer size for a scale, in pixels.
pub fn render_size(scale: u32) -> (u32, u32) {
    let scale = scale.clamp(MIN_SCALE, MAX_SCALE);
    (VITA_WIDTH * scale, VITA_HEIGHT * scale)
}

/// Framebuffer size for a quarter-step scale (`4..=32`), in pixels.
pub fn render_size_q(scale_q: u32) -> (u32, u32) {
    (scale_dim(VITA_WIDTH, scale_q), scale_dim(VITA_HEIGHT, scale_q))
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
        assert_eq!(auto_scale(&display(3840, 2160), MAX_SCALE), 4);
        assert_eq!(auto_scale(&display(6016, 3384), MAX_SCALE), 6);
        assert_eq!(auto_scale(&display(7680, 4320), MAX_SCALE), 8);
    }

    #[test]
    fn presets_and_explicit_resolutions_map_to_scales() {
        assert_eq!(scale_for_resolution(1280, 720), 1);
        assert_eq!(scale_for_resolution(1920, 1080), 2);
        assert_eq!(scale_for_resolution(2560, 1440), 3);
        assert_eq!(scale_for_resolution(3840, 2160), 4);
        assert_eq!(scale_for_resolution(7680, 4320), 8);
        assert_eq!(preset_index(2560, 1440), Some(2));
        assert_eq!(preset_index(1600, 900), None);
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
        assert_eq!(render_size(9), (7680, 4352), "clamped to MAX_SCALE");
    }

    #[test]
    fn quarter_step_scales_fit_windows_and_monitors() {
        assert_eq!(auto_scale_q(&display(1920, 1080), MAX_SCALE), 8);
        assert_eq!(auto_scale_q(&display(1920, 1013), MAX_SCALE), 7);
        assert_eq!(auto_scale_q(&display(2560, 1440), MAX_SCALE), 10);
        assert_eq!(auto_scale_q(&display(3840, 2160), MAX_SCALE), 16);
        assert_eq!(auto_scale_q(&display(7680, 4320), MAX_SCALE), 32);
        assert_eq!(render_size_q(8), (1920, 1088));
        assert_eq!(render_size_q(7), (1680, 952));
        assert_eq!(render_size_q(6), (1440, 816));
        assert_eq!(render_size_q(5), (1200, 680));
        assert_eq!(render_size_q(4), (960, 544));
        assert_eq!(scale_coord(960, 6), 1440);
        assert_eq!(scale_dim(544, 5), 680);
        assert_eq!(format_scale_q(8), "2x");
        assert_eq!(format_scale_q(7), "1.75x");
        assert_eq!(format_scale_q(6), "1.5x");
        assert_eq!(format_scale_q(5), "1.25x");
    }
}
