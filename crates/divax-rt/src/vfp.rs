//! VFPv3 scalar semantics shared by the IR executor and generated guest code.
//!
//! Values travel as raw bits (`u32` for single, `u64` for double precision), because the guest's
//! bit patterns are what matter: NaN payloads, signed zeros and flushed denormals are all
//! observable. Host floating point does the IEEE arithmetic, and the ARM-specific behaviour is
//! applied around it from FPSCR, following the ARMv7-A pseudocode (A2.7):
//!
//! - **FZ** (bit 24): denormal inputs are treated as signed zero, and a result that would be
//!   denormal is flushed to signed zero. PS Vita threads start with FZ set.
//! - **DN** (bit 25): every NaN result is the default NaN. Also set on the Vita. With DN clear,
//!   `FPProcessNaNs` picks the first signalling NaN operand, else the first quiet one, and quiets it.
//! - An invalid operation (∞ − ∞, 0 × ∞, 0 / 0, √−x) yields the default NaN either way.
//!
//! Only round-to-nearest is modelled (RMode = 00, the Vita's setting; `VCVTR` uses it too).
//! Cumulative exception bits and trapping are not modelled. `VMLA`/`VMLS` and friends are the
//! VFPv3 *chained* forms: the product is rounded before the addition, unlike the fused `VFMA`.

use crate::ops::{Width, load, store};
use crate::{Cpu, GuestMemory};

/// FPSCR bits this module reads.
pub const FPSCR_FZ: u32 = 1 << 24;
pub const FPSCR_DN: u32 = 1 << 25;
/// Thread start value on the PS Vita (Vita3K's `SCE_KERNEL_THREAD_INITIAL_FPSCR`).
pub const FPSCR_VITA_INITIAL: u32 = FPSCR_DN | FPSCR_FZ;

/// One IEEE binary format, described by its bit layout.
pub trait Format: Copy {
    type Host: Copy + PartialOrd;
    const SIGN: u64;
    const EXP: u64;
    const FRAC: u64;
    const QUIET: u64;
    const DEFAULT_NAN: u64;
    fn to_host(bits: u64) -> Self::Host;
    fn from_host(value: Self::Host) -> u64;
}

#[derive(Clone, Copy)]
pub struct F32;
#[derive(Clone, Copy)]
pub struct F64;

impl Format for F32 {
    type Host = f32;
    const SIGN: u64 = 0x8000_0000;
    const EXP: u64 = 0x7F80_0000;
    const FRAC: u64 = 0x007F_FFFF;
    const QUIET: u64 = 0x0040_0000;
    const DEFAULT_NAN: u64 = 0x7FC0_0000;
    fn to_host(bits: u64) -> f32 {
        f32::from_bits(bits as u32)
    }
    fn from_host(value: f32) -> u64 {
        u64::from(value.to_bits())
    }
}

impl Format for F64 {
    type Host = f64;
    const SIGN: u64 = 0x8000_0000_0000_0000;
    const EXP: u64 = 0x7FF0_0000_0000_0000;
    const FRAC: u64 = 0x000F_FFFF_FFFF_FFFF;
    const QUIET: u64 = 0x0008_0000_0000_0000;
    const DEFAULT_NAN: u64 = 0x7FF8_0000_0000_0000;
    fn to_host(bits: u64) -> f64 {
        f64::from_bits(bits)
    }
    fn from_host(value: f64) -> u64 {
        value.to_bits()
    }
}

fn is_nan<F: Format>(bits: u64) -> bool {
    bits & F::EXP == F::EXP && bits & F::FRAC != 0
}

fn is_signalling<F: Format>(bits: u64) -> bool {
    is_nan::<F>(bits) && bits & F::QUIET == 0
}

fn is_denormal<F: Format>(bits: u64) -> bool {
    bits & F::EXP == 0 && bits & F::FRAC != 0
}

/// FPUnpack's flush: with FZ, a denormal input reads as zero of the same sign.
fn input<F: Format>(fpscr: u32, bits: u64) -> u64 {
    if fpscr & FPSCR_FZ != 0 && is_denormal::<F>(bits) {
        bits & F::SIGN
    } else {
        bits
    }
}

/// FPRound's flush and the default-NaN rule for a computed result.
fn output<F: Format>(fpscr: u32, bits: u64) -> u64 {
    if is_nan::<F>(bits) {
        // Only reached for results that did not come from a NaN operand: an invalid operation.
        return F::DEFAULT_NAN;
    }
    if fpscr & FPSCR_FZ != 0 && is_denormal::<F>(bits) {
        return bits & F::SIGN;
    }
    bits
}

/// `FPProcessNaNs` for one or two operands: `Some(result)` when an operand is a NaN.
fn process_nans<F: Format>(fpscr: u32, ops: &[u64]) -> Option<u64> {
    let pick = ops
        .iter()
        .find(|&&b| is_signalling::<F>(b))
        .or_else(|| ops.iter().find(|&&b| is_nan::<F>(b)))?;
    Some(if fpscr & FPSCR_DN != 0 {
        F::DEFAULT_NAN
    } else {
        pick | F::QUIET
    })
}

/// A binary arithmetic operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arith {
    Add,
    Sub,
    Mul,
    Div,
}

fn binary<F: Format>(fpscr: u32, op: Arith, a: u64, b: u64) -> u64
where
    F::Host: std::ops::Add<Output = F::Host>
        + std::ops::Sub<Output = F::Host>
        + std::ops::Mul<Output = F::Host>
        + std::ops::Div<Output = F::Host>,
{
    let (a, b) = (input::<F>(fpscr, a), input::<F>(fpscr, b));
    if let Some(nan) = process_nans::<F>(fpscr, &[a, b]) {
        return nan;
    }
    let (x, y) = (F::to_host(a), F::to_host(b));
    let r = match op {
        Arith::Add => x + y,
        Arith::Sub => x - y,
        Arith::Mul => x * y,
        Arith::Div => x / y,
    };
    output::<F>(fpscr, F::from_host(r))
}

/// `a op b` in single precision.
pub fn arith32(fpscr: u32, op: Arith, a: u32, b: u32) -> u32 {
    binary::<F32>(fpscr, op, u64::from(a), u64::from(b)) as u32
}

/// `a op b` in double precision.
pub fn arith64(fpscr: u32, op: Arith, a: u64, b: u64) -> u64 {
    binary::<F64>(fpscr, op, a, b)
}

/// The VFPv3 multiply-accumulate family. `d` is the destination's old value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mac {
    /// VMLA: d + n*m
    Mla,
    /// VMLS: d - n*m (as d + -(n*m))
    Mls,
    /// VNMLA: -d - n*m
    Nmla,
    /// VNMLS: -d + n*m
    Nmls,
    /// VNMUL: -(n*m)
    Nmul,
}

fn mac<F: Format>(fpscr: u32, op: Mac, d: u64, n: u64, m: u64) -> u64
where
    F::Host: std::ops::Add<Output = F::Host>
        + std::ops::Sub<Output = F::Host>
        + std::ops::Mul<Output = F::Host>
        + std::ops::Div<Output = F::Host>,
{
    // The product is a full FPMul, rounded and NaN-processed on its own.
    let product = binary::<F>(fpscr, Arith::Mul, n, m);
    // FPNeg flips the sign bit and nothing else, NaNs included.
    let neg = |bits: u64| bits ^ F::SIGN;
    match op {
        Mac::Mla => binary::<F>(fpscr, Arith::Add, d, product),
        Mac::Mls => binary::<F>(fpscr, Arith::Add, d, neg(product)),
        Mac::Nmla => binary::<F>(fpscr, Arith::Add, neg(d), neg(product)),
        Mac::Nmls => binary::<F>(fpscr, Arith::Add, neg(d), product),
        Mac::Nmul => neg(product),
    }
}

pub fn mac32(fpscr: u32, op: Mac, d: u32, n: u32, m: u32) -> u32 {
    mac::<F32>(fpscr, op, u64::from(d), u64::from(n), u64::from(m)) as u32
}

pub fn mac64(fpscr: u32, op: Mac, d: u64, n: u64, m: u64) -> u64 {
    mac::<F64>(fpscr, op, d, n, m)
}

/// One-operand operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unary {
    /// VMOV register: the bits, untouched.
    Mov,
    /// VABS / VNEG: the sign bit only, no NaN processing or flushing (A8.8.280, A8.8.355).
    Abs,
    Neg,
    Sqrt,
}

fn unary<F: Format>(fpscr: u32, op: Unary, m: u64, sqrt: fn(F::Host) -> F::Host) -> u64 {
    match op {
        Unary::Mov => m,
        Unary::Abs => m & !F::SIGN,
        Unary::Neg => m ^ F::SIGN,
        Unary::Sqrt => {
            let m = input::<F>(fpscr, m);
            if let Some(nan) = process_nans::<F>(fpscr, &[m]) {
                return nan;
            }
            output::<F>(fpscr, F::from_host(sqrt(F::to_host(m))))
        }
    }
}

pub fn unary32(fpscr: u32, op: Unary, m: u32) -> u32 {
    unary::<F32>(fpscr, op, u64::from(m), f32::sqrt) as u32
}

pub fn unary64(fpscr: u32, op: Unary, m: u64) -> u64 {
    unary::<F64>(fpscr, op, m, f64::sqrt)
}

/// `FPCompare`: the N/Z/C/V nibble VCMP writes to FPSCR[31:28].
fn compare<F: Format>(fpscr: u32, a: u64, b: u64) -> u32 {
    let (a, b) = (input::<F>(fpscr, a), input::<F>(fpscr, b));
    if is_nan::<F>(a) || is_nan::<F>(b) {
        return 0b0011;
    }
    let (x, y) = (F::to_host(a), F::to_host(b));
    if x == y {
        0b0110
    } else if x < y {
        0b1000
    } else {
        0b0010
    }
}

/// VCMP{E}: compare and set FPSCR's flags. The E form differs only in exception signalling.
pub fn cmp32(fpscr: &mut u32, a: u32, b: u32) {
    let nzcv = compare::<F32>(*fpscr, u64::from(a), u64::from(b));
    *fpscr = (*fpscr & 0x0FFF_FFFF) | (nzcv << 28);
}

pub fn cmp64(fpscr: &mut u32, a: u64, b: u64) {
    let nzcv = compare::<F64>(*fpscr, a, b);
    *fpscr = (*fpscr & 0x0FFF_FFFF) | (nzcv << 28);
}

/// VCVT.F64.F32.
pub fn f32_to_f64(fpscr: u32, a: u32) -> u64 {
    let a = input::<F32>(fpscr, u64::from(a)) as u32;
    if is_nan::<F32>(u64::from(a)) {
        if fpscr & FPSCR_DN != 0 {
            return F64::DEFAULT_NAN;
        }
        // Quiet, keep sign and payload (shifted to the top of the wider fraction).
        let sign = u64::from(a & 0x8000_0000) << 32;
        let frac = u64::from(a & 0x007F_FFFF) << 29;
        return sign | F64::EXP | F64::QUIET | frac;
    }
    // Widening is exact.
    f64::from(f32::from_bits(a)).to_bits()
}

/// VCVTB/T.F32.F16 (`FPHalfToSingle`, IEEE half: FPSCR.AHP is 0). Half inputs are never
/// flushed (FZ does not apply to half precision) and every half value is exact in single.
pub fn half_to_f32(fpscr: u32, h: u16) -> u32 {
    let sign = u32::from(h & 0x8000) << 16;
    let exp = u32::from((h >> 10) & 0x1F);
    let frac = u32::from(h & 0x3FF);
    match (exp, frac) {
        (0x1F, 0) => sign | 0x7F80_0000,
        (0x1F, _) => {
            if fpscr & FPSCR_DN != 0 {
                F32::DEFAULT_NAN as u32
            } else {
                sign | 0x7FC0_0000 | (frac << 13)
            }
        }
        (0, 0) => sign,
        (0, _) => {
            // Denormal half: frac × 2^-24, normal in single.
            let value = frac as f32 * f32::from_bits(0x3380_0000); // 2^-24
            sign | value.to_bits()
        }
        _ => sign | ((exp + 112) << 23) | (frac << 13),
    }
}

/// VCVTB/T.F16.F32 (`FPSingleToHalf`, IEEE half), rounding to nearest even. A denormal single
/// input is flushed under FZ; half results may be denormal (FZ does not apply to them).
pub fn f32_to_half(fpscr: u32, a: u32) -> u16 {
    let a = input::<F32>(fpscr, u64::from(a)) as u32;
    let sign = ((a >> 16) & 0x8000) as u16;
    if is_nan::<F32>(u64::from(a)) {
        if fpscr & FPSCR_DN != 0 {
            return 0x7E00;
        }
        return sign | 0x7E00 | ((a & 0x007F_FFFF) >> 13) as u16;
    }
    let magnitude = f64::from(f32::from_bits(a & 0x7FFF_FFFF));
    if magnitude.is_infinite() {
        return sign | 0x7C00;
    }
    if magnitude == 0.0 {
        return sign;
    }
    // Units of the result's last place: 2^-24 below the normal range, else 2^(e-10).
    let e = magnitude.log2().floor() as i32;
    let ulp_exp = if e < -14 { -24 } else { e - 10 };
    let scaled = magnitude * 2f64.powi(-ulp_exp);
    let mut units = scaled.floor();
    let rest = scaled - units;
    if rest > 0.5 || (rest == 0.5 && units % 2.0 == 1.0) {
        units += 1.0;
    }
    let units = units as u32;
    if ulp_exp == -24 {
        // Denormal (1024 units is exactly the smallest normal, which encodes the same way).
        return sign | units as u16;
    }
    let (mut exp, mut frac) = (ulp_exp + 10 + 15, units);
    if frac == 2048 {
        exp += 1;
        frac = 1024;
    }
    if exp >= 0x1F {
        return sign | 0x7C00;
    }
    sign | ((exp as u16) << 10) | (frac & 0x3FF) as u16
}

/// VCVT.F32.F64.
pub fn f64_to_f32(fpscr: u32, a: u64) -> u32 {
    let a = input::<F64>(fpscr, a);
    if is_nan::<F64>(a) {
        if fpscr & FPSCR_DN != 0 {
            return F32::DEFAULT_NAN as u32;
        }
        let sign = ((a >> 32) as u32) & 0x8000_0000;
        let frac = ((a & F64::FRAC) >> 29) as u32;
        return sign | 0x7F80_0000 | 0x0040_0000 | frac;
    }
    output::<F32>(fpscr, u64::from((f64::from_bits(a) as f32).to_bits())) as u32
}

/// Float to 32-bit integer (`FPToFixed` with no fraction bits). `round_zero` is the plain VCVT;
/// without it (VCVTR) the FPSCR mode, round-to-nearest-even, applies. NaN converts to 0 and
/// out-of-range values saturate.
fn to_int(value: f64, signed: bool, round_zero: bool) -> u32 {
    if value.is_nan() {
        return 0;
    }
    let rounded = if round_zero {
        value.trunc()
    } else {
        value.round_ties_even()
    };
    if signed {
        rounded.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32 as u32
    } else {
        rounded.clamp(0.0, f64::from(u32::MAX)) as u32
    }
}

pub fn f32_to_int(fpscr: u32, a: u32, signed: bool, round_zero: bool) -> u32 {
    let a = input::<F32>(fpscr, u64::from(a)) as u32;
    // Every f32 is exactly representable as f64, so the rounding happens once, in `to_int`.
    to_int(f64::from(f32::from_bits(a)), signed, round_zero)
}

pub fn f64_to_int(fpscr: u32, a: u64, signed: bool, round_zero: bool) -> u32 {
    to_int(f64::from_bits(input::<F64>(fpscr, a)), signed, round_zero)
}

/// Integer to float, rounded to nearest (no result of these can be denormal).
pub fn int_to_f32(a: u32, signed: bool) -> u32 {
    if signed {
        (a as i32 as f32).to_bits()
    } else {
        (a as f32).to_bits()
    }
}

pub fn int_to_f64(a: u32, signed: bool) -> u64 {
    if signed {
        f64::from(a as i32).to_bits()
    } else {
        f64::from(a).to_bits()
    }
}

/// `VFPExpandImm` for single precision: `a:NOT(b):bbbbb:cdefgh:Zeros(19)`.
pub fn expand_imm32(imm8: u8) -> u32 {
    let imm = u32::from(imm8);
    let a = (imm >> 7) & 1;
    let b = (imm >> 6) & 1;
    let cdefgh = imm & 0x3F;
    (a << 31) | ((b ^ 1) << 30) | (if b == 1 { 0x1F << 25 } else { 0 }) | (cdefgh << 19)
}

/// `VFPExpandImm` for double precision: `a:NOT(b):bbbbbbbb:cdefgh:Zeros(48)`.
pub fn expand_imm64(imm8: u8) -> u64 {
    let imm = u64::from(imm8);
    let a = (imm >> 7) & 1;
    let b = (imm >> 6) & 1;
    let cdefgh = imm & 0x3F;
    (a << 63) | ((b ^ 1) << 62) | (if b == 1 { 0xFF << 54 } else { 0 }) | (cdefgh << 48)
}

impl Cpu {
    /// Single-precision register s`n` (0–31).
    #[inline(always)]
    pub fn s(&self, n: u8) -> u32 {
        let d = self.d[usize::from(n >> 1)];
        if n & 1 == 0 {
            d as u32
        } else {
            (d >> 32) as u32
        }
    }

    #[inline(always)]
    pub fn set_s(&mut self, n: u8, value: u32) {
        let d = &mut self.d[usize::from(n >> 1)];
        *d = if n & 1 == 0 {
            (*d & 0xFFFF_FFFF_0000_0000) | u64::from(value)
        } else {
            (*d & 0x0000_0000_FFFF_FFFF) | (u64::from(value) << 32)
        };
    }

    /// VMRS APSR_nzcv, FPSCR: copy the floating-point flags into the CPSR.
    #[inline(always)]
    pub fn vmrs_flags(&mut self) {
        self.cpsr = (self.cpsr & 0x0FFF_FFFF) | (self.fpscr & 0xF000_0000);
    }
}

/// VFP arithmetic as the IR names it: plain two-operand forms and the chained
/// multiply-accumulate family (where the destination is also an input).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Mla,
    Mls,
    Nmla,
    Nmls,
    Nmul,
}

/// `d = op(d, n, m)` on the register file, in single or double precision.
#[inline]
pub fn op(cpu: &mut Cpu, op: Op, d: u8, n: u8, m: u8, double: bool) {
    let fpscr = cpu.fpscr;
    let (dv, nv, mv) = (
        read(cpu, d, double),
        read(cpu, n, double),
        read(cpu, m, double),
    );
    let two = |a: Arith| {
        if double {
            arith64(fpscr, a, nv, mv)
        } else {
            u64::from(arith32(fpscr, a, nv as u32, mv as u32))
        }
    };
    let three = |k: Mac| {
        if double {
            mac64(fpscr, k, dv, nv, mv)
        } else {
            u64::from(mac32(fpscr, k, dv as u32, nv as u32, mv as u32))
        }
    };
    let result = match op {
        Op::Add => two(Arith::Add),
        Op::Sub => two(Arith::Sub),
        Op::Mul => two(Arith::Mul),
        Op::Div => two(Arith::Div),
        Op::Mla => three(Mac::Mla),
        Op::Mls => three(Mac::Mls),
        Op::Nmla => three(Mac::Nmla),
        Op::Nmls => three(Mac::Nmls),
        Op::Nmul => three(Mac::Nmul),
    };
    write(cpu, d, double, result);
}

/// `d = op(m)`: VMOV / VABS / VNEG / VSQRT.
#[inline]
pub fn unary_op(cpu: &mut Cpu, op: Unary, d: u8, m: u8, double: bool) {
    let mv = read(cpu, m, double);
    let result = if double {
        unary64(cpu.fpscr, op, mv)
    } else {
        u64::from(unary32(cpu.fpscr, op, mv as u32))
    };
    write(cpu, d, double, result);
}

/// VCMP{E} `d`, `m` (or `d`, #0.0 when `m` is `None`).
#[inline]
pub fn compare_op(cpu: &mut Cpu, d: u8, m: Option<u8>, double: bool) {
    let dv = read(cpu, d, double);
    let mv = m.map_or(0, |m| read(cpu, m, double));
    if double {
        cmp64(&mut cpu.fpscr, dv, mv);
    } else {
        cmp32(&mut cpu.fpscr, dv as u32, mv as u32);
    }
}

/// VCVT forms. `ToInt` writes the integer to a single register; `round_zero` is plain VCVT,
/// otherwise (VCVTR) FPSCR rounding applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cvt {
    F32ToF64,
    F64ToF32,
    /// VCVTB/VCVTT.F32.F16: the half in the bottom (or top) of the source single.
    HalfToF32 {
        top: bool,
    },
    /// VCVTB/VCVTT.F16.F32: into the bottom (or top) half of the destination, the other kept.
    F32ToHalf {
        top: bool,
    },
    ToInt {
        signed: bool,
        round_zero: bool,
    },
    FromInt {
        signed: bool,
    },
}

/// `d = convert(m)`. `d_double`/`m_double` give each side's register bank.
#[inline]
pub fn convert_op(cpu: &mut Cpu, op: Cvt, d: u8, d_double: bool, m: u8, m_double: bool) {
    let fpscr = cpu.fpscr;
    let mv = read(cpu, m, m_double);
    let result = match op {
        Cvt::F32ToF64 => f32_to_f64(fpscr, mv as u32),
        Cvt::F64ToF32 => u64::from(f64_to_f32(fpscr, mv)),
        Cvt::HalfToF32 { top } => {
            let half = if top { (mv >> 16) as u16 } else { mv as u16 };
            u64::from(half_to_f32(fpscr, half))
        }
        Cvt::F32ToHalf { top } => {
            let half = u64::from(f32_to_half(fpscr, mv as u32));
            let old = read(cpu, d, false);
            if top {
                (old & 0xFFFF) | (half << 16)
            } else {
                (old & 0xFFFF_0000) | half
            }
        }
        Cvt::ToInt { signed, round_zero } => u64::from(if m_double {
            f64_to_int(fpscr, mv, signed, round_zero)
        } else {
            f32_to_int(fpscr, mv as u32, signed, round_zero)
        }),
        Cvt::FromInt { signed } => {
            if d_double {
                int_to_f64(mv as u32, signed)
            } else {
                u64::from(int_to_f32(mv as u32, signed))
            }
        }
    };
    write(cpu, d, d_double, result);
}

/// VMOV between core registers `rt`, `rt2` and a double (`rt` low word) or the single pair
/// s`m`, s`m+1`.
#[inline]
pub fn move_pair(cpu: &mut Cpu, to_core: bool, rt: u8, rt2: u8, m: u8, double: bool) {
    let (rt, rt2) = (usize::from(rt), usize::from(rt2));
    match (to_core, double) {
        (true, true) => {
            let value = cpu.d[usize::from(m)];
            cpu.r[rt] = value as u32;
            cpu.r[rt2] = (value >> 32) as u32;
        }
        (false, true) => {
            cpu.d[usize::from(m)] = (u64::from(cpu.r[rt2]) << 32) | u64::from(cpu.r[rt]);
        }
        (true, false) => {
            let (a, b) = (cpu.s(m), cpu.s(m + 1));
            cpu.r[rt] = a;
            cpu.r[rt2] = b;
        }
        (false, false) => {
            let (a, b) = (cpu.r[rt], cpu.r[rt2]);
            cpu.set_s(m, a);
            cpu.set_s(m + 1, b);
        }
    }
}

/// Read extension register `n` (s`n` or d`n`) as raw bits.
#[inline(always)]
pub fn read(cpu: &Cpu, n: u8, double: bool) -> u64 {
    if double {
        cpu.d[usize::from(n)]
    } else {
        u64::from(cpu.s(n))
    }
}

/// Write extension register `n` from raw bits (singles take the low word).
#[inline(always)]
pub fn write(cpu: &mut Cpu, n: u8, double: bool, value: u64) {
    if double {
        cpu.d[usize::from(n)] = value;
    } else {
        cpu.set_s(n, value as u32);
    }
}

/// VLDR: one register from `addr`. A double is two words, the low word first.
pub fn vldr(cpu: &mut Cpu, mem: &GuestMemory, addr: u32, n: u8, double: bool) -> Result<(), u32> {
    let low = load(mem, addr, Width::U32)?;
    let value = if double {
        let high = load(mem, addr.wrapping_add(4), Width::U32)?;
        (u64::from(high) << 32) | u64::from(low)
    } else {
        u64::from(low)
    };
    write(cpu, n, double, value);
    Ok(())
}

/// VSTR: one register to `addr`.
pub fn vstr(cpu: &Cpu, mem: &mut GuestMemory, addr: u32, n: u8, double: bool) -> Result<(), u32> {
    let value = read(cpu, n, double);
    store(mem, addr, Width::U32, value as u32)?;
    if double {
        store(mem, addr.wrapping_add(4), Width::U32, (value >> 32) as u32)?;
    }
    Ok(())
}

/// VLDM/VSTM (and VPUSH = VSTMDB SP!, VPOP = VLDMIA SP!): `count` consecutive registers from
/// `first`, ascending addresses, IA or DB, with optional writeback of the base.
#[allow(clippy::too_many_arguments)]
pub fn transfer_multiple(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    base: usize,
    first: u8,
    count: u8,
    double: bool,
    load_regs: bool,
    writeback: bool,
    db: bool,
) -> Result<(), u32> {
    let step = if double { 8 } else { 4 };
    let bytes = u32::from(count) * step;
    let start = if db {
        cpu.r[base].wrapping_sub(bytes)
    } else {
        cpu.r[base]
    };
    let after = if db { start } else { start.wrapping_add(bytes) };
    for i in 0..count {
        let addr = start.wrapping_add(u32::from(i) * step);
        let n = first.wrapping_add(i);
        if load_regs {
            vldr(cpu, mem, addr, n, double)?;
        } else {
            vstr(cpu, mem, addr, n, double)?;
        }
    }
    if writeback {
        cpu.r[base] = after;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: u32 = 0x3F80_0000;
    const TWO: u32 = 0x4000_0000;
    const INF: u32 = 0x7F80_0000;
    const DENORM: u32 = 0x0000_0001;

    #[test]
    fn arithmetic_and_flush_to_zero() {
        assert_eq!(arith32(0, Arith::Add, ONE, ONE), TWO);
        // FZ: a denormal input is zero, and a denormal result is flushed.
        assert_eq!(arith32(FPSCR_FZ, Arith::Add, DENORM, DENORM), 0);
        assert_eq!(arith32(0, Arith::Add, DENORM, DENORM), 2);
        let tiny = f32::MIN_POSITIVE.to_bits();
        assert_eq!(arith32(FPSCR_FZ, Arith::Div, tiny, TWO), 0);
        assert_eq!(
            arith32(FPSCR_FZ, Arith::Div, tiny | 0x8000_0000, TWO),
            0x8000_0000
        );
    }

    #[test]
    fn nan_rules() {
        let qnan = 0x7FC0_1234;
        let snan = 0x7F80_0042;
        // Invalid operation: default NaN.
        assert_eq!(arith32(0, Arith::Sub, INF, INF), 0x7FC0_0000);
        // DN clear: signalling beats quiet, and is quietened.
        assert_eq!(arith32(0, Arith::Add, qnan, snan), snan | 0x0040_0000);
        assert_eq!(arith32(0, Arith::Add, qnan, ONE), qnan);
        // DN set: always the default NaN.
        assert_eq!(arith32(FPSCR_DN, Arith::Add, qnan, ONE), 0x7FC0_0000);
        // VNEG of a NaN only flips the sign.
        assert_eq!(unary32(FPSCR_DN, Unary::Neg, qnan), qnan | 0x8000_0000);
    }

    #[test]
    fn multiply_accumulate_rounds_the_product() {
        // d + n*m with the product rounded first: 1 + (1+2^-23)^2 differs from the fused result.
        let n = 0x3F80_0001; // 1 + 2^-23
        let d = 0xBF80_0002; // -(1 + 2^-22)
        let chained = mac32(0, Mac::Mla, d, n, n);
        let product = (f32::from_bits(n) * f32::from_bits(n)).to_bits();
        assert_eq!(chained, arith32(0, Arith::Add, d, product));
        assert_ne!(
            chained,
            f32::from_bits(n)
                .mul_add(f32::from_bits(n), f32::from_bits(d))
                .to_bits()
        );
        assert_eq!(mac32(0, Mac::Nmul, 0, TWO, TWO), 0xC080_0000); // -4
        assert_eq!(mac32(0, Mac::Nmls, ONE, TWO, TWO), 0x4040_0000); // -1 + 4 = 3
        assert_eq!(mac32(0, Mac::Nmla, ONE, TWO, TWO), 0xC0A0_0000); // -1 - 4 = -5
        assert_eq!(mac32(0, Mac::Mls, ONE, TWO, TWO), 0xC040_0000); // 1 - 4 = -3
    }

    #[test]
    fn compare_flags() {
        let mut fpscr = 0;
        cmp32(&mut fpscr, ONE, ONE);
        assert_eq!(fpscr >> 28, 0b0110);
        cmp32(&mut fpscr, ONE, TWO);
        assert_eq!(fpscr >> 28, 0b1000);
        cmp32(&mut fpscr, TWO, ONE);
        assert_eq!(fpscr >> 28, 0b0010);
        cmp32(&mut fpscr, 0x7FC0_0000, ONE);
        assert_eq!(fpscr >> 28, 0b0011);
        // +0 == -0, and with FZ a denormal equals zero.
        cmp32(&mut fpscr, 0, 0x8000_0000);
        assert_eq!(fpscr >> 28, 0b0110);
        let mut fz = FPSCR_FZ;
        cmp32(&mut fz, DENORM, 0);
        assert_eq!(fz >> 28, 0b0110);
    }

    #[test]
    fn conversions() {
        assert_eq!(f32_to_int(0, 0xC0300000, true, true), (-2i32) as u32); // -2.75 -> -2
        assert_eq!(f32_to_int(0, 0x40300000, true, false), 3); // 2.75 -> 3
        assert_eq!(f32_to_int(0, 0x40200000, true, false), 2); // 2.5 -> 2 (ties to even)
        assert_eq!(f32_to_int(0, 0x7FC0_0000, true, true), 0);
        assert_eq!(f32_to_int(0, 0x4F80_0000, true, true), i32::MAX as u32); // 2^32
        assert_eq!(f32_to_int(0, 0xBF80_0000, false, true), 0); // -1 -> u32 0
        assert_eq!(int_to_f32((-3i32) as u32, true), (-3.0f32).to_bits());
        assert_eq!(int_to_f32(u32::MAX, false), 4_294_967_296.0f32.to_bits());
        assert_eq!(f32_to_f64(0, ONE), 1.0f64.to_bits());
        assert_eq!(f64_to_f32(0, 0.1f64.to_bits()), 0.1f32.to_bits());
        assert_eq!(f64_to_f32(FPSCR_FZ, 1e-40f64.to_bits()), 0);
        assert_eq!(f32_to_f64(0, 0x7F80_0001), 0x7FF8_0000_2000_0000);
    }

    #[test]
    fn immediates() {
        assert_eq!(expand_imm32(0x70), 0x3F80_0000); // 1.0
        assert_eq!(expand_imm32(0x00), 0x4000_0000); // 2.0
        assert_eq!(expand_imm32(0xF0), 0xBF80_0000); // -1.0
        assert_eq!(expand_imm32(0x60), 0x3F00_0000); // 0.5
        assert_eq!(expand_imm64(0x70), 1.0f64.to_bits());
    }

    #[test]
    fn single_registers_alias_doubles() {
        let mut cpu = Cpu::new();
        cpu.set_s(2, 0x1111_1111);
        cpu.set_s(3, 0x2222_2222);
        assert_eq!(cpu.d[1], 0x2222_2222_1111_1111);
        assert_eq!(cpu.s(3), 0x2222_2222);
    }
}

#[cfg(test)]
mod half_tests {
    use super::*;

    #[test]
    fn half_round_trip_and_edges() {
        let ieee = 0; // no FZ, no DN
        for h in [
            0x0000u16, 0x8000, 0x3C00, 0xC000, 0x7BFF, 0x0001, 0x03FF, 0x0400, 0x7C00, 0xFC00,
        ] {
            assert_eq!(f32_to_half(ieee, half_to_f32(ieee, h)), h, "{h:#06x}");
        }
        assert_eq!(half_to_f32(ieee, 0x3C00), 1.0f32.to_bits());
        assert_eq!(half_to_f32(ieee, 0x0001), 2f32.powi(-24).to_bits());
        // Ties go to even, overflow to infinity, tiny values to zero.
        assert_eq!(
            f32_to_half(ieee, (1.0f32 + 2f32.powi(-11)).to_bits()),
            0x3C00
        );
        assert_eq!(
            f32_to_half(ieee, (1.0f32 + 3.0 * 2f32.powi(-11)).to_bits()),
            0x3C02
        );
        assert_eq!(f32_to_half(ieee, 65520.0f32.to_bits()), 0x7C00);
        assert_eq!(f32_to_half(ieee, 65519.0f32.to_bits()), 0x7BFF);
        assert_eq!(f32_to_half(ieee, 2f32.powi(-26).to_bits()), 0x0000);
        // NaNs: quieted with the payload, or the default NaN under DN.
        assert_eq!(f32_to_half(ieee, 0x7F80_2000), 0x7E01);
        assert_eq!(f32_to_half(FPSCR_DN, 0xFF80_0001), 0x7E00);
        assert_eq!(half_to_f32(FPSCR_DN, 0x7D00), 0x7FC0_0000);
    }
}
