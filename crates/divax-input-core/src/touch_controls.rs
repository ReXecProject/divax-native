//! On-screen controls for phones without a controller: a d-pad, the four face buttons, L, R,
//! Select, Start and a Star pad (the game's slide notes), drawn over the game and hit by the
//! fingers on them. Fingers anywhere else are the Vita's front touch panel.
//!
//! The layout is made from the window's size; [`Controls::picture`] draws it (half the window's
//! resolution, premultiplied RGBA) and [`Controls::touch`] turns the fingers into buttons.

/// What a control does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// A SceCtrl button, by `divax_boot::devices::button` name.
    Button(&'static str),
    /// The Star key (slide notes).
    Star,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Glyph {
    Triangle,
    Circle,
    Cross,
    Square,
    Arrow(f32, f32),
    L,
    R,
    Select,
    Start,
    Star,
}

#[derive(Debug, Clone, Copy)]
struct Control {
    action: Action,
    glyph: Glyph,
    /// Centre and half size, in window pixels; `round` is the corner radius.
    cx: f32,
    cy: f32,
    hw: f32,
    hh: f32,
    round: f32,
    /// Touches count within this much more around it.
    slack: f32,
    color: [f32; 3],
}

pub struct Controls {
    width: f32,
    height: f32,
    controls: Vec<Control>,
    /// The d-pad's centre and reach: fingers there press one or two directions.
    dpad: (f32, f32, f32),
    pressed: Vec<Action>,
    /// Every control drawn released, and pressed, once: a press only copies its rectangle.
    released: Vec<u8>,
    lit: Vec<u8>,
}

const WHITE: [f32; 3] = [1.0, 1.0, 1.0];

impl Controls {
    /// The layout for a `width` × `height` window (landscape).
    pub fn new(width: u32, height: u32) -> Self {
        let (w, h) = (width as f32, height as f32);
        let u = h.min(w * 0.6);
        let r = 0.068 * u; // face button radius
        let d = 0.135 * u; // their distance from the cluster's centre
        let (fx, fy) = (w - 0.24 * u, h - 0.30 * u);
        let (px, py) = (0.24 * u, h - 0.30 * u);
        let mut c = Vec::new();
        let round = |action, glyph, cx, cy, r: f32, color| Control {
            action,
            glyph,
            cx,
            cy,
            hw: r,
            hh: r,
            round: r,
            slack: 0.35 * r,
            color,
        };
        use Action::Button as B;
        c.push(round(B("triangle"), Glyph::Triangle, fx, fy - d, r, [0.35, 0.95, 0.75]));
        c.push(round(B("circle"), Glyph::Circle, fx + d, fy, r, [1.0, 0.45, 0.5]));
        c.push(round(B("cross"), Glyph::Cross, fx, fy + d, r, [0.55, 0.7, 1.0]));
        c.push(round(B("square"), Glyph::Square, fx - d, fy, r, [1.0, 0.6, 0.9]));
        for (name, dx, dy) in [("up", 0.0, -1.0), ("down", 0.0, 1.0), ("left", -1.0, 0.0), ("right", 1.0, 0.0)] {
            c.push(Control {
                slack: 0.0,
                ..round(B(name), Glyph::Arrow(dx, dy), px + dx * d, py + dy * d, r, WHITE)
            });
        }
        // Star: between the face buttons and the screen's centre.
        c.push(round(Action::Star, Glyph::Star, fx - 2.35 * d, fy + 0.55 * d, 0.95 * r, [1.0, 0.85, 0.3]));
        let pill = |action, glyph, cx, cy, hw, hh| Control {
            action,
            glyph,
            cx,
            cy,
            hw,
            hh,
            round: hh,
            slack: 0.3 * hh,
            color: WHITE,
        };
        let (sw, sh) = (0.13 * u, 0.055 * u);
        c.push(pill(B("l"), Glyph::L, 0.04 * u + sw, 0.05 * u + sh, sw, sh));
        c.push(pill(B("r"), Glyph::R, w - 0.04 * u - sw, 0.05 * u + sh, sw, sh));
        let (tw, th) = (0.075 * u, 0.04 * u);
        c.push(pill(B("select"), Glyph::Select, w / 2.0 - 0.11 * u, h - 0.03 * u - th, tw, th));
        c.push(pill(B("start"), Glyph::Start, w / 2.0 + 0.11 * u, h - 0.03 * u - th, tw, th));
        let mut made = Self {
            width: w,
            height: h,
            controls: c,
            dpad: (px, py, d + 1.4 * r),
            pressed: Vec::new(),
            released: Vec::new(),
            lit: Vec::new(),
        };
        made.released = made.draw(false);
        made.lit = made.draw(true);
        made
    }

    /// The picture's size: half the window's.
    fn picture_size(&self) -> (u32, u32) {
        (
            ((self.width * 0.5).ceil() as u32).max(1),
            ((self.height * 0.5).ceil() as u32).max(1),
        )
    }

    /// A control's rectangle in the picture: x and y ranges.
    fn rect(&self, c: &Control) -> (u32, u32, u32, u32) {
        let (pw, ph) = self.picture_size();
        let s = 0.5;
        let (cx, cy, hw, hh) = (c.cx * s, c.cy * s, c.hw * s, c.hh * s);
        (
            ((cx - hw - 2.0).floor().max(0.0)) as u32,
            ((cx + hw + 2.0).ceil() as u32).min(pw),
            ((cy - hh - 2.0).floor().max(0.0)) as u32,
            ((cy + hh + 2.0).ceil() as u32).min(ph),
        )
    }

    #[cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(dead_code))]
    pub fn size(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }

    /// The actions the fingers at `points` (window pixels) press, and the fingers on no control.
    pub fn touch(&mut self, points: &[(f32, f32)]) -> (Vec<Action>, Vec<(f32, f32)>) {
        let mut actions = Vec::new();
        let mut free = Vec::new();
        for &(x, y) in points {
            let mut hit = false;
            // The d-pad: by direction from its centre, diagonals too.
            let (px, py, reach) = self.dpad;
            let (dx, dy) = (x - px, y - py);
            if dx * dx + dy * dy <= reach * reach {
                hit = true;
                let dead = 0.25 * reach;
                let mut push = |name| actions.push(Action::Button(name));
                if dx.abs() > dead && dx.abs() > 0.4 * dy.abs() {
                    push(if dx < 0.0 { "left" } else { "right" });
                }
                if dy.abs() > dead && dy.abs() > 0.4 * dx.abs() {
                    push(if dy < 0.0 { "up" } else { "down" });
                }
            }
            if !hit {
                // The nearest control the finger is on (its slack included).
                let mut best: Option<(f32, Action)> = None;
                for c in &self.controls {
                    if matches!(c.glyph, Glyph::Arrow(..)) {
                        continue;
                    }
                    let dist = rounded_box(x - c.cx, y - c.cy, c.hw, c.hh, c.round);
                    if dist <= c.slack && best.is_none_or(|(b, _)| dist < b) {
                        best = Some((dist, c.action));
                    }
                }
                if let Some((_, a)) = best {
                    hit = true;
                    actions.push(a);
                }
            }
            if !hit {
                free.push((x, y));
            }
        }
        actions.dedup();
        (actions, free)
    }

    /// Remember what is pressed, for [`Controls::picture`]; whether it changed.
    pub fn set_pressed(&mut self, actions: &[Action]) -> bool {
        if self.pressed == actions {
            return false;
        }
        self.pressed = actions.to_vec();
        true
    }

    /// The controls drawn at half the window's resolution, those pressed lit: premultiplied
    /// RGBA.
    pub fn picture(&self) -> (u32, u32, Vec<u8>) {
        let (pw, ph) = self.picture_size();
        let mut px = self.released.clone();
        for c in self.controls.iter().filter(|c| self.pressed.contains(&c.action)) {
            let (x0, x1, y0, y1) = self.rect(c);
            for y in y0..y1 {
                let row = ((y * pw + x0) * 4) as usize..((y * pw + x1) * 4) as usize;
                px[row.clone()].copy_from_slice(&self.lit[row]);
            }
        }
        (pw, ph, px)
    }

    /// Every control, all released or all pressed.
    fn draw(&self, down: bool) -> Vec<u8> {
        let s = 0.5;
        let (pw, ph) = self.picture_size();
        let mut px = vec![0f32; (pw * ph * 4) as usize];
        for c in &self.controls {
            let (cx, cy, hw, hh, round) = (c.cx * s, c.cy * s, c.hw * s, c.hh * s, c.round * s);
            let (x0, x1, y0, y1) = self.rect(c);
            let line = (0.09 * hh.min(hw)).max(1.2);
            for y in y0..y1 {
                for x in x0..x1 {
                    let (fx, fy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
                    let d = rounded_box(fx, fy, hw, hh, round);
                    let inside = coverage(d);
                    if inside <= 0.0 {
                        continue;
                    }
                    let edge = coverage((d + line * 0.5).abs() - line * 0.5);
                    // Glyph coordinates: -1..1 across the shorter side.
                    let k = hw.min(hh);
                    let g = coverage(glyph(c.glyph, fx / k, fy / k, hw / k) * k);
                    let fill = if down { 0.42 } else { 0.16 };
                    let mut over = [0.0f32; 4];
                    blend(&mut over, [0.1, 0.1, 0.12], fill * inside);
                    blend(&mut over, WHITE, if down { 0.9 } else { 0.5 } * edge);
                    blend(&mut over, c.color, if down { 1.0 } else { 0.8 } * g);
                    let at = ((y * pw + x) * 4) as usize;
                    let dst = &mut px[at..at + 4];
                    for i in 0..4 {
                        dst[i] = over[i] + dst[i] * (1.0 - over[3]);
                    }
                }
            }
        }
        px.iter()
            .map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8)
            .collect()
    }
}

/// `color` at `alpha` over `dst` (premultiplied).
fn blend(dst: &mut [f32; 4], color: [f32; 3], alpha: f32) {
    let a = alpha.clamp(0.0, 1.0);
    for i in 0..3 {
        dst[i] = color[i] * a + dst[i] * (1.0 - a);
    }
    dst[3] = a + dst[3] * (1.0 - a);
}

/// How much of a pixel a shape covers, from its signed distance in pixels.
fn coverage(d: f32) -> f32 {
    (0.5 - d).clamp(0.0, 1.0)
}

/// Signed distance to a box of half size `hw` × `hh` with corners rounded by `r`.
fn rounded_box(x: f32, y: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let r = r.min(hw).min(hh);
    let qx = x.abs() - (hw - r);
    let qy = y.abs() - (hh - r);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - r
}

fn segment(px: f32, py: f32, (ax, ay): (f32, f32), (bx, by): (f32, f32)) -> f32 {
    let (bax, bay) = (bx - ax, by - ay);
    let (pax, pay) = (px - ax, py - ay);
    let t = ((pax * bax + pay * bay) / (bax * bax + bay * bay).max(1e-6)).clamp(0.0, 1.0);
    ((pax - bax * t).powi(2) + (pay - bay * t).powi(2)).sqrt()
}

/// A line from one point to another.
type Line = ((f32, f32), (f32, f32));

fn strokes(px: f32, py: f32, lines: &[Line], width: f32) -> f32 {
    lines
        .iter()
        .map(|&(a, b)| segment(px, py, a, b))
        .fold(f32::MAX, f32::min)
        - width
}

/// Signed distance to a filled polygon (even-odd).
fn polygon(px: f32, py: f32, points: &[(f32, f32)]) -> f32 {
    let mut d = f32::MAX;
    let mut inside = false;
    for i in 0..points.len() {
        let a = points[i];
        let b = points[(i + 1) % points.len()];
        d = d.min(segment(px, py, a, b));
        if (a.1 > py) != (b.1 > py) && px < (b.0 - a.0) * (py - a.1) / (b.1 - a.1) + a.0 {
            inside = !inside;
        }
    }
    if inside { -d } else { d }
}

/// Signed distance to a control's symbol; coordinates span -1..1 across the shorter side, `wide`
/// is the longer side's half extent in those units.
fn glyph(glyph: Glyph, x: f32, y: f32, wide: f32) -> f32 {
    let w = 0.085;
    match glyph {
        Glyph::Triangle => {
            let p = [(0.0, -0.48), (0.46, 0.34), (-0.46, 0.34)];
            strokes(x, y, &[(p[0], p[1]), (p[1], p[2]), (p[2], p[0])], w)
        }
        Glyph::Circle => ((x * x + y * y).sqrt() - 0.42).abs() - w,
        Glyph::Cross => strokes(x, y, &[((-0.4, -0.4), (0.4, 0.4)), ((-0.4, 0.4), (0.4, -0.4))], w),
        Glyph::Square => {
            let s = 0.38;
            strokes(
                x,
                y,
                &[((-s, -s), (s, -s)), ((s, -s), (s, s)), ((s, s), (-s, s)), ((-s, s), (-s, -s))],
                w,
            )
        }
        Glyph::Arrow(dx, dy) => {
            // A filled triangle pointing (dx, dy).
            let (tx, ty) = (dx * 0.45, dy * 0.45);
            let (nx, ny) = (-dy, dx);
            let base = (-dx * 0.25, -dy * 0.25);
            polygon(
                x,
                y,
                &[
                    (tx, ty),
                    (base.0 + nx * 0.4, base.1 + ny * 0.4),
                    (base.0 - nx * 0.4, base.1 - ny * 0.4),
                ],
            )
        }
        Glyph::L => strokes(x, y, &[((-0.25, -0.5), (-0.25, 0.5)), ((-0.25, 0.5), (0.3, 0.5))], w),
        Glyph::R => strokes(
            x,
            y,
            &[
                ((-0.3, -0.5), (-0.3, 0.5)),
                ((-0.3, -0.5), (0.12, -0.5)),
                ((0.12, -0.5), (0.3, -0.33)),
                ((0.3, -0.33), (0.3, -0.17)),
                ((0.3, -0.17), (0.12, 0.0)),
                ((0.12, 0.0), (-0.3, 0.0)),
                ((0.0, 0.0), (0.32, 0.5)),
            ],
            w,
        ),
        Glyph::Select => {
            let s = (0.45 * wide).min(0.7);
            strokes(x, y, &[((-s, -0.22), (s, -0.22)), ((-s, 0.22), (s, 0.22))], w)
        }
        Glyph::Start => polygon(x, y, &[(0.4, 0.0), (-0.3, -0.42), (-0.3, 0.42)]),
        Glyph::Star => {
            let mut p = Vec::with_capacity(10);
            for i in 0..10 {
                let a = std::f32::consts::PI * (i as f32 / 5.0) - std::f32::consts::FRAC_PI_2;
                let r = if i % 2 == 0 { 0.55 } else { 0.23 };
                p.push((a.cos() * r, a.sin() * r + 0.04));
            }
            polygon(x, y, &p)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingers_press_the_controls_under_them() {
        let mut c = Controls::new(2257, 1080);
        let cross = c.controls.iter().find(|c| c.action == Action::Button("cross")).unwrap();
        let (cx, cy) = (cross.cx, cross.cy);
        let (pad_x, pad_y, reach) = c.dpad;
        let (a, free) = c.touch(&[(cx, cy), (pad_x - reach * 0.7, pad_y - reach * 0.7), (1128.0, 400.0)]);
        assert!(a.contains(&Action::Button("cross")));
        assert!(a.contains(&Action::Button("left")) && a.contains(&Action::Button("up")));
        assert_eq!(free, vec![(1128.0, 400.0)]);
        let (w, h, px) = c.picture();
        assert_eq!(px.len(), (w * h * 4) as usize);
        assert!(px.chunks(4).any(|p| p[3] > 100));
        // A press lights its control, and only that.
        assert!(c.set_pressed(&[Action::Button("cross")]));
        let (_, _, lit) = c.picture();
        let cross = *c.controls.iter().find(|c| c.action == Action::Button("cross")).unwrap();
        let (x0, x1, y0, y1) = c.rect(&cross);
        let changed: Vec<usize> = (0..px.len()).filter(|&i| px[i] != lit[i]).collect();
        assert!(!changed.is_empty());
        assert!(changed.iter().all(|&i| {
            let p = (i / 4) as u32;
            (x0..x1).contains(&(p % w)) && (y0..y1).contains(&(p / w))
        }));
    }
}
