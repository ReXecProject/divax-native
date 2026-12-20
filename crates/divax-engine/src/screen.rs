//! Framebuffer scaling helpers and overlay image type.
//!
//! The game is rendered at a quarter-step multiple of the Vita's 960 × 544 frame and always
//! stretched to the window. There is no screen-fit choice: the picture fills the output surface.

/// A picture drawn over the whole window, above the game: premultiplied RGBA, any size (it is
/// stretched to the window).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overlay {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Scale a framebuffer dimension by quarter-steps (`scale_q / 4`), rounded to the nearest pixel.
#[inline]
pub fn scale_dim(dim: u32, scale_q: u32) -> u32 {
    let q = scale_q.clamp(2, 32);
    ((u64::from(dim) * u64::from(q) + 2) / 4).max(1) as u32
}

/// Scale a scissor/viewport origin coordinate by quarter-steps (`scale_q / 4`).
#[inline]
pub fn scale_coord(coord: u32, scale_q: u32) -> u32 {
    let q = scale_q.clamp(2, 32);
    ((u64::from(coord) * u64::from(q)) / 4) as u32
}

/// 5×7 uppercase/digit glyph rows (bit 4 = leftmost pixel).
fn glyph(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'm' => [0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10001, 0b10001],
        's' => [0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        _ => [0; 7],
    }
}

#[inline]
fn blend_pm(dst: &mut [u8], r: u8, g: u8, b: u8, a: u8) {
    let af = f32::from(a) / 255.0;
    let inv = 1.0 - af;
    dst[0] = (f32::from(r) * af + f32::from(dst[0]) * inv).round().clamp(0.0, 255.0) as u8;
    dst[1] = (f32::from(g) * af + f32::from(dst[1]) * inv).round().clamp(0.0, 255.0) as u8;
    dst[2] = (f32::from(b) * af + f32::from(dst[2]) * inv).round().clamp(0.0, 255.0) as u8;
    dst[3] = (f32::from(a) + f32::from(dst[3]) * inv).round().clamp(0.0, 255.0) as u8;
}

fn draw_text(
    pixels: &mut [u8],
    canvas_w: u32,
    canvas_h: u32,
    mut x: i32,
    y: i32,
    scale: i32,
    text: &str,
    color: (u8, u8, u8, u8),
) {
    for ch in text.chars() {
        let adv = if ch == ' ' {
            4 * scale
        } else if ch == '.' {
            3 * scale
        } else {
            let rows = glyph(ch);
            for (ry, row) in rows.iter().enumerate() {
                for rx in 0..5 {
                    if (row >> (4 - rx)) & 1 == 0 {
                        continue;
                    }
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = x + rx * scale + sx;
                            let py = y + ry as i32 * scale + sy;
                            if px >= 0 && py >= 0 && (px as u32) < canvas_w && (py as u32) < canvas_h
                            {
                                let idx = ((py as u32 * canvas_w + px as u32) * 4) as usize;
                                blend_pm(&mut pixels[idx..idx + 4], color.0, color.1, color.2, color.3);
                            }
                        }
                    }
                }
            }
            6 * scale
        };
        x += adv;
    }
}

fn text_width(text: &str, scale: i32) -> i32 {
    text.chars()
        .map(|ch| match ch {
            ' ' => 4 * scale,
            '.' => 3 * scale,
            _ => 6 * scale,
        })
        .sum()
}

/// Build a modern, translucent, rounded-pill FPS overlay anchored in the top-right corner of a
/// `960×544` logical canvas (shared across Linux, Android, macOS, iOS, Windows, and Xbox One).
/// Shows only `FPS` and frame time in `ms` — never resolution multipliers like `2.5x`.
pub fn fps_overlay(fps: f32, frame_ms: f32) -> Overlay {
    const W: u32 = 960;
    const H: u32 = 544;
    let mut pixels = vec![0u8; (W * H * 4) as usize];

    let fps_int = fps.round().clamp(0.0, 999.0) as u32;
    let ms_val = frame_ms.clamp(0.0, 999.9);
    let fps_num = format!("{fps_int}");
    let fps_lbl = "FPS";
    let ms_str = format!("{ms_val:.1}ms");

    let s = 2i32;
    let pad_x = 12i32;
    let dot_d = 8i32;
    let gap = 7i32;
    let content_w = dot_d + gap + text_width(&fps_num, s) + 4 + text_width(fps_lbl, 1) + 10 + text_width(&ms_str, 1);
    let pill_w = content_w + pad_x * 2;
    let pill_h = 26i32;
    let margin_x = 14i32;
    let margin_y = 12i32;
    let x0 = W as i32 - margin_x - pill_w;
    let y0 = margin_y;
    let radius = 10.0f32;

    // Anti-aliased rounded glass pill with subtle 1px border.
    let cx_half = pill_w as f32 * 0.5;
    let cy_half = pill_h as f32 * 0.5;
    for py in (y0 - 1).max(0)..=(y0 + pill_h + 1).min(H as i32 - 1) {
        for px in (x0 - 1).max(0)..=(x0 + pill_w + 1).min(W as i32 - 1) {
            let lx = (px as f32 + 0.5) - (x0 as f32 + cx_half);
            let ly = (py as f32 + 0.5) - (y0 as f32 + cy_half);
            let qx = (lx.abs() - (cx_half - radius)).max(0.0);
            let qy = (ly.abs() - (cy_half - radius)).max(0.0);
            let dist = (qx * qx + qy * qy).sqrt() - radius;
            let fill_cov = (0.5 - dist).clamp(0.0, 1.0);
            if fill_cov <= 0.0 {
                continue;
            }
            let idx = ((py as u32 * W + px as u32) * 4) as usize;
            let bg_a = (fill_cov * 165.0).round() as u8;
            blend_pm(&mut pixels[idx..idx + 4], 12, 16, 24, bg_a);

            // Subtle 1px light border ring.
            let border = (1.0 - (dist + 0.6).abs()).clamp(0.0, 1.0);
            if border > 0.0 {
                let ba = (border * 46.0).round() as u8;
                blend_pm(&mut pixels[idx..idx + 4], 255, 255, 255, ba);
            }
        }
    }

    // Status indicator dot colored by frame rate.
    let (dr, dg, db) = if fps_int >= 58 {
        (74, 222, 128) // emerald
    } else if fps_int >= 40 {
        (251, 191, 36) // amber
    } else {
        (248, 113, 113) // coral
    };
    let dot_cx = (x0 + pad_x + dot_d / 2) as f32;
    let dot_cy = (y0 + pill_h / 2) as f32;
    let dot_r = 3.2f32;
    for py in (y0 + 4)..(y0 + pill_h - 4) {
        for px in (x0 + pad_x - 2)..(x0 + pad_x + dot_d + 2) {
            let dx = px as f32 + 0.5 - dot_cx;
            let dy = py as f32 + 0.5 - dot_cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (dot_r + 0.6 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                let idx = ((py as u32 * W + px as u32) * 4) as usize;
                blend_pm(&mut pixels[idx..idx + 4], dr, dg, db, (cov * 240.0).round() as u8);
            }
        }
    }

    // Crisp FPS number, "FPS" label, and frame time in ms.
    let mut tx = x0 + pad_x + dot_d + gap;
    draw_text(&mut pixels, W, H, tx, y0 + 6, s, &fps_num, (246, 249, 252, 248));
    tx += text_width(&fps_num, s) + 4;
    draw_text(&mut pixels, W, H, tx, y0 + 13, 1, fps_lbl, (176, 188, 206, 215));
    tx += text_width(fps_lbl, 1) + 10;
    draw_text(&mut pixels, W, H, tx, y0 + 13, 1, &ms_str, (152, 165, 186, 198));

    Overlay {
        width: W,
        height: H,
        pixels,
    }
}

/// Composite `top` over `base` in premultiplied RGBA (matching `base`'s dimensions when equal).
pub fn composite_overlay(base: &Overlay, top: &Overlay) -> Overlay {
    if base.width != top.width || base.height != top.height {
        return base.clone();
    }
    let mut pixels = base.pixels.clone();
    for (dst, src) in pixels.chunks_exact_mut(4).zip(top.pixels.chunks_exact(4)) {
        if src[3] == 0 {
            continue;
        }
        let inv = 1.0 - f32::from(src[3]) / 255.0;
        for i in 0..4 {
            dst[i] = (f32::from(src[i]) + f32::from(dst[i]) * inv)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
    }
    Overlay {
        width: base.width,
        height: base.height,
        pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quarter_step_scaling() {
        assert_eq!(scale_dim(960, 7), 1680);
        assert_eq!(scale_coord(544, 6), 816);
        assert_eq!(scale_dim(544, 5), 680);
    }

    #[test]
    fn fps_overlay_renders_only_in_top_right_corner() {
        let o = fps_overlay(120.0, 8.3);
        assert_eq!((o.width, o.height), (960, 544));
        // Top-left and center must remain completely transparent.
        assert_eq!(o.pixels[3], 0);
        let mid = ((272 * 960 + 480) * 4 + 3) as usize;
        assert_eq!(o.pixels[mid], 0);
        // Top-right pill must be opaque/translucent.
        let pill = ((25 * 960 + 910) * 4 + 3) as usize;
        assert!(o.pixels[pill] > 100);
    }
}
