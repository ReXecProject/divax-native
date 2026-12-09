//! Render resolution derived from the window or monitor.
//!
//! The Vita renders at 960 × 544. DivaX renders the same picture at the highest quarter-step
//! scale that fits the current output surface, so menus and transitions are drawn at the native
//! window resolution (or the monitor's when full screen) instead of an arbitrary 1×/2× step.
//!
//! During song gameplay only, the window may lower that scale when frames do not fit a 60 FPS
//! budget, and raises it back when there is headroom. Menus, character select and movies always
//! stay at the native scale.

use crate::display::DisplayInfo;

/// Width the Vita presents its frame at.
pub const VITA_WIDTH: u32 = 960;
/// Height the Vita presents its frame at.
pub const VITA_HEIGHT: u32 = 544;
/// Quarter-step denominator (`4` = `1.0x`, `8` = `2.0x`).
pub const SCALE_SUBSTEPS: u32 = 4;
/// Smallest quarter-step render scale (`4` = `1.0x` = 960 × 544).
pub const MIN_SCALE_Q: u32 = 4;
/// Largest quarter-step render scale (`32` = `8.0x` = 7680 × 4352, 8K).
pub const MAX_SCALE_Q: u32 = 32;

/// Quarter-step render scale that matches an output surface of `width` × `height` pixels.
///
/// The engine scales uniformly and stretches the result to the window, so the scale follows the
/// smaller of the two axes: that is the most pixels the surface can actually show without
/// rendering work that is immediately thrown away.
pub fn native_scale_q(width: u32, height: u32) -> u32 {
    let q_for = |pixels: u32, unit: u32| {
        let scaled = (u64::from(pixels) * u64::from(SCALE_SUBSTEPS) + u64::from(unit) / 2)
            / u64::from(unit);
        scaled.clamp(u64::from(MIN_SCALE_Q), u64::from(MAX_SCALE_Q)) as u32
    };
    q_for(width, VITA_WIDTH).min(q_for(height, VITA_HEIGHT))
}

/// Quarter-step scale for the game's initial window: `share` of the monitor, with the window then
/// sized to the rendered picture so windowed menus are pixel-for-pixel.
pub fn window_scale_q(display: &DisplayInfo, share: f64) -> u32 {
    let share = share.clamp(0.25, 1.0);
    native_scale_q(
        (f64::from(display.width_px) * share).round() as u32,
        (f64::from(display.height_px) * share).round() as u32,
    )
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

/// Framebuffer size for a quarter-step scale (`4..=32`), in pixels.
pub fn render_size_q(scale_q: u32) -> (u32, u32) {
    (scale_dim(VITA_WIDTH, scale_q), scale_dim(VITA_HEIGHT, scale_q))
}

/// Format a quarter-step scale factor (e.g. `8 -> "2x"`, `7 -> "1.75x"`).
pub fn format_scale_q(scale_q: u32) -> String {
    match scale_q % 4 {
        0 => format!("{}x", scale_q / 4),
        2 => format!("{}.5x", scale_q / 4),
        1 => format!("{}.25x", scale_q / 4),
        _ => format!("{}.75x", scale_q / 4),
    }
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
    fn native_scale_follows_the_output_surface() {
        assert_eq!(native_scale_q(960, 544), 4);
        assert_eq!(native_scale_q(1280, 720), 5);
        assert_eq!(native_scale_q(1920, 1080), 8);
        assert_eq!(native_scale_q(2560, 1440), 11);
        assert_eq!(native_scale_q(3840, 2160), 16);
        assert_eq!(native_scale_q(7680, 4320), 32);
        assert_eq!(native_scale_q(0, 0), MIN_SCALE_Q);
    }

    #[test]
    fn ultrawide_follows_the_shorter_axis() {
        // No point rendering 5K rows for a 1440-row surface.
        assert_eq!(native_scale_q(3440, 1440), 11);
        assert_eq!(native_scale_q(5120, 1440), 11);
    }

    #[test]
    fn initial_window_is_a_share_of_the_monitor() {
        assert_eq!(window_scale_q(&display(1920, 1080), 0.8), 6);
        assert_eq!(window_scale_q(&display(3840, 2160), 0.8), 13);
        assert_eq!(window_scale_q(&display(960, 544), 0.8), 4);
        assert_eq!(render_size_q(6), (1440, 816));
    }

    #[test]
    fn quarter_step_scales() {
        assert_eq!(render_size_q(8), (1920, 1088));
        assert_eq!(render_size_q(11), (2640, 1496));
        assert_eq!(scale_coord(960, 6), 1440);
        assert_eq!(scale_dim(544, 5), 680);
        assert_eq!(format_scale_q(8), "2x");
        assert_eq!(format_scale_q(7), "1.75x");
    }
}
