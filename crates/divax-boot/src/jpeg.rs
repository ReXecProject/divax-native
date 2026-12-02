//! SceJpeg and SceJpegEnc on the host, following Vita3K's `modules/SceJpeg*` and
//! `codec/src/mjpeg.cpp` for the buffer layouts (pitch of each plane, sizes, return values).
//!
//! - Decoding uses zune-jpeg for the entropy decoding and IDCT; the planar YCbCr the console
//!   produces (luma, then each chroma plane at the stream's subsampling) is rebuilt from its
//!   full-resolution output, with the console's power-of-two downscaling.
//! - Encoding is a baseline JPEG encoder here: standard (Annex K) tables scaled by the
//!   compression ratio as Vita3K maps it (ratio 0..255 to a quantiser scale of 1..16).
//! - Colour conversion is JFIF full-range BT.601; with `SCE_JPEG_COLORSPACE_BT601` it is the
//!   limited (video) range. Vita3K ignores that flag.

use crate::hle::{arg, read, read_u32, write, write_u32};
use divax_rt::{Cpu, GuestMemory};

const SCE_JPEG_ERROR_IMAGE_EMPTY: u32 = 0x8065_0003;
const SCE_JPEG_ERROR_DECODE_ERROR: u32 = 0x8065_0009;
const SCE_JPEG_ERROR_INVALID_POINTER: u32 = 0x8065_0010;
const SCE_JPEG_ERROR_UNSUPPORT_COLORSPACE: u32 = 0x8065_0013;
const SCE_JPEG_ERROR_UNSUPPORT_SAMPLING: u32 = 0x8065_0016;
const SCE_JPEG_ERROR_UNSUPPORT_IMAGE_SIZE: u32 = 0x8065_0020;
const SCE_JPEG_ERROR_INVALID_COLOR_FORMAT: u32 = 0x8065_0050;
const SCE_JPEG_ERROR_UNSUPPORT_DOWNSCALE: u32 = 0x8065_0060;
const SCE_JPEG_ERROR_INSUFFICIENT_BUFFER: u32 = 0x8065_0030;

const SCE_JPEGENC_ERROR_INSUFFICIENT_BUFFER: u32 = 0x8065_0201;
const SCE_JPEGENC_ERROR_INVALID_COMPRATIO: u32 = 0x8065_0202;
const SCE_JPEGENC_ERROR_INVALID_PIXELFORMAT: u32 = 0x8065_0203;
const SCE_JPEGENC_ERROR_INVALID_HEADER_MODE: u32 = 0x8065_0204;
const SCE_JPEGENC_ERROR_INVALID_POINTER: u32 = 0x8065_0205;

const PIXEL_RGBA8888: u32 = 0;
const PIXEL_BGRA8888: u32 = 4;
const NO_CSC_OUTPUT: u32 = u32::MAX;
const COLORSPACE_BT601: u32 = 0x10;

/// The planar layouts a JPEG decodes to, named as the SDK names them (`SCE_JPEG_COLORSPACE_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sampling {
    Gray,
    Yuv444,
    Yuv440,
    Yuv441,
    Yuv422,
    Yuv420,
    Yuv411,
}

impl Sampling {
    pub fn sdk(self) -> u32 {
        match self {
            Sampling::Gray => 0x10101,
            Sampling::Yuv444 => 0x20101,
            Sampling::Yuv440 => 0x20102,
            Sampling::Yuv441 => 0x20104,
            Sampling::Yuv422 => 0x20201,
            Sampling::Yuv420 => 0x20202,
            Sampling::Yuv411 => 0x20401,
        }
    }

    fn from_sdk(value: u32) -> Option<Self> {
        [
            Sampling::Gray,
            Sampling::Yuv444,
            Sampling::Yuv440,
            Sampling::Yuv441,
            Sampling::Yuv422,
            Sampling::Yuv420,
            Sampling::Yuv411,
        ]
        .into_iter()
        .find(|s| s.sdk() == value)
    }

    /// Chroma divisors (horizontal, vertical) and the MCU block size.
    fn geometry(self) -> ((u32, u32), (u32, u32)) {
        match self {
            Sampling::Gray => ((1, 1), (8, 8)),
            Sampling::Yuv411 => ((4, 1), (32, 8)),
            Sampling::Yuv420 => ((2, 2), (16, 16)),
            Sampling::Yuv422 => ((2, 1), (16, 8)),
            Sampling::Yuv440 => ((1, 2), (8, 16)),
            Sampling::Yuv441 => ((1, 4), (8, 32)),
            Sampling::Yuv444 => ((1, 1), (8, 8)),
        }
    }
}

/// Width, height and sampling from a JPEG's frame header (SOF0..SOF3, SOF5..7, SOF9..11, SOF13..15).
pub fn frame_header(jpeg: &[u8]) -> Option<(u32, u32, Sampling)> {
    if jpeg.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut at = 2;
    loop {
        while *jpeg.get(at)? != 0xFF {
            at += 1;
        }
        while *jpeg.get(at)? == 0xFF {
            at += 1;
        }
        let marker = *jpeg.get(at)?;
        at += 1;
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        let len = usize::from(u16::from_be_bytes([*jpeg.get(at)?, *jpeg.get(at + 1)?]));
        let is_sof = matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
        if is_sof {
            let seg = jpeg.get(at..at + len)?;
            let height = u32::from(u16::from_be_bytes([seg[3], seg[4]]));
            let width = u32::from(u16::from_be_bytes([seg[5], seg[6]]));
            let count = seg[7];
            let factors = |i: usize| -> Option<(u8, u8)> {
                let b = *seg.get(8 + 3 * i + 1)?;
                Some((b >> 4, b & 0xF))
            };
            let sampling = if count == 1 {
                Sampling::Gray
            } else {
                let (h, v) = factors(0)?;
                if factors(1)? != (1, 1) || factors(2)? != (1, 1) {
                    return None;
                }
                match (h, v) {
                    (1, 1) => Sampling::Yuv444,
                    (1, 2) => Sampling::Yuv440,
                    (1, 4) => Sampling::Yuv441,
                    (2, 1) => Sampling::Yuv422,
                    (2, 2) => Sampling::Yuv420,
                    (4, 1) => Sampling::Yuv411,
                    _ => return None,
                }
            };
            return Some((width, height, sampling));
        }
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        at += len;
    }
}

/// Plane sizes as `calculate_pitch_info` gives them: `(x, y)` for luma, Cb, Cr.
pub fn pitches(
    width: u32,
    height: u32,
    ratio: u32,
    sampling: Sampling,
    standard: bool,
) -> [(u32, u32); 3] {
    let ((cw, ch), (bw, bh)) = sampling.geometry();
    let base = match width.next_multiple_of(bw).checked_div(ratio) {
        None => (width, height),
        Some(w) => (
            w.next_multiple_of(bw),
            (height.next_multiple_of(bh) / ratio).next_multiple_of(if standard { 8 } else { 1 }),
        ),
    };

    if sampling == Sampling::Gray {
        return [base, (0, 0), (0, 0)];
    }
    let mut chroma = (base.0 / cw, base.1 / ch);
    if standard && matches!(sampling, Sampling::Yuv420 | Sampling::Yuv422) {
        chroma.0 = chroma.0.next_multiple_of(16);
    }
    [base, chroma, chroma]
}

/// The decode mode word: bits 0..2 the Huffman-table mode (0 and 1 are the standard decoder),
/// bits 4..6 the downscale (8 × the ratio).
fn mode(decode_mode: u32) -> (bool, u32) {
    let standard = decode_mode & 0b111 <= 1;
    let downscale = decode_mode & 0b111_0000;
    (standard, if downscale == 0 { 1 } else { downscale / 8 })
}

/// A decoded image as planar YCbCr in the console's layout, and its plane sizes.
struct Planar {
    data: Vec<u8>,
    pitch: [(u32, u32); 3],
    sampling: Sampling,
}

fn decode_planar(jpeg: &[u8], decode_mode: u32) -> Result<Planar, u32> {
    use zune_core::bytestream::ZCursor;
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;
    let (width, height, sampling) = frame_header(jpeg).ok_or(SCE_JPEG_ERROR_DECODE_ERROR)?;
    let (standard, ratio) = mode(decode_mode);
    let options =
        DecoderOptions::default().jpeg_set_out_colorspace(if sampling == Sampling::Gray {
            ColorSpace::Luma
        } else {
            ColorSpace::YCbCr
        });
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
    let pixels = decoder.decode().map_err(|_| SCE_JPEG_ERROR_DECODE_ERROR)?;
    let channels = if sampling == Sampling::Gray { 1 } else { 3 };
    let pitch = pitches(width, height, ratio, sampling, standard);
    // Sample a full-resolution channel over a box of `sx × sy` source pixels per output pixel,
    // repeating the edge past the image.
    let plane = |c: usize, (pw, ph): (u32, u32), sx: u32, sy: u32| -> Vec<u8> {
        let mut out = vec![0u8; (pw * ph) as usize];
        for y in 0..ph {
            for x in 0..pw {
                let mut sum = 0u32;
                for dy in 0..sy {
                    for dx in 0..sx {
                        let px = (x * sx + dx).min(width - 1);
                        let py = (y * sy + dy).min(height - 1);
                        sum += u32::from(pixels[((py * width + px) as usize) * channels + c]);
                    }
                }
                out[(y * pw + x) as usize] = ((sum + sx * sy / 2) / (sx * sy)) as u8;
            }
        }
        out
    };
    let ((cw, ch), _) = sampling.geometry();
    let mut data = plane(0, pitch[0], ratio, ratio);
    if sampling != Sampling::Gray {
        data.extend(plane(1, pitch[1], ratio * cw, ratio * ch));
        data.extend(plane(2, pitch[2], ratio * cw, ratio * ch));
    }
    Ok(Planar {
        data,
        pitch,
        sampling,
    })
}

/// Planar YCbCr → RGBA/BGRA, `frame_width` pixels per output row.
fn csc(planar: &Planar, frame_width: u32, bgra: bool, limited: bool) -> Vec<u8> {
    let [(w, h), (cw_, _), _] = planar.pitch;
    let ((dx, dy), _) = planar.sampling.geometry();
    let luma = (w * h) as usize;
    let chroma = (planar.pitch[1].0 * planar.pitch[1].1) as usize;
    let mut out = vec![0u8; (frame_width.max(w) * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let yv = f32::from(planar.data[(y * w + x) as usize]);
            let (cb, cr) = if planar.sampling == Sampling::Gray {
                (128.0, 128.0)
            } else {
                let i = ((y / dy) * cw_ + x / dx) as usize;
                (
                    f32::from(planar.data[luma + i]),
                    f32::from(planar.data[luma + chroma + i]),
                )
            };
            let (r, g, b) = ycbcr_to_rgb(yv, cb, cr, limited);
            let at = ((y * frame_width.max(w) + x) * 4) as usize;
            let (r, b) = if bgra { (b, r) } else { (r, b) };
            out[at..at + 4].copy_from_slice(&[r, g, b, 0xFF]);
        }
    }
    out
}

fn clamp8(v: f32) -> u8 {
    v.round().clamp(0.0, 255.0) as u8
}

/// BT.601: JFIF full range, or the limited 16..235 / 16..240 range.
fn ycbcr_to_rgb(y: f32, cb: f32, cr: f32, limited: bool) -> (u8, u8, u8) {
    let (y, cb, cr) = if limited {
        (
            (y - 16.0) * 255.0 / 219.0,
            (cb - 128.0) * 255.0 / 224.0,
            (cr - 128.0) * 255.0 / 224.0,
        )
    } else {
        (y, cb - 128.0, cr - 128.0)
    };
    (
        clamp8(y + 1.402 * cr),
        clamp8(y - 0.344_136 * cb - 0.714_136 * cr),
        clamp8(y + 1.772 * cb),
    )
}

fn rgb_to_ycbcr(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    (
        0.299 * r + 0.587 * g + 0.114 * b,
        -0.168_736 * r - 0.331_264 * g + 0.5 * b + 128.0,
        0.5 * r - 0.418_688 * g - 0.081_312 * b + 128.0,
    )
}

// ---- decoder calls -------------------------------------------------------------------------

pub fn accept(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = 0;
}

fn input(cpu: &mut Cpu, mem: &GuestMemory, ptr: u32, size: u32) -> Result<Vec<u8>, u32> {
    if ptr == 0 {
        return Err(SCE_JPEG_ERROR_INVALID_POINTER);
    }
    if size == 0 {
        return Err(SCE_JPEG_ERROR_IMAGE_EMPTY);
    }
    Ok(read(cpu, mem, ptr, size))
}

fn unsupported_size((w, h): (u32, u32)) -> bool {
    w < 64 || h < 64 || w > 2032 || h > 1088
}

/// `int sceJpegDecodeMJpegYCbCr(const void *jpeg, SceSize isize, void *out, SceSize osize, int
/// mode, void *coef, SceSize coefSize)`: planar YCbCr; returns pitch width << 16 | height.
pub fn decode_ycbcr(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (jpeg, isize, out, osize) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let decode_mode = arg(cpu, mem, 4);
    let result = input(cpu, mem, jpeg, isize).and_then(|b| decode_planar(&b, decode_mode));
    cpu.r[0] = match result {
        Ok(p) if p.data.len() > osize as usize => SCE_JPEG_ERROR_INSUFFICIENT_BUFFER,
        Ok(p) => {
            write(cpu, mem, out, &p.data);
            (p.pitch[0].0 << 16) | p.pitch[0].1
        }
        Err(code) => code,
    };
}

/// `int sceJpegDecodeMJpeg(const void *jpeg, SceSize isize, void *rgba, SceSize osize, int mode,
/// void *temp, SceSize tempSize, void *coef, SceSize coefSize)`: RGBA, pitch × height.
pub fn decode_rgba(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (jpeg, isize, out, osize) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let decode_mode = arg(cpu, mem, 4);
    let result = input(cpu, mem, jpeg, isize).and_then(|b| decode_planar(&b, decode_mode));
    cpu.r[0] = match result {
        Ok(p) if unsupported_size(p.pitch[0]) => SCE_JPEG_ERROR_UNSUPPORT_IMAGE_SIZE,
        Ok(p) => {
            let rgba = csc(&p, p.pitch[0].0, false, false);
            if rgba.len() > osize as usize {
                SCE_JPEG_ERROR_INSUFFICIENT_BUFFER
            } else {
                write(cpu, mem, out, &rgba);
                (p.pitch[0].0 << 16) | p.pitch[0].1
            }
        }
        Err(code) => code,
    };
}

/// `int sceJpegGetOutputInfo(const void *jpeg, SceSize isize, int format, int mode,
/// SceJpegOutputInfo *info)`: colour space, width:u16, height:u16, output size, temp size,
/// coefficient size, then four (x, y) pitches.
pub fn get_output_info(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (jpeg, isize, format, decode_mode) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let out = arg(cpu, mem, 4);
    if jpeg == 0 || out == 0 || isize == 0 {
        cpu.r[0] = SCE_JPEG_ERROR_INVALID_POINTER;
        return;
    }
    if ![NO_CSC_OUTPUT, PIXEL_RGBA8888, PIXEL_BGRA8888].contains(&format) {
        cpu.r[0] = SCE_JPEG_ERROR_INVALID_COLOR_FORMAT;
        return;
    }
    let bytes = read(cpu, mem, jpeg, isize);
    let Some((width, height, sampling)) = frame_header(&bytes) else {
        cpu.r[0] = SCE_JPEG_ERROR_DECODE_ERROR;
        return;
    };
    let (standard, ratio) = mode(decode_mode);
    if standard && sampling == Sampling::Gray {
        cpu.r[0] = SCE_JPEG_ERROR_UNSUPPORT_COLORSPACE;
        return;
    }
    if standard && !matches!(sampling, Sampling::Yuv420 | Sampling::Yuv422) {
        cpu.r[0] = SCE_JPEG_ERROR_UNSUPPORT_SAMPLING;
        return;
    }
    if !standard && format != NO_CSC_OUTPUT {
        cpu.r[0] = SCE_JPEG_ERROR_UNSUPPORT_DOWNSCALE;
        return;
    }
    let mut pitch = pitches(width, height, ratio, sampling, standard);
    let yuv: u32 = pitch.iter().map(|(x, y)| x * y).sum();
    let (output, temp) = if format != NO_CSC_OUTPUT {
        pitch[0].0 *= 4;
        pitch[1] = (0, 0);
        pitch[2] = (0, 0);
        (
            (pitch[0].0 * pitch[0].1).next_multiple_of(256),
            yuv.next_multiple_of(256),
        )
    } else {
        (yuv.next_multiple_of(256), 0)
    };
    let mut info = Vec::with_capacity(0x34);
    info.extend_from_slice(&sampling.sdk().to_le_bytes());
    info.extend_from_slice(&(width as u16).to_le_bytes());
    info.extend_from_slice(&(height as u16).to_le_bytes());
    info.extend_from_slice(&output.to_le_bytes());
    info.extend_from_slice(&temp.to_le_bytes());
    info.extend_from_slice(&0x100u32.to_le_bytes());
    for (x, y) in pitch.iter().chain(std::iter::once(&(0, 0))) {
        info.extend_from_slice(&x.to_le_bytes());
        info.extend_from_slice(&y.to_le_bytes());
    }
    write(cpu, mem, out, &info);
    cpu.r[0] = 0;
}

/// `sceJpeg{,MJpeg}Csc(void *rgba, const void *ycbcr, int xysize, int frameWidth, int
/// colorOption, int sampling)`: planar YCbCr of `xysize` (width << 16 | height) to RGBA.
fn csc_call(cpu: &mut Cpu, mem: &mut GuestMemory, mjpeg: bool) {
    let (out, ycbcr, xysize, frame_width) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let option = arg(cpu, mem, 4);
    let sampling_bits = arg(cpu, mem, 5);
    let limited = option & COLORSPACE_BT601 != 0;
    let format = option & !COLORSPACE_BT601;
    let allowed = if mjpeg {
        format == PIXEL_RGBA8888 || format == PIXEL_BGRA8888
    } else {
        format == PIXEL_RGBA8888
    };
    let sampling = Sampling::from_sdk(0x20000 | sampling_bits)
        .or_else(|| Sampling::from_sdk(0x10000 | sampling_bits));
    let Some(sampling) = sampling.filter(|_| allowed) else {
        cpu.r[0] = SCE_JPEG_ERROR_INVALID_COLOR_FORMAT;
        return;
    };
    if !mjpeg && !matches!(sampling, Sampling::Gray | Sampling::Yuv444) {
        cpu.r[0] = SCE_JPEG_ERROR_INVALID_COLOR_FORMAT;
        return;
    }
    let (width, height) = (xysize >> 16, xysize & 0xFFFF);
    if mjpeg && unsupported_size((width, height)) {
        cpu.r[0] = SCE_JPEG_ERROR_UNSUPPORT_IMAGE_SIZE;
        return;
    }
    let pitch = pitches(width, height, 0, sampling, mjpeg);
    let size: u32 = pitch.iter().map(|(x, y)| x * y).sum();
    let planar = Planar {
        data: read(cpu, mem, ycbcr, size),
        pitch,
        sampling,
    };
    let rgba = csc(&planar, frame_width, format == PIXEL_BGRA8888, limited);
    write(cpu, mem, out, &rgba);
    cpu.r[0] = 0;
}

pub fn csc_basic(cpu: &mut Cpu, mem: &mut GuestMemory) {
    csc_call(cpu, mem, false)
}

pub fn csc_mjpeg(cpu: &mut Cpu, mem: &mut GuestMemory) {
    csc_call(cpu, mem, true)
}

// ---- encoder -------------------------------------------------------------------------------

/// The encoder context lives in the game's memory, laid out as Vita3K lays it out: width,
/// height, pixel format, output buffer, output size, option, compression ratio, header mode.
const CTX_SIZE: u32 = 32;
const PIXEL_YCBCR420: u32 = 8;
const PIXEL_YCBCR422: u32 = 9;

pub fn enc_context_size(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = CTX_SIZE;
}

fn enc_init_fields(cpu: &mut Cpu, mem: &mut GuestMemory, ctx: u32, fields: [u32; 6]) {
    for (i, v) in fields.into_iter().enumerate() {
        write_u32(cpu, mem, ctx + 4 * i as u32, v);
    }
    write_u32(cpu, mem, ctx + 24, 64);
    write_u32(cpu, mem, ctx + 28, 0);
}

/// `sceJpegEncoderInit(ctx, width, height, pixelFormat, void *out, SceSize outSize)`.
pub fn enc_init(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (ctx, w, h, fmt) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let out = arg(cpu, mem, 4);
    let size = arg(cpu, mem, 5);
    if ctx == 0 {
        cpu.r[0] = SCE_JPEGENC_ERROR_INVALID_POINTER;
        return;
    }
    enc_init_fields(cpu, mem, ctx, [w, h, fmt, out, size, 0]);
    cpu.r[0] = 0;
}

/// `sceJpegEncoderInitWithParam(ctx, const SceJpegEncoderInitParam *p)`: p is size, width,
/// height, pixel format, out, out size, option.
pub fn enc_init_with_param(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (ctx, p) = (cpu.r[0], cpu.r[1]);
    if ctx == 0 || p == 0 {
        cpu.r[0] = SCE_JPEGENC_ERROR_INVALID_POINTER;
        return;
    }
    let f = |cpu: &mut Cpu, i: u32| read_u32(cpu, mem, p + 4 * i);
    let fields = [
        f(cpu, 1),
        f(cpu, 2),
        f(cpu, 3),
        f(cpu, 4),
        f(cpu, 5),
        f(cpu, 6),
    ];
    enc_init_fields(cpu, mem, ctx, fields);
    cpu.r[0] = 0;
}

pub fn enc_set_compression_ratio(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (ctx, ratio) = (cpu.r[0], cpu.r[1]);
    if ratio > 255 {
        cpu.r[0] = SCE_JPEGENC_ERROR_INVALID_COMPRATIO;
        return;
    }
    write_u32(cpu, mem, ctx + 24, ratio);
    cpu.r[0] = 0;
}

/// Only the JPEG header mode (0) is produced; MJPEG (1, no DHT) is refused as unsupported.
pub fn enc_set_header_mode(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (ctx, mode) = (cpu.r[0], cpu.r[1]);
    cpu.r[0] = match mode {
        0 => {
            write_u32(cpu, mem, ctx + 28, 0);
            0
        }
        1 => SCE_JPEGENC_ERROR_INVALID_HEADER_MODE,
        _ => SCE_JPEGENC_ERROR_INVALID_HEADER_MODE,
    };
}

/// Chroma divisors of the encoder's pixel format.
fn enc_layout(format: u32) -> Option<(u32, u32)> {
    match format & 0xF {
        PIXEL_YCBCR420 => Some((2, 2)),
        PIXEL_YCBCR422 => Some((2, 1)),
        _ => None,
    }
}

/// `sceJpegEncoderCsc(ctx, void *ycbcr, const void *rgba, int inPitch, int inPixelFormat)`:
/// RGBA/BGRA (rows `inPitch` pixels apart) to the context's planar YCbCr.
pub fn enc_csc(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (ctx, out, input, pitch) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let in_format = arg(cpu, mem, 4);
    let w = read_u32(cpu, mem, ctx);
    let h = read_u32(cpu, mem, ctx + 4);
    let Some((dx, dy)) = enc_layout(read_u32(cpu, mem, ctx + 8)) else {
        cpu.r[0] = SCE_JPEGENC_ERROR_INVALID_PIXELFORMAT;
        return;
    };
    let bgra = match in_format {
        PIXEL_RGBA8888 => false,
        PIXEL_BGRA8888 => true,
        _ => {
            cpu.r[0] = SCE_JPEGENC_ERROR_INVALID_PIXELFORMAT;
            return;
        }
    };
    let pitch = pitch.max(w);
    let rgba = read(cpu, mem, input, pitch * h * 4);
    let (cw, ch) = (w.div_ceil(dx), h.div_ceil(dy));
    let mut y_plane = vec![0u8; (w * h) as usize];
    let mut cb = vec![0f32; (cw * ch) as usize];
    let mut cr = vec![0f32; (cw * ch) as usize];
    let mut counts = vec![0f32; (cw * ch) as usize];
    for y in 0..h {
        for x in 0..w {
            let at = ((y * pitch + x) * 4) as usize;
            let (mut r, g, mut b) = (rgba[at], rgba[at + 1], rgba[at + 2]);
            if bgra {
                std::mem::swap(&mut r, &mut b);
            }
            let (yy, u, v) = rgb_to_ycbcr(f32::from(r), f32::from(g), f32::from(b));
            y_plane[(y * w + x) as usize] = clamp8(yy);
            let c = ((y / dy) * cw + x / dx) as usize;
            cb[c] += u;
            cr[c] += v;
            counts[c] += 1.0;
        }
    }
    let mut planar = y_plane;
    planar.extend(cb.iter().zip(&counts).map(|(s, n)| clamp8(s / n)));
    planar.extend(cr.iter().zip(&counts).map(|(s, n)| clamp8(s / n)));
    write(cpu, mem, out, &planar);
    cpu.r[0] = 0;
}

/// `int sceJpegEncoderEncode(ctx, const void *ycbcr)`: the JPEG's size, written to the
/// context's output buffer.
pub fn enc_encode(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (ctx, input) = (cpu.r[0], cpu.r[1]);
    if ctx == 0 || input == 0 {
        cpu.r[0] = SCE_JPEGENC_ERROR_INVALID_POINTER;
        return;
    }
    let w = read_u32(cpu, mem, ctx);
    let h = read_u32(cpu, mem, ctx + 4);
    let Some((dx, dy)) = enc_layout(read_u32(cpu, mem, ctx + 8)) else {
        cpu.r[0] = SCE_JPEGENC_ERROR_INVALID_PIXELFORMAT;
        return;
    };
    let out = read_u32(cpu, mem, ctx + 12);
    let out_size = read_u32(cpu, mem, ctx + 16);
    let ratio = read_u32(cpu, mem, ctx + 24);
    let (cw, ch) = (w.div_ceil(dx), h.div_ceil(dy));
    let planar = read(cpu, mem, input, w * h + 2 * cw * ch);
    let jpeg = encode(&planar, w, h, (dx, dy), ratio * 15 / 255 + 1);
    cpu.r[0] = if jpeg.len() > out_size as usize {
        SCE_JPEGENC_ERROR_INSUFFICIENT_BUFFER
    } else {
        write(cpu, mem, out, &jpeg);
        jpeg.len() as u32
    };
}

// ---- photo export ----------------------------------------------------------------------------

/// `int scePhotoExportFromData(const void *data, SceSize size, const PhotoExportParam *param,
/// void *work, cancelFunc, void *userdata, char *exportedPath, SceSize exportedPathLength)`:
/// the photo is saved to `ux0:picture/` and its path given back.
pub fn photo_export_from_data(cpu: &mut Cpu, mem: &mut GuestMemory) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let (data, size) = (cpu.r[0], cpu.r[1]);
    let path_out = arg(cpu, mem, 6);
    let path_len = arg(cpu, mem, 7);
    if data == 0 || size == 0 {
        cpu.r[0] = 0x8013_2001; // SCE_PHOTO_EXPORT_ERROR_PARAM
        return;
    }
    let bytes = read(cpu, mem, data, size);
    let name = format!(
        "ux0:picture/DIVAX_{:04}.JPG",
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let saved = crate::io::resolve(&name).and_then(|(host, writable)| {
        if !writable {
            return None;
        }
        std::fs::create_dir_all(host.parent()?).ok()?;
        std::fs::write(&host, &bytes).ok()
    });
    if saved.is_none() {
        cpu.r[0] = 0x8013_2002; // SCE_PHOTO_EXPORT_ERROR_NO_SPACE
        return;
    }
    if path_out != 0 && path_len != 0 {
        let mut p = name.into_bytes();
        p.truncate(path_len as usize - 1);
        p.push(0);
        write(cpu, mem, path_out, &p);
    }
    cpu.r[0] = 0;
}

// ---- baseline JPEG encoder -------------------------------------------------------------------

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Annex K.1 quantisation tables, natural order.
const LUMA_Q: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];
const CHROMA_Q: [u16; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// Annex K.3 Huffman tables: code counts per length 1..16, then the values.
const DC_LUMA: ([u8; 16], &[u8]) = (
    [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0],
    &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
);
const DC_CHROMA: ([u8; 16], &[u8]) = (
    [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0],
    &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
);
const AC_LUMA: ([u8; 16], &[u8]) = (
    [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d],
    &[
        0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61,
        0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52,
        0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25,
        0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45,
        0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64,
        0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83,
        0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99,
        0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6,
        0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3,
        0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8,
        0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
    ],
);
const AC_CHROMA: ([u8; 16], &[u8]) = (
    [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77],
    &[
        0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61,
        0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33,
        0x52, 0xf0, 0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18,
        0x19, 0x1a, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44,
        0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63,
        0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a,
        0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
        0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4,
        0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca,
        0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7,
        0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
    ],
);

/// Code and length per symbol of a Huffman table.
fn huffman_codes((counts, values): ([u8; 16], &[u8])) -> [(u16, u8); 256] {
    let mut table = [(0u16, 0u8); 256];
    let mut code = 0u16;
    let mut k = 0;
    for (len, &n) in counts.iter().enumerate() {
        for _ in 0..n {
            table[usize::from(values[k])] = (code, len as u8 + 1);
            code += 1;
            k += 1;
        }
        code <<= 1;
    }
    table
}

struct Bits {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Bits {
    fn put(&mut self, code: u32, len: u8) {
        for i in (0..len).rev() {
            self.acc = (self.acc << 1) | ((code >> i) & 1);
            self.n += 1;
            if self.n == 8 {
                let byte = self.acc as u8;
                self.out.push(byte);
                if byte == 0xFF {
                    self.out.push(0);
                }
                self.acc = 0;
                self.n = 0;
            }
        }
    }

    fn flush(&mut self) {
        while self.n != 0 {
            self.put(1, 1);
        }
    }
}

/// Magnitude category and its bits for a coefficient.
fn category(v: i32) -> (u8, u32) {
    let size = 32 - v.unsigned_abs().leading_zeros();
    let bits = if v < 0 {
        (v - 1) as u32 & ((1 << size) - 1)
    } else {
        v as u32
    };
    (size as u8, bits)
}

fn fdct(block: &[f32; 64]) -> [f32; 64] {
    let mut out = [0f32; 64];
    let c = |k: usize| {
        if k == 0 {
            std::f32::consts::FRAC_1_SQRT_2
        } else {
            1.0
        }
    };
    for v in 0..8 {
        for u in 0..8 {
            let mut sum = 0.0;
            for y in 0..8 {
                for x in 0..8 {
                    sum += block[y * 8 + x]
                        * (((2 * x + 1) as f32 * u as f32 * std::f32::consts::PI) / 16.0).cos()
                        * (((2 * y + 1) as f32 * v as f32 * std::f32::consts::PI) / 16.0).cos();
                }
            }
            out[v * 8 + u] = 0.25 * c(u) * c(v) * sum;
        }
    }
    out
}

/// Encode planar YCbCr (luma `w × h`, then Cb and Cr at `w/dx × h/dy`, rounded up) as a
/// baseline JFIF with the standard tables scaled by `scale` (1..16, 1 the finest).
pub fn encode(planar: &[u8], w: u32, h: u32, (dx, dy): (u32, u32), scale: u32) -> Vec<u8> {
    let (cw, ch) = (w.div_ceil(dx), h.div_ceil(dy));
    let q = |base: &[u16; 64]| -> [u16; 64] {
        let mut t = [0u16; 64];
        for (i, v) in base.iter().enumerate() {
            t[i] = ((u32::from(*v) * scale).div_ceil(2)).clamp(1, 255) as u16;
        }
        t
    };
    let (ql, qc) = (q(&LUMA_Q), q(&CHROMA_Q));
    let mut out = vec![0xFF, 0xD8];
    // APP0 JFIF.
    out.extend_from_slice(&[
        0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F', 0, 1, 1, 0, 0, 1, 0, 1, 0, 0,
    ]);
    for (id, table) in [(0u8, &ql), (1, &qc)] {
        out.extend_from_slice(&[0xFF, 0xDB, 0, 67, id]);
        out.extend(ZIGZAG.iter().map(|&i| table[i] as u8));
    }
    out.extend_from_slice(&[0xFF, 0xC0, 0, 17, 8]);
    out.extend_from_slice(&(h as u16).to_be_bytes());
    out.extend_from_slice(&(w as u16).to_be_bytes());
    out.extend_from_slice(&[
        3,
        1,
        ((dx as u8) << 4) | dy as u8,
        0,
        2,
        0x11,
        1,
        3,
        0x11,
        1,
    ]);
    for (class_id, (counts, values)) in [
        (0x00u8, DC_LUMA),
        (0x10, AC_LUMA),
        (0x01, DC_CHROMA),
        (0x11, AC_CHROMA),
    ] {
        let len = 2 + 1 + 16 + values.len();
        out.extend_from_slice(&[0xFF, 0xC4]);
        out.extend_from_slice(&(len as u16).to_be_bytes());
        out.push(class_id);
        out.extend_from_slice(&counts);
        out.extend_from_slice(values);
    }
    out.extend_from_slice(&[0xFF, 0xDA, 0, 12, 3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);

    let codes = [
        (huffman_codes(DC_LUMA), huffman_codes(AC_LUMA)),
        (huffman_codes(DC_CHROMA), huffman_codes(AC_CHROMA)),
    ];
    let luma = &planar[..(w * h) as usize];
    let cb = &planar[(w * h) as usize..(w * h + cw * ch) as usize];
    let cr = &planar[(w * h + cw * ch) as usize..];
    let mut bits = Bits { out, acc: 0, n: 0 };
    let mut pred = [0i32; 3];
    let mut block =
        |bits: &mut Bits, plane: &[u8], pw: u32, ph: u32, bx: u32, by: u32, c: usize| {
            let mut b = [0f32; 64];
            for y in 0..8 {
                for x in 0..8 {
                    let px = (bx + x).min(pw - 1);
                    let py = (by + y).min(ph - 1);
                    b[(y * 8 + x) as usize] = f32::from(plane[(py * pw + px) as usize]) - 128.0;
                }
            }
            let coef = fdct(&b);
            let table = if c == 0 { &ql } else { &qc };
            let quant: Vec<i32> = ZIGZAG
                .iter()
                .map(|&i| (coef[i] / f32::from(table[i])).round() as i32)
                .collect();
            let (dc_codes, ac_codes) = &codes[usize::from(c != 0)];
            let diff = quant[0] - pred[c];
            pred[c] = quant[0];
            let (size, value) = category(diff);
            let (code, len) = dc_codes[usize::from(size)];
            bits.put(u32::from(code), len);
            bits.put(value, size);
            let mut run = 0;
            for &v in &quant[1..] {
                if v == 0 {
                    run += 1;
                    continue;
                }
                while run > 15 {
                    let (code, len) = ac_codes[0xF0];
                    bits.put(u32::from(code), len);
                    run -= 16;
                }
                let (size, value) = category(v);
                let (code, len) = ac_codes[(run << 4) | usize::from(size)];
                bits.put(u32::from(code), len);
                bits.put(value, size);
                run = 0;
            }
            if run > 0 {
                let (code, len) = ac_codes[0];
                bits.put(u32::from(code), len);
            }
        };
    let (mcu_w, mcu_h) = (8 * dx, 8 * dy);
    for my in 0..h.div_ceil(mcu_h) {
        for mx in 0..w.div_ceil(mcu_w) {
            for sy in 0..dy {
                for sx in 0..dx {
                    block(
                        &mut bits,
                        luma,
                        w,
                        h,
                        mx * mcu_w + sx * 8,
                        my * mcu_h + sy * 8,
                        0,
                    );
                }
            }
            block(&mut bits, cb, cw, ch, mx * 8, my * 8, 1);
            block(&mut bits, cr, cw, ch, mx * 8, my * 8, 2);
        }
    }
    bits.flush();
    let mut out = bits.out;
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4:2:0 gradient, encoded here and decoded back: the frame header reads back, and the
    /// planar output is close to the input.
    #[test]
    fn encode_then_decode_round_trip() {
        let (w, h) = (96u32, 80u32);
        let (cw, ch) = (w / 2, h / 2);
        let mut planar = Vec::new();
        planar.extend((0..w * h).map(|i| ((i % w) * 255 / w) as u8));
        planar.extend((0..cw * ch).map(|i| (64 + (i / cw) * 2) as u8));
        planar.extend((0..cw * ch).map(|i| (192 - (i % cw)) as u8));
        let jpeg = encode(&planar, w, h, (2, 2), 1);
        assert_eq!(frame_header(&jpeg), Some((w, h, Sampling::Yuv420)));
        let decoded = decode_planar(&jpeg, 0).expect("decodes");
        assert_eq!(decoded.pitch, [(96, 80), (48, 40), (48, 40)]);
        let error: f64 = planar
            .iter()
            .zip(&decoded.data)
            .map(|(a, b)| (f64::from(*a) - f64::from(*b)).powi(2))
            .sum::<f64>()
            / planar.len() as f64;
        let psnr = 10.0 * (255.0f64 * 255.0 / error.max(1e-9)).log10();
        assert!(psnr > 35.0, "PSNR {psnr:.1} dB");
    }

    #[test]
    fn pitches_follow_vita3k() {
        // Standard decoder, 4:2:0, 100×50 at full size: MCU-aligned luma, 16-aligned chroma.
        assert_eq!(
            pitches(100, 50, 1, Sampling::Yuv420, true),
            [(112, 64), (64, 32), (64, 32)]
        );
        // Halved.
        assert_eq!(
            pitches(640, 480, 2, Sampling::Yuv422, true),
            [(320, 240), (160, 240), (160, 240)]
        );
        assert_eq!(
            pitches(64, 64, 0, Sampling::Gray, true),
            [(64, 64), (0, 0), (0, 0)]
        );
    }

    #[test]
    fn colour_conversion_is_jfif() {
        assert_eq!(ycbcr_to_rgb(255.0, 128.0, 128.0, false), (255, 255, 255));
        assert_eq!(ycbcr_to_rgb(235.0, 128.0, 128.0, true), (255, 255, 255));
        assert_eq!(ycbcr_to_rgb(76.0, 85.0, 255.0, false), (254, 0, 0));
    }
}
