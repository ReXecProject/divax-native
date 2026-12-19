//! GXM transfers: the engine's block copies between surfaces (linear, tiled, swizzled), done on
//! the CPU straight in guest memory.
//!
//! The engine's links to `sceGxmTransferCopy` (`0x81447500`) and `sceGxmTransferFinish`
//! (`0x814474f0`) are bound here; the boot layer's import table points at the same functions.

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

use crate::guest::{r32, stack_arg, w32};

const SCE_GXM_ERROR_INVALID_VALUE: u32 = 0x805b_0003;
const SCE_GXM_ERROR_INVALID_POINTER: u32 = 0x805b_0004;

const LINEAR: u32 = 0;
const TILED: u32 = 0x0040_0000;
const SWIZZLED: u32 = 0x0080_0000;

const COLORKEY_PASS: u32 = 1;
const COLORKEY_REJECT: u32 = 2;

/// Bytes per pixel of a `SceGxmTransferFormat`.
fn pixel_bytes(format: u32) -> Option<u32> {
    Some(match format {
        0x0000_0000 => 1,                                                         // U8_R
        0x0001_0000..=0x0004_0000 | 0x0007_0000..=0x000a_0000 | 0x000f_0000 => 2, // 16-bit / YUV422 / RAW16
        0x0005_0000 => 3,                                                         // U8U8U8_BGR
        0x0006_0000 | 0x000d_0000 | 0x0011_0000 => 4,                             // 32-bit / RAW32
        0x0012_0000 => 8,                                                         // RAW64
        0x0013_0000 => 16,                                                        // RAW128
        _ => return None,
    })
}

/// One side of a transfer: type, address, position and stride in bytes.
#[derive(Clone, Copy)]
struct Side {
    kind: u32,
    address: u32,
    x: u32,
    y: u32,
    stride: i32,
}

impl Side {
    /// The byte offset of pixel `(dx, dy)` of a `width`×`height` block.
    fn offset(&self, dx: u32, dy: u32, bpp: u32, width: u32, height: u32) -> i64 {
        match self.kind {
            TILED => {
                let stride_px = i64::from(self.stride) / i64::from(bpp);
                let in_tile = i64::from((dy % 32) * 32 + (dx % 32));
                let tile = (stride_px / 32) * i64::from(dy / 32) + i64::from(dx / 32);
                (tile * 1024 + in_tile) * i64::from(bpp)
            }
            SWIZZLED => {
                let m = divax_engine::texture::morton(
                    dx,
                    dy,
                    width.next_power_of_two(),
                    height.next_power_of_two(),
                );
                i64::from(m * bpp)
            }
            _ => i64::from(dy) * i64::from(self.stride) + i64::from(dx * bpp),
        }
    }

    fn at(&self, dx: u32, dy: u32, bpp: u32, width: u32, height: u32) -> u32 {
        let offset = self.offset(self.x + dx, self.y + dy, bpp, width, height);
        self.address.wrapping_add_signed(offset as i32)
    }
}

/// `int sceGxmTransferCopy(width, height, colorKeyValue, colorKeyMask, colorKeyMode,
/// srcFormat, srcType, srcAddress, srcX, srcY, srcStride,
/// destFormat, destType, destAddress, destX, destY, destStride,
/// syncObject, syncFlags, notification)`: the copy is done when this returns, so the
/// notification is written at once. Colour keys are not applied.
pub fn copy(c: &mut Cpu, m: &mut GuestMemory) {
    let (width, height, color_key_value, color_key_mask) = (c.r[0], c.r[1], c.r[2], c.r[3]);
    let arg = |i: u32| stack_arg(c, m, i - 4);
    let color_key_mode = arg(4);
    let (src_format, dest_format) = (arg(5), arg(11));
    let src = Side {
        kind: arg(6),
        address: arg(7),
        x: arg(8),
        y: arg(9),
        stride: arg(10) as i32,
    };
    let dest = Side {
        kind: arg(12),
        address: arg(13),
        x: arg(14),
        y: arg(15),
        stride: arg(16) as i32,
    };
    let notification = arg(19);
    // A whole video picture that stayed on the GPU, copied into the game's texture: the
    // texture names the same picture, and no bytes move.
    #[cfg(unix)]
    let aliased = src.kind == LINEAR
        && dest.kind == LINEAR
        && src_format == dest_format
        && (src.x, src.y, dest.x, dest.y) == (0, 0, 0, 0)
        && src.stride == dest.stride
        && pixel_bytes(src_format).is_some_and(|bpp| src.stride as u32 == width * bpp)
        && divax_engine::video_frames::alias(src.address, dest.address, src.stride as u32 * height);
    #[cfg(not(unix))]
    let aliased = false;
    #[cfg(unix)]
    if !aliased {
        if std::env::var_os("DIVAX_TRACE_VIDEO").is_some_and(|v| v != "0")
            && divax_engine::video_frames::key_at(src.address).is_some()
        {
            static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 5 {
                eprintln!(
                    "[video] transfer miss: {}x{} fmt=0x{src_format:x}->0x{dest_format:x} kind=0x{:x}->0x{:x} \
                     src=0x{:08x}({},{}) stride={} -> dst=0x{:08x}({},{}) stride={}",
                    width,
                    height,
                    src.kind,
                    dest.kind,
                    src.address,
                    src.x,
                    src.y,
                    src.stride,
                    dest.address,
                    dest.x,
                    dest.y,
                    dest.stride,
                );
            }
        }
        divax_engine::video_frames::forget(dest.address);
    }
    c.r[0] = if aliased {
        0
    } else {
        transfer(
            m,
            width,
            height,
            color_key_mode,
            color_key_value,
            color_key_mask,
            (src_format, src),
            (dest_format, dest),
        )
    };
    if c.r[0] == 0 {
        if let Some(bpp) = pixel_bytes(dest_format)
            && width > 0
            && height > 0
            && let Some((span_addr, span_len)) = dest_span(&dest, width, height, bpp)
            && let Some(fe) = crate::gfx::try_fe()
        {
            (fe.invalidate_range)(span_addr, span_len);
        }
        if notification != 0 {
            let address = r32(m, notification);
            if address != 0 {
                w32(m, address, r32(m, notification + 4));
            }
        }
    }
}

fn dest_span(dest: &Side, width: u32, height: u32, bpp: u32) -> Option<(u32, u32)> {
    if dest.kind == SWIZZLED {
        let len = (dest.x + width).next_power_of_two()
            * (dest.y + height).next_power_of_two()
            * bpp;
        return Some((dest.address, len));
    }
    let corners = [
        dest.at(0, 0, bpp, width, height),
        dest.at(width - 1, 0, bpp, width, height),
        dest.at(0, height - 1, bpp, width, height),
        dest.at(width - 1, height - 1, bpp, width, height),
    ];
    let min_addr = *corners.iter().min()?;
    let max_addr = *corners.iter().max()?;
    Some((min_addr, max_addr.saturating_sub(min_addr).saturating_add(bpp)))
}

fn read_pixel_word(m: &GuestMemory, addr: u32, bpp: u32) -> Option<u32> {
    let b = m.slice(addr, bpp)?;
    Some(match bpp {
        1 => u32::from(b[0]),
        2 => u32::from(u16::from_le_bytes([b[0], b[1]])),
        3 => u32::from(b[0]) | (u32::from(b[1]) << 8) | (u32::from(b[2]) << 16),
        _ => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
    })
}

#[allow(clippy::too_many_arguments)]
fn transfer(
    m: &mut GuestMemory,
    width: u32,
    height: u32,
    color_key_mode: u32,
    color_key_value: u32,
    color_key_mask: u32,
    (src_format, src): (u32, Side),
    (dest_format, dest): (u32, Side),
) -> u32 {
    if src.address == 0 || dest.address == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    if (src.kind == TILED && dest.kind == SWIZZLED)
        || (src.kind == SWIZZLED && dest.kind == TILED)
        || (src.kind == SWIZZLED && dest.kind == SWIZZLED)
    {
        return SCE_GXM_ERROR_INVALID_VALUE;
    }
    let (Some(bpp), Some(dest_bpp)) = (pixel_bytes(src_format), pixel_bytes(dest_format)) else {
        return SCE_GXM_ERROR_INVALID_VALUE;
    };
    if width == 0 || height == 0 || bpp != dest_bpp {
        return 0;
    }
    let row = width * bpp;
    let key_active = bpp <= 4 && matches!(color_key_mode, COLORKEY_PASS | COLORKEY_REJECT);
    if src.kind == LINEAR && dest.kind == LINEAR && !key_active {
        let packed = |s: &Side| s.stride == row as i32 && s.x == 0 && s.y == 0;
        if packed(&src) && packed(&dest) {
            let _ = m.copy_within(src.address, dest.address, row * height);
        } else {
            let src0 = src.at(0, 0, bpp, width, height);
            let dst0 = dest.at(0, 0, bpp, width, height);
            let backward = src.stride > 0
                && dest.stride > 0
                && dst0 > src0
                && u64::from(dst0) < u64::from(src0) + u64::from(src.stride as u32) * u64::from(height);
            if backward {
                for y in (0..height).rev() {
                    let from = src.at(0, y, bpp, width, height);
                    let to = dest.at(0, y, bpp, width, height);
                    let _ = m.copy_within(from, to, row);
                }
            } else {
                for y in 0..height {
                    let from = src.at(0, y, bpp, width, height);
                    let to = dest.at(0, y, bpp, width, height);
                    let _ = m.copy_within(from, to, row);
                }
            }
        }
    } else {
        let fmt_mask = if bpp >= 4 { u32::MAX } else { (1u32 << (bpp * 8)) - 1 };
        let mask = color_key_mask & fmt_mask;
        for y in 0..height {
            for x in 0..width {
                let from = src.at(x, y, bpp, width, height);
                if key_active
                    && let Some(px) = read_pixel_word(m, from, bpp)
                {
                    let matches = (px & mask) == (color_key_value & mask);
                    if (color_key_mode == COLORKEY_PASS && !matches)
                        || (color_key_mode == COLORKEY_REJECT && matches)
                    {
                        continue;
                    }
                }
                let to = dest.at(x, y, bpp, width, height);
                let _ = m.copy_within(from, to, bpp);
            }
        }
    }
    0
}

/// `int sceGxmTransferFinish(void)`: every transfer is already done.
pub fn finish(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

pub static ENGINE: &[(u32, GuestFn)] = &[(0x8144_7500, copy), (0x8144_74f0, finish)];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_copy_with_offsets_and_tiled_source() {
        let mut m = GuestMemory::new(0x1_0000).unwrap();
        // A 4x2 block of 32-bit pixels from (1, 1) of a 8-pixel-wide surface to a packed one.
        for i in 0..64u32 {
            w32(&mut m, 0x1000 + 4 * i, i);
        }
        let src = Side {
            kind: LINEAR,
            address: 0x1000,
            x: 1,
            y: 1,
            stride: 32,
        };
        let dest = Side {
            kind: LINEAR,
            address: 0x2000,
            x: 0,
            y: 0,
            stride: 16,
        };
        assert_eq!(
            transfer(&mut m, 4, 2, 0, 0, 0, (0x6_0000, src), (0x6_0000, dest)),
            0
        );
        assert_eq!(
            (0..8).map(|i| r32(&m, 0x2000 + 4 * i)).collect::<Vec<_>>(),
            [9, 10, 11, 12, 17, 18, 19, 20]
        );
        // Overlapping downward linear copy preserves rows without overwriting source rows.
        for row in 0..4u32 {
            for col in 0..4u32 {
                w32(&mut m, 0x3000 + row * 16 + col * 4, row * 10 + col);
            }
        }
        let ov_src = Side {
            kind: LINEAR,
            address: 0x3000,
            x: 0,
            y: 0,
            stride: 16,
        };
        let ov_dst = Side {
            kind: LINEAR,
            address: 0x3000,
            x: 0,
            y: 1,
            stride: 16,
        };
        assert_eq!(
            transfer(&mut m, 3, 2, 0, 0, 0, (0x6_0000, ov_src), (0x6_0000, ov_dst)),
            0
        );
        assert_eq!(
            (0..3).map(|col| r32(&m, 0x3020 + col * 4)).collect::<Vec<_>>(),
            [10, 11, 12]
        );
        // Color-key reject skips matching pixels.
        w32(&mut m, 0x4000, 0xAA00_0001);
        w32(&mut m, 0x4004, 0xAA00_0002);
        w32(&mut m, 0x5000, 0xDEAD_BEEF);
        w32(&mut m, 0x5004, 0xDEAD_BEEF);
        let ck_src = Side { kind: LINEAR, address: 0x4000, x: 0, y: 0, stride: 8 };
        let ck_dst = Side { kind: LINEAR, address: 0x5000, x: 0, y: 0, stride: 8 };
        assert_eq!(
            transfer(
                &mut m,
                2,
                1,
                COLORKEY_REJECT,
                0x0000_0001,
                0x00FF_FFFF,
                (0x6_0000, ck_src),
                (0x6_0000, ck_dst),
            ),
            0
        );
        assert_eq!(r32(&m, 0x5000), 0xDEAD_BEEF);
        assert_eq!(r32(&m, 0x5004), 0xAA00_0002);
        // Tiled: pixel (1, 1) of a 32-pixel-wide tile is word 33.
        let tiled = Side {
            kind: TILED,
            address: 0x1000,
            x: 1,
            y: 1,
            stride: 128,
        };
        assert_eq!(
            transfer(&mut m, 1, 1, 0, 0, 0, (0x6_0000, tiled), (0x6_0000, dest)),
            0
        );
        assert_eq!(r32(&m, 0x2000), 33);
        // Swizzled to swizzled is refused; a null address too.
        let sw = Side {
            kind: SWIZZLED,
            ..dest
        };
        assert_eq!(
            transfer(&mut m, 1, 1, 0, 0, 0, (0x6_0000, sw), (0x6_0000, sw)),
            SCE_GXM_ERROR_INVALID_VALUE
        );
        let null = Side { address: 0, ..dest };
        assert_eq!(
            transfer(&mut m, 1, 1, 0, 0, 0, (0x6_0000, src), (0x6_0000, null)),
            SCE_GXM_ERROR_INVALID_POINTER
        );
    }
}
