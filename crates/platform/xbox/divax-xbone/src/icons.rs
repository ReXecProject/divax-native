//! Generates all Xbox One UWP MSIX visual assets (tiles, store logo, splash screen) from the
//! project's logo (`assets/icon.png`).

/// The project's logo (`assets/icon.png`, 1024 × 1024).
const LOGO: &[u8] = include_bytes!("../../../../../assets/icon.png");

/// Background RGB for wide tiles and splash screen (`#0E0F13`).
const BG: [f32; 4] = [14.0 / 255.0, 15.0 / 255.0, 19.0 / 255.0, 1.0];

/// One generated MSIX visual asset: relative path under `Assets/` and PNG bytes.
pub struct Asset {
    pub file_name: &'static str,
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

struct Image {
    width: usize,
    height: usize,
    /// Premultiplied RGBA, 0..1.
    pixels: Vec<[f32; 4]>,
}

fn decode(png_bytes: &[u8]) -> Result<Image, String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| format!("logo: {e}"))?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or("logo: too large")?];
    let info = reader.next_frame(&mut buf).map_err(|e| format!("logo: {e}"))?;
    let channels = info.color_type.samples();
    let (width, height) = (info.width as usize, info.height as usize);
    let pixels = buf[..info.buffer_size()]
        .chunks(channels)
        .map(|c| {
            let v = |i: usize| c[i.min(channels - 1)] as f32 / 255.0;
            let (r, g, b) = if channels >= 3 {
                (v(0), v(1), v(2))
            } else {
                (v(0), v(0), v(0))
            };
            let a = if channels == 4 || channels == 2 {
                v(channels - 1)
            } else {
                1.0
            };
            [r * a, g * a, b * a, a]
        })
        .collect();
    Ok(Image {
        width,
        height,
        pixels,
    })
}

fn encode(width: usize, height: usize, pixels: &[[f32; 4]]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, width as u32, height as u32);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    e.set_compression(png::Compression::High);
    let bytes: Vec<u8> = pixels
        .iter()
        .flat_map(|&[r, g, b, a]| {
            let un = |v: f32| if a > 0.0 { (v / a).clamp(0.0, 1.0) } else { 0.0 };
            let q = |v: f32| (v * 255.0 + 0.5) as u8;
            [q(un(r)), q(un(g)), q(un(b)), q(a.clamp(0.0, 1.0))]
        })
        .collect();
    let mut w = e.write_header().expect("PNG header to memory");
    w.write_image_data(&bytes).expect("PNG data to memory");
    drop(w);
    out
}

/// Render `logo` centered onto a `width × height` canvas with `fill` background and the logo
/// occupying `logo_fraction` of the shorter edge.
fn render_canvas(
    logo: &Image,
    width: usize,
    height: usize,
    fill: [f32; 4],
    logo_fraction: f32,
) -> Vec<[f32; 4]> {
    let side = (width.min(height) as f32 * logo_fraction).max(1.0);
    let ox = (width as f32 - side) * 0.5;
    let oy = (height as f32 - side) * 0.5;
    let src_side = logo.width.max(logo.height) as f32;
    let step = src_side / side;
    let n = (step.ceil() as usize).clamp(1, 8);
    let mut out = vec![fill; width * height];
    for dy in 0..height {
        for dx in 0..width {
            let lx = dx as f32 - ox;
            let ly = dy as f32 - oy;
            if lx + 1.0 <= 0.0 || ly + 1.0 <= 0.0 || lx >= side || ly >= side {
                continue;
            }
            let mut sum = [0f32; 4];
            let mut samples = 0usize;
            for sy in 0..n {
                for sx in 0..n {
                    let fx = lx + (sx as f32 + 0.5) / n as f32;
                    let fy = ly + (sy as f32 + 0.5) / n as f32;
                    samples += 1;
                    if fx < 0.0 || fy < 0.0 || fx >= side || fy >= side {
                        continue;
                    }
                    let u = (fx * step).floor() as isize;
                    let v = (fy * step).floor() as isize;
                    if u >= 0 && v >= 0 && (u as usize) < logo.width && (v as usize) < logo.height {
                        let p = logo.pixels[v as usize * logo.width + u as usize];
                        for (s, c) in sum.iter_mut().zip(p) {
                            *s += c;
                        }
                    }
                }
            }
            let k = samples.max(1) as f32;
            let fg = sum.map(|v| v / k);
            // Porter-Duff source-over premultiplied composite onto `fill`.
            let inv = 1.0 - fg[3];
            out[dy * width + dx] = [
                fg[0] + fill[0] * inv,
                fg[1] + fill[1] * inv,
                fg[2] + fill[2] * inv,
                fg[3] + fill[3] * inv,
            ];
        }
    }
    out
}

/// Generate all standard UWP / Xbox One MSIX icon and splash screen PNGs from the project logo.
pub fn generate_all() -> Result<Vec<Asset>, String> {
    let logo = decode(LOGO)?;
    let specs: &[(&str, usize, usize, f32)] = &[
        ("StoreLogo.png", 50, 50, 1.0),
        ("Square44x44Logo.png", 44, 44, 1.0),
        ("Square150x150Logo.png", 150, 150, 0.84),
        ("Wide310x150Logo.png", 310, 150, 0.78),
        ("SplashScreen.png", 620, 300, 0.62),
    ];
    let mut assets = Vec::with_capacity(specs.len());
    for &(file_name, width, height, frac) in specs {
        let pixels = render_canvas(&logo, width, height, BG, frac);
        assets.push(Asset {
            file_name,
            width: width as u32,
            height: height as u32,
            png: encode(width, height, &pixels),
        });
    }
    Ok(assets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_all_xbox_msix_visual_assets() {
        let assets = generate_all().unwrap();
        assert_eq!(assets.len(), 5);
        for asset in &assets {
            let reader = png::Decoder::new(std::io::Cursor::new(&asset.png))
                .read_info()
                .unwrap();
            assert_eq!(reader.info().width, asset.width);
            assert_eq!(reader.info().height, asset.height);
        }
    }
}
