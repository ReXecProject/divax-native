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

    /// Sorted `(width, height)` display modes supported by this monitor (from min to max).
    pub fn supported_modes(&self) -> Vec<(u32, u32)> {
        platform::supported_modes(self)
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

    pub fn supported_modes(primary: &DisplayInfo) -> Vec<(u32, u32)> {
        super::bounded_standard_modes(primary)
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

    pub fn supported_modes(primary: &DisplayInfo) -> Vec<(u32, u32)> {
        super::bounded_standard_modes(primary)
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

    pub fn supported_modes(primary: &DisplayInfo) -> Vec<(u32, u32)> {
        super::bounded_standard_modes(primary)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::DisplayInfo;

    fn parse_wh(s: &str) -> Option<(u32, u32)> {
        let (w, h) = s.trim().split_once('x')?;
        let w = w.parse::<u32>().ok()?;
        let h = h.parse::<u32>().ok()?;
        (w > 0 && h > 0).then_some((w, h))
    }

    pub(super) struct XrandrModes {
        pub active: Option<(u32, u32)>,
        pub modes: Vec<(u32, u32)>,
    }

    pub(super) fn parse_xrandr(text: &str) -> XrandrModes {
        let mut active: Option<(u32, u32)> = None;
        let mut modes: Vec<(u32, u32)> = Vec::new();
        let mut fallback_active: Option<(u32, u32)> = None;
        let mut fallback_modes: Vec<(u32, u32)> = Vec::new();
        let mut in_connected = false;
        let mut is_primary = false;
        let mut found_primary = false;

        for line in text.lines() {
            if !line.starts_with(' ') && !line.starts_with('\t') {
                in_connected = line.contains(" connected");
                is_primary = in_connected && line.contains(" primary ");
                if is_primary {
                    found_primary = true;
                    modes.clear();
                    active = None;
                }
                continue;
            }
            if !in_connected {
                continue;
            }
            let Some(token) = line.split_whitespace().next() else {
                continue;
            };
            let Some(wh) = parse_wh(token) else {
                continue;
            };
            if is_primary {
                modes.push(wh);
                if line.contains('*') && active.is_none() {
                    active = Some(wh);
                }
            } else if !found_primary {
                fallback_modes.push(wh);
                if line.contains('*') && fallback_active.is_none() {
                    fallback_active = Some(wh);
                }
            }
        }
        if found_primary {
            XrandrModes { active, modes }
        } else {
            XrandrModes {
                active: fallback_active,
                modes: fallback_modes,
            }
        }
    }

    fn drm_modes() -> Vec<(u32, u32)> {
        let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
            return Vec::new();
        };
        let mut all = Vec::new();
        for entry in entries.flatten() {
            let modes_path = entry.path().join("modes");
            let Ok(text) = std::fs::read_to_string(modes_path) else {
                continue;
            };
            let parsed: Vec<(u32, u32)> = text.lines().filter_map(parse_wh).collect();
            if !parsed.is_empty() {
                all = parsed;
                break;
            }
        }
        all
    }

    /// Query the primary monitor via `xrandr --current`, falling back to `/sys/class/drm/*/modes`.
    pub fn primary() -> Option<DisplayInfo> {
        if let Ok(out) = std::process::Command::new("xrandr").arg("--current").output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let parsed = parse_xrandr(&text);
            if let Some((w, h)) = parsed.active.or_else(|| parsed.modes.first().copied()) {
                return Some(DisplayInfo {
                    width_px: w,
                    height_px: h,
                    scale_factor: 1.0,
                });
            }
        }
        if let Some(&(w, h)) = drm_modes().first() {
            return Some(DisplayInfo {
                width_px: w,
                height_px: h,
                scale_factor: 1.0,
            });
        }
        None
    }

    pub fn supported_modes(primary: &DisplayInfo) -> Vec<(u32, u32)> {
        if let Ok(out) = std::process::Command::new("xrandr").arg("--current").output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let parsed = parse_xrandr(&text);
            if !parsed.modes.is_empty() {
                return super::finalize_modes(parsed.modes, (primary.width_px, primary.height_px));
            }
        }
        let drm = drm_modes();
        if !drm.is_empty() {
            return super::finalize_modes(drm, (primary.width_px, primary.height_px));
        }
        super::bounded_standard_modes(primary)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod platform {
    use super::DisplayInfo;

    pub fn primary() -> Option<DisplayInfo> {
        None
    }

    pub fn supported_modes(primary: &DisplayInfo) -> Vec<(u32, u32)> {
        super::bounded_standard_modes(primary)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn parses_xrandr_primary_modes_and_filters_bounds() {
        let sample = "\
Screen 0: minimum 16 x 16, current 1920 x 1080, maximum 32767 x 32767
DP-3 connected primary 1920x1080+0+0 (normal left) 480mm x 270mm
   1920x1080     59.96*+
   1600x900      59.95
   1280x720      59.86
   640x480       59.38
   320x240       59.29
HDMI-1 disconnected (normal)
";
        let parsed = platform::parse_xrandr(sample);
        assert_eq!(parsed.active, Some((1920, 1080)));
        let final_modes = finalize_modes(parsed.modes, (1920, 1080));
        assert_eq!(final_modes.first().copied(), Some((640, 480)));
        assert_eq!(final_modes.last().copied(), Some((1920, 1080)));
        assert!(!final_modes.contains(&(320, 240)));
        assert_eq!(min_max_modes(&final_modes), ((640, 480), (1920, 1080)));
    }
}
