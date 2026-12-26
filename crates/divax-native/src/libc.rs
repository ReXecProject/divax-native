//! SceLibc's memory and string functions, native: `memcpy`, `memmove`, `memset`, `memchr`,
//! `memcmp`, `strlen`, `strcmp`, `strcpy`, `strncpy`.
//!
//! The bundled SceLibc runs as recompiled guest code, and its `memcpy` is the hottest function
//! in the whole game (scene and buffer copies on the main thread, every frame). The Thumb
//! originals move one word at a time through guest-memory helpers; these move whole ranges with
//! one bounds-checked copy each.
//!
//! Bound at the shifted addresses the module is placed at (SceLibc is first in
//! `divax_boot::module_layout`, at `0xb210_0000`): the recompiler leaves these addresses out of
//! the generated crates through [`crate::replaced_for`], and direct calls link here by symbol.

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

/// Copy up to `buf.len()` bytes at `addr` into `buf`; the count copied (less near the end of
/// guest memory, where the byte fallback would fault anyway).
fn chunk(m: &GuestMemory, addr: u32, buf: &mut [u8]) -> usize {
    let mut len = buf.len();
    while len > 0 {
        if let Some(s) = m.slice(addr, len as u32) {
            buf[..len].copy_from_slice(s);
            return len;
        }
        len /= 2;
    }
    0
}

fn byte_at(m: &GuestMemory, addr: u32) -> u8 {
    m.read_u8(addr).unwrap_or(0)
}

/// `memcpy(dst, src, n)`: bulk copy inside guest memory; returns `dst`.
fn memcpy(c: &mut Cpu, m: &mut GuestMemory) {
    let _ = m.copy_within(c.r[1], c.r[0], c.r[2]);
}

/// `memmove(dst, src, n)`: `copy_within` allows overlap, in the right direction internally.
fn memmove(c: &mut Cpu, m: &mut GuestMemory) {
    let _ = m.copy_within(c.r[1], c.r[0], c.r[2]);
}

/// `memset(dst, val, n)`: fill with the low byte of `val`; returns `dst`.
fn memset(c: &mut Cpu, m: &mut GuestMemory) {
    if let Some(s) = m.slice_mut(c.r[0], c.r[2]) {
        s.fill(c.r[1] as u8);
    }
}

/// `memchr(s, val, n)`: address of the first byte equal to `val`, or 0.
fn memchr(c: &mut Cpu, m: &mut GuestMemory) {
    let (s, val, n) = (c.r[0], c.r[1] as u8, c.r[2]);
    c.r[0] = match m.slice(s, n) {
        Some(bytes) => bytes
            .iter()
            .position(|&b| b == val)
            .map_or(0, |i| s + i as u32),
        None => (0..n).find_map(|i| (byte_at(m, s + i) == val).then_some(s + i)).unwrap_or(0),
    };
}

/// `memcmp(a, b, n)`: the unsigned-byte difference at the first mismatch, or 0.
fn memcmp(c: &mut Cpu, m: &mut GuestMemory) {
    let (a, b, n) = (c.r[0], c.r[1], c.r[2]);
    let diff = match (m.slice(a, n), m.slice(b, n)) {
        (Some(x), Some(y)) => x
            .iter()
            .zip(y)
            .filter_map(|(&p, &q)| (p != q).then_some(i32::from(p) - i32::from(q)))
            .next()
            .unwrap_or(0),
        _ => (0..n)
            .filter_map(|i| {
                let (p, q) = (byte_at(m, a + i), byte_at(m, b + i));
                (p != q).then_some(i32::from(p) - i32::from(q))
            })
            .next()
            .unwrap_or(0),
    };
    c.r[0] = diff as u32;
}

/// `strlen(s)`: bytes before the first NUL.
fn strlen(c: &mut Cpu, m: &mut GuestMemory) {
    let s = c.r[0];
    let mut buf = [0u8; 256];
    let mut off = 0u32;
    loop {
        let n = chunk(m, s + off, &mut buf);
        if n == 0 {
            // Unmapped tail: fall back to single bytes (a fault there reads as NUL).
            while byte_at(m, s + off) != 0 {
                off += 1;
            }
            break;
        }
        match buf[..n].iter().position(|&b| b == 0) {
            Some(i) => {
                off += i as u32;
                break;
            }
            None => off += n as u32,
        }
    }
    c.r[0] = off;
}

/// `strcmp(a, b)`: the unsigned-byte difference at the first mismatch (NUL included), or 0.
fn strcmp(c: &mut Cpu, m: &mut GuestMemory) {
    let (a, b) = (c.r[0], c.r[1]);
    let mut buf_a = [0u8; 256];
    let mut buf_b = [0u8; 256];
    let mut off = 0u32;
    let diff = loop {
        let na = chunk(m, a + off, &mut buf_a);
        let nb = chunk(m, b + off, &mut buf_b);
        let n = na.min(nb);
        let mut done = None;
        for i in 0..n {
            let (p, q) = (buf_a[i], buf_b[i]);
            if p != q {
                done = Some(i32::from(p) - i32::from(q));
                break;
            }
            if p == 0 {
                done = Some(0);
                break;
            }
        }
        if let Some(d) = done {
            break d;
        }
        if n == 0 {
            // Unmapped tail: byte-at-a-time (a fault reads as NUL).
            let mut d = 0;
            loop {
                let (p, q) = (byte_at(m, a + off), byte_at(m, b + off));
                if p != q {
                    d = i32::from(p) - i32::from(q);
                    break;
                }
                if p == 0 {
                    break;
                }
                off += 1;
            }
            break d;
        }
        off += n as u32;
    };
    c.r[0] = diff as u32;
}

/// `strcpy(dst, src)`: copy through the terminating NUL; returns `dst`.
fn strcpy(c: &mut Cpu, m: &mut GuestMemory) {
    let (dst, src) = (c.r[0], c.r[1]);
    let mut buf = [0u8; 256];
    let mut off = 0u32;
    loop {
        let n = chunk(m, src + off, &mut buf);
        if n == 0 {
            // Unmapped tail: one byte at a time.
            loop {
                let b = byte_at(m, src + off);
                let _ = m.write_bytes(dst + off, &[b]);
                off += 1;
                if b == 0 {
                    break;
                }
            }
            break;
        }
        let upto = buf[..n]
            .iter()
            .position(|&b| b == 0)
            .map_or(n, |i| i + 1);
        let _ = m.write_bytes(dst + off, &buf[..upto]);
        off += upto as u32;
        if upto <= n && buf[upto - 1] == 0 {
            break;
        }
    }
}

/// `strncpy(dst, src, n)`: copy at most `n` bytes, NUL-padding the rest; returns `dst`.
fn strncpy(c: &mut Cpu, m: &mut GuestMemory) {
    let (dst, src, n) = (c.r[0], c.r[1], c.r[2]);
    let mut buf = [0u8; 256];
    let mut off = 0u32;
    let mut padded_from: Option<u32> = None;
    while off < n {
        let want = ((n - off) as usize).min(buf.len());
        let got = chunk(m, src + off, &mut buf[..want]);
        if got == 0 {
            padded_from = Some(off);
            break;
        }
        let upto = buf[..got]
            .iter()
            .position(|&b| b == 0)
            .map_or(got, |i| i + 1)
            .min(want);
        let _ = m.write_bytes(dst + off, &buf[..upto]);
        off += upto as u32;
        if upto <= got && buf[upto - 1] == 0 {
            padded_from = Some(off);
            break;
        }
        if got < want {
            padded_from = Some(off);
            break;
        }
    }
    if let Some(from) = padded_from
        && from < n
        && let Some(s) = m.slice_mut(dst + from, n - from)
    {
        s.fill(0);
    }
}

/// The shifted guest addresses (SceLibc at `0xb210_0000`) this module replaces.
pub static LIBC: &[(u32, GuestFn)] = &[
    (0xb211_3f00, g_b2113f00),
    (0xb211_3f78, g_b2113f78),
    (0xb211_4010, g_b2114010),
    (0xb211_40dc, g_b21140dc),
    (0xb211_418c, g_b211418c),
    (0xb211_4244, g_b2114244),
    (0xb211_429e, g_b211429e),
    (0xb211_42b0, g_b21142b0),
    (0xb211_42f0, g_b21142f0),
];

/// Project DIVA F (`PCSB00419`) & F 2nd (`PCSB00554`) verified `SceLibc` addresses
/// (all 9 matched by exact `SceLibc` export NID against `PCSB01007`).
pub static LIBC_DIVAF: &[(u32, GuestFn)] = &[
    (0xb211_3d70, g_b2113d70),
    (0xb211_3de8, g_b2113de8),
    (0xb211_3e80, g_b2113e80),
    (0xb210_55ac, g_b21055ac),
    (0xb210_6938, g_b2106938),
    (0xb210_55c4, g_b21055c4),
    (0xb210_6768, g_b2106768),
    (0xb210_68c0, g_b21068c0),
    (0xb210_69fc, g_b21069fc),
];

/// Per-title `SceLibc` override table.
pub fn engine_for(title_id: &str) -> &'static [(u32, GuestFn)] {
    match title_id {
        "PCSB01007" => LIBC,
        "PCSB00419" | "PCSB00554" => LIBC_DIVAF,
        _ => &[],
    }
}

macro_rules! entry {
    ($name:ident, $inner:expr) => {
        #[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
        pub unsafe fn $name(c: &mut Cpu, m: &mut GuestMemory) {
            $inner(c, m)
        }
    };
}

entry!(g_b2113f00, memcpy);
entry!(g_b2113f78, memmove);
entry!(g_b2114010, memset);
entry!(g_b21140dc, memchr);
entry!(g_b211418c, strlen);
entry!(g_b2114244, memcmp);
entry!(g_b211429e, strcmp);
entry!(g_b21142b0, strcpy);
entry!(g_b21142f0, strncpy);

#[unsafe(no_mangle)]
pub unsafe fn g_b2113d70(c: &mut Cpu, m: &mut GuestMemory) {
    memcpy(c, m)
}
#[unsafe(no_mangle)]
pub unsafe fn g_b2113de8(c: &mut Cpu, m: &mut GuestMemory) {
    memmove(c, m)
}
#[unsafe(no_mangle)]
pub unsafe fn g_b2113e80(c: &mut Cpu, m: &mut GuestMemory) {
    memset(c, m)
}
#[unsafe(no_mangle)]
pub unsafe fn g_b21055ac(c: &mut Cpu, m: &mut GuestMemory) {
    memchr(c, m)
}
#[unsafe(no_mangle)]
pub unsafe fn g_b2106938(c: &mut Cpu, m: &mut GuestMemory) {
    strlen(c, m)
}
#[unsafe(no_mangle)]
pub unsafe fn g_b21055c4(c: &mut Cpu, m: &mut GuestMemory) {
    memcmp(c, m)
}
#[unsafe(no_mangle)]
pub unsafe fn g_b2106768(c: &mut Cpu, m: &mut GuestMemory) {
    strcmp(c, m)
}
#[unsafe(no_mangle)]
pub unsafe fn g_b21068c0(c: &mut Cpu, m: &mut GuestMemory) {
    strcpy(c, m)
}
#[unsafe(no_mangle)]
pub unsafe fn g_b21069fc(c: &mut Cpu, m: &mut GuestMemory) {
    strncpy(c, m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(f: GuestFn, m: &mut GuestMemory, r: [u32; 3]) -> u32 {
        let mut c = Cpu::default();
        c.r[..3].copy_from_slice(&r);
        // SAFETY: plain guest-memory operations on the fixture below.
        unsafe { f(&mut c, m) };
        c.r[0]
    }

    fn bytes(m: &GuestMemory, at: u32, n: u32) -> Vec<u8> {
        m.slice(at, n).unwrap().to_vec()
    }

    #[test]
    fn memory_functions_match_c_semantics() {
        let mut m = GuestMemory::new(1 << 16).unwrap();
        m.write_bytes(0x1000, b"hello\x00world").unwrap();
        m.write_bytes(0x2000, &[9u8; 32]).unwrap();
        // memcpy / memmove / memset return dst.
        assert_eq!(call(g_b2113f00, &mut m, [0x2000, 0x1000, 6]), 0x2000);
        assert_eq!(&bytes(&m, 0x2000, 6), b"hello\x00");
        assert_eq!(call(g_b2114010, &mut m, [0x2004, 0xEE, 3]), 0x2004);
        assert_eq!(&bytes(&m, 0x2000, 8), &[b'h', b'e', b'l', b'l', 0xEE, 0xEE, 0xEE, 9]);
        assert_eq!(call(g_b2113f78, &mut m, [0x2000, 0x2004, 4]), 0x2000);
        assert_eq!(&bytes(&m, 0x2000, 4), &[0xEE, 0xEE, 0xEE, 9]);
        // memchr finds and misses.
        assert_eq!(call(g_b21140dc, &mut m, [0x1000, b'e' as u32, 6]), 0x1001);
        assert_eq!(call(g_b21140dc, &mut m, [0x1000, b'z' as u32, 6]), 0);
        // memcmp / strcmp / strlen over the fixture string.
        m.write_bytes(0x3000, b"abc").unwrap();
        m.write_bytes(0x3100, b"abd").unwrap();
        assert_eq!(call(g_b2114244, &mut m, [0x3000, 0x3100, 3]) as i32, -1);
        assert_eq!(call(g_b2114244, &mut m, [0x3000, 0x3000, 3]), 0);
        assert_eq!(call(g_b211418c, &mut m, [0x1000, 0, 0]), 5);
        assert_eq!(call(g_b211429e, &mut m, [0x3000, 0x3100, 0]) as i32, -1);
        assert_eq!(call(g_b211429e, &mut m, [0x3000, 0x3000, 0]), 0);
        // strcpy copies through the NUL; strncpy pads with zeros.
        assert_eq!(call(g_b21142b0, &mut m, [0x4000, 0x1000, 0]), 0x4000);
        assert_eq!(&bytes(&m, 0x4000, 6), b"hello\x00");
        m.write_bytes(0x4000, &[7u8; 10]).unwrap();
        assert_eq!(call(g_b21142f0, &mut m, [0x4000, 0x1000, 8]), 0x4000);
        assert_eq!(&bytes(&m, 0x4000, 8), b"hello\x00\x00\x00");
    }
}
