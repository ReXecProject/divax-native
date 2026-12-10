//! Small operations statically recompiled code is written in.
//!
//! Generated code runs on the 4 GiB guest space, where every guest address is in bounds, so memory
//! goes through the base pointer without checks. Floating point uses host arithmetic: the guest's
//! FPSCR (flush-to-zero, default NaN, round to nearest — what Vita threads start with and the game
//! never changes) has the same meaning as the host's FPCR bits, which [`FloatMode`] sets for as
//! long as guest code runs on a thread.

use crate::exec::{self, Stop};
use crate::{Cpu, GuestMemory, neon};

/// An unaligned little-endian value in guest memory.
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Cell<T>(T);

macro_rules! access {
    ($ld:ident, $ld_local:ident, $st:ident, $t:ty) => {
        /// Load. Volatile, because another guest thread may be writing: a guest loop that waits
        /// for a value must keep reading it.
        ///
        /// # Safety
        /// `b` is the base of a full guest space.
        #[inline(always)]
        pub unsafe fn $ld(b: *mut u8, a: u32) -> $t {
            unsafe {
                b.add(a as usize)
                    .cast::<Cell<$t>>()
                    .cast_const()
                    .read_volatile()
                    .0
            }
        }
        /// Load from thread-private stack (`SP`) or read-only literal pool (`PC`): non-volatile so
        /// LLVM can merge loads (`ldp`) and hoist/register-promote across instructions.
        ///
        /// # Safety
        /// `b` is the base of a full guest space and `a` points to non-shared/constant memory.
        #[inline(always)]
        pub unsafe fn $ld_local(b: *mut u8, a: u32) -> $t {
            unsafe { b.add(a as usize).cast::<$t>().read_unaligned() }
        }
        /// Store.
        ///
        /// # Safety
        /// `b` is the base of a full guest space.
        #[inline(always)]
        pub unsafe fn $st(b: *mut u8, a: u32, v: $t) {
            unsafe { b.add(a as usize).cast::<$t>().write_unaligned(v) }
        }
    };
}
access!(ld8, ld8_local, st8, u8);
access!(ld16, ld16_local, st16, u16);
access!(ld32, ld32_local, st32, u32);
access!(ld64, ld64_local, st64, u64);

/// Single-precision register s`n` as raw bits.
#[inline(always)]
pub fn s(c: &Cpu, n: usize) -> u32 {
    debug_assert!(n < 64);
    // Safety: the register file is 64 words; little-endian, so s(2n) is the low word of d(n).
    unsafe { c.d.as_ptr().cast::<u32>().add(n).read() }
}

#[inline(always)]
pub fn set_s(c: &mut Cpu, n: usize, v: u32) {
    debug_assert!(n < 64);
    // Safety: as in `s`.
    unsafe { c.d.as_mut_ptr().cast::<u32>().add(n).write(v) }
}

#[inline(always)]
pub fn f(c: &Cpu, n: usize) -> f32 {
    f32::from_bits(s(c, n))
}

#[inline(always)]
pub fn set_f(c: &mut Cpu, n: usize, v: f32) {
    set_s(c, n, v.to_bits());
}

#[inline(always)]
pub fn g(c: &Cpu, n: usize) -> f64 {
    f64::from_bits(c.d[n])
}

#[inline(always)]
pub fn set_g(c: &mut Cpu, n: usize, v: f64) {
    c.d[n] = v.to_bits();
}

/// Register shifts, by the low byte of `n`, without flags.
#[inline(always)]
pub fn lsl(v: u32, n: u32) -> u32 {
    if n & 0xE0 == 0 { v << (n & 31) } else { 0 }
}

#[inline(always)]
pub fn lsr(v: u32, n: u32) -> u32 {
    if n & 0xE0 == 0 { v >> (n & 31) } else { 0 }
}

#[inline(always)]
pub fn asr(v: u32, n: u32) -> u32 {
    let n = if n & 0xE0 == 0 { n & 31 } else { 31 };
    ((v as i32) >> n) as u32
}

#[inline(always)]
pub fn ror(v: u32, n: u32) -> u32 {
    v.rotate_right(n & 31)
}

/// FPSCR's flag nibble for a comparison.
#[inline(always)]
pub fn fpscr_flags(less: bool, equal: bool, unordered: bool) -> u32 {
    (u32::from(less) << 31)
        | (u32::from(equal) << 30)
        | (u32::from(!less) << 29)
        | (u32::from(unordered) << 28)
}

/// The APSR's four flags as bits 31..28.
#[inline(always)]
pub fn nzcv(n: bool, z: bool, c: bool, v: bool) -> u32 {
    (u32::from(n) << 31) | (u32::from(z) << 30) | (u32::from(c) << 29) | (u32::from(v) << 28)
}

/// A Thumb MOVW/MOVT whose immediate the loader patches (an imported variable's address): read
/// back from the instruction in memory.
///
/// # Safety
/// `b` is the base of a full guest space.
#[inline(never)]
pub unsafe fn patched_immediate(b: *mut u8, at: u32) -> u16 {
    let (low, high) = unsafe { (ld16(b, at), ld16(b, at.wrapping_add(2))) };
    ((low & 0xF) << 12) | ((low & 0x400) << 1) | ((high & 0x7000) >> 4) | (high & 0xFF)
}

#[inline(never)]
pub fn ldrex(c: &mut Cpu, m: &GuestMemory, at: u32, addr: u32, size: u32) -> u64 {
    match crate::ops::load_exclusive(c, m, addr, size) {
        Ok(v) => v,
        Err(addr) => exec::stop(Stop::Fault { at, addr }),
    }
}

#[inline(never)]
pub fn strex(c: &mut Cpu, m: &GuestMemory, at: u32, addr: u32, size: u32, value: u64) -> u32 {
    match crate::ops::store_exclusive(c, m, addr, size, value) {
        Ok(v) => v,
        Err(addr) => exec::stop(Stop::Fault { at, addr }),
    }
}

/// An instruction with no translation was reached.
#[inline(never)]
#[cold]
pub fn trap(c: &mut Cpu, at: u32, word: u32) -> ! {
    c.r[15] = at;
    exec::stop(Stop::Untranslated { at, word })
}

/// An Advanced SIMD instruction without a short form: the general implementation.
#[inline(never)]
pub fn simd(c: &mut Cpu, m: &mut GuestMemory, at: u32, op: &neon::Neon) {
    if let Err(addr) = neon::exec(c, m, op) {
        exec::stop(Stop::Fault { at, addr })
    }
}

/// While it lives, the host thread's floating point behaves as a Vita thread's: flush-to-zero and
/// default NaN. On x86-64, MXCSR's flush-to-zero and denormals-are-zero give the flushing (x86 has
/// no default-NaN mode; NaN payloads may differ).
pub struct FloatMode(u64);

impl FloatMode {
    /// FPCR's FZ and DN.
    #[cfg(target_arch = "aarch64")]
    const GUEST: u64 = (1 << 24) | (1 << 25);
    /// MXCSR's FTZ and DAZ.
    #[cfg(target_arch = "x86_64")]
    const GUEST: u64 = (1 << 15) | (1 << 6);
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    const GUEST: u64 = 0;

    pub fn guest() -> Self {
        let old = read_fpcr();
        write_fpcr(old | Self::GUEST);
        Self(old)
    }
}

impl Drop for FloatMode {
    fn drop(&mut self) {
        write_fpcr(self.0);
    }
}

#[cfg(target_arch = "aarch64")]
fn read_fpcr() -> u64 {
    let v: u64;
    // Safety: reading FPCR has no side effects.
    unsafe { std::arch::asm!("mrs {}, fpcr", out(reg) v, options(nomem, nostack)) };
    v
}

#[cfg(target_arch = "aarch64")]
fn write_fpcr(v: u64) {
    // Safety: only FZ and DN change, and only while guest code runs.
    unsafe { std::arch::asm!("msr fpcr, {}", in(reg) v, options(nomem, nostack)) };
}

#[cfg(target_arch = "x86_64")]
fn read_fpcr() -> u64 {
    let mut v: u32 = 0;
    // Safety: stores MXCSR into `v`.
    unsafe {
        std::arch::asm!("stmxcsr [{}]", in(reg) &mut v, options(nostack, preserves_flags))
    };
    u64::from(v)
}

#[cfg(target_arch = "x86_64")]
fn write_fpcr(v: u64) {
    let v = v as u32;
    // Safety: only FTZ and DAZ change, and only while guest code runs.
    unsafe { std::arch::asm!("ldmxcsr [{}]", in(reg) &v, options(nostack, readonly)) };
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
fn read_fpcr() -> u64 {
    0
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
fn write_fpcr(_: u64) {}

/// Advanced SIMD on hosts without it: the same names on lane arrays (see `tools/gen_vport.py`).
#[cfg(not(target_arch = "aarch64"))]
#[path = "vport.rs"]
pub mod v;

/// Advanced SIMD on host registers. `q` is a pair of d registers, `d` one; everything travels as
/// bytes and is reinterpreted by the operation.
#[cfg(target_arch = "aarch64")]
pub mod v {
    use crate::Cpu;
    pub use core::arch::aarch64::*;

    #[inline(always)]
    pub fn d(c: &Cpu, n: usize) -> uint8x8_t {
        // Safety: n < 32; every bit pattern is a valid vector.
        unsafe { vld1_u8(c.d.as_ptr().add(n).cast()) }
    }
    #[inline(always)]
    pub fn q(c: &Cpu, n: usize) -> uint8x16_t {
        debug_assert!(n < 31);
        // Safety: n + 1 < 32.
        unsafe { vld1q_u8(c.d.as_ptr().add(n).cast()) }
    }
    #[inline(always)]
    pub fn set_d(c: &mut Cpu, n: usize, v: uint8x8_t) {
        // Safety: as in `d`.
        unsafe { vst1_u8(c.d.as_mut_ptr().add(n).cast(), v) }
    }
    #[inline(always)]
    pub fn set_q(c: &mut Cpu, n: usize, v: uint8x16_t) {
        debug_assert!(n < 31);
        // Safety: as in `q`.
        unsafe { vst1q_u8(c.d.as_mut_ptr().add(n).cast(), v) }
    }

    /// VRECPS: `2 − a·b` with both steps rounded (the host's own FRECPS is fused), and 2 for ∞·0.
    ///
    /// # Safety
    /// Advanced SIMD is always present on AArch64.
    #[inline(always)]
    pub unsafe fn recps(a: float32x4_t, b: float32x4_t) -> float32x4_t {
        unsafe { recip_step(a, b, 2.0, 2.0, 1.0) }
    }

    /// VRSQRTS: `(3 − a·b) / 2`, 1.5 for ∞·0.
    ///
    /// # Safety
    /// Advanced SIMD is always present on AArch64.
    #[inline(always)]
    pub unsafe fn rsqrts(a: float32x4_t, b: float32x4_t) -> float32x4_t {
        unsafe { recip_step(a, b, 3.0, 1.5, 0.5) }
    }

    #[inline(always)]
    unsafe fn recip_step(
        a: float32x4_t,
        b: float32x4_t,
        from: f32,
        special: f32,
        scale: f32,
    ) -> float32x4_t {
        unsafe {
            let p = vmulq_f32(a, b);
            let r = vmulq_f32(vsubq_f32(vdupq_n_f32(from), p), vdupq_n_f32(scale));
            let numbers = vandq_u32(vceqq_f32(a, a), vceqq_f32(b, b));
            let invalid = vbicq_u32(numbers, vceqq_f32(p, p));
            vbslq_f32(invalid, vdupq_n_f32(special), r)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::FloatMode;
    use std::hint::black_box;

    #[test]
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn guest_float_mode_flushes_denormals() {
        let tiny = black_box(f32::MIN_POSITIVE);
        assert!(black_box(tiny * 0.5) != 0.0, "the host keeps denormals by default");
        {
            let _mode = FloatMode::guest();
            assert_eq!(black_box(tiny * 0.5), 0.0);
            assert_eq!(black_box(f32::from_bits(1)) * 1.0, 0.0);
        }
        assert!(black_box(tiny * 0.5) != 0.0, "the old mode comes back");
    }
}
