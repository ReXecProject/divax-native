//! How the game's 960 × 544 picture fills a screen of another shape: a phone (about 2.2:1), an
//! ultrawide monitor, a 16:10 laptop. Every renderer places the picture with [`place`], and the
//! window maps touches and the mouse back through the same rectangle, so they always agree.

use std::sync::atomic::{AtomicU8, Ordering};

/// Scale a framebuffer dimension by quarter-steps (`scale_q / 4`), rounded to the nearest pixel.
#[inline]
pub fn scale_dim(dim: u32, scale_q: u32) -> u32 {
    let q = scale_q.clamp(4, 32);
    ((u64::from(dim) * u64::from(q) + 2) / 4).max(1) as u32
}

/// Scale a scissor/viewport origin coordinate by quarter-steps (`scale_q / 4`).
#[inline]
pub fn scale_coord(coord: u32, scale_q: u32) -> u32 {
    let q = scale_q.clamp(4, 32);
    ((u64::from(coord) * u64::from(q)) / 4) as u32
}

/// The ways to fill a screen whose shape is not the game's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Fit {
    /// The whole picture, its shape kept, black around it.
    Original = 0,
    /// The whole picture, its shape kept; around it a blurred, darkened copy of the picture
    /// fills the screen, so it does not look boxed in. Renderers without the backdrop draw
    /// black bars.
    Ambient = 1,
    /// The picture fills the screen, its shape kept: what falls outside (top and bottom on a
    /// phone) is cut off.
    Zoom = 2,
    /// The picture fills the screen, stretched to its shape.
    Stretch = 3,
}

impl Fit {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "original" | "fit" => Self::Original,
            "ambient" => Self::Ambient,
            "zoom" | "fill" => Self::Zoom,
            "stretch" => Self::Stretch,
            _ => return None,
        })
    }
}

static FIT: AtomicU8 = AtomicU8::new(Fit::Ambient as u8);

/// Use `fit` from the next frame on.
pub fn set_fit(fit: Fit) {
    FIT.store(fit as u8, Ordering::Relaxed);
}

/// The fit in use.
pub fn fit() -> Fit {
    match FIT.load(Ordering::Relaxed) {
        0 => Fit::Original,
        2 => Fit::Zoom,
        3 => Fit::Stretch,
        _ => Fit::Ambient,
    }
}

/// Bars this thin (pixels) are not worth drawing: the picture is grown by a fraction of a
/// percent to cover the window instead. The Vita's 544 rows at 2× are 1088, and a 1080p
/// display would otherwise get a 7-pixel bar and a full-screen ambient blur every frame.
const SNAP_PX: f64 = 8.0;

/// Where a `picture`-sized image goes in a `window` (both in pixels) under `fit`:
/// `[x, y, width, height]`, whole pixels. Under [`Fit::Zoom`] it reaches past the window.
pub fn place(fit: Fit, picture: (f64, f64), window: (f64, f64)) -> [f64; 4] {
    let ((w, h), (ww, wh)) = (picture, window);
    if w <= 0.0 || h <= 0.0 || ww <= 0.0 || wh <= 0.0 {
        return [0.0, 0.0, ww.max(0.0), wh.max(0.0)];
    }
    let scale = match fit {
        Fit::Stretch => return [0.0, 0.0, ww, wh],
        Fit::Zoom => (ww / w).max(wh / h),
        Fit::Original | Fit::Ambient => (ww / w).min(wh / h),
    };
    let (fw, fh) = ((w * scale).floor(), (h * scale).floor());
    let placed = [((ww - fw) / 2.0).floor(), ((wh - fh) / 2.0).floor(), fw, fh];
    // Under `Ambient`, hairline bars only buy a full-screen blur: cover them instead.
    if fit == Fit::Ambient
        && !w.is_nan()
        && bars(placed, (ww, wh))
            .iter()
            .all(|b| b[2].min(b[3]) <= SNAP_PX)
    {
        let cover = (ww / w).max(wh / h);
        let (cw, ch) = ((w * cover).ceil(), (h * cover).ceil());
        return [((ww - cw) / 2.0).floor(), ((wh - ch) / 2.0).floor(), cw, ch];
    }
    placed
}

/// The bands of `window` the picture at `placed` leaves uncovered: `[x, y, width, height]`
/// each, at most two (left and right, or top and bottom).
pub fn bars(placed: [f64; 4], window: (f64, f64)) -> Vec<[f64; 4]> {
    let [x, y, w, h] = placed;
    let (ww, wh) = window;
    let mut out = Vec::new();
    if x >= 1.0 {
        out.push([0.0, 0.0, x, wh]);
    }
    if x + w <= ww - 1.0 {
        out.push([x + w, 0.0, ww - x - w, wh]);
    }
    if y >= 1.0 {
        out.push([0.0, 0.0, ww, y]);
    }
    if y + h <= wh - 1.0 {
        out.push([0.0, y + h, ww, wh - y - h]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_phone_gets_each_fit() {
        let (game, phone) = ((960.0, 544.0), (2340.0, 1080.0));
        let fitted = place(Fit::Original, game, phone);
        assert_eq!(fitted, [217.0, 0.0, 1905.0, 1080.0]);
        assert_eq!(place(Fit::Ambient, game, phone), fitted);
        assert_eq!(bars(fitted, phone), [[0.0, 0.0, 217.0, 1080.0], [2122.0, 0.0, 218.0, 1080.0]]);
        let zoomed = place(Fit::Zoom, game, phone);
        assert_eq!(zoomed[2], 2340.0);
        assert!(zoomed[1] < 0.0 && zoomed[3] > 1080.0);
        assert!(bars(zoomed, phone).is_empty());
        assert_eq!(place(Fit::Stretch, game, phone), [0.0, 0.0, 2340.0, 1080.0]);
        assert_eq!(Fit::parse("Zoom"), Some(Fit::Zoom));
        assert_eq!(scale_dim(960, 7), 1680);
        assert_eq!(scale_coord(544, 6), 816);
    }

    #[test]
    fn hairline_bars_snap_to_cover() {
        // 2× on a 1080p display: 1920 × 1088 would leave 7-pixel bars and an ambient blur.
        let (game, screen) = ((1920.0, 1088.0), (1920.0, 1080.0));
        assert_eq!(bars(place(Fit::Original, game, screen), screen).len(), 2);
        let ambient = place(Fit::Ambient, game, screen);
        assert!(bars(ambient, screen).is_empty());
        assert!(ambient[2] >= 1920.0 && ambient[3] >= 1080.0);
        // 1× on the same screen: the 7-pixel bars are hairlines too.
        let (game, screen) = ((960.0, 544.0), (1920.0, 1080.0));
        assert!(bars(place(Fit::Ambient, game, screen), screen).is_empty());
        // A 4:3-ish window keeps the game's shape with real bars.
        let (game, screen) = ((960.0, 544.0), (1600.0, 1080.0));
        assert_eq!(bars(place(Fit::Ambient, game, screen), screen).len(), 2);
    }
}
