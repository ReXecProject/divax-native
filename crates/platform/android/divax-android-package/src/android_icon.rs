//! The launcher icon, drawn from the project's logo (`assets/icon.png`) for each screen
//! density: the whole logo for old launchers, and for Android 8 and later an adaptive icon, the
//! logo's white emblem over black, which the launcher shapes as it likes (circle, squircle,
//! square) and Android 13 recolours for themed icons.

/// The project's logo, 1024 × 1024: a black rounded square holding a white ring and emblem.
const LOGO: &[u8] = include_bytes!("../../../../../assets/icon.png");
/// The ring's centre and outer radius in the logo, in pixels.
const RING: (f32, f32, f32) = (512.0, 511.0, 378.0);
/// The densities Android has buckets for, and the 48 dp legacy icon's size in each.
const DENSITIES: [u16; 5] = [160, 240, 320, 480, 640];
/// The adaptive icon's layers are 108 dp; launchers show the middle 72 dp at most and keep a
/// 66 dp circle whole. The ring is drawn that size.
const LAYER_DP: f32 = 108.0;
const SAFE_DP: f32 = 66.0;
/// The background layer: the logo's black.
pub const BACKGROUND: u32 = 0xff00_0000;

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
            let (r, g, b) = if channels >= 3 { (v(0), v(1), v(2)) } else { (v(0), v(0), v(0)) };
            let a = if channels == 4 || channels == 2 { v(channels - 1) } else { 1.0 };
            [r * a, g * a, b * a, a]
        })
        .collect();
    Ok(Image { width, height, pixels })
}

fn encode(size: usize, pixels: &[[f32; 4]]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, size as u32, size as u32);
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

/// A `size` × `size` picture of the square of `image` with corner `(x0, y0)` and side `side`
/// (it may reach outside the image: transparent there), each pixel the average of the source
/// pixels it covers; `map` changes a source pixel first.
fn resample(image: &Image, (x0, y0, side): (f32, f32, f32), size: usize, map: impl Fn(f32, f32, [f32; 4]) -> [f32; 4]) -> Vec<[f32; 4]> {
    let step = side / size as f32;
    // Samples per output pixel and axis: at least one per source pixel covered.
    let n = (step.ceil() as usize).clamp(1, 16);
    let mut out = Vec::with_capacity(size * size);
    for dy in 0..size {
        for dx in 0..size {
            let mut sum = [0f32; 4];
            for sy in 0..n {
                for sx in 0..n {
                    let x = x0 + (dx as f32 + (sx as f32 + 0.5) / n as f32) * step;
                    let y = y0 + (dy as f32 + (sy as f32 + 0.5) / n as f32) * step;
                    let (ix, iy) = (x.floor(), y.floor());
                    if ix < 0.0 || iy < 0.0 || ix as usize >= image.width || iy as usize >= image.height {
                        continue;
                    }
                    let p = map(x, y, image.pixels[iy as usize * image.width + ix as usize]);
                    for (s, v) in sum.iter_mut().zip(p) {
                        *s += v;
                    }
                }
            }
            let k = (n * n) as f32;
            out.push(sum.map(|v| v / k));
        }
    }
    out
}

/// The icon's pictures: `(legacy, foreground)`, each `(dpi, PNG)`.
#[allow(clippy::type_complexity)]
pub fn pictures() -> Result<(Vec<(u16, Vec<u8>)>, Vec<(u16, Vec<u8>)>), String> {
    let logo = decode(LOGO)?;
    let whole = (0.0, 0.0, logo.width.max(logo.height) as f32);
    let (cx, cy, r) = RING;
    // The layer is 108 dp of which the ring takes 66: so many logo pixels wide.
    let side = 2.0 * r * LAYER_DP / SAFE_DP;
    let layer = (cx - side / 2.0, cy - side / 2.0, side);
    // The emblem: white wherever the logo is light, inside the ring; nothing elsewhere.
    let emblem = |x: f32, y: f32, [_, g, _, a]: [f32; 4]| {
        let inside = (r + 0.5 - ((x - cx).powi(2) + (y - cy).powi(2)).sqrt()).clamp(0.0, 1.0);
        let alpha = (g * inside).min(a);
        [alpha, alpha, alpha, alpha]
    };
    let mut legacy = Vec::new();
    let mut foreground = Vec::new();
    for dpi in DENSITIES {
        let scale = dpi as f32 / 160.0;
        let icon = (48.0 * scale).round() as usize;
        legacy.push((dpi, encode(icon, &resample(&logo, whole, icon, |_, _, p| p))));
        let layer_px = (LAYER_DP * scale).round() as usize;
        foreground.push((dpi, encode(layer_px, &resample(&logo, layer, layer_px, emblem))));
    }
    Ok((legacy, foreground))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_density_has_both_pictures_at_its_size() {
        let (legacy, foreground) = pictures().unwrap();
        let size = |png_bytes: &[u8]| {
            let r = png::Decoder::new(std::io::Cursor::new(png_bytes)).read_info().unwrap();
            (r.info().width, r.info().height)
        };
        let sizes: Vec<_> = legacy.iter().map(|(d, p)| (*d, size(p))).collect();
        assert_eq!(sizes, [(160, (48, 48)), (240, (72, 72)), (320, (96, 96)), (480, (144, 144)), (640, (192, 192))]);
        let sizes: Vec<_> = foreground.iter().map(|(_, p)| size(p).0).collect();
        assert_eq!(sizes, [108, 162, 216, 324, 432]);
    }

    /// `DIVAX_ICON_PREVIEW=<dir>`: writes the pictures there to look at.
    #[test]
    fn preview() {
        let Some(dir) = std::env::var_os("DIVAX_ICON_PREVIEW") else { return };
        let dir = std::path::PathBuf::from(dir);
        let (legacy, foreground) = pictures().unwrap();
        for (dpi, png) in legacy {
            std::fs::write(dir.join(format!("legacy-{dpi}.png")), png).unwrap();
        }
        for (dpi, png) in foreground {
            std::fs::write(dir.join(format!("foreground-{dpi}.png")), png).unwrap();
        }
    }
}
