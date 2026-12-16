//! Build PNG iOS app icons from the installed game's `app0/sce_sys/icon0.png` (or a clean
//! fallback tile).

use std::path::Path;

fn encode_square_rgba(src_rgba: &[u8], sw: u32, sh: u32, side: u32) -> Result<Vec<u8>, String> {
    let mut dst = Vec::with_capacity((side * side * 4) as usize);
    for dy in 0..side {
        let sy = ((u64::from(dy) * u64::from(sh)) / u64::from(side)) as usize;
        for dx in 0..side {
            let sx = ((u64::from(dx) * u64::from(sw)) / u64::from(side)) as usize;
            let idx = (sy * sw as usize + sx) * 4;
            dst.extend_from_slice(&src_rgba[idx..idx + 4]);
        }
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, side, side);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()
        .and_then(|mut w| w.write_image_data(&dst))
        .map_err(|e| format!("png encode failed: {e}"))?;
    Ok(out)
}

pub fn bundle_icons(app0: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    let candidates = [
        app0.join("sce_sys/icon0.png"),
        app0.join("sce_sys/livearea/contents/bg0.png"),
    ];
    let (src, sw, sh) = candidates
        .iter()
        .find_map(|p| {
            let file = std::fs::File::open(p).ok()?;
            let mut dec = png::Decoder::new(std::io::BufReader::new(file));
            dec.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
            let mut reader = dec.read_info().ok()?;
            let mut buf = vec![0u8; reader.output_buffer_size()?];
            let info = reader.next_frame(&mut buf).ok()?;
            buf.truncate(info.buffer_size());
            Some((buf, info.width, info.height))
        })
        .unwrap_or_else(|| {
            let side = 128u32;
            let mut px = Vec::with_capacity((side * side * 4) as usize);
            for y in 0..side {
                for x in 0..side {
                    let r = ((x + y) * 180 / (2 * side)) as u8;
                    px.extend_from_slice(&[24, 140u8.saturating_add(r / 3), 185, 255]);
                }
            }
            (px, side, side)
        });

    let mut out = Vec::new();
    for (name, side) in [
        ("AppIcon60x60@2x.png", 120),
        ("AppIcon60x60@3x.png", 180),
        ("AppIcon76x76@2x~ipad.png", 152),
    ] {
        out.push((name.to_string(), encode_square_rgba(&src, sw, sh, side)?));
    }
    Ok(out)
}
