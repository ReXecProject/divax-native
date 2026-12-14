//! Linux display query via `xrandr --current` and `/sys/class/drm/*/modes`.

fn parse_wh(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.trim().split_once('x')?;
    let w = w.parse::<u32>().ok()?;
    let h = h.parse::<u32>().ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

struct XrandrModes {
    active: Option<(u32, u32)>,
    modes: Vec<(u32, u32)>,
}

fn parse_xrandr(text: &str) -> XrandrModes {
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

/// Primary display `(width_px, height_px, scale_factor)`.
pub fn primary() -> Option<(u32, u32, f32)> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = std::process::Command::new("xrandr").arg("--current").output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let parsed = parse_xrandr(&text);
            if let Some((w, h)) = parsed.active.or_else(|| parsed.modes.first().copied()) {
                return Some((w, h, 1.0));
            }
        }
        if let Some(&(w, h)) = drm_modes().first() {
            return Some((w, h, 1.0));
        }
    }
    None
}

/// Platform-queried raw display modes, or `None` to fall back to standard modes.
pub fn native_modes(_width_px: u32, _height_px: u32) -> Option<Vec<(u32, u32)>> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = std::process::Command::new("xrandr").arg("--current").output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let parsed = parse_xrandr(&text);
            if !parsed.modes.is_empty() {
                return Some(parsed.modes);
            }
        }
        let drm = drm_modes();
        if !drm.is_empty() {
            return Some(drm);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xrandr_primary_modes() {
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
        let parsed = parse_xrandr(sample);
        assert_eq!(parsed.active, Some((1920, 1080)));
        assert_eq!(parsed.modes.len(), 5);
    }
}
