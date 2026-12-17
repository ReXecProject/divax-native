//! Render resolution derived from the window or monitor.
//!
//! The Vita renders at 960 × 544. DivaX renders the same picture at the highest quarter-step
//! scale that fits the current output surface, so menus and transitions are drawn at the native
//! window resolution (or the monitor's when full screen) instead of an arbitrary 1×/2× step.
//!
//! When dynamic resolution is on, the window may lower that scale whenever frames do not fit the
//! 60 FPS budget (in every supported game, in menus and song gameplay alike), and raises it back
//! when there is headroom.

use crate::display::DisplayInfo;

/// Width the Vita presents its frame at.
pub const VITA_WIDTH: u32 = 960;
/// Height the Vita presents its frame at.
pub const VITA_HEIGHT: u32 = 544;
/// Quarter-step denominator (`4` = `1.0x`, `8` = `2.0x`).
pub const SCALE_SUBSTEPS: u32 = 4;
/// Smallest quarter-step render scale (`2` = `0.5x` = 480 × 272): phones can go below the
/// Vita's 1x when a heavy scene needs the headroom to hold 60 FPS.
pub const MIN_SCALE_Q: u32 = 2;
/// Largest quarter-step render scale (`32` = `8.0x` = 7680 × 4352, 8K).
pub const MAX_SCALE_Q: u32 = 32;

/// Quarter-step render scale that matches an output surface of `width` × `height` pixels.
///
/// The engine scales uniformly and stretches the result to the window, so the scale follows the
/// smaller of the two axes: that is the most pixels the surface can actually show without
/// rendering work that is immediately thrown away.
pub fn native_scale_q(width: u32, height: u32) -> u32 {
    let q_for = |pixels: u32, unit: u32| {
        // Rounded up: the picture is never stretched up to the surface, only (slightly) down.
        let scaled = (u64::from(pixels) * u64::from(SCALE_SUBSTEPS)).div_ceil(u64::from(unit));
        scaled.clamp(u64::from(MIN_SCALE_Q), u64::from(MAX_SCALE_Q)) as u32
    };
    q_for(width, VITA_WIDTH).min(q_for(height, VITA_HEIGHT))
}

/// Whether this build always adapts its resolution (Android, iOS, Xbox One): no setting turns
/// it off. Handhelds and consoles have fixed hardware, so they always trade resolution for the
/// frame-rate target; desktop builds keep it as an explicit opt-in setting.
pub const DYNAMIC_ALWAYS: bool = cfg!(any(
    target_os = "android",
    target_os = "ios",
    target_vendor = "uwp"
));

/// Render resolutions offered for a monitor of `width` × `height`: the common 16:9 sizes it can
/// show, from the PS Vita's own up, and the monitor's own size last.
pub fn choices(width: u32, height: u32) -> Vec<(u32, u32)> {
    const COMMON: [(u32, u32); 9] = [
        (VITA_WIDTH, VITA_HEIGHT),
        (1280, 720),
        (1600, 900),
        (1920, 1080),
        (2560, 1440),
        (3200, 1800),
        (3840, 2160),
        (5120, 2880),
        (7680, 4320),
    ];
    let mut list: Vec<(u32, u32)> = COMMON
        .into_iter()
        .filter(|&(w, h)| w <= width && h <= height)
        .collect();
    if width >= VITA_WIDTH && height >= VITA_HEIGHT && !list.contains(&(width, height)) {
        list.push((width, height));
    }
    if list.is_empty() {
        list.push((VITA_WIDTH, VITA_HEIGHT));
    }
    list
}

/// `WIDTHxHEIGHT` as numbers; `None` for anything else (empty: the window's resolution).
pub fn parse(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.trim().split_once(['x', 'X', '×'])?;
    let (w, h) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// Quarter-step scale for the game's initial window: `share` of the monitor, with the window then
/// sized to the rendered picture so windowed menus are pixel-for-pixel.
pub fn window_scale_q(display: &DisplayInfo, share: f64) -> u32 {
    let share = share.clamp(0.25, 1.0);
    // The window is sized to the picture: the nearest step, not a larger window.
    let q_for = |pixels: f64, unit: u32| {
        ((pixels * f64::from(SCALE_SUBSTEPS) / f64::from(unit)).round() as u32)
            .clamp(MIN_SCALE_Q, MAX_SCALE_Q)
    };
    q_for(f64::from(display.width_px) * share, VITA_WIDTH)
        .min(q_for(f64::from(display.height_px) * share, VITA_HEIGHT))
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
        assert_eq!(native_scale_q(1280, 720), 6);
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
    fn resolution_choices_fit_the_monitor() {
        assert_eq!(
            choices(1920, 1080),
            vec![(960, 544), (1280, 720), (1600, 900), (1920, 1080)]
        );
        assert_eq!(choices(2560, 1080).last(), Some(&(2560, 1080)));
        assert_eq!(choices(800, 480), vec![(960, 544)]);
        assert_eq!(parse("1920x1080"), Some((1920, 1080)));
        assert_eq!(parse(""), None);
        assert_eq!(parse("0x5"), None);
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
