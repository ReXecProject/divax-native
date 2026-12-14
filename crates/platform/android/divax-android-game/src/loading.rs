//! The loading screen a phone shows while it builds its shader cache (the first start takes
//! minutes): a dark Material-style card with the work's name, a progress bar and how far it is.
//! Drawn on the CPU into an RGBA picture the renderer shows on its own.

use ab_glyph::{Font, FontArc, PxScale, ScaleFont};

/// The phone's own fonts, tried in order (Android has had Roboto since 4.0).
const FONTS: &[&str] = &[
    "/system/fonts/Roboto-Regular.ttf",
    "/system/fonts/RobotoStatic-Regular.ttf",
    "/system/fonts/DroidSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
];

const BACKGROUND_TOP: [f32; 3] = [0.071, 0.075, 0.086];
const BACKGROUND_BOTTOM: [f32; 3] = [0.106, 0.114, 0.133];
const TEXT: [f32; 3] = [0.93, 0.94, 0.96];
const MUTED: [f32; 3] = [0.66, 0.68, 0.73];
const TRACK: [f32; 3] = [0.18, 0.19, 0.22];
const ACCENT: [f32; 3] = [0.224, 0.773, 0.733];

fn font() -> Option<&'static FontArc> {
    static FONT: std::sync::OnceLock<Option<FontArc>> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        FONTS
            .iter()
            .filter_map(|path| std::fs::read(path).ok())
            .find_map(|bytes| FontArc::try_from_vec(bytes).ok())
    })
    .as_ref()
}

/// What the screen says.
pub struct Loading<'a> {
    pub title: &'a str,
    pub detail: &'a str,
    pub note: &'a str,
    /// Done of all; `None` before the count is known.
    pub progress: Option<(usize, usize)>,
}

/// The picture, `width` × `height` RGBA, opaque.
pub fn picture(width: u32, height: u32, what: &Loading) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut px = vec![[0f32; 3]; w * h];
    for y in 0..h {
        let t = y as f32 / h.max(1) as f32;
        let row = mix(BACKGROUND_TOP, BACKGROUND_BOTTOM, t);
        px[y * w..(y + 1) * w].fill(row);
    }
    // Everything is sized by the shorter side, so it looks the same on any screen.
    let unit = width.min(height) as f32 / 100.0;
    let cx = width as f32 / 2.0;
    let mut y = height as f32 * 0.36;
    text(&mut px, w, h, what.title, cx, y, unit * 7.0, TEXT);
    y += unit * 9.0;
    text(&mut px, w, h, what.detail, cx, y, unit * 4.0, MUTED);
    y += unit * 8.0;
    let bar_w = (width as f32 * 0.5).max(unit * 60.0).min(width as f32 * 0.9);
    let bar_h = unit * 1.4;
    let x0 = cx - bar_w / 2.0;
    let fraction = what
        .progress
        .map(|(done, all)| if all == 0 { 1.0 } else { done as f32 / all as f32 })
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    rounded_bar(&mut px, w, h, (x0, y, bar_w, bar_h), TRACK);
    if fraction > 0.0 {
        rounded_bar(&mut px, w, h, (x0, y, (bar_w * fraction).max(bar_h), bar_h), ACCENT);
    }
    y += unit * 7.0;
    if let Some((done, all)) = what.progress {
        let line = format!("{} %  ·  {done} / {all}", (fraction * 100.0).floor() as u32);
        text(&mut px, w, h, &line, cx, y, unit * 3.6, TEXT);
    }
    y += unit * 7.0;
    text(&mut px, w, h, what.note, cx, y, unit * 3.2, MUTED);
    px.iter()
        .flat_map(|c| {
            let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            [b(c[0]), b(c[1]), b(c[2]), 255]
        })
        .collect()
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t)
}

/// A bar with round ends, `(x, y, width, height)`, its top at `y`.
fn rounded_bar(px: &mut [[f32; 3]], w: usize, h: usize, (x, y, bw, bh): (f32, f32, f32, f32), color: [f32; 3]) {
    let r = bh / 2.0;
    let (cy, x1) = (y + r, x + bw);
    for py in (y.floor().max(0.0) as usize)..((y + bh).ceil() as usize).min(h) {
        for qx in (x.floor().max(0.0) as usize)..(x1.ceil() as usize).min(w) {
            let (fx, fy) = (qx as f32 + 0.5, py as f32 + 0.5);
            // Distance to the segment between the two end centres, less the radius.
            let sx = fx.clamp(x + r, (x1 - r).max(x + r));
            let d = ((fx - sx).powi(2) + (fy - cy).powi(2)).sqrt() - r;
            let a = (0.5 - d).clamp(0.0, 1.0);
            if a > 0.0 {
                let p = &mut px[py * w + qx];
                *p = mix(*p, color, a);
            }
        }
    }
}

/// `line` centred on `cx`, its baseline's middle third at `cy`, `size` pixels high.
#[allow(clippy::too_many_arguments)]
fn text(px: &mut [[f32; 3]], w: usize, h: usize, line: &str, cx: f32, cy: f32, size: f32, color: [f32; 3]) {
    let Some(font) = font() else { return };
    let scaled = font.as_scaled(PxScale::from(size));
    let mut width = 0.0;
    let mut last = None;
    for c in line.chars() {
        let id = scaled.glyph_id(c);
        if let Some(prev) = last {
            width += scaled.kern(prev, id);
        }
        width += scaled.h_advance(id);
        last = Some(id);
    }
    let baseline = cy + (scaled.ascent() + scaled.descent()) / 2.0;
    let mut x = cx - width / 2.0;
    let mut last = None;
    for c in line.chars() {
        let id = scaled.glyph_id(c);
        if let Some(prev) = last {
            x += scaled.kern(prev, id);
        }
        let glyph = id.with_scale_and_position(PxScale::from(size), ab_glyph::point(x, baseline));
        if let Some(outline) = font.outline_glyph(glyph) {
            let b = outline.px_bounds();
            outline.draw(|gx, gy, a| {
                let (qx, qy) = (b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32);
                if a > 0.0 && qx >= 0 && qy >= 0 && (qx as usize) < w && (qy as usize) < h {
                    let p = &mut px[qy as usize * w + qx as usize];
                    *p = mix(*p, color, a.min(1.0));
                }
            });
        }
        x += scaled.h_advance(id);
        last = Some(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_fills_with_the_work_done() {
        let shown = |done| {
            picture(400, 200, &Loading {
                title: "",
                detail: "",
                note: "",
                progress: Some((done, 4)),
            })
        };
        let accent = |p: &[u8]| {
            p.chunks(4)
                .filter(|c| c[1] > 150 && c[0] < 100 && c[3] == 255)
                .count()
        };
        let (none, half, all) = (accent(&shown(0)), accent(&shown(2)), accent(&shown(4)));
        assert_eq!(none, 0);
        assert!(half > 0 && all > half * 3 / 2, "{none} {half} {all}");
        assert_eq!(shown(1).len(), 400 * 200 * 4);
    }
}

#[cfg(test)]
mod preview {
    /// `DIVAX_LOADING_PREVIEW=<file.png>`: writes the screen as a phone shows it.
    #[test]
    fn preview() {
        let Some(path) = std::env::var_os("DIVAX_LOADING_PREVIEW") else { return };
        let (w, h) = (2340, 1080);
        let pixels = super::picture(w, h, &super::Loading {
            title: "Preparing graphics",
            detail: "Building shaders for this phone's GPU",
            note: "Only on the first start: later starts take seconds",
            progress: Some((1234, 3021)),
        });
        let file = std::fs::File::create(path).unwrap();
        let mut e = png::Encoder::new(file, w, h);
        e.set_color(png::ColorType::Rgba);
        e.write_header().unwrap().write_image_data(&pixels).unwrap();
    }
}
