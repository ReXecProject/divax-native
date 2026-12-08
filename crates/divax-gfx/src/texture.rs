//! Texture memory: how big a texture's top level is and how to read its texels.
//!
//! Formats are `SceGxmTextureFormat` words: base format in the top byte, component order in bits
//! 12..14. Only the formats the game has been seen to use are decoded; others are an error.

use crate::stream::Texture;

/// Base formats (top byte).
pub const U8X4: u32 = 0x0C;
pub const F16X4: u32 = 0x1B;
pub const U8X3: u32 = 0x98;
pub const UBC1: u32 = 0x85;
pub const UBC2: u32 = 0x86;
pub const UBC3: u32 = 0x87;
pub const YUV420P2: u32 = 0x90;
pub const YUV420P3: u32 = 0x91;

/// Texture types (`SceGxmTextureType >> 29`).
pub const SWIZZLED: u32 = 0;
pub const CUBE: u32 = 2;
pub const LINEAR: u32 = 3;
pub const SWIZZLED_ARBITRARY: u32 = 5;
pub const CUBE_ARBITRARY: u32 = 7;

impl Texture {
    pub fn is_cube(&self) -> bool {
        matches!(self.texture_type, CUBE | CUBE_ARBITRARY)
    }

    /// Whether its texels are in Morton order.
    fn swizzled(&self) -> bool {
        self.is_cube() || matches!(self.texture_type, SWIZZLED | SWIZZLED_ARBITRARY)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Format(u32),
    Layout(u32),
    Truncated,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Format(v) => write!(f, "texture format 0x{v:08x} is not decoded"),
            Error::Layout(v) => write!(f, "texture layout {v} is not decoded"),
            Error::Truncated => write!(f, "texture data truncated"),
        }
    }
}

/// Bytes per 4×4 block for block-compressed formats.
fn block_bytes(base: u32) -> Option<u32> {
    match base {
        UBC1 => Some(8),
        UBC2 | UBC3 => Some(16),
        _ => None,
    }
}

fn texel_bytes(base: u32) -> Option<u32> {
    match base {
        U8X3 => Some(3),
        U8X4 => Some(4),
        F16X4 => Some(8),
        _ => None,
    }
}

/// Texels per row of a linear texture: rows are padded to eight texels.
fn row(t: &Texture, bytes: u32) -> u32 {
    if t.stride != 0 {
        t.stride
    } else {
        t.width.next_multiple_of(8) * bytes
    }
}

/// Bytes of the top level (of all six, from the first to the last, for a cube).
pub fn top_level_size(t: &Texture) -> Result<u32, Error> {
    let one = level_size(t, t.width, t.height)?;
    Ok(if t.is_cube() {
        5 * face_stride(t)? + one
    } else {
        one
    })
}

/// The levels of a swizzled 2D texture's mip chain, largest first, each as a texture of its own
/// size and its offset from the top level's start; the top level alone for other textures.
/// `min_side`: the smallest width or height a level may have (4 for block-compressed images).
pub fn mip_chain(t: &Texture, min_side: u32) -> Result<Vec<(Texture, u32)>, Error> {
    let chained = t.mip_count > 1
        && matches!(t.texture_type, SWIZZLED | SWIZZLED_ARBITRARY)
        && !matches!(t.format >> 24, YUV420P2 | YUV420P3);
    let mut levels = vec![(*t, 0)];
    if !chained {
        return Ok(levels);
    }
    let mut offset = 0;
    let (mut w, mut h) = (t.width, t.height);
    for _ in 1..t.mip_count {
        offset += level_size(t, w, h)?;
        (w, h) = ((w / 2).max(1), (h / 2).max(1));
        if w.min(h) < min_side || (min_side > 1 && (w % min_side != 0 || h % min_side != 0)) {
            break;
        }
        levels.push((Texture { width: w, height: h, ..*t }, offset));
        if w == 1 && h == 1 {
            break;
        }
    }
    Ok(levels)
}

/// Bytes of one image of the given size in a texture's layout.
fn level_size(t: &Texture, width: u32, height: u32) -> Result<u32, Error> {
    let base = t.format >> 24;
    if matches!(base, YUV420P2 | YUV420P3) {
        let stride = if t.stride != 0 {
            t.stride
        } else {
            width.next_multiple_of(8)
        };
        let h = height.next_multiple_of(2);
        return Ok(stride * h * 3 / 2);
    }
    if let Some(bytes) = block_bytes(base) {
        return Ok(width.div_ceil(4) * height.div_ceil(4) * bytes);
    }
    let bytes = texel_bytes(base).ok_or(Error::Format(t.format))?;
    if t.swizzled() {
        Ok(width.next_power_of_two() * height.next_power_of_two() * bytes)
    } else if t.texture_type == 4 {
        Err(Error::Layout(t.texture_type))
    } else {
        Ok(row(t, bytes) * height)
    }
}

/// From one cube face to the next: with mips, a face is laid out as if it had all of them, and
/// faces from a certain size on start at multiples of 2 KiB.
fn face_stride(t: &Texture) -> Result<u32, Error> {
    if t.mip_count == 0 {
        return level_size(t, t.width, t.height);
    }
    let (mut w, mut h, mut size) = (t.width, t.height, 0);
    while w > 0 && h > 0 {
        size += level_size(t, w, h)?;
        (w, h) = (w / 2, h / 2);
    }
    let base = t.format >> 24;
    let texel = texel_bytes(base).unwrap_or(1);
    let least = match texel {
        8 => 8,
        2 | 4 => 16,
        1 => 32,
        _ => u32::MAX,
    };
    Ok(if t.width.min(t.height) >= least {
        size.next_multiple_of(2048)
    } else {
        size.next_multiple_of(4)
    })
}

/// IEEE half to single.
pub fn half(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let (exp, frac) = (i32::from((h >> 10) & 0x1F), f32::from(h & 0x3FF));
    match exp {
        0 => sign * frac * 2f32.powi(-24),
        0x1F if frac == 0.0 => sign * f32::INFINITY,
        0x1F => f32::NAN,
        _ => sign * (1.0 + frac / 1024.0) * 2f32.powi(exp - 15),
    }
}

#[inline(always)]
fn part1by1(mut v: u32) -> u32 {
    v &= 0x0000_ffff;
    v = (v | (v << 8)) & 0x00ff_00ff;
    v = (v | (v << 4)) & 0x0f0f_0f0f;
    v = (v | (v << 2)) & 0x3333_3333;
    (v | (v << 1)) & 0x5555_5555
}

/// Position of (x, y) in a swizzled (Morton order) image of `w × h`: y takes the even bits; past
/// the smaller side's bits, the larger side's follow in order.
#[inline(always)]
pub fn morton(x: u32, y: u32, w: u32, h: u32) -> u32 {
    let shared = w.min(h).trailing_zeros();
    let mask = if shared >= 16 { 0xFFFF } else { (1u32 << shared) - 1 };
    let out = part1by1(y & mask) | (part1by1(x & mask) << 1);
    let rest = if w > h { x >> shared } else { y >> shared };
    out | rest << (2 * shared)
}

/// A decoded top level: RGBA floats, row by row (a cube's six faces one after another).
#[derive(Debug, Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub cube: bool,
    pub texels: Vec<[f32; 4]>,
}

fn rgb565(c: u16) -> [f32; 3] {
    [
        f32::from(c >> 11) / 31.0,
        f32::from((c >> 5) & 0x3F) / 63.0,
        f32::from(c & 0x1F) / 31.0,
    ]
}

/// The sixteen colours of a BC1 colour block. `four` forces the four-colour mode (BC2/BC3).
fn bc1_colors(b: &[u8], four: bool) -> [[f32; 4]; 16] {
    let (c0, c1) = (
        u16::from_le_bytes([b[0], b[1]]),
        u16::from_le_bytes([b[2], b[3]]),
    );
    let (p, q) = (rgb565(c0), rgb565(c1));
    let mix = |a: f32, b: f32| [0, 1, 2].map(|i| p[i] * a + q[i] * b);
    let (third, fourth) = if four || c0 > c1 {
        let (a, b) = (mix(2.0 / 3.0, 1.0 / 3.0), mix(1.0 / 3.0, 2.0 / 3.0));
        ([a[0], a[1], a[2], 1.0], [b[0], b[1], b[2], 1.0])
    } else {
        let a = mix(0.5, 0.5);
        ([a[0], a[1], a[2], 1.0], [0.0; 4])
    };
    let table = [
        [p[0], p[1], p[2], 1.0],
        [q[0], q[1], q[2], 1.0],
        third,
        fourth,
    ];
    let bits = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    std::array::from_fn(|i| table[(bits >> (2 * i)) as usize & 3])
}

/// The sixteen alphas of a BC3 alpha block.
fn bc3_alphas(b: &[u8]) -> [f32; 16] {
    let (a0, a1) = (f32::from(b[0]), f32::from(b[1]));
    let mut table = [a0, a1, 0.0, 0.0, 0.0, 0.0, 0.0, 255.0];
    if b[0] > b[1] {
        for i in 1..7 {
            table[i + 1] = (a0 * (7 - i) as f32 + a1 * i as f32) / 7.0;
        }
    } else {
        for i in 1..5 {
            table[i + 1] = (a0 * (5 - i) as f32 + a1 * i as f32) / 5.0;
        }
    }
    let bits = u64::from_le_bytes([b[2], b[3], b[4], b[5], b[6], b[7], 0, 0]);
    std::array::from_fn(|i| table[(bits >> (3 * i)) as usize & 7] / 255.0)
}

/// Component order of four-component formats: how the stored components 0..3 (least significant
/// first) become r, g, b, a.
fn order4(format: u32, v: [f32; 4]) -> [f32; 4] {
    let [a, b, c, d] = v;
    match (format >> 12) & 7 {
        0 => [a, b, c, d],   // ABGR
        1 => [c, b, a, d],   // ARGB
        2 => [d, c, b, a],   // RGBA
        3 => [b, c, d, a],   // BGRA
        4 => [a, b, c, 1.0], // 1BGR
        5 => [c, b, a, 1.0], // 1RGB
        6 => [d, c, b, 1.0], // RGB1
        _ => [b, c, d, 1.0], // BGR1
    }
}

/// Decode the top level from its memory.
pub fn decode(t: &Texture, data: &[u8]) -> Result<Image, Error> {
    if !t.is_cube() {
        return decode_one(t, data);
    }
    let stride = face_stride(t)? as usize;
    let mut texels = Vec::new();
    for face in 0..6 {
        let face = data.get(face * stride..).ok_or(Error::Truncated)?;
        texels.extend(decode_one(t, face)?.texels);
    }
    Ok(Image {
        width: t.width,
        height: t.height,
        cube: true,
        texels,
    })
}

fn decode_one(t: &Texture, data: &[u8]) -> Result<Image, Error> {
    let base = t.format >> 24;
    let (w, h) = (t.width, t.height);
    if matches!(base, YUV420P2 | YUV420P3) {
        let rgba = decode_yuv420_rgba8(t, data)?;
        let texels = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| [0, 1, 2, 3].map(|i| f32::from(p[i]) / 255.0))
            .collect();
        return Ok(Image {
            width: w,
            height: h,
            cube: false,
            texels,
        });
    }
    let mut texels = vec![[0f32; 4]; (w * h) as usize];
    if let Some(bytes) = block_bytes(base) {
        let (bw, bh) = (w.div_ceil(4), h.div_ceil(4));
        for by in 0..bh {
            for bx in 0..bw {
                let index = match t.texture_type {
                    _ if t.swizzled() => {
                        morton(bx, by, bw.next_power_of_two(), bh.next_power_of_two())
                    }
                    LINEAR => by * bw + bx,
                    other => return Err(Error::Layout(other)),
                };
                let at = (index * bytes) as usize;
                let b = data.get(at..at + bytes as usize).ok_or(Error::Truncated)?;
                let mut colors = match base {
                    UBC1 => bc1_colors(b, false),
                    _ => bc1_colors(&b[8..], true),
                };
                match base {
                    UBC3 => {
                        for (c, a) in colors.iter_mut().zip(bc3_alphas(b)) {
                            c[3] = a;
                        }
                    }
                    UBC2 => {
                        let bits = u64::from_le_bytes(b[..8].try_into().unwrap_or([0; 8]));
                        for (i, c) in colors.iter_mut().enumerate() {
                            c[3] = ((bits >> (4 * i)) & 0xF) as f32 / 15.0;
                        }
                    }
                    _ => {}
                }
                for (i, c) in colors.iter().enumerate() {
                    let (x, y) = (bx * 4 + i as u32 % 4, by * 4 + i as u32 / 4);
                    if x < w && y < h {
                        texels[(y * w + x) as usize] = order4(t.format, *c);
                    }
                }
            }
        }
        return Ok(Image {
            width: w,
            height: h,
            cube: false,
            texels,
        });
    }
    let bytes = texel_bytes(base).ok_or(Error::Format(t.format))?;
    for y in 0..h {
        for x in 0..w {
            let at = match t.texture_type {
                _ if t.swizzled() => {
                    morton(x, y, w.next_power_of_two(), h.next_power_of_two()) * bytes
                }
                4 => return Err(Error::Layout(t.texture_type)),
                _ => y * row(t, bytes) + x * bytes,
            } as usize;
            let b = data.get(at..at + bytes as usize).ok_or(Error::Truncated)?;
            let v = match base {
                U8X3 => {
                    // BGR order (0) keeps red in the first byte, RGB in the last.
                    let [p, q, r] = [0, 1, 2].map(|i| f32::from(b[i]) / 255.0);
                    texels[(y * w + x) as usize] = if (t.format >> 12) & 7 == 0 {
                        [p, q, r, 1.0]
                    } else {
                        [r, q, p, 1.0]
                    };
                    continue;
                }
                U8X4 => [0, 1, 2, 3].map(|i| f32::from(b[i]) / 255.0),
                _ => [0, 1, 2, 3].map(|i| half(u16::from_le_bytes([b[2 * i], b[2 * i + 1]]))),
            };
            texels[(y * w + x) as usize] = order4(t.format, v);
        }
    }
    Ok(Image {
        width: w,
        height: h,
        cube: false,
        texels,
    })
}

fn order4_raw<T: Copy>(format: u32, v: [T; 4], one: T) -> [T; 4] {
    let [a, b, c, d] = v;
    match (format >> 12) & 7 {
        0 => [a, b, c, d],   // ABGR
        1 => [c, b, a, d],   // ARGB
        2 => [d, c, b, a],   // RGBA
        3 => [b, c, d, a],   // BGRA
        4 => [a, b, c, one], // 1BGR
        5 => [c, b, a, one], // 1RGB
        6 => [d, c, b, one], // RGB1
        _ => [b, c, d, one], // BGR1
    }
}

/// Unswizzle raw BC1/BC2/BC3 4×4 blocks into linear Metal order (six faces back-to-back for
/// cubes), without software decompression.
pub fn unswizzle_bc(t: &Texture, data: &[u8]) -> Result<Vec<u8>, Error> {
    let base = t.format >> 24;
    let bytes = block_bytes(base).ok_or(Error::Format(t.format))?;
    let (bw, bh) = (t.width.div_ceil(4), t.height.div_ceil(4));
    let (pbw, pbh) = (bw.next_power_of_two(), bh.next_power_of_two());
    let swizzled = t.swizzled();
    if !swizzled && t.texture_type != LINEAR {
        return Err(Error::Layout(t.texture_type));
    }
    let face_bytes = (bw * bh * bytes) as usize;
    let faces = if t.is_cube() { 6 } else { 1 };
    let stride = if t.is_cube() {
        face_stride(t)? as usize
    } else {
        0
    };
    let mut out = vec![0u8; face_bytes * faces];
    for face in 0..faces {
        let src = if t.is_cube() {
            data.get(face * stride..).ok_or(Error::Truncated)?
        } else {
            data
        };
        let dst = &mut out[face * face_bytes..(face + 1) * face_bytes];
        for by in 0..bh {
            for bx in 0..bw {
                let index = if swizzled {
                    morton(bx, by, pbw, pbh)
                } else {
                    by * bw + bx
                };
                let at = (index * bytes) as usize;
                let block = src.get(at..at + bytes as usize).ok_or(Error::Truncated)?;
                let dst_at = ((by * bw + bx) * bytes) as usize;
                dst[dst_at..dst_at + bytes as usize].copy_from_slice(block);
            }
        }
    }
    Ok(out)
}

/// Decode `YUV420P2` (NV12) or `YUV420P3` (I420) textures into tight `RGBA8` bytes.
fn decode_yuv420_rgba8(t: &Texture, data: &[u8]) -> Result<Vec<u8>, Error> {
    let base = t.format >> 24;
    let (w, h) = (t.width, t.height);
    let stride = if t.stride != 0 {
        t.stride
    } else {
        w.next_multiple_of(8)
    } as usize;
    let h_aligned = h.next_multiple_of(2) as usize;
    let y_len = stride * h_aligned;
    let total = y_len * 3 / 2;
    if data.len() < total {
        return Err(Error::Truncated);
    }
    let y_plane = &data[..y_len];
    let chroma = &data[y_len..total];
    let csc1 = ((t.format >> 13) & 1) != 0;
    let p3 = base == YUV420P3;
    let u_plane_len = (stride / 2) * (h_aligned / 2);

    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h as usize {
        let y_row = &y_plane[y * stride..y * stride + w as usize];
        let cy = y / 2;
        for (x, &yv) in y_row.iter().enumerate() {
            let cx = x / 2;
            let (u, v) = if p3 {
                let idx = cy * (stride / 2) + cx;
                (chroma[idx], chroma[u_plane_len + idx])
            } else {
                let idx = cy * stride + (x & !1);
                (chroma[idx], chroma[idx + 1])
            };
            let c = (f32::from(yv) - 16.0).max(0.0) * (255.0 / 219.0);
            let d = f32::from(u) - 128.0;
            let e = f32::from(v) - 128.0;
            let (r, g, b) = if csc1 {
                (
                    c + 1.792_741 * e,
                    c - 0.213_249 * d - 0.532_909 * e,
                    c + 2.112_402 * d,
                )
            } else {
                (
                    c + 1.596_027 * e,
                    c - 0.391_762 * d - 0.812_968 * e,
                    c + 2.017_232 * d,
                )
            };
            out.extend_from_slice(&[
                r.clamp(0.0, 255.0).round() as u8,
                g.clamp(0.0, 255.0).round() as u8,
                b.clamp(0.0, 255.0).round() as u8,
                255,
            ]);
        }
    }
    Ok(out)
}

/// Decode directly to tight `RGBA8` bytes (avoiding an intermediate `Vec<[f32; 4]>`).
pub fn decode_rgba8(t: &Texture, data: &[u8]) -> Result<Vec<u8>, Error> {
    let base = t.format >> 24;
    if matches!(base, YUV420P2 | YUV420P3) {
        return decode_yuv420_rgba8(t, data);
    }
    if matches!(base, UBC1 | UBC2 | UBC3) {
        let image = decode(t, data)?;
        let mut out = Vec::with_capacity(image.texels.len() * 4);
        for c in &image.texels {
            for &v in c {
                out.push((v.clamp(0.0, 1.0) * 255.0).round() as u8);
            }
        }
        return Ok(out);
    }
    let bytes = texel_bytes(base).ok_or(Error::Format(t.format))?;
    if !matches!(base, U8X3 | U8X4) {
        return Err(Error::Format(t.format));
    }
    let (w, h) = (t.width, t.height);
    let faces = if t.is_cube() { 6 } else { 1 };
    let stride = if t.is_cube() {
        face_stride(t)? as usize
    } else {
        0
    };
    let face_bytes = (w * h * 4) as usize;
    let mut out = vec![0u8; face_bytes * faces];
    let swizzled = t.swizzled();
    if !swizzled && t.texture_type == 4 {
        return Err(Error::Layout(t.texture_type));
    }
    let (pw, ph) = (w.next_power_of_two(), h.next_power_of_two());
    let row_bytes = row(t, bytes);
    let bgr_u8x3 = (t.format >> 12) & 7 == 0;
    for face in 0..faces {
        let src = if t.is_cube() {
            data.get(face * stride..).ok_or(Error::Truncated)?
        } else {
            data
        };
        let dst = &mut out[face * face_bytes..(face + 1) * face_bytes];
        for y in 0..h {
            for x in 0..w {
                let at = if swizzled {
                    morton(x, y, pw, ph) * bytes
                } else {
                    y * row_bytes + x * bytes
                } as usize;
                let b = src.get(at..at + bytes as usize).ok_or(Error::Truncated)?;
                let px = if base == U8X3 {
                    if bgr_u8x3 {
                        [b[0], b[1], b[2], 255]
                    } else {
                        [b[2], b[1], b[0], 255]
                    }
                } else {
                    order4_raw(t.format, [b[0], b[1], b[2], b[3]], 255)
                };
                let dst_at = ((y * w + x) * 4) as usize;
                dst[dst_at..dst_at + 4].copy_from_slice(&px);
            }
        }
    }
    Ok(out)
}

/// Decode `F16X4` directly to raw `RGBA16Float` bytes without `f16 -> f32 -> f16` round-trips.
pub fn decode_f16x4(t: &Texture, data: &[u8]) -> Result<Vec<u8>, Error> {
    if t.format >> 24 != F16X4 {
        return Err(Error::Format(t.format));
    }
    let (w, h) = (t.width, t.height);
    let faces = if t.is_cube() { 6 } else { 1 };
    let stride = if t.is_cube() {
        face_stride(t)? as usize
    } else {
        0
    };
    let face_bytes = (w * h * 8) as usize;
    let mut out = vec![0u8; face_bytes * faces];
    let swizzled = t.swizzled();
    if !swizzled && t.texture_type == 4 {
        return Err(Error::Layout(t.texture_type));
    }
    let (pw, ph) = (w.next_power_of_two(), h.next_power_of_two());
    let row_bytes = row(t, 8);
    const ONE_F16: u16 = 0x3C00;
    for face in 0..faces {
        let src = if t.is_cube() {
            data.get(face * stride..).ok_or(Error::Truncated)?
        } else {
            data
        };
        let dst = &mut out[face * face_bytes..(face + 1) * face_bytes];
        for y in 0..h {
            for x in 0..w {
                let at = if swizzled {
                    morton(x, y, pw, ph) * 8
                } else {
                    y * row_bytes + x * 8
                } as usize;
                let b = src.get(at..at + 8).ok_or(Error::Truncated)?;
                let raw = [
                    u16::from_le_bytes([b[0], b[1]]),
                    u16::from_le_bytes([b[2], b[3]]),
                    u16::from_le_bytes([b[4], b[5]]),
                    u16::from_le_bytes([b[6], b[7]]),
                ];
                let ordered = order4_raw(t.format, raw, ONE_F16);
                let dst_at = ((y * w + x) * 8) as usize;
                for (i, ch) in ordered.into_iter().enumerate() {
                    dst[dst_at + 2 * i..dst_at + 2 * i + 2].copy_from_slice(&ch.to_le_bytes());
                }
            }
        }
    }
    Ok(out)
}

impl Image {
    fn at(&self, x: i64, y: i64, wrap: [u32; 2]) -> [f32; 4] {
        let fold = |v: i64, n: u32, mode: u32| -> u32 {
            let n = i64::from(n);
            (match mode {
                0 => v.rem_euclid(n),
                1 => {
                    let m = v.rem_euclid(2 * n);
                    if m < n { m } else { 2 * n - 1 - m }
                }
                _ => v.clamp(0, n - 1),
            }) as u32
        };
        let (x, y) = (fold(x, self.width, wrap[0]), fold(y, self.height, wrap[1]));
        self.texels[(y * self.width + x) as usize]
    }

    /// Sample a cube along a direction: the face of its largest component, and the place on it.
    pub fn sample_cube(&self, d: [f32; 3], linear: bool) -> [f32; 4] {
        let [x, y, z] = d;
        let (ax, ay, az) = (x.abs(), y.abs(), z.abs());
        let (face, s, t, m) = if ax >= ay && ax >= az {
            let face = u32::from(x < 0.0);
            (face, if x < 0.0 { z } else { -z }, -y, ax)
        } else if ay >= az {
            (2 + u32::from(y < 0.0), x, if y < 0.0 { -z } else { z }, ay)
        } else {
            (4 + u32::from(z < 0.0), if z < 0.0 { -x } else { x }, -y, az)
        };
        let size = (self.width * self.height) as usize;
        let one = Image {
            width: self.width,
            height: self.height,
            cube: false,
            texels: match self
                .texels
                .get(face as usize * size..(face as usize + 1) * size)
            {
                Some(t) if m > 0.0 => t.to_vec(),
                _ => return [0.0; 4],
            },
        };
        one.sample((s / m + 1.0) / 2.0, (t / m + 1.0) / 2.0, linear, [2, 2])
    }

    /// Sample at normalised (u, v); `wrap` are the address modes (0 repeat, 1 mirror, else clamp).
    pub fn sample(&self, u: f32, v: f32, linear: bool, wrap: [u32; 2]) -> [f32; 4] {
        if !u.is_finite() || !v.is_finite() {
            return [0.0; 4];
        }
        let (x, y) = (u * self.width as f32, v * self.height as f32);
        if !linear {
            return self.at(x.floor() as i64, y.floor() as i64, wrap);
        }
        let (x, y) = (x - 0.5, y - 0.5);
        let (fx, fy) = (x - x.floor(), y - y.floor());
        let (ix, iy) = (x.floor() as i64, y.floor() as i64);
        let [a, b, c, d] =
            [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| self.at(ix + dx, iy + dy, wrap));
        std::array::from_fn(|i| {
            let top = a[i] + (b[i] - a[i]) * fx;
            let bottom = c[i] + (d[i] - c[i]) * fx;
            top + (bottom - top) * fy
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mip_levels_follow_one_another() {
        let t = Texture {
            format: U8X4 << 24,
            texture_type: SWIZZLED,
            width: 64,
            height: 32,
            mip_count: 4,
            ..Texture::default()
        };
        let chain: Vec<(u32, u32, u32)> =
            mip_chain(&t, 1).unwrap().iter().map(|(l, at)| (l.width, l.height, *at)).collect();
        assert_eq!(chain, vec![(64, 32, 0), (32, 16, 8192), (16, 8, 10240), (8, 4, 10752)]);
        // Block-compressed levels stop at 4 × 4; a linear texture has no chain.
        let bc = Texture { format: UBC1 << 24, width: 64, height: 64, mip_count: 9, ..t };
        assert_eq!(mip_chain(&bc, 4).unwrap().len(), 5);
        let linear = Texture { texture_type: LINEAR, ..t };
        assert_eq!(mip_chain(&linear, 1).unwrap().len(), 1);
    }

    #[test]
    fn morton_order_interleaves_y_first() {
        let order: Vec<u32> = (0..4)
            .flat_map(|y| (0..4).map(move |x| morton(x, y, 4, 4)))
            .collect();
        assert_eq!(
            order,
            [0, 2, 8, 10, 1, 3, 9, 11, 4, 6, 12, 14, 5, 7, 13, 15]
        );
        // Wider than tall: the remaining x bits follow.
        let mut all: Vec<u32> = (0..4)
            .flat_map(|y| (0..16).map(move |x| morton(x, y, 16, 4)))
            .collect();
        all.sort_unstable();
        assert_eq!(all, (0..64).collect::<Vec<_>>());
    }

    #[test]
    fn block_colours_and_alphas() {
        // Red and blue ends, selectors 0, 1, 2, 3 in the first row.
        let b = [0x00, 0xF8, 0x1F, 0x00, 0b1110_0100, 0, 0, 0];
        let c = bc1_colors(&b, false);
        assert_eq!(c[0], [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(c[1], [0.0, 0.0, 1.0, 1.0]);
        assert!((c[2][0] - 2.0 / 3.0).abs() < 1e-6 && (c[3][0] - 1.0 / 3.0).abs() < 1e-6);
        let a = bc3_alphas(&[255, 0, 0b0000_1000, 0, 0, 0, 0, 0]);
        assert_eq!((a[0], a[1]), (1.0, 0.0));
    }

    #[test]
    fn halves() {
        assert_eq!(half(0x3C00), 1.0);
        assert_eq!(half(0xC000), -2.0);
        assert_eq!(half(0x0001), 2f32.powi(-24));
    }

    #[test]
    fn fast_decoders_match_reference_and_unswizzle_bc() {
        // 4x4 linear U8X4 ABGR
        let mut raw = vec![0u8; 8 * 4 * 4];
        for i in 0..16 {
            raw[i * 4..i * 4 + 4].copy_from_slice(&[i as u8 * 10, 40, 200, 255]);
        }
        let t = Texture {
            format: U8X4 << 24,
            texture_type: LINEAR,
            data: 0,
            width: 4,
            height: 4,
            stride: 0,
            mip_count: 1,
            min_filter: 0,
            mag_filter: 0,
            mip_filter: 0,
            u_addr: 0,
            v_addr: 0,
            palette: 0,
        };
        let rgba8 = decode_rgba8(&t, &raw).unwrap();
        let ref_img = decode(&t, &raw).unwrap();
        for (px, ref_px) in rgba8.as_chunks::<4>().0.iter().zip(&ref_img.texels) {
            for c in 0..4 {
                assert_eq!(px[c], (ref_px[c] * 255.0).round() as u8);
            }
        }

        // 8x8 swizzled BC1 -> 2x2 blocks in Morton order: block (1,0) is at index 2, (0,1) at index 1.
        let mut bc = vec![0u8; 4 * 8];
        for idx in 0..4u8 {
            bc[idx as usize * 8] = idx;
        }
        let t_bc = Texture {
            format: UBC1 << 24,
            texture_type: SWIZZLED,
            width: 8,
            height: 8,
            ..t
        };
        let lin = unswizzle_bc(&t_bc, &bc).unwrap();
        assert_eq!([lin[0], lin[8], lin[16], lin[24]], [0, 2, 1, 3]);
    }

    #[test]
    fn decodes_yuv420p2_and_p3_textures() {
        let base_tex = Texture {
            format: 0x9000_3000, // YUV420P2 CSC1
            texture_type: LINEAR,
            data: 0,
            width: 8,
            height: 2,
            stride: 0,
            mip_count: 1,
            min_filter: 0,
            mag_filter: 0,
            mip_filter: 0,
            u_addr: 0,
            v_addr: 0,
            palette: 0,
        };
        assert_eq!(top_level_size(&base_tex).unwrap(), 24);
        // Black (Y=16, U=128, V=128) on top-left 2x2 block, white (Y=235) on rest, plus chroma push.
        let mut p2 = vec![0x80u8; 24];
        p2[..16].fill(235);
        p2[0] = 16;
        p2[1] = 16;
        p2[8] = 16;
        p2[9] = 16;
        let rgba_p2 = decode_rgba8(&base_tex, &p2).unwrap();
        assert_eq!(&rgba_p2[0..4], &[0, 0, 0, 255]);
        assert_eq!(&rgba_p2[8..12], &[255, 255, 255, 255]);

        // High V (red-shifted) on YUV420P3 CSC0.
        let p3_tex = Texture {
            format: YUV420P3 << 24,
            ..base_tex
        };
        let mut p3 = vec![0x80u8; 24];
        p3[..16].fill(128);
        p3[20..24].fill(240); // V plane > 128
        let rgba_p3 = decode_rgba8(&p3_tex, &p3).unwrap();
        assert!(rgba_p3[0] > rgba_p3[1] && rgba_p3[0] > rgba_p3[2]);
        assert_eq!(rgba_p3[3], 255);
    }

    #[test]
    fn morton_branchless_matches_reference() {
        fn ref_morton(x: u32, y: u32, w: u32, h: u32) -> u32 {
            let shared = w.min(h).trailing_zeros();
            let mut out = 0;
            for i in 0..shared {
                out |= ((y >> i) & 1) << (2 * i) | ((x >> i) & 1) << (2 * i + 1);
            }
            let rest = if w > h { x >> shared } else { y >> shared };
            out | rest << (2 * shared)
        }

        for &(w, h) in &[
            (1, 1),
            (4, 4),
            (16, 8),
            (8, 32),
            (64, 64),
            (128, 32),
            (256, 512),
        ] {
            let step_x = (w / 32).max(1);
            let step_y = (h / 32).max(1);
            for y in (0..h).step_by(step_y as usize) {
                for x in (0..w).step_by(step_x as usize) {
                    assert_eq!(morton(x, y, w, h), ref_morton(x, y, w, h), "({x}, {y}) in {w}x{h}");
                }
            }
            assert_eq!(morton(w - 1, h - 1, w, h), ref_morton(w - 1, h - 1, w, h));
        }
    }
}
