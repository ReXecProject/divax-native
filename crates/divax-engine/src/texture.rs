//! Texture memory: how big a texture's top level is and how to read its texels.
//!
//! Formats are `SceGxmTextureFormat` words: base format in the top byte, component order in bits
//! 12..14. Only the formats the game has been seen to use are decoded; others are an error.

use crate::stream::Texture;

/// Base formats (top byte).
pub const U8: u32 = 0x00;
pub const S8: u32 = 0x01;
pub const U4X4: u32 = 0x02;
pub const U1U5X3: u32 = 0x04;
pub const U5U6U5: u32 = 0x05;
pub const U8X2: u32 = 0x07;
pub const S8X2: u32 = 0x08;
pub const U16: u32 = 0x09;
pub const F16: u32 = 0x0B;
pub const U8X4: u32 = 0x0C;
pub const S8X4: u32 = 0x0D;
pub const F16X2: u32 = 0x11;
pub const F32: u32 = 0x12;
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
pub const TILED: u32 = 4;
pub const SWIZZLED_ARBITRARY: u32 = 5;
pub const LINEAR_STRIDED: u32 = 6;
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

/// Whether `t` may validly alias a GXM render-target color surface (never cube, BC, or YUV).
pub fn can_be_color_surface(t: &Texture) -> bool {
    !t.is_cube() && !matches!(t.format >> 24, UBC1 | UBC2 | UBC3 | YUV420P2 | YUV420P3)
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
        U8 | S8 => Some(1),
        U4X4 | U1U5X3 | U5U6U5 | U8X2 | S8X2 | U16 | F16 => Some(2),
        U8X3 => Some(3),
        U8X4 | S8X4 | F16X2 | F32 => Some(4),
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

/// Bytes to capture for `t`: top level plus its swizzled mip chain when `mip_count > 1`.
pub fn capture_size(t: &Texture) -> Result<u32, Error> {
    let top = top_level_size(t)?;
    if t.is_cube() || t.mip_count <= 1 || matches!(t.format >> 24, YUV420P2 | YUV420P3) {
        return Ok(top);
    }
    let min_side = if block_bytes(t.format >> 24).is_some()
        && ((t.format >> 12) & 7) == 0
        && t.width >= 4
        && t.height >= 4
        && t.width.is_multiple_of(4)
        && t.height.is_multiple_of(4)
    {
        4
    } else {
        1
    };
    let chain = mip_chain(t, min_side)?;
    if let Some((last, offset)) = chain.last()
        && chain.len() > 1
        && let Ok(last_len) = level_size(last, last.width, last.height)
    {
        return Ok(offset + last_len);
    }
    Ok(top)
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
        return Ok(if t.swizzled() {
            width.div_ceil(4).next_power_of_two()
                * height.div_ceil(4).next_power_of_two()
                * bytes
        } else if t.texture_type == TILED {
            (width.next_multiple_of(32) / 4) * (height.next_multiple_of(32) / 4) * bytes
        } else if t.texture_type == LINEAR_STRIDED && t.stride != 0 {
            t.stride * height.div_ceil(4)
        } else {
            width.div_ceil(4) * height.div_ceil(4) * bytes
        });
    }
    let bytes = texel_bytes(base).ok_or(Error::Format(t.format))?;
    if t.swizzled() {
        Ok(width.next_power_of_two() * height.next_power_of_two() * bytes)
    } else if t.texture_type == TILED {
        Ok(width.next_multiple_of(32) * height.next_multiple_of(32) * bytes)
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
    let least = match base {
        F16X4 => 8,
        U4X4 | U1U5X3 | U5U6U5 | U8X2 | S8X2 | U16 | F16 | U8X3 | U8X4 | S8X4 | F16X2 | F32 => {
            16
        }
        U8 | S8 | UBC2 | UBC3 => 32,
        UBC1 => 64,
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

fn order1(format: u32, r: f32) -> [f32; 4] {
    match (format >> 12) & 7 {
        0 => [r, 0.0, 0.0, 1.0], // R
        1 => [r, 0.0, 0.0, 0.0], // 000R
        2 => [r, 1.0, 1.0, 1.0], // 111R
        3 => [r, r, r, r],       // RRRR
        4 => [r, r, r, 0.0],     // 0RRR
        5 => [r, r, r, 1.0],     // 1RRR
        6 => [0.0, 0.0, 0.0, r], // R000
        _ => [1.0, 1.0, 1.0, r], // R111
    }
}

fn order2(format: u32, r: f32, g: f32) -> [f32; 4] {
    match (format >> 12) & 7 {
        0 => [r, g, 0.0, 1.0], // GR
        1 => [r, g, 0.0, 0.0], // 00GR
        2 => [r, r, r, g],     // GRRR
        3 => [g, g, g, r],     // RGGG
        4 => [r, g, r, g],     // GRGR
        _ => [g, r, 0.0, 0.0], // 00RG
    }
}

fn block_index(t: &Texture, bx: u32, by: u32, bw: u32, bh: u32, bytes: u32) -> Result<u32, Error> {
    match t.texture_type {
        _ if t.swizzled() => Ok(morton(bx, by, bw.next_power_of_two(), bh.next_power_of_two())),
        LINEAR => Ok(by * bw + bx),
        LINEAR_STRIDED => {
            let stride_blocks = if t.stride != 0 { (t.stride / bytes).max(bw) } else { bw };
            Ok(by * stride_blocks + bx)
        }
        TILED => {
            let tiles_x = t.width.next_multiple_of(32) / 32;
            let tile = (by / 8) * tiles_x + (bx / 8);
            Ok(tile * 64 + (by % 8) * 8 + (bx % 8))
        }
        other => Err(Error::Layout(other)),
    }
}

fn texel_offset(t: &Texture, x: u32, y: u32, bytes: u32, pw: u32, ph: u32, row_bytes: u32) -> usize {
    match t.texture_type {
        _ if t.swizzled() => (morton(x, y, pw, ph) * bytes) as usize,
        TILED => {
            let tiles_x = t.width.div_ceil(32);
            let tile = (y / 32) * tiles_x + (x / 32);
            let in_tile = (y % 32) * 32 + (x % 32);
            ((tile * 1024 + in_tile) * bytes) as usize
        }
        _ => (y * row_bytes + x * bytes) as usize,
    }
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
                let index = block_index(t, bx, by, bw, bh, bytes)?;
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
    let (pw, ph) = (w.next_power_of_two(), h.next_power_of_two());
    let row_bytes = row(t, bytes);
    let swiz = (t.format >> 12) & 7;
    for y in 0..h {
        for x in 0..w {
            let at = texel_offset(t, x, y, bytes, pw, ph, row_bytes);
            let b = data.get(at..at + bytes as usize).ok_or(Error::Truncated)?;
            texels[(y * w + x) as usize] = match base {
                U8 => order1(t.format, f32::from(b[0]) / 255.0),
                S8 => order1(t.format, (f32::from(b[0] as i8) / 127.0).max(-1.0)),
                U16 => {
                    let u = u16::from_le_bytes([b[0], b[1]]);
                    order1(t.format, f32::from(u) / 65535.0)
                }
                F16 => order1(t.format, half(u16::from_le_bytes([b[0], b[1]]))),
                F32 => order1(t.format, f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
                U8X2 => order2(t.format, f32::from(b[0]) / 255.0, f32::from(b[1]) / 255.0),
                S8X2 => order2(
                    t.format,
                    (f32::from(b[0] as i8) / 127.0).max(-1.0),
                    (f32::from(b[1] as i8) / 127.0).max(-1.0),
                ),
                F16X2 => order2(
                    t.format,
                    half(u16::from_le_bytes([b[0], b[1]])),
                    half(u16::from_le_bytes([b[2], b[3]])),
                ),
                U4X4 => {
                    let u = u16::from_le_bytes([b[0], b[1]]);
                    let v = [
                        f32::from(u & 0xF) / 15.0,
                        f32::from((u >> 4) & 0xF) / 15.0,
                        f32::from((u >> 8) & 0xF) / 15.0,
                        f32::from((u >> 12) & 0xF) / 15.0,
                    ];
                    order4(t.format, v)
                }
                U1U5X3 => {
                    let u = u16::from_le_bytes([b[0], b[1]]);
                    let v = if matches!(swiz, 0 | 1 | 4 | 5) {
                        [
                            f32::from(u & 0x1F) / 31.0,
                            f32::from((u >> 5) & 0x1F) / 31.0,
                            f32::from((u >> 10) & 0x1F) / 31.0,
                            f32::from((u >> 15) & 1),
                        ]
                    } else {
                        [
                            f32::from(u & 1),
                            f32::from((u >> 1) & 0x1F) / 31.0,
                            f32::from((u >> 6) & 0x1F) / 31.0,
                            f32::from((u >> 11) & 0x1F) / 31.0,
                        ]
                    };
                    order4(t.format, v)
                }
                U5U6U5 => {
                    let u = u16::from_le_bytes([b[0], b[1]]);
                    let [r, g, bl] = [
                        f32::from(u & 0x1F) / 31.0,
                        f32::from((u >> 5) & 0x3F) / 63.0,
                        f32::from((u >> 11) & 0x1F) / 31.0,
                    ];
                    if swiz == 0 { [r, g, bl, 1.0] } else { [bl, g, r, 1.0] }
                }
                U8X3 => {
                    // BGR order (0) keeps red in the first byte, RGB in the last.
                    let [p, q, r] = [0, 1, 2].map(|i| f32::from(b[i]) / 255.0);
                    if swiz == 0 { [p, q, r, 1.0] } else { [r, q, p, 1.0] }
                }
                U8X4 => order4(t.format, [0, 1, 2, 3].map(|i| f32::from(b[i]) / 255.0)),
                S8X4 => order4(
                    t.format,
                    [0, 1, 2, 3].map(|i| (f32::from(b[i] as i8) / 127.0).max(-1.0)),
                ),
                _ => order4(
                    t.format,
                    [0, 1, 2, 3].map(|i| half(u16::from_le_bytes([b[2 * i], b[2 * i + 1]]))),
                ),
            };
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
                let index = block_index(t, bx, by, bw, bh, bytes)?;
                let at = (index * bytes) as usize;
                let block = src.get(at..at + bytes as usize).ok_or(Error::Truncated)?;
                let dst_at = ((by * bw + bx) * bytes) as usize;
                dst[dst_at..dst_at + bytes as usize].copy_from_slice(block);
            }
        }
    }
    Ok(out)
}

/// Decode `YUV420P2` (NV12/NV21) or `YUV420P3` (I420/YV12) textures into tight `RGBA8` bytes.
fn decode_yuv420_rgba8(t: &Texture, data: &[u8]) -> Result<Vec<u8>, Error> {
    let base = t.format >> 24;
    let (w, h) = (t.width, t.height);
    let stride = if t.stride != 0 {
        t.stride
    } else {
        w.next_multiple_of(8)
    } as usize;
    if stride < w as usize {
        return Err(Error::Truncated);
    }
    let h_aligned = h.next_multiple_of(2) as usize;
    let y_len = stride * h_aligned;
    let total = y_len * 3 / 2;
    if data.len() < total {
        return Err(Error::Truncated);
    }
    let y_plane = &data[..y_len];
    let chroma = &data[y_len..total];
    let yvu = ((t.format >> 12) & 1) != 0;
    let csc1 = ((t.format >> 13) & 1) != 0;
    let p3 = base == YUV420P3;
    let u_plane_len = (stride / 2) * (h_aligned / 2);

    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h as usize {
        let y_row = &y_plane[y * stride..y * stride + w as usize];
        let cy = y / 2;
        for (x, &yv) in y_row.iter().enumerate() {
            let cx = x / 2;
            let (c0, c1) = if p3 {
                let idx = cy * (stride / 2) + cx;
                (chroma[idx], chroma[u_plane_len + idx])
            } else {
                let idx = cy * stride + (x & !1);
                (chroma[idx], chroma[idx + 1])
            };
            let (u, v) = if yvu { (c1, c0) } else { (c0, c1) };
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
    if !matches!(base, U8X3 | U8X4) {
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
    let (w, h) = (t.width, t.height);
    let faces = if t.is_cube() { 6 } else { 1 };
    let stride = if t.is_cube() {
        face_stride(t)? as usize
    } else {
        0
    };
    let face_bytes = (w * h * 4) as usize;
    let mut out = vec![0u8; face_bytes * faces];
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
                let at = texel_offset(t, x, y, bytes, pw, ph, row_bytes);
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
                let at = texel_offset(t, x, y, 8, pw, ph, row_bytes);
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

        // YVU swizzle (bit 12 set) swaps U and V.
        let p2_yvu = Texture {
            format: (YUV420P2 << 24) | 0x1000,
            ..base_tex
        };
        let mut uv_data = vec![0x80u8; 24];
        uv_data[..16].fill(128);
        // Set chroma[0] = 240, chroma[1] = 128: in YVU, chroma[0] is V (red-shifted).
        uv_data[16] = 240;
        let rgba_yvu = decode_rgba8(&p2_yvu, &uv_data).unwrap();
        assert!(rgba_yvu[0] > rgba_yvu[2]);
    }

    #[test]
    fn npot_swizzled_bc_and_extended_formats_and_surface_rules() {
        // 48x48 swizzled BC1 has 12x12 blocks padded in Morton space to 16x16 blocks = 2048 bytes.
        let npot_bc = Texture {
            format: UBC1 << 24,
            texture_type: SWIZZLED,
            width: 48,
            height: 48,
            mip_count: 3,
            ..Texture::default()
        };
        assert_eq!(top_level_size(&npot_bc).unwrap(), 16 * 16 * 8);
        // Level 0 (2048) + Level 1 (24x24 -> 6x6 blocks -> 8x8*8 = 512) + Level 2 (12x12 -> 3x3 blocks -> 4x4*8 = 128).
        let cap = capture_size(&npot_bc).unwrap();
        assert_eq!(cap, 2048 + 512 + 128);
        let data = vec![0u8; cap as usize];
        assert_eq!(unswizzle_bc(&npot_bc, &data).unwrap().len(), 12 * 12 * 8);

        // Extended U8_1RRR, U5U6U5, TILED, and surface exclusion checks.
        let u8_tex = Texture {
            format: (U8 << 24) | 0x5000, // 1RRR
            texture_type: TILED,
            width: 2,
            height: 2,
            mip_count: 1,
            ..Texture::default()
        };
        assert_eq!(top_level_size(&u8_tex).unwrap(), 32 * 32);
        let mut tiled = vec![0u8; 32 * 32];
        tiled[33] = 255; // (x=1, y=1) inside tile 0
        let decoded = decode_rgba8(&u8_tex, &tiled).unwrap();
        assert_eq!(&decoded[12..16], &[255, 255, 255, 255]);

        let rgb565_tex = Texture {
            format: U5U6U5 << 24, // BGR: red in LSB 5 bits
            texture_type: LINEAR,
            width: 1,
            height: 1,
            mip_count: 1,
            ..Texture::default()
        };
        let px565 = decode_rgba8(&rgb565_tex, &0x001Fu16.to_le_bytes()).unwrap();
        assert_eq!(&px565[..4], &[255, 0, 0, 255]);

        assert!(!can_be_color_surface(&npot_bc));
        assert!(can_be_color_surface(&Texture {
            format: U8X4 << 24,
            texture_type: LINEAR,
            ..Texture::default()
        }));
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
