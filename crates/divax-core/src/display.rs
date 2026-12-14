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
        let (width_px, height_px, scale_factor) = divax_platform::display::primary()?;
        Some(Self {
            width_px,
            height_px,
            scale_factor,
        })
    }

    /// The primary display, or [`DisplayInfo::fallback`].
    pub fn primary_or_fallback() -> Self {
        Self::primary().unwrap_or_else(Self::fallback)
    }

    /// Sorted `(width, height)` display modes supported by this monitor (from min to max).
    pub fn supported_modes(&self) -> Vec<(u32, u32)> {
        if let Some(modes) = divax_platform::display::native_modes(self.width_px, self.height_px) {
            return finalize_modes(modes, (self.width_px, self.height_px));
        }
        bounded_standard_modes(self)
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

/// Supported modes for the primary display, sorted from minimum to maximum.
pub fn supported_modes() -> Vec<(u32, u32)> {
    DisplayInfo::primary_or_fallback().supported_modes()
}

/// Minimum and maximum `(width, height)` pair from a non-empty mode list.
pub fn min_max_modes(modes: &[(u32, u32)]) -> ((u32, u32), (u32, u32)) {
    let min = modes
        .iter()
        .copied()
        .min_by_key(|&(w, h)| (u64::from(w) * u64::from(h), w))
        .unwrap_or((640, 360));
    let max = modes
        .iter()
        .copied()
        .max_by_key(|&(w, h)| (u64::from(w) * u64::from(h), w))
        .unwrap_or((1920, 1080));
    (min, max)
}

#[allow(dead_code)]
const STANDARD_MODES: &[(u32, u32)] = &[
    (640, 480),
    (800, 600),
    (1024, 576),
    (1024, 768),
    (1152, 720),
    (1280, 720),
    (1280, 800),
    (1280, 1024),
    (1366, 768),
    (1440, 900),
    (1600, 900),
    (1680, 1050),
    (1920, 1080),
    (2560, 1440),
    (3840, 2160),
    (5120, 2880),
    (7680, 4320),
];

#[allow(dead_code)]
fn bounded_standard_modes(primary: &DisplayInfo) -> Vec<(u32, u32)> {
    let modes: Vec<(u32, u32)> = STANDARD_MODES
        .iter()
        .copied()
        .filter(|&(w, h)| w <= primary.width_px && h <= primary.height_px)
        .collect();
    finalize_modes(modes, (primary.width_px, primary.height_px))
}

fn finalize_modes(mut modes: Vec<(u32, u32)>, current: (u32, u32)) -> Vec<(u32, u32)> {
    if current.0 >= 640 && current.1 >= 360 {
        modes.push(current);
    }
    modes.retain(|&(w, h)| w >= 640 && h >= 360);
    modes.sort_by_key(|&(w, h)| (u64::from(w) * u64::from(h), w));
    modes.dedup();
    modes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finalize_modes_filters_and_sorts() {
        let final_modes = finalize_modes(
            vec![(1920, 1080), (1600, 900), (1280, 720), (640, 480), (320, 240)],
            (1920, 1080),
        );
        assert_eq!(final_modes.first().copied(), Some((640, 480)));
        assert_eq!(final_modes.last().copied(), Some((1920, 1080)));
        assert!(!final_modes.contains(&(320, 240)));
        assert_eq!(min_max_modes(&final_modes), ((640, 480), (1920, 1080)));
    }
}
