//! Advanced SIMD (NEON) semantics shared by the IR executor and generated guest code.
//!
//! One description, [`Neon`], names an instruction with all its operands; [`exec`] runs it on the
//! register file. The executor calls `exec` with the decoded value and generated code calls it with
//! the same value written out as a Rust literal (see [`syntax`]), so both run the same code and the
//! compiler can specialise the call on the constant.
//!
//! Conventions follow the ARMv7-A pseudocode (A8.8, "Advanced SIMD"):
//!
//! - Registers: `d`, `n`, `m` are d-register numbers. A quadword operand (`q` set) is the pair
//!   d`x`, d`x+1`. Lanes are little-endian within a register, elements little-endian in memory.
//! - Floating point uses the **standard FPSCR value**, whatever FPSCR holds: flush-to-zero,
//!   default NaN, round to nearest. Only single precision exists in Advanced SIMD.
//! - Saturation sets FPSCR.QC (bit 27).
//! - Every input is read before any output register is written, so overlapping operands (a long
//!   operation writing q8 from d16 and d17, say) behave as on the hardware.

use crate::ops::{Width, load, store};
use crate::vfp::{self, Arith, FPSCR_DN, FPSCR_FZ};
use crate::{Cpu, GuestMemory};

/// The FPSCR value Advanced SIMD floating point always uses.
pub const STANDARD_FPSCR: u32 = FPSCR_DN | FPSCR_FZ;
/// FPSCR.QC, the cumulative saturation flag.
pub const FPSCR_QC: u32 = 1 << 27;

/// Element size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    S8,
    S16,
    S32,
    S64,
}

impl Size {
    pub fn bits(self) -> u32 {
        match self {
            Size::S8 => 8,
            Size::S16 => 16,
            Size::S32 => 32,
            Size::S64 => 64,
        }
    }
    pub fn bytes(self) -> u32 {
        self.bits() / 8
    }
    /// Lanes in one doubleword.
    pub fn lanes(self) -> u32 {
        64 / self.bits()
    }
    fn mask(self) -> u64 {
        if self == Size::S64 {
            u64::MAX
        } else {
            (1u64 << self.bits()) - 1
        }
    }
    fn double(self) -> Size {
        match self {
            Size::S8 => Size::S16,
            Size::S16 => Size::S32,
            _ => Size::S64,
        }
    }
    pub fn from_bits(bits: u32) -> Size {
        match bits & 3 {
            0 => Size::S8,
            1 => Size::S16,
            2 => Size::S32,
            _ => Size::S64,
        }
    }
}

/// Lane `i` of `v`, zero-extended.
#[inline(always)]
fn lane(v: u64, size: Size, i: u32) -> u64 {
    (v >> (i * size.bits())) & size.mask()
}

#[inline(always)]
fn with_lane(v: u64, size: Size, i: u32, x: u64) -> u64 {
    let shift = i * size.bits();
    (v & !(size.mask() << shift)) | ((x & size.mask()) << shift)
}

/// Sign-extend an element.
#[inline(always)]
fn sext(x: u64, size: Size) -> i64 {
    let unused = 64 - size.bits();
    ((x << unused) as i64) >> unused
}

/// An element interpreted as a wide integer, signed or not.
#[inline(always)]
fn int(x: u64, size: Size, unsigned: bool) -> i128 {
    if unsigned {
        i128::from(x & size.mask())
    } else {
        i128::from(sext(x, size))
    }
}

/// Saturate `x` to an element of `size`; the flag says whether it saturated.
fn saturate(x: i128, size: Size, unsigned: bool) -> (u64, bool) {
    let bits = size.bits();
    let (lo, hi) = if unsigned {
        (0i128, (1i128 << bits) - 1)
    } else {
        (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
    };
    let clamped = x.clamp(lo, hi);
    (clamped as u64 & size.mask(), clamped != x)
}

fn all_ones(cond: bool, size: Size) -> u64 {
    if cond { size.mask() } else { 0 }
}

// ---- single-precision helpers under the standard FPSCR value ---------------------------------

fn fbits(x: u64) -> u32 {
    x as u32
}

fn flush(x: u32) -> u32 {
    if x & 0x7F80_0000 == 0 {
        x & 0x8000_0000
    } else {
        x
    }
}

fn is_nan(x: u32) -> bool {
    x & 0x7F80_0000 == 0x7F80_0000 && x & 0x007F_FFFF != 0
}

fn fval(x: u32) -> f32 {
    f32::from_bits(flush(x))
}

fn farith(op: Arith, a: u64, b: u64) -> u64 {
    u64::from(vfp::arith32(STANDARD_FPSCR, op, fbits(a), fbits(b)))
}

/// FPMax / FPMin: NaN gives the default NaN; between zeros, max prefers +0 and min prefers −0.
fn fmaxmin(a: u64, b: u64, max: bool) -> u64 {
    let (a, b) = (flush(fbits(a)), flush(fbits(b)));
    if is_nan(a) || is_nan(b) {
        return 0x7FC0_0000;
    }
    let (x, y) = (f32::from_bits(a), f32::from_bits(b));
    let r = if x == 0.0 && y == 0.0 {
        if max { a & b } else { a | b }
    } else if (x > y) == max {
        a
    } else {
        b
    };
    u64::from(r)
}

/// FPRecipStep: 2 − a·b, with ∞·0 giving 2.
fn recip_step(a: u64, b: u64) -> u64 {
    step(a, b, 0x4000_0000, false)
}

/// FPRSqrtStep: (3 − a·b) / 2, with ∞·0 giving 1.5.
fn rsqrt_step(a: u64, b: u64) -> u64 {
    step(a, b, 0x4040_0000, true)
}

fn step(a: u64, b: u64, constant: u32, halve: bool) -> u64 {
    let (a, b) = (flush(fbits(a)), flush(fbits(b)));
    let inf_zero = |x: u32, y: u32| x & 0x7FFF_FFFF == 0x7F80_0000 && y & 0x7FFF_FFFF == 0;
    if !is_nan(a) && !is_nan(b) && (inf_zero(a, b) || inf_zero(b, a)) {
        return u64::from(if halve { 0x3FC0_0000u32 } else { 0x4000_0000 });
    }
    let product = vfp::arith32(STANDARD_FPSCR, Arith::Mul, a, b);
    let diff = vfp::arith32(STANDARD_FPSCR, Arith::Sub, constant, product);
    u64::from(if halve {
        vfp::arith32(STANDARD_FPSCR, Arith::Div, diff, 0x4000_0000)
    } else {
        diff
    })
}

/// VMAX.F32 on one lane (bits in, bits out), for recompiled code on hosts without NEON.
#[inline]
pub fn fmax_lane(a: u32, b: u32) -> u32 {
    fmaxmin(u64::from(a), u64::from(b), true) as u32
}

/// VMIN.F32 on one lane.
#[inline]
pub fn fmin_lane(a: u32, b: u32) -> u32 {
    fmaxmin(u64::from(a), u64::from(b), false) as u32
}

/// VRECPS.F32 on one lane.
#[inline]
pub fn recip_step_lane(a: u32, b: u32) -> u32 {
    recip_step(u64::from(a), u64::from(b)) as u32
}

/// VRSQRTS.F32 on one lane.
#[inline]
pub fn rsqrt_step_lane(a: u32, b: u32) -> u32 {
    rsqrt_step(u64::from(a), u64::from(b)) as u32
}

/// FPRecipEstimate for single precision (ARMv7 A2.8.6), bit-exact.
pub fn recip_estimate(x: u32) -> u32 {
    let x = flush(x);
    let sign = x & 0x8000_0000;
    if is_nan(x) {
        return 0x7FC0_0000;
    }
    let exp = (x >> 23) & 0xFF;
    if exp == 0xFF {
        return sign; // ±∞ → ±0
    }
    if exp == 0 {
        return sign | 0x7F80_0000; // ±0 → ±∞
    }
    if exp >= 253 {
        return sign; // result would be denormal: flushed
    }
    // Scale to [0.5, 1): q = floor(a * 512) with a = 0.1fff..., i.e. 256 + top 8 fraction bits.
    let q = 256 + ((x >> 15) & 0xFF);
    // r = 1 / ((q + 0.5) / 512); s = round(256 * r) = round(2^18 / (2q + 1)), done in integers
    let s = ((1u32 << 19) / (2 * q + 1)).div_ceil(2);
    let result_exp = 253 - exp;
    sign | (result_exp << 23) | ((s - 256) << 15)
}

/// Unsigned reciprocal estimate (VRECPE.U32).
pub fn recip_estimate_u32(x: u32) -> u32 {
    if x & 0x8000_0000 == 0 {
        return 0xFFFF_FFFF;
    }
    let q = x >> 23; // 256..511
    let s = ((1u32 << 19) / (2 * q + 1)).div_ceil(2);
    s << 23
}

// ---- instruction descriptions -------------------------------------------------------------

/// Three registers of the same length (A7.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bin3 {
    Vhadd,
    Vqadd,
    Vrhadd,
    Vhsub,
    Vqsub,
    Vcgt,
    Vcge,
    Vshl,
    Vrshl,
    Vmax,
    Vmin,
    Vabd,
    Vaba,
    Vadd,
    Vsub,
    Vtst,
    Vceq,
    Vmla,
    Vmls,
    Vmul,
    Vmulp,
    Vpmax,
    Vpmin,
    Vqdmulh,
    Vqrdmulh,
    Vpadd,
    Vand,
    Vbic,
    Vorr,
    Vorn,
    Veor,
    Vbsl,
    Vbit,
    Vbif,
    Vaddf,
    Vsubf,
    Vpaddf,
    Vabdf,
    Vmlaf,
    Vmlsf,
    Vmulf,
    Vceqf,
    Vcgef,
    Vcgtf,
    Vacgef,
    Vacgtf,
    Vmaxf,
    Vminf,
    Vpmaxf,
    Vpminf,
    Vrecpsf,
    Vrsqrtsf,
}

/// One register and a modified immediate (A7.4.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImmOp {
    ImmMov,
    ImmMvn,
    ImmOrr,
    ImmBic,
}

/// Two registers and a shift amount (A7.4.4). Right shifts carry the architectural amount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShOp {
    Vshr,
    Vsra,
    Vrshr,
    Vrsra,
    Vsri,
    VshlImm,
    Vsli,
    /// Narrowing: Q `m` to D `d`, elements of `size` are the *narrow* ones.
    Vshrn,
    Vrshrn,
    /// Lengthening: D `m` to Q `d`, `size` is the narrow element; shift 0 is VMOVL.
    Vshll,
}

/// Three registers of different lengths (A7.4.2). `size` is the narrow element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Long3 {
    Vaddl,
    Vaddw,
    Vsubl,
    Vsubw,
    Vaddhn,
    Vraddhn,
    Vsubhn,
    Vrsubhn,
    Vabal,
    Vabdl,
    Vmlal,
    Vmlsl,
    Vmull,
    Vmullp,
}

/// Two registers and a scalar (A7.4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScOp {
    ScMla,
    ScMls,
    ScMul,
    ScMlaf,
    ScMlsf,
    ScMulf,
    ScMlal,
    ScMlsl,
    ScMull,
}

/// Two registers, miscellaneous (A7.4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Misc2 {
    Vrev64,
    Vrev32,
    Vrev16,
    Vpaddl,
    Vpadal,
    Vcls,
    Vclz,
    Vcnt,
    Vmvn,
    Vqabs,
    Vqneg,
    VcgtZ,
    VcgeZ,
    VceqZ,
    VcleZ,
    VcltZ,
    Vabs,
    Vneg,
    VcgtZf,
    VcgeZf,
    VceqZf,
    VcleZf,
    VcltZf,
    Vabsf,
    Vnegf,
    Vswp,
    Vtrn,
    Vuzp,
    Vzip,
    /// Narrowing: Q `m` to D `d`; `size` is the narrow element.
    Vmovn,
    Vqmovun,
    Vqmovn,
    /// VSHLL by the element size (lengthening).
    VshllMax,
    Vrecpef,
    Vrecpeu,
    /// VCVT.F32.S32 / .F32.U32 / .S32.F32 / .U32.F32 (to integer rounds toward zero).
    VcvtFs,
    VcvtFu,
    VcvtSf,
    VcvtUf,
}

/// A whole Advanced SIMD instruction. Register numbers are d-registers; `q` makes the operands
/// quadwords (pairs), `unsigned` selects the U variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Neon {
    Three {
        op: Bin3,
        size: Size,
        unsigned: bool,
        q: bool,
        d: u8,
        n: u8,
        m: u8,
    },
    Imm {
        op: ImmOp,
        q: bool,
        d: u8,
        value: u64,
    },
    Shift {
        op: ShOp,
        size: Size,
        unsigned: bool,
        q: bool,
        d: u8,
        m: u8,
        shift: u8,
    },
    Long {
        op: Long3,
        size: Size,
        unsigned: bool,
        d: u8,
        n: u8,
        m: u8,
    },
    Scalar {
        op: ScOp,
        size: Size,
        unsigned: bool,
        q: bool,
        d: u8,
        n: u8,
        m: u8,
        index: u8,
    },
    Misc {
        op: Misc2,
        size: Size,
        unsigned: bool,
        q: bool,
        d: u8,
        m: u8,
    },
    Ext {
        q: bool,
        d: u8,
        n: u8,
        m: u8,
        imm: u8,
    },
    Tbl {
        extension: bool,
        d: u8,
        n: u8,
        len: u8,
        m: u8,
    },
    DupScalar {
        size: Size,
        q: bool,
        d: u8,
        m: u8,
        index: u8,
    },
    DupCore {
        size: Size,
        q: bool,
        d: u8,
        rt: u8,
    },
    /// VMOV between a core register and lane `index` of d`d`.
    LaneMove {
        to_core: bool,
        unsigned: bool,
        size: Size,
        d: u8,
        index: u8,
        rt: u8,
    },
    /// VLDn / VSTn of multiple structures: `regs` registers per structure member, member
    /// registers `inc` apart (A7.7, "multiple elements").
    ElemMultiple {
        load: bool,
        structure: u8,
        regs: u8,
        inc: u8,
        size: Size,
        d: u8,
        rn: u8,
        rm: u8,
    },
    /// VLDn / VSTn of one structure to or from lane `index`.
    ElemLane {
        load: bool,
        structure: u8,
        inc: u8,
        size: Size,
        index: u8,
        d: u8,
        rn: u8,
        rm: u8,
    },
    /// VLDn of one structure to all lanes; for VLD1, `regs` registers get the same value.
    ElemAllLanes {
        structure: u8,
        regs: u8,
        inc: u8,
        size: Size,
        d: u8,
        rn: u8,
        rm: u8,
    },
}

/// Every name [`Neon`]'s `Debug` output uses, so generated code can write a value back as Rust:
/// `{ use divax_rt::neon::syntax::*; neon::exec(cpu, mem, &Three { op: Vadd, ... }) }`.
pub mod syntax {
    pub use super::Bin3::*;
    pub use super::ImmOp::*;
    pub use super::Long3::*;
    pub use super::Misc2::*;
    pub use super::Neon::*;
    pub use super::ScOp::*;
    pub use super::ShOp::*;
    pub use super::Size::*;
}

// ---- execution -----------------------------------------------------------------------------

fn regs(q: bool) -> u8 {
    if q { 2 } else { 1 }
}

fn read(cpu: &Cpu, first: u8, count: u8) -> [u64; 4] {
    let mut out = [0u64; 4];
    for i in 0..count {
        out[usize::from(i)] = cpu.d[usize::from(first.wrapping_add(i) & 31)];
    }
    out
}

fn write(cpu: &mut Cpu, first: u8, values: &[u64]) {
    for (i, v) in values.iter().enumerate() {
        cpu.d[(usize::from(first) + i) & 31] = *v;
    }
}

fn set_qc(cpu: &mut Cpu, saturated: bool) {
    if saturated {
        cpu.fpscr |= FPSCR_QC;
    }
}

/// Run one Advanced SIMD instruction. `Err` carries a faulting guest address.
#[inline]
pub fn exec(cpu: &mut Cpu, mem: &mut GuestMemory, op: &Neon) -> Result<(), u32> {
    match *op {
        Neon::Three {
            op,
            size,
            unsigned,
            q,
            d,
            n,
            m,
        } => {
            three(cpu, op, size, unsigned, q, d, n, m);
            Ok(())
        }
        Neon::Imm { op, q, d, value } => {
            let r = regs(q);
            let old = read(cpu, d, r);
            let mut out = [0u64; 2];
            for i in 0..usize::from(r) {
                out[i] = match op {
                    ImmOp::ImmMov => value,
                    ImmOp::ImmMvn => !value,
                    ImmOp::ImmOrr => old[i] | value,
                    ImmOp::ImmBic => old[i] & !value,
                };
            }
            write(cpu, d, &out[..usize::from(r)]);
            Ok(())
        }
        Neon::Shift {
            op,
            size,
            unsigned,
            q,
            d,
            m,
            shift,
        } => {
            shift_op(cpu, op, size, unsigned, q, d, m, u32::from(shift));
            Ok(())
        }
        Neon::Long {
            op,
            size,
            unsigned,
            d,
            n,
            m,
        } => {
            long_op(cpu, op, size, unsigned, d, n, m);
            Ok(())
        }
        Neon::Scalar {
            op,
            size,
            unsigned,
            q,
            d,
            n,
            m,
            index,
        } => {
            scalar_op(cpu, op, size, unsigned, q, d, n, m, index);
            Ok(())
        }
        Neon::Misc {
            op,
            size,
            unsigned,
            q,
            d,
            m,
        } => {
            misc(cpu, op, size, unsigned, q, d, m);
            Ok(())
        }
        Neon::Ext { q, d, n, m, imm } => {
            let r = regs(q);
            let (nv, mv) = (read(cpu, n, r), read(cpu, m, r));
            let bytes = usize::from(r) * 8;
            let mut source = [0u8; 32];
            for i in 0..usize::from(r) {
                source[i * 8..i * 8 + 8].copy_from_slice(&nv[i].to_le_bytes());
                source[bytes + i * 8..bytes + i * 8 + 8].copy_from_slice(&mv[i].to_le_bytes());
            }
            let mut out = [0u64; 2];
            for (i, slot) in out.iter_mut().take(usize::from(r)).enumerate() {
                let start = usize::from(imm) + i * 8;
                let mut b = [0u8; 8];
                b.copy_from_slice(&source[start..start + 8]);
                *slot = u64::from_le_bytes(b);
            }
            write(cpu, d, &out[..usize::from(r)]);
            Ok(())
        }
        Neon::Tbl {
            extension,
            d,
            n,
            len,
            m,
        } => {
            let table = read(cpu, n, len);
            let index = cpu.d[usize::from(m)];
            let mut out = cpu.d[usize::from(d)];
            for i in 0..8 {
                let j = lane(index, Size::S8, i) as usize;
                if j < usize::from(len) * 8 {
                    out = with_lane(out, Size::S8, i, table[j / 8] >> ((j % 8) * 8));
                } else if !extension {
                    out = with_lane(out, Size::S8, i, 0);
                }
            }
            cpu.d[usize::from(d)] = out;
            Ok(())
        }
        Neon::DupScalar {
            size,
            q,
            d,
            m,
            index,
        } => {
            let x = lane(cpu.d[usize::from(m)], size, u32::from(index));
            let value = replicate(x, size);
            write(cpu, d, &[value, value][..usize::from(regs(q))]);
            Ok(())
        }
        Neon::DupCore { size, q, d, rt } => {
            let value = replicate(u64::from(cpu.r[usize::from(rt)]), size);
            write(cpu, d, &[value, value][..usize::from(regs(q))]);
            Ok(())
        }
        Neon::LaneMove {
            to_core,
            unsigned,
            size,
            d,
            index,
            rt,
        } => {
            let reg = &mut cpu.d[usize::from(d)];
            if to_core {
                let x = lane(*reg, size, u32::from(index));
                cpu.r[usize::from(rt)] = if unsigned {
                    x as u32
                } else {
                    sext(x, size) as u32
                };
            } else {
                *reg = with_lane(
                    *reg,
                    size,
                    u32::from(index),
                    u64::from(cpu.r[usize::from(rt)]),
                );
            }
            Ok(())
        }
        Neon::ElemMultiple {
            load: is_load,
            structure,
            regs,
            inc,
            size,
            d,
            rn,
            rm,
        } => {
            let base = cpu.r[usize::from(rn)];
            let es = size.bytes();
            let total = u32::from(regs) * u32::from(structure) * 8;
            // Bulk transfer: one checked slice for the whole structure
            // instead of a checked guest access per element; the per-element
            // loop below remains as the out-of-bounds fallback (same faults).
            let bulk = if is_load {
                mem.slice(base, total).map(|slice| {
                    let mut off = 0usize;
                    if structure == 1 {
                        for r in 0..regs {
                            let reg = (d.wrapping_add(r) & 31) as usize;
                            let mut buf = [0u8; 8];
                            buf.copy_from_slice(&slice[off..off + 8]);
                            cpu.d[reg] = u64::from_le_bytes(buf);
                            off += 8;
                        }
                    } else {
                        for r in 0..regs {
                            for e in 0..size.lanes() {
                                for s in 0..structure {
                                    let reg = (d.wrapping_add(r).wrapping_add(s * inc) & 31) as usize;
                                    let x = lane_bytes(&slice[off..off + es as usize], size);
                                    cpu.d[reg] = with_lane(cpu.d[reg], size, e, x);
                                    off += es as usize;
                                }
                            }
                        }
                    }
                })
            } else if (total as usize) <= 128 {
                let mut buf = [0u8; 128];
                let mut off = 0usize;
                if structure == 1 {
                    for r in 0..regs {
                        let reg = (d.wrapping_add(r) & 31) as usize;
                        buf[off..off + 8].copy_from_slice(&cpu.d[reg].to_le_bytes());
                        off += 8;
                    }
                } else {
                    for r in 0..regs {
                        for e in 0..size.lanes() {
                            for s in 0..structure {
                                let reg = (d.wrapping_add(r).wrapping_add(s * inc) & 31) as usize;
                                put_lane_bytes(
                                    &mut buf[off..off + es as usize],
                                    lane(cpu.d[reg], size, e),
                                    size,
                                );
                                off += es as usize;
                            }
                        }
                    }
                }
                mem.slice_mut(base, total).map(|slice| {
                    slice.copy_from_slice(&buf[..off]);
                })
            } else {
                None
            };
            if bulk.is_none() {
                let mut addr = base;
                if structure == 1 {
                    for r in 0..regs {
                        let reg = d.wrapping_add(r);
                        for e in 0..size.lanes() {
                            element(cpu, mem, is_load, addr, reg, size, e)?;
                            addr = addr.wrapping_add(es);
                        }
                    }
                } else {
                    // `regs` rounds; each round transfers one element of every member per lane.
                    for r in 0..regs {
                        for e in 0..size.lanes() {
                            for s in 0..structure {
                                let reg = d.wrapping_add(r).wrapping_add(s * inc);
                                element(cpu, mem, is_load, addr, reg, size, e)?;
                                addr = addr.wrapping_add(es);
                            }
                        }
                    }
                }
            }
            writeback(cpu, rn, rm, base, total);
            Ok(())
        }
        Neon::ElemLane {
            load: is_load,
            structure,
            inc,
            size,
            index,
            d,
            rn,
            rm,
        } => {
            let base = cpu.r[usize::from(rn)];
            let es = size.bytes();
            let total = u32::from(structure) * es;
            let bulk = if is_load {
                mem.slice(base, total).map(|slice| {
                    for s in 0..structure {
                        let reg = (d.wrapping_add(s * inc) & 31) as usize;
                        let x = lane_bytes(
                            &slice[(usize::from(s) * es as usize)..(usize::from(s) * es as usize + es as usize)],
                            size,
                        );
                        cpu.d[reg] = with_lane(cpu.d[reg], size, u32::from(index), x);
                    }
                })
            } else {
                mem.slice_mut(base, total).map(|slice| {
                    for s in 0..structure {
                        let reg = (d.wrapping_add(s * inc) & 31) as usize;
                        put_lane_bytes(
                            &mut slice[(usize::from(s) * es as usize)..(usize::from(s) * es as usize + es as usize)],
                            lane(cpu.d[reg], size, u32::from(index)),
                            size,
                        );
                    }
                })
            };
            if bulk.is_none() {
                for s in 0..structure {
                    let addr = base.wrapping_add(u32::from(s) * es);
                    let reg = d.wrapping_add(s * inc);
                    element(cpu, mem, is_load, addr, reg, size, u32::from(index))?;
                }
            }
            writeback(cpu, rn, rm, base, total);
            Ok(())
        }
        Neon::ElemAllLanes {
            structure,
            regs,
            inc,
            size,
            d,
            rn,
            rm,
        } => {
            let base = cpu.r[usize::from(rn)];
            let es = size.bytes();
            let total = u32::from(structure) * es;
            let bulk = mem.slice(base, total).map(|slice| {
                for s in 0..structure {
                    let x = lane_bytes(&slice[(usize::from(s) * es as usize)..(usize::from(s) * es as usize + es as usize)], size);
                    let value = replicate(x, size);
                    let copies = if structure == 1 { regs } else { 1 };
                    for c in 0..copies {
                        cpu.d[usize::from(d.wrapping_add(s * inc).wrapping_add(c) & 31)] = value;
                    }
                }
            });
            if bulk.is_none() {
                for s in 0..structure {
                    let x = read_element(mem, base.wrapping_add(u32::from(s) * es), size)?;
                    let value = replicate(x, size);
                    let copies = if structure == 1 { regs } else { 1 };
                    for c in 0..copies {
                        cpu.d[usize::from(d.wrapping_add(s * inc).wrapping_add(c) & 31)] = value;
                    }
                }
            }
            writeback(cpu, rn, rm, base, total);
            Ok(())
        }
    }
}

fn replicate(x: u64, size: Size) -> u64 {
    // `x` is one masked lane; broadcast by multiplication.
    match size {
        Size::S8 => x.wrapping_mul(0x0101_0101_0101_0101),
        Size::S16 => x.wrapping_mul(0x0001_0001_0001_0001),
        Size::S32 => x | (x << 32),
        Size::S64 => x,
    }
}

/// One lane's bytes as an integer (little-endian guest layout).
fn lane_bytes(bytes: &[u8], size: Size) -> u64 {
    match size {
        Size::S8 => u64::from(bytes[0]),
        Size::S16 => u64::from(u16::from_le_bytes([bytes[0], bytes[1]])),
        Size::S32 => u64::from(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
        Size::S64 => u64::from_le_bytes(bytes.try_into().expect("8 bytes")),
    }
}

/// Store one lane's low bytes.
fn put_lane_bytes(out: &mut [u8], x: u64, size: Size) {
    match size {
        Size::S8 => out[0] = x as u8,
        Size::S16 => out[..2].copy_from_slice(&(x as u16).to_le_bytes()),
        Size::S32 => out[..4].copy_from_slice(&(x as u32).to_le_bytes()),
        Size::S64 => out[..8].copy_from_slice(&x.to_le_bytes()),
    }
}

fn read_element(mem: &GuestMemory, addr: u32, size: Size) -> Result<u64, u32> {
    Ok(match size {
        Size::S8 => u64::from(load(mem, addr, Width::U8)?),
        Size::S16 => u64::from(load(mem, addr, Width::U16)?),
        Size::S32 => u64::from(load(mem, addr, Width::U32)?),
        Size::S64 => {
            let low = load(mem, addr, Width::U32)?;
            let high = load(mem, addr.wrapping_add(4), Width::U32)?;
            (u64::from(high) << 32) | u64::from(low)
        }
    })
}

fn element(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    is_load: bool,
    addr: u32,
    reg: u8,
    size: Size,
    index: u32,
) -> Result<(), u32> {
    let slot = usize::from(reg & 31);
    if is_load {
        let x = read_element(mem, addr, size)?;
        cpu.d[slot] = with_lane(cpu.d[slot], size, index, x);
    } else {
        let x = lane(cpu.d[slot], size, index);
        match size {
            Size::S8 => store(mem, addr, Width::U8, x as u32)?,
            Size::S16 => store(mem, addr, Width::U16, x as u32)?,
            Size::S32 => store(mem, addr, Width::U32, x as u32)?,
            Size::S64 => {
                store(mem, addr, Width::U32, x as u32)?;
                store(mem, addr.wrapping_add(4), Width::U32, (x >> 32) as u32)?;
            }
        }
    }
    Ok(())
}

/// Rm = 15: no writeback; Rm = 13: Rn += transfer size; otherwise Rn += Rm.
fn writeback(cpu: &mut Cpu, rn: u8, rm: u8, base: u32, bytes: u32) {
    match rm {
        15 => {}
        13 => cpu.r[usize::from(rn)] = base.wrapping_add(bytes),
        _ => cpu.r[usize::from(rn)] = base.wrapping_add(cpu.r[usize::from(rm)]),
    }
}

/// Shift `x` (an element, interpreted per `unsigned`) by a signed amount: left when positive,
/// right (arithmetic for signed) when negative, with optional rounding. Not saturating.
fn shift_signed(x: u64, size: Size, unsigned: bool, amount: i32, round: bool) -> u64 {
    let v = int(x, size, unsigned);
    let r = if amount >= 0 {
        if amount >= 128 { 0 } else { v << amount }
    } else {
        let s = (-amount).min(127) as u32;
        let rounding = if round { 1i128 << (s - 1) } else { 0 };
        (v + rounding) >> s
    };
    r as u64 & size.mask()
}

#[allow(clippy::too_many_arguments)]
// ---- x86-64 fast paths -----------------------------------------------------------------------
//
// Lowering patterns follow Dynarmic's public x86-64 vector emitter (BSD-3-Clause):
// three-register NEON ops become packed SSE ops lane-for-lane, with explicit
// flush/NaN canonicalization where the scalar semantics demand it (the
// STANDARD_FPSCR has FZ+DN set, so denormals flush and NaN results are the
// default QNaN). FMA is never fused: NEON VMLA rounds the product first,
// exactly like Dynarmic's non-unsafe mode. Anything not handled here returns
// false and the scalar lane loop below runs unchanged.

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Feat {
    Scalar,
    Sse2,
    SsSe3,
    Sse41,
}

#[cfg(target_arch = "x86_64")]
fn feat() -> Feat {
    static F: std::sync::OnceLock<Feat> = std::sync::OnceLock::new();
    *F.get_or_init(|| {
        use std::arch::is_x86_feature_detected as has;
        if has!("sse4.1") {
            Feat::Sse41
        } else if has!("ssse3") {
            Feat::SsSe3
        } else if has!("sse2") {
            Feat::Sse2
        } else {
            Feat::Scalar
        }
    })
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn load128(cpu: &Cpu, first: u8, q: bool) -> std::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    let p = unsafe { cpu.d.as_ptr().add((first & 31) as usize) }.cast::<__m128i>();
    unsafe {
        if q {
            _mm_loadu_si128(p)
        } else {
            _mm_loadl_epi64(p)
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn store128(cpu: &mut Cpu, first: u8, q: bool, v: std::arch::x86_64::__m128i) {
    use std::arch::x86_64::*;
    let p = unsafe { cpu.d.as_mut_ptr().add((first & 31) as usize) }.cast::<__m128i>();
    unsafe {
        if q {
            _mm_storeu_si128(p, v);
        } else {
            _mm_storel_epi64(p, v);
        }
    }
}

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

/// Flush denormal magnitudes to signed zero (FZ), lanes otherwise untouched.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn flush_ps(x: __m128) -> __m128 {
    unsafe {
        let sign = _mm_set1_ps(-0.0);
        let tiny = _mm_cmplt_ps(_mm_andnot_ps(sign, x), _mm_set1_ps(f32::from_bits(0x0080_0000)));
        let xi = _mm_castps_si128(x);
        let ti = _mm_castps_si128(tiny);
        _mm_castsi128_ps(_mm_or_si128(
            _mm_andnot_si128(ti, xi),
            _mm_and_si128(ti, _mm_and_si128(xi, _mm_castps_si128(sign))),
        ))
    }
}

/// Replace lanes selected by `nan` (an integer mask) with the default QNaN (DN).
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn canon_ps(x: __m128, nan: __m128i) -> __m128 {
    unsafe {
        let dnan = _mm_set1_epi32(0x7FC0_0000u32 as i32);
        _mm_castsi128_ps(_mm_or_si128(
            _mm_andnot_si128(nan, _mm_castps_si128(x)),
            _mm_and_si128(nan, dnan),
        ))
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn nan_mask_ps(x: __m128) -> __m128i {
    unsafe { _mm_castps_si128(_mm_cmpunord_ps(x, x)) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn float3(cpu: &mut Cpu, op: Bin3, q: bool, d: u8, n: u8, m: u8) {
    unsafe {
        let a0 = _mm_castsi128_ps(load128(cpu, n, q));
        let a = flush_ps(a0);
        let mut nan = nan_mask_ps(a0);
        let r = match op {
            Bin3::Vaddf => {
                let b0 = _mm_castsi128_ps(load128(cpu, m, q));
                nan = _mm_or_si128(nan, nan_mask_ps(b0));
                let r = _mm_add_ps(a, flush_ps(b0));
                canon_ps(flush_ps(r), _mm_or_si128(nan, nan_mask_ps(r)))
            }
            Bin3::Vsubf => {
                let b0 = _mm_castsi128_ps(load128(cpu, m, q));
                nan = _mm_or_si128(nan, nan_mask_ps(b0));
                let r = _mm_sub_ps(a, flush_ps(b0));
                canon_ps(flush_ps(r), _mm_or_si128(nan, nan_mask_ps(r)))
            }
            Bin3::Vmulf => {
                let b0 = _mm_castsi128_ps(load128(cpu, m, q));
                nan = _mm_or_si128(nan, nan_mask_ps(b0));
                let r = _mm_mul_ps(a, flush_ps(b0));
                canon_ps(flush_ps(r), _mm_or_si128(nan, nan_mask_ps(r)))
            }
            Bin3::Vmlaf | Bin3::Vmlsf => {
                let b0 = _mm_castsi128_ps(load128(cpu, m, q));
                nan = _mm_or_si128(nan, nan_mask_ps(b0));
                let p = _mm_mul_ps(a, flush_ps(b0));
                nan = _mm_or_si128(nan, nan_mask_ps(p));
                let p = canon_ps(flush_ps(p), nan);
                let d0 = _mm_castsi128_ps(load128(cpu, d, q));
                nan = _mm_or_si128(nan, nan_mask_ps(d0));
                let old = flush_ps(d0);
                let r = if op == Bin3::Vmlaf {
                    _mm_add_ps(old, p)
                } else {
                    _mm_sub_ps(old, p)
                };
                canon_ps(flush_ps(r), _mm_or_si128(nan, nan_mask_ps(r)))
            }
            Bin3::Vabdf => {
                let b0 = _mm_castsi128_ps(load128(cpu, m, q));
                nan = _mm_or_si128(nan, nan_mask_ps(b0));
                let r = _mm_sub_ps(a, flush_ps(b0));
                let r = canon_ps(flush_ps(r), _mm_or_si128(nan, nan_mask_ps(r)));
                _mm_andnot_ps(_mm_set1_ps(-0.0), r)
            }
            Bin3::Vmaxf | Bin3::Vminf => {
                let b0 = _mm_castsi128_ps(load128(cpu, m, q));
                nan = _mm_or_si128(nan, nan_mask_ps(b0));
                let b = flush_ps(b0);
                let r = if op == Bin3::Vmaxf {
                    _mm_max_ps(a, b)
                } else {
                    _mm_min_ps(a, b)
                };
                // Both-zero lanes take the sign AND (max) / OR (min) of the inputs.
                let zero = _mm_setzero_ps();
                let both_zero = _mm_and_ps(_mm_cmpeq_ps(a, zero), _mm_cmpeq_ps(b, zero));
                let sign_fix = if op == Bin3::Vmaxf {
                    _mm_and_ps(a, b)
                } else {
                    _mm_or_ps(a, b)
                };
                let r = _mm_castsi128_ps(_mm_or_si128(
                    _mm_andnot_si128(_mm_castps_si128(both_zero), _mm_castps_si128(r)),
                    _mm_and_si128(_mm_castps_si128(both_zero), _mm_castps_si128(sign_fix)),
                ));
                canon_ps(r, nan)
            }
            Bin3::Vceqf | Bin3::Vcgef | Bin3::Vcgtf => {
                let b = flush_ps(_mm_castsi128_ps(load128(cpu, m, q)));
                match op {
                    Bin3::Vceqf => _mm_cmpeq_ps(a, b),
                    Bin3::Vcgtf => _mm_cmpgt_ps(a, b),
                    _ => _mm_cmple_ps(b, a),
                }
            }
            Bin3::Vacgef | Bin3::Vacgtf => {
                let sign = _mm_set1_ps(-0.0);
                let b = flush_ps(_mm_castsi128_ps(load128(cpu, m, q)));
                let (a, b) = (_mm_andnot_ps(sign, a), _mm_andnot_ps(sign, b));
                if op == Bin3::Vacgtf {
                    _mm_cmpgt_ps(a, b)
                } else {
                    _mm_cmple_ps(b, a)
                }
            }
            Bin3::Vrecpsf | Bin3::Vrsqrtsf => {
                let b0 = _mm_castsi128_ps(load128(cpu, m, q));
                nan = _mm_or_si128(nan, nan_mask_ps(b0));
                let b = flush_ps(b0);
                // inf * 0 lanes take the constant (2 or 3/2), as in `step`.
                let absmask = _mm_set1_ps(f32::from_bits(0x7FFF_FFFF));
                let inf = _mm_set1_ps(f32::INFINITY);
                let a_inf = _mm_cmpeq_ps(_mm_andnot_ps(_mm_set1_ps(-0.0), a), inf);
                let b_inf = _mm_cmpeq_ps(_mm_andnot_ps(_mm_set1_ps(-0.0), b), inf);
                let a_zero = _mm_cmpeq_ps(a, _mm_setzero_ps());
                let b_zero = _mm_cmpeq_ps(b, _mm_setzero_ps());
                let _ = absmask;
                let inf_zero = _mm_or_ps(_mm_and_ps(a_inf, b_zero), _mm_and_ps(b_inf, a_zero));
                let p = _mm_mul_ps(a, b);
                nan = _mm_or_si128(nan, nan_mask_ps(p));
                let p = canon_ps(flush_ps(p), nan);
                let (constant, halve) = if op == Bin3::Vrecpsf {
                    (2.0f32, false)
                } else {
                    (3.0f32, true)
                };
                let diff = _mm_sub_ps(_mm_set1_ps(constant), p);
                let r = if halve {
                    _mm_mul_ps(diff, _mm_set1_ps(0.5))
                } else {
                    diff
                };
                let r = canon_ps(flush_ps(r), _mm_or_si128(nan, nan_mask_ps(r)));
                let c = _mm_set1_ps(if halve { 1.5 } else { 2.0 });
                _mm_castsi128_ps(_mm_or_si128(_mm_andnot_si128(_mm_castps_si128(inf_zero), _mm_castps_si128(r)), _mm_and_si128(_mm_castps_si128(inf_zero), _mm_castps_si128(c))))
            }
            _ => unreachable!("float3 op"),
        };
        store128(cpu, d, q, _mm_castps_si128(r));
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn mullo32(a: __m128i, b: __m128i) -> __m128i {
    unsafe { _mm_mullo_epi32(a, b) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn pmaxsb8(a: __m128i, b: __m128i) -> __m128i {
    unsafe { _mm_max_epi8(a, b) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn pminsb8(a: __m128i, b: __m128i) -> __m128i {
    unsafe { _mm_min_epi8(a, b) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn max32(a: __m128i, b: __m128i, unsigned: bool) -> __m128i {
    unsafe {
        if unsigned {
            _mm_max_epu32(a, b)
        } else {
            _mm_max_epi32(a, b)
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn min32(a: __m128i, b: __m128i, unsigned: bool) -> __m128i {
    unsafe {
        if unsigned {
            _mm_min_epu32(a, b)
        } else {
            _mm_min_epi32(a, b)
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn mulhrs16(a: __m128i, b: __m128i) -> __m128i {
    unsafe { _mm_mulhrs_epi16(a, b) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn maxu16(a: __m128i, b: __m128i) -> __m128i {
    unsafe { _mm_max_epu16(a, b) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn minu16(a: __m128i, b: __m128i) -> __m128i {
    unsafe { _mm_min_epu16(a, b) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn maxu32(a: __m128i, b: __m128i) -> __m128i {
    unsafe { _mm_max_epu32(a, b) }
}

/// |a − b| per lane (NEON VABD): the subtraction in the greater operand's
/// direction, so overflow wraps modulo the lane size exactly as specified.
/// (The max-of-two-wrapped-subtractions shortcut is wrong: the wrapped
/// subtraction is the large wrong value, not the difference.)
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn vabd128(a: __m128i, b: __m128i, size: Size, unsigned: bool, f: Feat) -> Option<__m128i> {
    unsafe {
        let mask = cmp_epi(a, b, size, unsigned, f)?;
        let (lo, hi) = match size {
            Size::S8 => (_mm_sub_epi8(a, b), _mm_sub_epi8(b, a)),
            Size::S16 => (_mm_sub_epi16(a, b), _mm_sub_epi16(b, a)),
            Size::S32 => (_mm_sub_epi32(a, b), _mm_sub_epi32(b, a)),
            Size::S64 => return None,
        };
        Some(_mm_or_si128(_mm_and_si128(mask, lo), _mm_andnot_si128(mask, hi)))
    }
}

/// Signed/unsigned compare with the sign-bit flip for unsigned operands.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn cmp_epi(a: __m128i, b: __m128i, size: Size, unsigned: bool, f: Feat) -> Option<__m128i> {
    unsafe {
        let (a, b) = if unsigned {
            let flip = match size {
                Size::S8 => _mm_set1_epi8(-128),
                Size::S16 => _mm_set1_epi16(-32768),
                _ => _mm_set1_epi32(i32::MIN),
            };
            (_mm_xor_si128(a, flip), _mm_xor_si128(b, flip))
        } else {
            (a, b)
        };
        Some(match size {
            Size::S8 => _mm_cmpgt_epi8(a, b),
            Size::S16 => _mm_cmpgt_epi16(a, b),
            Size::S32 => _mm_cmpgt_epi32(a, b),
            Size::S64 => return None,
        })
    }
}

/// The x86-64 door into `three`: packed SSE for the common three-register
/// ops, scalar lane loop for everything else. Returns false when no
/// fast path applies.
#[cfg(target_arch = "x86_64")]
fn three_x86(cpu: &mut Cpu, op: Bin3, size: Size, unsigned: bool, q: bool, d: u8, n: u8, m: u8) -> bool {
    use Bin3::*;
    if q && d % 2 == 1 {
        return false; // odd Q base cannot be a contiguous pair there
    }
    let f = feat();
    if f == Feat::Scalar {
        return false;
    }
    if matches!(
        op,
        Vaddf | Vsubf | Vmulf | Vmlaf | Vmlsf | Vabdf | Vmaxf | Vminf | Vceqf | Vcgef | Vcgtf
            | Vacgef | Vacgtf | Vrecpsf | Vrsqrtsf
    ) {
        if size != Size::S32 {
            return false;
        }
        unsafe { float3(cpu, op, q, d, n, m) };
        return true;
    }
    unsafe { int3(cpu, op, size, unsigned, q, d, n, m, f) }
}

#[cfg(target_arch = "x86_64")]
unsafe fn int3(
    cpu: &mut Cpu,
    op: Bin3,
    size: Size,
    unsigned: bool,
    q: bool,
    d: u8,
    n: u8,
    m: u8,
    f: Feat,
) -> bool {
    use Bin3::*;
    unsafe {
        let (a, b, old) = (load128(cpu, n, q), load128(cpu, m, q), load128(cpu, d, q));
        let zero = _mm_setzero_si128();
        let r: __m128i = match (op, size) {
            (Vadd, Size::S8) => _mm_add_epi8(a, b),
            (Vadd, Size::S16) => _mm_add_epi16(a, b),
            (Vadd, Size::S32) => _mm_add_epi32(a, b),
            (Vadd, Size::S64) => _mm_add_epi64(a, b),
            (Vsub, Size::S8) => _mm_sub_epi8(a, b),
            (Vsub, Size::S16) => _mm_sub_epi16(a, b),
            (Vsub, Size::S32) => _mm_sub_epi32(a, b),
            (Vsub, Size::S64) => _mm_sub_epi64(a, b),
            (Vmul, Size::S16) => _mm_mullo_epi16(a, b),
            (Vmul, Size::S32) if f == Feat::Sse41 => mullo32(a, b),
            (Vmul, Size::S8) => {
                let mask = _mm_set1_epi16(0x00FF);
                let lo = _mm_and_si128(_mm_mullo_epi16(_mm_unpacklo_epi8(a, zero), _mm_unpacklo_epi8(b, zero)), mask);
                let hi = _mm_and_si128(_mm_mullo_epi16(_mm_unpackhi_epi8(a, zero), _mm_unpackhi_epi8(b, zero)), mask);
                _mm_packus_epi16(lo, hi)
            }
            (Vmla, Size::S16) => _mm_add_epi16(old, _mm_mullo_epi16(a, b)),
            (Vmla, Size::S32) if f == Feat::Sse41 => _mm_add_epi32(old, mullo32(a, b)),
            (Vmls, Size::S16) => _mm_sub_epi16(old, _mm_mullo_epi16(a, b)),
            (Vmls, Size::S32) if f == Feat::Sse41 => _mm_sub_epi32(old, mullo32(a, b)),
            (Vmla | Vmls, Size::S8) => {
                let mask = _mm_set1_epi16(0x00FF);
                let lo = _mm_and_si128(_mm_mullo_epi16(_mm_unpacklo_epi8(a, zero), _mm_unpacklo_epi8(b, zero)), mask);
                let hi = _mm_and_si128(_mm_mullo_epi16(_mm_unpackhi_epi8(a, zero), _mm_unpackhi_epi8(b, zero)), mask);
                let prod = _mm_packus_epi16(lo, hi);
                if op == Vmla {
                    _mm_add_epi8(old, prod)
                } else {
                    _mm_sub_epi8(old, prod)
                }
            }
            (Vmax, Size::S8) if unsigned => _mm_max_epu8(a, b),
            (Vmax, Size::S8) if f >= Feat::SsSe3 => pmaxsb8(a, b),
            (Vmax, Size::S16) if unsigned && f == Feat::Sse41 => maxu16(a, b),
            (Vmax, Size::S16) if !unsigned => _mm_max_epi16(a, b),
            (Vmax, Size::S32) if f == Feat::Sse41 => max32(a, b, unsigned),
            (Vmin, Size::S8) if unsigned => _mm_min_epu8(a, b),
            (Vmin, Size::S8) if f >= Feat::SsSe3 => pminsb8(a, b),
            (Vmin, Size::S16) if unsigned && f == Feat::Sse41 => minu16(a, b),
            (Vmin, Size::S16) if !unsigned => _mm_min_epi16(a, b),
            (Vmin, Size::S32) if f == Feat::Sse41 => min32(a, b, unsigned),
            (Vcgt, _) => match cmp_epi(a, b, size, unsigned, f) {
                Some(v) => v,
                None => return false,
            },
            (Vcge, _) => match cmp_epi(b, a, size, unsigned, f) {
                // a >= b  ==  NOT (a < b)  ==  (b < a) inverted... use <=: b <= a
                Some(v) => _mm_xor_si128(v, _mm_set1_epi8(-1)),
                None => return false,
            },
            (Vceq, Size::S8) => _mm_cmpeq_epi8(a, b),
            (Vceq, Size::S16) => _mm_cmpeq_epi16(a, b),
            (Vceq, Size::S32) => _mm_cmpeq_epi32(a, b),
            (Vtst, Size::S8) => _mm_xor_si128(_mm_cmpeq_epi8(_mm_and_si128(a, b), zero), _mm_set1_epi8(-1)),
            (Vtst, Size::S16) => _mm_xor_si128(_mm_cmpeq_epi16(_mm_and_si128(a, b), zero), _mm_set1_epi16(-1)),
            (Vtst, Size::S32) => _mm_xor_si128(_mm_cmpeq_epi32(_mm_and_si128(a, b), zero), _mm_set1_epi32(-1)),
            // Rounding halves: unsigned Vrhadd is exactly the hardware
            // averaging instruction; Vhadd (and signed Vrhadd) use the
            // shift-and-correct identity floor((a±b)/2) = (a>>1)+(b>>1)+corr
            // with corr = (a&b)&1 (Vhadd) or (a|b)&1 (Vrhadd), arithmetic
            // shifts when signed, logical when unsigned.
            (Vrhadd, Size::S8) if unsigned => _mm_avg_epu8(a, b),
            (Vrhadd, Size::S16) if unsigned => _mm_avg_epu16(a, b),
            (Vhadd, Size::S8) if unsigned => {
                let one = _mm_set1_epi16(1);
                let half = |x: __m128i, y: __m128i| {
                    _mm_add_epi16(
                        _mm_add_epi16(_mm_srli_epi16::<1>(x), _mm_srli_epi16::<1>(y)),
                        _mm_and_si128(_mm_and_si128(x, y), one),
                    )
                };
                _mm_packus_epi16(
                    half(_mm_unpacklo_epi8(a, zero), _mm_unpacklo_epi8(b, zero)),
                    half(_mm_unpackhi_epi8(a, zero), _mm_unpackhi_epi8(b, zero)),
                )
            }
            (Vhadd, Size::S16) if unsigned => {
                let one = _mm_set1_epi16(1);
                _mm_add_epi16(
                    _mm_add_epi16(_mm_srli_epi16::<1>(a), _mm_srli_epi16::<1>(b)),
                    _mm_and_si128(_mm_and_si128(a, b), one),
                )
            }
            (Vhadd, Size::S32) if unsigned => {
                let one = _mm_set1_epi32(1);
                _mm_add_epi32(
                    _mm_add_epi32(_mm_srli_epi32::<1>(a), _mm_srli_epi32::<1>(b)),
                    _mm_and_si128(_mm_and_si128(a, b), one),
                )
            }
            (Vrhadd, Size::S32) if unsigned => {
                let one = _mm_set1_epi32(1);
                _mm_add_epi32(
                    _mm_add_epi32(_mm_srli_epi32::<1>(a), _mm_srli_epi32::<1>(b)),
                    _mm_and_si128(_mm_or_si128(a, b), one),
                )
            }
            (Vhadd, Size::S16) => {
                let one = _mm_set1_epi16(1);
                _mm_add_epi16(
                    _mm_add_epi16(_mm_srai_epi16::<1>(a), _mm_srai_epi16::<1>(b)),
                    _mm_and_si128(_mm_and_si128(a, b), one),
                )
            }
            (Vrhadd, Size::S16) => {
                let one = _mm_set1_epi16(1);
                _mm_add_epi16(
                    _mm_add_epi16(_mm_srai_epi16::<1>(a), _mm_srai_epi16::<1>(b)),
                    _mm_and_si128(_mm_or_si128(a, b), one),
                )
            }
            (Vhadd, Size::S32) => {
                let one = _mm_set1_epi32(1);
                _mm_add_epi32(
                    _mm_add_epi32(_mm_srai_epi32::<1>(a), _mm_srai_epi32::<1>(b)),
                    _mm_and_si128(_mm_and_si128(a, b), one),
                )
            }
            (Vrhadd, Size::S32) => {
                let one = _mm_set1_epi32(1);
                _mm_add_epi32(
                    _mm_add_epi32(_mm_srai_epi32::<1>(a), _mm_srai_epi32::<1>(b)),
                    _mm_and_si128(_mm_or_si128(a, b), one),
                )
            }
            (Vhsub, Size::S16) => {
                let corr = _mm_and_si128(_mm_andnot_si128(a, b), _mm_set1_epi16(1));
                _mm_sub_epi16(
                    _mm_sub_epi16(_mm_srai_epi16::<1>(a), _mm_srai_epi16::<1>(b)),
                    corr,
                )
            }
            (Vhsub, Size::S32) => {
                let corr = _mm_and_si128(_mm_andnot_si128(a, b), _mm_set1_epi32(1));
                _mm_sub_epi32(
                    _mm_sub_epi32(_mm_srai_epi32::<1>(a), _mm_srai_epi32::<1>(b)),
                    corr,
                )
            }
            (Vabd, _) => match vabd128(a, b, size, unsigned, f) {
                Some(v) => v,
                None => return false,
            },
            (Vaba, _) => match vabd128(a, b, size, unsigned, f) {
                Some(v) => match size {
                    Size::S8 => _mm_add_epi8(old, v),
                    Size::S16 => _mm_add_epi16(old, v),
                    Size::S32 => _mm_add_epi32(old, v),
                    Size::S64 => return false,
                },
                None => return false,
            },
            (Vqrdmulh, Size::S16) if f >= Feat::SsSe3 => {
                let min = _mm_set1_epi16(-32768);
                let sat = _mm_and_si128(_mm_cmpeq_epi16(a, min), _mm_cmpeq_epi16(b, min));
                let v = mulhrs16(a, b);
                if _mm_movemask_epi8(sat) != 0 {
                    set_qc(cpu, true);
                }
                v
            }
            _ => return false,
        };
        store128(cpu, d, q, r);
        true
    }
}

fn three(cpu: &mut Cpu, op: Bin3, size: Size, unsigned: bool, q: bool, d: u8, n: u8, m: u8) {
    use Bin3::*;
    let r = regs(q);
    let (dv, nv, mv) = (read(cpu, d, r), read(cpu, n, r), read(cpu, m, r));
    let mut saturated = false;

    // Pairwise operations work across the concatenation n:m (doubleword only).
    if matches!(op, Vpmax | Vpmin | Vpadd | Vpaddf | Vpmaxf | Vpminf) {
        let half = size.lanes() / 2;
        let mut out = 0u64;
        for i in 0..size.lanes() {
            let src = if i < half { nv[0] } else { mv[0] };
            let j = (i % half) * 2;
            let (a, b) = (lane(src, size, j), lane(src, size, j + 1));
            let x = match op {
                Vpadd => a.wrapping_add(b),
                Vpmax => {
                    if int(a, size, unsigned) >= int(b, size, unsigned) {
                        a
                    } else {
                        b
                    }
                }
                Vpmin => {
                    if int(a, size, unsigned) <= int(b, size, unsigned) {
                        a
                    } else {
                        b
                    }
                }
                Vpaddf => farith(Arith::Add, a, b),
                Vpmaxf => fmaxmin(a, b, true),
                _ => fmaxmin(a, b, false),
            };
            out = with_lane(out, size, i, x);
        }
        cpu.d[usize::from(d)] = out;
        return;
    }

    #[cfg(target_arch = "x86_64")]
    if three_x86(cpu, op, size, unsigned, q, d, n, m) {
        return;
    }

    let mut out = [0u64; 2];
    for c in 0..usize::from(r) {
        let (dw, nw, mw) = (dv[c], nv[c], mv[c]);
        out[c] = match op {
            Vand => nw & mw,
            Vbic => nw & !mw,
            Vorr => nw | mw,
            Vorn => nw | !mw,
            Veor => nw ^ mw,
            Vbsl => (nw & dw) | (mw & !dw),
            Vbit => (dw & !mw) | (nw & mw),
            Vbif => (dw & mw) | (nw & !mw),
            _ => {
                let mut acc = 0u64;
                for i in 0..size.lanes() {
                    let (a, b, old) = (lane(nw, size, i), lane(mw, size, i), lane(dw, size, i));
                    let (sa, sb) = (int(a, size, unsigned), int(b, size, unsigned));
                    let x = match op {
                        Vhadd => ((sa + sb) >> 1) as u64,
                        Vrhadd => ((sa + sb + 1) >> 1) as u64,
                        Vhsub => ((sa - sb) >> 1) as u64,
                        Vqadd | Vqsub => {
                            let (v, s) = saturate(
                                if op == Vqadd { sa + sb } else { sa - sb },
                                size,
                                unsigned,
                            );
                            saturated |= s;
                            v
                        }
                        Vcgt => all_ones(sa > sb, size),
                        Vcge => all_ones(sa >= sb, size),
                        // VSHL/VRSHL (register): the value is Dm, the signed amount Dn's low byte.
                        Vshl | Vrshl => {
                            let amount = i32::from(a as u8 as i8);
                            shift_signed(b, size, unsigned, amount, op == Vrshl)
                        }
                        Vmax => {
                            if sa >= sb {
                                a
                            } else {
                                b
                            }
                        }
                        Vmin => {
                            if sa <= sb {
                                a
                            } else {
                                b
                            }
                        }
                        Vabd => (sa - sb).unsigned_abs() as u64,
                        Vaba => old.wrapping_add((sa - sb).unsigned_abs() as u64),
                        Vadd => a.wrapping_add(b),
                        Vsub => a.wrapping_sub(b),
                        Vtst => all_ones(a & b != 0, size),
                        Vceq => all_ones(a == b, size),
                        Vmla => old.wrapping_add(a.wrapping_mul(b)),
                        Vmls => old.wrapping_sub(a.wrapping_mul(b)),
                        Vmul => a.wrapping_mul(b),
                        Vmulp => poly_mul(a, b, 8),
                        Vqdmulh | Vqrdmulh => {
                            let bits = size.bits();
                            let round = if op == Vqrdmulh {
                                1i128 << (bits - 1)
                            } else {
                                0
                            };
                            let (v, s) = saturate((2 * sa * sb + round) >> bits, size, false);
                            saturated |= s;
                            v
                        }
                        Vaddf => farith(Arith::Add, a, b),
                        Vsubf => farith(Arith::Sub, a, b),
                        Vabdf => farith(Arith::Sub, a, b) & 0x7FFF_FFFF,
                        Vmulf => farith(Arith::Mul, a, b),
                        Vmlaf => farith(Arith::Add, old, farith(Arith::Mul, a, b)),
                        Vmlsf => farith(Arith::Sub, old, farith(Arith::Mul, a, b)),
                        Vceqf => all_ones(fcmp(a, b) == Some(std::cmp::Ordering::Equal), size),
                        Vcgef => all_ones(
                            matches!(fcmp(a, b), Some(o) if o != std::cmp::Ordering::Less),
                            size,
                        ),
                        Vcgtf => all_ones(fcmp(a, b) == Some(std::cmp::Ordering::Greater), size),
                        Vacgef | Vacgtf => {
                            let ord = fcmp(a & 0x7FFF_FFFF, b & 0x7FFF_FFFF);
                            let yes = match ord {
                                Some(std::cmp::Ordering::Greater) => true,
                                Some(std::cmp::Ordering::Equal) => op == Vacgef,
                                _ => false,
                            };
                            all_ones(yes, size)
                        }
                        Vmaxf => fmaxmin(a, b, true),
                        Vminf => fmaxmin(a, b, false),
                        Vrecpsf => recip_step(a, b),
                        Vrsqrtsf => rsqrt_step(a, b),
                        _ => unreachable!("handled above"),
                    };
                    acc = with_lane(acc, size, i, x);
                }
                acc
            }
        };
    }
    set_qc(cpu, saturated);
    write(cpu, d, &out[..usize::from(r)]);
}

/// Compare two singles under the standard FPSCR (inputs flushed); `None` when unordered.
fn fcmp(a: u64, b: u64) -> Option<std::cmp::Ordering> {
    let (a, b) = (fbits(a), fbits(b));
    if is_nan(a) || is_nan(b) {
        return None;
    }
    fval(a).partial_cmp(&fval(b))
}

/// Carry-less multiply of two `bits`-wide polynomials (low `bits` of the result for VMUL.P8).
fn poly_mul(a: u64, b: u64, bits: u32) -> u64 {
    let mut r = 0u64;
    for i in 0..bits {
        if (b >> i) & 1 == 1 {
            r ^= a << i;
        }
    }
    r
}

#[allow(clippy::too_many_arguments)]
#[cfg(target_arch = "x86_64")]
fn shift_x86(
    cpu: &mut Cpu,
    op: ShOp,
    size: Size,
    unsigned: bool,
    q: bool,
    d: u8,
    m: u8,
    shift: u32,
) -> bool {
    use ShOp::*;
    let f = feat();
    if f == Feat::Scalar {
        return false;
    }
    unsafe { shift_x86_inner(cpu, op, size, unsigned, q, d, m, shift, f) }
}

#[cfg(target_arch = "x86_64")]
/// Arithmetic epi64 shift by a variable amount, built from epi32 shifts
/// (there is no SSE2 variable epi64 arithmetic shift; the intrinsic is
/// AVX-512F's). `s` must be < 64.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn sra_epi64_var(x: __m128i, s: u32) -> __m128i {
    unsafe {
        if s == 0 {
            return x;
        }
        let cnt = _mm_set_epi64x(0, s as i64);
        let lo = _mm_srl_epi32(x, cnt);
        // Interleave the even dwords of two vectors (result low/high halves
        // of each epi64 lane live at dwords 0,2 and 1,3 respectively).
        let interleave = |a: __m128i, b: __m128i| -> __m128i {
            let m = _mm_setr_epi32(-1, 0, -1, 0);
            _mm_or_si128(
                _mm_and_si128(a, m),
                _mm_bslli_si128::<4>(_mm_and_si128(b, m)),
            )
        };
        if s < 32 {
            // Low dword of each lane: logical shift plus bits crossed from
            // the high dword (shuffled down). High dword: arithmetic shift
            // of the high dword itself (shuffled down, shifted, even lanes).
            let cross = _mm_sll_epi32(
                _mm_shuffle_epi32::<0xF5>(x),
                _mm_set_epi64x(0, (32 - s) as i64),
            );
            let lo32 = _mm_or_si128(lo, cross);
            let hi32 = _mm_sra_epi32(_mm_shuffle_epi32::<0xF5>(x), cnt);
            interleave(lo32, hi32)
        } else {
            // Every lane is the high dword's arithmetic shift by (s-32),
            // sign-filled from the high dword's own sign. The shuffle puts
            // each lane's high dword at the even positions first.
            let hi_shuf = _mm_shuffle_epi32::<0xF5>(x);
            let hi = _mm_sra_epi32(hi_shuf, _mm_set_epi64x(0, (s - 32) as i64));
            let sign = _mm_sra_epi32(hi_shuf, _mm_set_epi64x(0, 31));
            interleave(hi, sign)
        }
    }
}

/// Rounding right shift via the double-width lanes: the bias addition must
/// not wrap in the lane's own width (near-max lanes carry into the result),
/// so S16 lanes shift in epi32 and S32 lanes in epi64, then pack back.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn round_shift_wide(
    a: __m128i,
    size: Size,
    unsigned: bool,
    shift: u32,
    bias: u64,
) -> Option<__m128i> {
    unsafe {
        let zero = _mm_setzero_si128();
        match size {
            Size::S16 => {
                let fill = if unsigned {
                    zero
                } else {
                    _mm_cmpgt_epi16(zero, a)
                };
                let lo = _mm_add_epi32(
                    _mm_unpacklo_epi16(a, fill),
                    _mm_set1_epi32(bias as i32),
                );
                let hi = _mm_add_epi32(
                    _mm_unpackhi_epi16(a, fill),
                    _mm_set1_epi32(bias as i32),
                );
                let cnt = _mm_set_epi64x(0, shift as i64);
                let (lo, hi) = if unsigned {
                    (_mm_srl_epi32(lo, cnt), _mm_srl_epi32(hi, cnt))
                } else {
                    (_mm_sra_epi32(lo, cnt), _mm_sra_epi32(hi, cnt))
                };
                Some(if unsigned {
                    _mm_packus_epi32(lo, hi)
                } else {
                    _mm_packs_epi32(lo, hi)
                })
            }
            Size::S32 => {
                let fill = if unsigned {
                    zero
                } else {
                    _mm_cmpgt_epi32(zero, a)
                };
                let lo = _mm_add_epi64(
                    _mm_unpacklo_epi32(a, fill),
                    _mm_set1_epi64x(bias as i64),
                );
                let hi = _mm_add_epi64(
                    _mm_unpackhi_epi32(a, fill),
                    _mm_set1_epi64x(bias as i64),
                );
                let (lo, hi) = if unsigned {
                    let cnt = _mm_set_epi64x(0, shift as i64);
                    (_mm_srl_epi64(lo, cnt), _mm_srl_epi64(hi, cnt))
                } else {
                    (sra_epi64_var(lo, shift), sra_epi64_var(hi, shift))
                };
                let lo32 = _mm_shuffle_epi32::<0x08>(lo);
                let hi32 = _mm_shuffle_epi32::<0x08>(hi);
                Some(_mm_unpacklo_epi64(lo32, hi32))
            }
            _ => None,
        }
    }
}

#[cfg(target_arch = "x86_64")]
unsafe fn shift_x86_inner(
    cpu: &mut Cpu,
    op: ShOp,
    size: Size,
    unsigned: bool,
    q: bool,
    d: u8,
    m: u8,
    shift: u32,
    f: Feat,
) -> bool {
    use ShOp::*;
    unsafe {
        match op {
            Vshrn | Vrshrn => {
                let wide = size.double();
                if shift > wide.bits() {
                    return false;
                }
                let src = load128(cpu, m, true);
                let biased = if op == Vrshrn && shift > 0 {
                    match wide {
                        Size::S16 => _mm_add_epi16(src, _mm_set1_epi16((1u32 << (shift - 1)) as i16)),
                        Size::S32 => _mm_add_epi32(src, _mm_set1_epi32((1u32 << (shift - 1)) as i32)),
                        _ => return false,
                    }
                } else {
                    src
                };
                let shifted = match wide {
                    Size::S16 => _mm_srl_epi16(biased, _mm_set_epi64x(0, shift as i64)),
                    Size::S32 => _mm_srl_epi32(biased, _mm_set_epi64x(0, shift as i64)),
                    _ => return false,
                };
                let packed = match size {
                    Size::S8 => _mm_packus_epi16(
                        _mm_and_si128(shifted, _mm_set1_epi16(0x00FF)),
                        _mm_setzero_si128(),
                    ),
                    Size::S16 => {
                        if f != Feat::Sse41 {
                            return false;
                        }
                        _mm_packus_epi32(
                            _mm_and_si128(shifted, _mm_set1_epi32(0x0000_FFFF)),
                            _mm_and_si128(shifted, _mm_set1_epi32(0x0000_FFFF)),
                        )
                    }
                    _ => return false,
                };
                store128(cpu, d, false, packed);
                true
            }
            Vshll => {
                let wide = size.double();
                let src = load128(cpu, m, false);
                let ext = match extend128(src, size, unsigned) {
                    Some(v) => v,
                    None => return false,
                };
                if shift >= wide.bits() {
                    store128(cpu, d, true, _mm_setzero_si128());
                    return true;
                }
                let r = match wide {
                    Size::S16 => _mm_sll_epi16(ext, _mm_set_epi64x(0, shift as i64)),
                    Size::S32 => _mm_sll_epi32(ext, _mm_set_epi64x(0, shift as i64)),
                    Size::S64 => _mm_sll_epi64(ext, _mm_set1_epi64x(shift as i64)),
                    Size::S8 => unreachable!("wide is never S8"),
                };
                store128(cpu, d, true, r);
                true
            }
            Vshr | Vrshr | Vsra | Vrsra | VshlImm | Vsli | Vsri => {
                let bits = size.bits();
                if shift > bits || (size == Size::S64 && shift >= 63) {
                    return false;
                }
                if matches!(op, Vsli | Vsri) && shift >= bits {
                    return false;
                }
                let a = load128(cpu, m, q);
                let old = load128(cpu, d, q);
                let rounding = matches!(op, Vrshr | Vrsra);
                let bias = if rounding && shift > 0 {
                    1u64 << (shift - 1)
                } else {
                    0
                };
                if rounding && size == Size::S64 {
                    return false; // bias would wrap in-lane; scalar widens
                }
                if rounding && shift > 0 && matches!(size, Size::S16 | Size::S32) {
                    if f != Feat::Sse41 {
                        return false;
                    }
                    let Some(packed) = round_shift_wide(a, size, unsigned, shift, bias) else {
                        return false;
                    };
                    let r = if matches!(op, Vsra | Vrsra) {
                        match size {
                            Size::S16 => _mm_add_epi16(old, packed),
                            _ => _mm_add_epi32(old, packed),
                        }
                    } else {
                        packed
                    };
                    store128(cpu, d, q, r);
                    return true;
                }
                // Shift in the lane's own width (bytes go through words).
                let shifted: __m128i = match size {
                    Size::S8 => {
                        let signfill = if unsigned {
                            _mm_setzero_si128()
                        } else {
                            _mm_cmpgt_epi8(_mm_setzero_si128(), a)
                        };
                        let lo = _mm_unpacklo_epi8(a, signfill);
                        let hi = _mm_unpackhi_epi8(a, signfill);
                        let sh = |x: __m128i| -> __m128i {
                            if op == VshlImm || op == Vsli {
                                _mm_sll_epi16(x, _mm_set_epi64x(0, shift as i64))
                            } else if unsigned {
                                let b = _mm_add_epi16(x, _mm_set1_epi16(bias as i16));
                                _mm_srl_epi16(b, _mm_set_epi64x(0, shift as i64))
                            } else {
                                let b = _mm_add_epi16(x, _mm_set1_epi16(bias as i16));
                                _mm_sra_epi16(b, _mm_set_epi64x(0, shift as i64))
                            }
                        };
                        match op {
                            VshlImm => _mm_packus_epi16(
                                _mm_and_si128(sh(lo), _mm_set1_epi16(0x00FF)),
                                _mm_and_si128(sh(hi), _mm_set1_epi16(0x00FF)),
                            ),
                            Vsli => {
                                let inserted = ((size.mask() << shift) & size.mask()) as i16;
                                let mask = _mm_set1_epi16(inserted);
                                let oldlo = _mm_unpacklo_epi8(old, _mm_setzero_si128());
                                let oldhi = _mm_unpackhi_epi8(old, _mm_setzero_si128());
                                _mm_packus_epi16(
                                    _mm_or_si128(
                                        _mm_andnot_si128(mask, oldlo),
                                        _mm_and_si128(mask, sh(lo)),
                                    ),
                                    _mm_or_si128(
                                        _mm_andnot_si128(mask, oldhi),
                                        _mm_and_si128(mask, sh(hi)),
                                    ),
                                )
                            }
                            Vsri => {
                                let kept = (!(size.mask() >> shift)) as u8;
                                let keptv = _mm_set1_epi8(kept as i8);
                                let s = _mm_packus_epi16(
                                    _mm_srli_epi16::<0>(sh(lo)),
                                    _mm_srli_epi16::<0>(sh(hi)),
                                );
                                _mm_or_si128(_mm_and_si128(old, keptv), _mm_andnot_si128(keptv, s))
                            }
                            _ => {
                                // Right shifts / accumulating shifts, S8: the
                                // shifted words pack straight back to bytes.
                                let s = if unsigned {
                                    _mm_packus_epi16(sh(lo), sh(hi))
                                } else {
                                    _mm_packs_epi16(sh(lo), sh(hi))
                                };
                                if matches!(op, Vsra | Vrsra) {
                                    _mm_add_epi8(old, s)
                                } else {
                                    s
                                }
                            }
                        }
                    }
                    Size::S16 => {
                        let sh = |x: __m128i| -> __m128i {
                            if op == VshlImm || op == Vsli {
                                _mm_sll_epi16(x, _mm_set_epi64x(0, shift as i64))
                            } else if unsigned {
                                _mm_srl_epi16(
                                    _mm_add_epi16(x, _mm_set1_epi16(bias as i16)),
                                    _mm_set_epi64x(0, shift as i64),
                                )
                            } else {
                                _mm_sra_epi16(
                                    _mm_add_epi16(x, _mm_set1_epi16(bias as i16)),
                                    _mm_set_epi64x(0, shift as i64),
                                )
                            }
                        };
                        match op {
                            Vsli => {
                                let mask = _mm_set1_epi16(((size.mask() << shift) & size.mask()) as i16);
                                _mm_or_si128(_mm_andnot_si128(mask, old), _mm_and_si128(mask, sh(a)))
                            }
                            Vsri => {
                                let kept = _mm_set1_epi16((!(size.mask() >> shift)) as i16);
                                let s = _mm_srl_epi16(a, _mm_set_epi64x(0, shift as i64));
                                _mm_or_si128(_mm_and_si128(old, kept), _mm_andnot_si128(kept, s))
                            }
                            Vsra | Vrsra => _mm_add_epi16(old, sh(a)),
                            _ => sh(a),
                        }
                    }
                    Size::S32 => {
                        let sh = |x: __m128i| -> __m128i {
                            if op == VshlImm || op == Vsli {
                                _mm_sll_epi32(x, _mm_set_epi64x(0, shift as i64))
                            } else if unsigned {
                                _mm_srl_epi32(
                                    _mm_add_epi32(x, _mm_set1_epi32(bias as i32)),
                                    _mm_set_epi64x(0, shift as i64),
                                )
                            } else {
                                _mm_sra_epi32(
                                    _mm_add_epi32(x, _mm_set1_epi32(bias as i32)),
                                    _mm_set_epi64x(0, shift as i64),
                                )
                            }
                        };
                        match op {
                            Vsli => {
                                let mask = _mm_set1_epi32(((size.mask() << shift) & size.mask()) as i32);
                                _mm_or_si128(_mm_andnot_si128(mask, old), _mm_and_si128(mask, sh(a)))
                            }
                            Vsri => {
                                let kept = _mm_set1_epi32((!(size.mask() >> shift)) as i32);
                                let s = _mm_srl_epi32(a, _mm_set_epi64x(0, shift as i64));
                                _mm_or_si128(_mm_and_si128(old, kept), _mm_andnot_si128(kept, s))
                            }
                            Vsra | Vrsra => _mm_add_epi32(old, sh(a)),
                            _ => sh(a),
                        }
                    }
                    Size::S64 => {
                        // No SSE2 variable arithmetic shift for 64-bit lanes
                        // (the intrinsic is AVX-512F's); scalar handles it.
                        if !unsigned && !matches!(op, VshlImm | Vsli) {
                            return false;
                        }
                        let sh = |x: __m128i| -> __m128i {
                            if op == VshlImm || op == Vsli {
                                _mm_sll_epi64(x, _mm_set1_epi64x(shift as i64))
                            } else if unsigned {
                                _mm_srl_epi64(
                                    _mm_add_epi64(x, _mm_set1_epi64x(bias as i64)),
                                    _mm_set1_epi64x(shift as i64),
                                )
                            } else {
                                _mm_sra_epi64(
                                    _mm_add_epi64(x, _mm_set1_epi64x(bias as i64)),
                                    _mm_set1_epi64x(shift as i64),
                                )
                            }
                        };
                        match op {
                            Vsli => {
                                let mask = _mm_set1_epi64x(((size.mask() << shift) & size.mask()) as i64);
                                _mm_or_si128(_mm_andnot_si128(mask, old), _mm_and_si128(mask, sh(a)))
                            }
                            Vsri => {
                                let kept = _mm_set1_epi64x((!(size.mask() >> shift)) as i64);
                                let s = _mm_srl_epi64(a, _mm_set1_epi64x(shift as i64));
                                _mm_or_si128(_mm_and_si128(old, kept), _mm_andnot_si128(kept, s))
                            }
                            Vsra | Vrsra => _mm_add_epi64(old, sh(a)),
                            _ => sh(a),
                        }
                    }
                };
                store128(cpu, d, q, shifted);
                true
            }
        }
    }
}

fn shift_op(
    cpu: &mut Cpu,
    op: ShOp,
    size: Size,
    unsigned: bool,
    q: bool,
    d: u8,
    m: u8,
    shift: u32,
) {
    use ShOp::*;
    #[cfg(target_arch = "x86_64")]
    if shift_x86(cpu, op, size, unsigned, q, d, m, shift) {
        return;
    }
    match op {
        Vshrn | Vrshrn => {
            // Q m (wide elements) to D d (narrow elements of `size`).
            let wide = size.double();
            let src = read(cpu, m, 2);
            let mut out = 0u64;
            for i in 0..size.lanes() {
                let x = lane(src[(i / wide.lanes()) as usize], wide, i % wide.lanes());
                let r = shift_signed(x, wide, true, -(shift as i32), op == Vrshrn);
                out = with_lane(out, size, i, r);
            }
            cpu.d[usize::from(d)] = out;
        }
        Vshll => {
            let wide = size.double();
            let src = cpu.d[usize::from(m)];
            let mut out = [0u64; 2];
            for i in 0..size.lanes() {
                let x = int(lane(src, size, i), size, unsigned) << shift;
                let slot = (i / wide.lanes()) as usize;
                out[slot] = with_lane(out[slot], wide, i % wide.lanes(), x as u64);
            }
            write(cpu, d, &out);
        }
        _ => {
            let r = regs(q);
            let (dv, mv) = (read(cpu, d, r), read(cpu, m, r));
            let mut out = [0u64; 2];
            for c in 0..usize::from(r) {
                let mut acc = 0u64;
                for i in 0..size.lanes() {
                    let (x, old) = (lane(mv[c], size, i), lane(dv[c], size, i));
                    let right = |round| shift_signed(x, size, unsigned, -(shift as i32), round);
                    let bits = size.bits();
                    let v = match op {
                        Vshr => right(false),
                        Vrshr => right(true),
                        Vsra => old.wrapping_add(right(false)),
                        Vrsra => old.wrapping_add(right(true)),
                        VshlImm => shift_signed(x, size, true, shift as i32, false),
                        Vsri => {
                            let kept = if shift >= bits {
                                size.mask()
                            } else {
                                !(size.mask() >> shift)
                            };
                            (old & kept) | (if shift >= bits { 0 } else { x >> shift })
                        }
                        Vsli => {
                            let inserted = (size.mask() << shift) & size.mask();
                            (old & !inserted) | ((x << shift) & inserted)
                        }
                        _ => unreachable!("narrowing and lengthening handled above"),
                    };
                    acc = with_lane(acc, size, i, v);
                }
                out[c] = acc;
            }
            write(cpu, d, &out[..usize::from(r)]);
        }
    }
}

/// Extend a D-register's narrow lanes to wide lanes in an `__m128i`.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn extend128(src: __m128i, size: Size, unsigned: bool) -> Option<__m128i> {
    unsafe {
        let zero = _mm_setzero_si128();
        Some(match size {
            // SSE2 spelling of pmovsx/zx via unpack with a sign/zero mask.
            Size::S8 => {
                let fill = if unsigned {
                    zero
                } else {
                    _mm_cmpgt_epi8(zero, src)
                };
                _mm_unpacklo_epi8(src, fill)
            }
            Size::S16 => {
                let fill = if unsigned {
                    zero
                } else {
                    _mm_cmpgt_epi16(zero, src)
                };
                _mm_unpacklo_epi16(src, fill)
            }
            Size::S32 => {
                let fill = if unsigned {
                    zero
                } else {
                    _mm_cmpgt_epi32(zero, src)
                };
                _mm_unpacklo_epi32(src, fill)
            }
            Size::S64 => return None,
        })
    }
}

#[cfg(target_arch = "x86_64")]
fn long_x86(cpu: &mut Cpu, op: Long3, size: Size, unsigned: bool, d: u8, n: u8, m: u8) -> bool {
    use Long3::*;
    let f = feat();
    if f == Feat::Scalar {
        return false;
    }
    unsafe { long_x86_inner(cpu, op, size, unsigned, d, n, m, f) }
}

#[cfg(target_arch = "x86_64")]
unsafe fn long_x86_inner(
    cpu: &mut Cpu,
    op: Long3,
    size: Size,
    unsigned: bool,
    d: u8,
    n: u8,
    m: u8,
    f: Feat,
) -> bool {
    use Long3::*;
    unsafe {
        // Narrowing: Q wide operands to one D of narrow lanes (high halves).
        if matches!(op, Vaddhn | Vraddhn | Vsubhn | Vrsubhn) {
            let a = load128(cpu, n, true);
            let b = load128(cpu, m, true);
            let round = matches!(op, Vraddhn | Vrsubhn);
            let bias_bits = size.bits() - 1;
            let shifted = match size {
                Size::S8 => {
                    let mut s = if matches!(op, Vaddhn | Vraddhn) {
                        _mm_add_epi16(a, b)
                    } else {
                        _mm_sub_epi16(a, b)
                    };
                    if round {
                        s = _mm_add_epi16(s, _mm_set1_epi16((1i32 << bias_bits) as i16));
                    }
                    _mm_srli_epi16::<8>(s)
                }
                Size::S16 => {
                    let mut s = if matches!(op, Vaddhn | Vraddhn) {
                        _mm_add_epi32(a, b)
                    } else {
                        _mm_sub_epi32(a, b)
                    };
                    if round {
                        s = _mm_add_epi32(s, _mm_set1_epi32((1i32 << bias_bits) as i32));
                    }
                    _mm_srli_epi32::<16>(s)
                }
                _ => return false,
            };
            let packed = match size {
                Size::S8 => _mm_packus_epi16(shifted, _mm_setzero_si128()),
                Size::S16 => {
                    if f != Feat::Sse41 {
                        return false;
                    }
                    _mm_packus_epi32(shifted, shifted)
                }
                _ => return false,
            };
            store128(cpu, d, false, packed);
            return true;
        }
        let wide_n = matches!(op, Vaddw | Vsubw);
        let a_narrow = load128(cpu, n, false);
        let b_narrow = load128(cpu, m, false);
        let a = if wide_n {
            load128(cpu, n, true)
        } else {
            match extend128(a_narrow, size, unsigned) {
                Some(v) => v,
                None => return false,
            }
        };
        let b = match extend128(b_narrow, size, unsigned) {
            Some(v) => v,
            None => return false,
        };
        let old = load128(cpu, d, true);
        let r = match (op, size) {
            (Vaddl | Vaddw, Size::S8) => _mm_add_epi16(a, b),
            (Vaddl | Vaddw, Size::S16) => _mm_add_epi32(a, b),
            (Vaddl | Vaddw, Size::S32) => _mm_add_epi64(a, b),
            (Vsubl | Vsubw, Size::S8) => _mm_sub_epi16(a, b),
            (Vsubl | Vsubw, Size::S16) => _mm_sub_epi32(a, b),
            (Vsubl | Vsubw, Size::S32) => _mm_sub_epi64(a, b),
            (Vmull, Size::S8) => _mm_mullo_epi16(a, b),
            (Vmull, Size::S16) if f == Feat::Sse41 => mullo32(a, b),
            (Vmull, Size::S32) if unsigned => _mm_mul_epu32(a, b),
            (Vmlal, Size::S8) => _mm_add_epi16(old, _mm_mullo_epi16(a, b)),
            (Vmlal, Size::S16) if f == Feat::Sse41 => _mm_add_epi32(old, mullo32(a, b)),
            (Vmlal, Size::S32) if unsigned => _mm_add_epi64(old, _mm_mul_epu32(a, b)),
            (Vmlsl, Size::S8) => _mm_sub_epi16(old, _mm_mullo_epi16(a, b)),
            (Vmlsl, Size::S16) if f == Feat::Sse41 => _mm_sub_epi32(old, mullo32(a, b)),
            (Vmlsl, Size::S32) if unsigned => _mm_sub_epi64(old, _mm_mul_epu32(a, b)),
            (Vabdl, _) => match vabd128(a, b, size.double(), unsigned, f) {
                Some(v) => v,
                None => return false,
            },
            (Vabal, _) => match vabd128(a, b, size.double(), unsigned, f) {
                Some(v) => match size {
                    Size::S8 => _mm_add_epi16(old, v),
                    Size::S16 => _mm_add_epi32(old, v),
                    Size::S32 => _mm_add_epi64(old, v),
                    Size::S64 => return false,
                },
                None => return false,
            },
            _ => return false,
        };
        store128(cpu, d, true, r);
        true
    }
}

fn long_op(cpu: &mut Cpu, op: Long3, size: Size, unsigned: bool, d: u8, n: u8, m: u8) {
    #[cfg(target_arch = "x86_64")]
    if long_x86(cpu, op, size, unsigned, d, n, m) {
        return;
    }
    use Long3::*;
    let wide = size.double();
    let narrow_out = matches!(op, Vaddhn | Vraddhn | Vsubhn | Vrsubhn);
    let wide_n = matches!(op, Vaddw | Vsubw) || narrow_out;
    let wide_m = narrow_out;
    let nv = read(cpu, n, if wide_n { 2 } else { 1 });
    let mv = read(cpu, m, if wide_m { 2 } else { 1 });
    let dv = read(cpu, d, 2);
    let elem = |v: &[u64; 4], wide_operand: bool, i: u32| -> i128 {
        if wide_operand {
            int(
                lane(v[(i / wide.lanes()) as usize], wide, i % wide.lanes()),
                wide,
                unsigned,
            )
        } else {
            int(lane(v[0], size, i), size, unsigned)
        }
    };
    if narrow_out {
        let mut out = 0u64;
        for i in 0..size.lanes() {
            let a = lane(nv[(i / wide.lanes()) as usize], wide, i % wide.lanes());
            let b = lane(mv[(i / wide.lanes()) as usize], wide, i % wide.lanes());
            let mut x = if matches!(op, Vaddhn | Vraddhn) {
                a.wrapping_add(b)
            } else {
                a.wrapping_sub(b)
            } & wide.mask();
            if matches!(op, Vraddhn | Vrsubhn) {
                x = x.wrapping_add(1 << (size.bits() - 1)) & wide.mask();
            }
            out = with_lane(out, size, i, x >> size.bits());
        }
        cpu.d[usize::from(d)] = out;
        return;
    }
    let mut out = [0u64; 2];
    for i in 0..size.lanes() {
        let slot = (i / wide.lanes()) as usize;
        let old = lane(dv[slot], wide, i % wide.lanes());
        let a = elem(&nv, wide_n, i);
        let b = elem(&mv, false, i);
        let x: u64 = match op {
            Vaddl | Vaddw => (a + b) as u64,
            Vsubl | Vsubw => (a - b) as u64,
            Vabdl => (a - b).unsigned_abs() as u64,
            Vabal => old.wrapping_add((a - b).unsigned_abs() as u64),
            Vmull => (a * b) as u64,
            Vmlal => old.wrapping_add((a * b) as u64),
            Vmlsl => old.wrapping_sub((a * b) as u64),
            Vmullp => poly_mul(lane(nv[0], size, i), lane(mv[0], size, i), size.bits()),
            _ => unreachable!("narrowing handled above"),
        };
        out[slot] = with_lane(out[slot], wide, i % wide.lanes(), x);
    }
    write(cpu, d, &out);
}

#[allow(clippy::too_many_arguments)]
fn scalar_op(
    cpu: &mut Cpu,
    op: ScOp,
    size: Size,
    unsigned: bool,
    q: bool,
    d: u8,
    n: u8,
    m: u8,
    index: u8,
) {
    use ScOp::*;
    let scalar = lane(cpu.d[usize::from(m)], size, u32::from(index));
    if matches!(op, ScMlal | ScMlsl | ScMull) {
        let wide = size.double();
        let nv = cpu.d[usize::from(n)];
        let dv = read(cpu, d, 2);
        let mut out = [0u64; 2];
        let b = int(scalar, size, unsigned);
        for i in 0..size.lanes() {
            let slot = (i / wide.lanes()) as usize;
            let old = lane(dv[slot], wide, i % wide.lanes());
            let p = int(lane(nv, size, i), size, unsigned) * b;
            let x = match op {
                ScMlal => old.wrapping_add(p as u64),
                ScMlsl => old.wrapping_sub(p as u64),
                _ => p as u64,
            };
            out[slot] = with_lane(out[slot], wide, i % wide.lanes(), x);
        }
        write(cpu, d, &out);
        return;
    }
    let r = regs(q);
    let (dv, nv) = (read(cpu, d, r), read(cpu, n, r));
    let mut out = [0u64; 2];
    for c in 0..usize::from(r) {
        let mut acc = 0u64;
        for i in 0..size.lanes() {
            let (a, old) = (lane(nv[c], size, i), lane(dv[c], size, i));
            let x = match op {
                ScMla => old.wrapping_add(a.wrapping_mul(scalar)),
                ScMls => old.wrapping_sub(a.wrapping_mul(scalar)),
                ScMul => a.wrapping_mul(scalar),
                ScMulf => farith(Arith::Mul, a, scalar),
                ScMlaf => farith(Arith::Add, old, farith(Arith::Mul, a, scalar)),
                ScMlsf => farith(Arith::Sub, old, farith(Arith::Mul, a, scalar)),
                _ => unreachable!("long forms handled above"),
            };
            acc = with_lane(acc, size, i, x);
        }
        out[c] = acc;
    }
    write(cpu, d, &out[..usize::from(r)]);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn pabs8(a: __m128i) -> __m128i {
    unsafe { _mm_abs_epi8(a) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn ext8_16(a: __m128i) -> __m128i {
    unsafe { _mm_cvtepi8_epi16(a) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn ext16_32(a: __m128i) -> __m128i {
    unsafe { _mm_cvtepi16_epi32(a) }
}

/// Saturation report for a pack: any lane whose source value did not survive.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn pack_saturated_epi16(src: __m128i, packed_ext: __m128i) -> bool {
    unsafe { _mm_movemask_epi8(_mm_cmpeq_epi16(src, packed_ext)) != 0xFFFF }
}

#[cfg(target_arch = "x86_64")]
fn misc_x86(cpu: &mut Cpu, op: Misc2, size: Size, unsigned: bool, q: bool, d: u8, m: u8) -> bool {
    use Misc2::*;
    let f = feat();
    if f == Feat::Scalar {
        return false;
    }
    unsafe { misc_x86_inner(cpu, op, size, unsigned, q, d, m, f) }
}

#[cfg(target_arch = "x86_64")]
unsafe fn misc_x86_inner(
    cpu: &mut Cpu,
    op: Misc2,
    size: Size,
    unsigned: bool,
    q: bool,
    d: u8,
    m: u8,
    f: Feat,
) -> bool {
    use Misc2::*;
    unsafe {
        // Narrowing moves live in misc's early arm: Q wide source to D dest.
        if matches!(op, Vmovn | Vqmovn | Vqmovun) {
            let src = load128(cpu, m, true);
            let (packed, saturated) = match (op, size) {
                (Vmovn, Size::S8) => {
                    let masked = _mm_and_si128(src, _mm_set1_epi16(0x00FF));
                    (_mm_packus_epi16(masked, _mm_setzero_si128()), false)
                }
                (Vmovn, Size::S16) if f == Feat::Sse41 => {
                    let masked = _mm_and_si128(src, _mm_set1_epi32(0x0000_FFFF));
                    (_mm_packus_epi32(masked, masked), false)
                }
                (Vmovn, Size::S32) => (_mm_shuffle_epi32::<0x08>(src), false),
                (Vqmovn, Size::S8) if f == Feat::Sse41 => {
                    let packed = _mm_packs_epi16(src, src);
                    let ext = ext8_16(packed);
                    (packed, pack_saturated_epi16(src, ext))
                }
                (Vqmovn, Size::S16) if f == Feat::Sse41 => {
                    let packed = _mm_packs_epi32(src, src);
                    let ext = ext16_32(packed);
                    let sat = _mm_movemask_epi8(_mm_cmpeq_epi32(src, ext)) != 0xFFFF;
                    (packed, sat)
                }
                (Vqmovun, Size::S8) => {
                    let packed = _mm_packus_epi16(src, _mm_setzero_si128());
                    let sat = _mm_movemask_epi8(_mm_or_si128(
                        _mm_cmpgt_epi16(src, _mm_set1_epi16(255)),
                        _mm_cmpgt_epi16(_mm_setzero_si128(), src),
                    )) != 0;
                    (packed, sat)
                }
                (Vqmovun, Size::S16) if f == Feat::Sse41 => {
                    let packed = _mm_packus_epi32(src, src);
                    let sat = _mm_movemask_epi8(_mm_or_si128(
                        _mm_cmpgt_epi32(src, _mm_set1_epi32(65535)),
                        _mm_cmpgt_epi32(_mm_setzero_si128(), src),
                    )) != 0;
                    (packed, sat)
                }
                _ => return false,
            };
            store128(cpu, d, false, packed);
            set_qc(cpu, saturated);
            return true;
        }
        if matches!(op, Vswp | Vtrn | Vuzp | Vzip | VshllMax | Vcls | Vclz | Vrecpef | Vrecpeu | VcvtSf | VcvtUf | Vqmovn | Vqmovun | Vmovn) {
            return false;
        }
        let a = load128(cpu, m, q);
        let zero = _mm_setzero_si128();
        let ones8 = _mm_set1_epi8(-1);
        let r = match (op, size) {
            (Vabs, Size::S8) if f >= Feat::SsSe3 => pabs8(a),
            (Vabs, Size::S16) => _mm_abs_epi16(a),
            (Vabs, Size::S32) => _mm_abs_epi32(a),
            (Vneg, Size::S8) => _mm_sub_epi8(zero, a),
            (Vneg, Size::S16) => _mm_sub_epi16(zero, a),
            (Vneg, Size::S32) => _mm_sub_epi32(zero, a),
            (Vneg, Size::S64) => _mm_sub_epi64(zero, a),
            (Vqabs | Vqneg, _) => {
                let min = match size {
                    Size::S8 => _mm_set1_epi8(-128),
                    Size::S16 => _mm_set1_epi16(-32768),
                    Size::S32 => _mm_set1_epi32(i32::MIN),
                    Size::S64 => return false,
                };
                let max = match size {
                    Size::S8 => _mm_set1_epi8(127),
                    Size::S16 => _mm_set1_epi16(32767),
                    _ => _mm_set1_epi32(i32::MAX),
                };
                let hit = _mm_cmpeq_epi8(a, min);
                let sat = _mm_movemask_epi8(hit) != 0;
                let v = if op == Vqabs {
                    match size {
                        Size::S8 if f >= Feat::SsSe3 => pabs8(a),
                        Size::S16 => _mm_abs_epi16(a),
                        _ => _mm_abs_epi32(a),
                    }
                } else {
                    match size {
                        Size::S8 => _mm_sub_epi8(zero, a),
                        Size::S16 => _mm_sub_epi16(zero, a),
                        _ => _mm_sub_epi32(zero, a),
                    }
                };
                if sat {
                    set_qc(cpu, true);
                }
                _mm_or_si128(_mm_andnot_si128(hit, v), _mm_and_si128(hit, max))
            }
            (VcgtZ, _) => match cmp_epi(a, zero, size, unsigned, f) {
                Some(v) => v,
                None => return false,
            },
            (VcltZ, _) => match cmp_epi(zero, a, size, unsigned, f) {
                Some(v) => v,
                None => return false,
            },
            (VcgeZ, _) => match cmp_epi(zero, a, size, unsigned, f) {
                Some(v) => _mm_xor_si128(v, ones8),
                None => return false,
            },
            (VcleZ, _) => match cmp_epi(a, zero, size, unsigned, f) {
                Some(v) => _mm_xor_si128(v, ones8),
                None => return false,
            },
            (VceqZ, Size::S8) => _mm_cmpeq_epi8(a, zero),
            (VceqZ, Size::S16) => _mm_cmpeq_epi16(a, zero),
            (VceqZ, Size::S32) => _mm_cmpeq_epi32(a, zero),
            (Vabsf, Size::S32) => _mm_castps_si128(_mm_andnot_ps(_mm_set1_ps(-0.0), _mm_castsi128_ps(a))),
            (Vnegf, Size::S32) => _mm_castps_si128(_mm_xor_ps(_mm_castsi128_ps(a), _mm_set1_ps(-0.0))),
            (VcgtZf, Size::S32) => _mm_castps_si128(_mm_cmpgt_ps(flush_ps(_mm_castsi128_ps(a)), _mm_setzero_ps())),
            (VceqZf, Size::S32) => _mm_castps_si128(_mm_cmpeq_ps(flush_ps(_mm_castsi128_ps(a)), _mm_setzero_ps())),
            (VcgeZf, Size::S32) => _mm_castps_si128(_mm_cmple_ps(_mm_setzero_ps(), flush_ps(_mm_castsi128_ps(a)))),
            (VcltZf, Size::S32) => _mm_castps_si128(_mm_cmplt_ps(flush_ps(_mm_castsi128_ps(a)), _mm_setzero_ps())),
            (VcleZf, Size::S32) => _mm_castps_si128(_mm_cmple_ps(flush_ps(_mm_castsi128_ps(a)), _mm_setzero_ps())),
            (Vcnt, _) if f >= Feat::SsSe3 => {
                let lut = _mm_setr_epi8(0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4);
                let lo = _mm_shuffle_epi8(lut, _mm_and_si128(a, _mm_set1_epi8(0x0F)));
                let hi = _mm_shuffle_epi8(lut, _mm_and_si128(_mm_srli_epi16::<4>(a), _mm_set1_epi8(0x0F)));
                _mm_add_epi8(lo, hi)
            }
            (Vrev64, Size::S8) if f >= Feat::SsSe3 => _mm_shuffle_epi8(
                a,
                _mm_setr_epi8(7, 6, 5, 4, 3, 2, 1, 0, 15, 14, 13, 12, 11, 10, 9, 8),
            ),
            (Vrev64, Size::S16) if f >= Feat::SsSe3 => _mm_shuffle_epi8(
                a,
                _mm_setr_epi8(6, 7, 4, 5, 2, 3, 0, 1, 14, 15, 12, 13, 10, 11, 8, 9),
            ),
            (Vrev64, Size::S32) if f >= Feat::SsSe3 => _mm_shuffle_epi8(
                a,
                _mm_setr_epi8(4, 5, 6, 7, 0, 1, 2, 3, 12, 13, 14, 15, 8, 9, 10, 11),
            ),
            (Vrev32, Size::S8) if f >= Feat::SsSe3 => _mm_shuffle_epi8(
                a,
                _mm_setr_epi8(3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12),
            ),
            (Vrev32, Size::S16) if f >= Feat::SsSe3 => _mm_shuffle_epi8(
                a,
                _mm_setr_epi8(2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13),
            ),
            (Vrev16, Size::S8) if f >= Feat::SsSe3 => _mm_shuffle_epi8(
                a,
                _mm_setr_epi8(1, 0, 3, 2, 5, 4, 7, 6, 9, 8, 11, 10, 13, 12, 15, 14),
            ),
            (Vpaddl | Vpadal, Size::S8) if f >= Feat::SsSe3 => {
                let fill = if unsigned {
                    _mm_setzero_si128()
                } else {
                    _mm_cmpgt_epi8(zero, a)
                };
                let lo = _mm_unpacklo_epi8(a, fill);
                let hi = _mm_unpackhi_epi8(a, fill);
                let sums = _mm_hadd_epi16(lo, hi);
                if op == Vpadal {
                    _mm_add_epi16(load128(cpu, d, q), sums)
                } else {
                    sums
                }
            }
            (Vpaddl | Vpadal, Size::S16) if f >= Feat::SsSe3 => {
                let fill = if unsigned {
                    _mm_setzero_si128()
                } else {
                    _mm_cmpgt_epi16(zero, a)
                };
                let lo = _mm_unpacklo_epi16(a, fill);
                let hi = _mm_unpackhi_epi16(a, fill);
                let sums = _mm_hadd_epi32(lo, hi);
                if op == Vpadal {
                    _mm_add_epi32(load128(cpu, d, q), sums)
                } else {
                    sums
                }
            }
            (VcvtFs, Size::S32) => _mm_castps_si128(_mm_cvtepi32_ps(a)),
            // VcvtFu stays scalar: the SSE4.1 unsigned convert intrinsic is
            // unstable in this rustc, and the shift-and-add emulation can
            // double-round at the mantissa edge.
            _ => return false,
        };
        store128(cpu, d, q, r);
        true
    }
}

fn misc(cpu: &mut Cpu, op: Misc2, size: Size, unsigned: bool, q: bool, d: u8, m: u8) {
    use Misc2::*;
    #[cfg(target_arch = "x86_64")]
    if misc_x86(cpu, op, size, unsigned, q, d, m) {
        return;
    }
    let r = regs(q);
    let mut saturated = false;
    match op {
        Vswp => {
            let (dv, mv) = (read(cpu, d, r), read(cpu, m, r));
            write(cpu, d, &mv[..usize::from(r)]);
            write(cpu, m, &dv[..usize::from(r)]);
            return;
        }
        Vtrn | Vuzp | Vzip => {
            permute(cpu, op, size, q, d, m);
            return;
        }
        Vmovn | Vqmovn | Vqmovun => {
            let wide = size.double();
            let src = read(cpu, m, 2);
            let mut out = 0u64;
            for i in 0..size.lanes() {
                let x = lane(src[(i / wide.lanes()) as usize], wide, i % wide.lanes());
                let v = match op {
                    Vmovn => x,
                    Vqmovn => {
                        let (v, s) = saturate(int(x, wide, unsigned), size, unsigned);
                        saturated |= s;
                        v
                    }
                    _ => {
                        let (v, s) = saturate(int(x, wide, false), size, true);
                        saturated |= s;
                        v
                    }
                };
                out = with_lane(out, size, i, v);
            }
            cpu.d[usize::from(d)] = out;
            set_qc(cpu, saturated);
            return;
        }
        VshllMax => {
            shift_op(cpu, ShOp::Vshll, size, true, false, d, m, size.bits());
            return;
        }
        _ => {}
    }
    let (dv, mv) = (read(cpu, d, r), read(cpu, m, r));
    let mut out = [0u64; 2];
    for c in 0..usize::from(r) {
        let (dw, mw) = (dv[c], mv[c]);
        out[c] = match op {
            Vrev64 | Vrev32 | Vrev16 => {
                let group = match op {
                    Vrev64 => 64,
                    Vrev32 => 32,
                    _ => 16,
                } / size.bits();
                let mut acc = 0u64;
                for i in 0..size.lanes() {
                    let base = i - i % group;
                    let j = base + (group - 1 - i % group);
                    acc = with_lane(acc, size, j, lane(mw, size, i));
                }
                acc
            }
            Vpaddl | Vpadal => {
                let wide = size.double();
                let mut acc = 0u64;
                for i in 0..wide.lanes() {
                    let a = int(lane(mw, size, 2 * i), size, unsigned);
                    let b = int(lane(mw, size, 2 * i + 1), size, unsigned);
                    let mut x = (a + b) as u64;
                    if op == Vpadal {
                        x = x.wrapping_add(lane(dw, wide, i));
                    }
                    acc = with_lane(acc, wide, i, x);
                }
                acc
            }
            Vmvn => !mw,
            _ => {
                let mut acc = 0u64;
                for i in 0..size.lanes() {
                    let x = lane(mw, size, i);
                    let s = sext(x, size);
                    let zero = std::cmp::Ordering::Equal;
                    let v = match op {
                        Vcls => {
                            let bits = size.bits();
                            let lead = if s < 0 { !x & size.mask() } else { x };
                            (lead.leading_zeros() - (64 - bits)).saturating_sub(1) as u64
                        }
                        Vclz => u64::from(x.leading_zeros() - (64 - size.bits())),
                        Vcnt => u64::from(x.count_ones()),
                        Vqabs | Vqneg => {
                            let v = if op == Vqabs {
                                i128::from(s).abs()
                            } else {
                                -i128::from(s)
                            };
                            let (v, sat) = saturate(v, size, false);
                            saturated |= sat;
                            v
                        }
                        VcgtZ => all_ones(s > 0, size),
                        VcgeZ => all_ones(s >= 0, size),
                        VceqZ => all_ones(x == 0, size),
                        VcleZ => all_ones(s <= 0, size),
                        VcltZ => all_ones(s < 0, size),
                        Vabs => s.unsigned_abs() & size.mask(),
                        Vneg => (s.wrapping_neg() as u64) & size.mask(),
                        VcgtZf => all_ones(fcmp(x, 0) == Some(std::cmp::Ordering::Greater), size),
                        VcgeZf => all_ones(
                            matches!(fcmp(x, 0), Some(o) if o != std::cmp::Ordering::Less),
                            size,
                        ),
                        VceqZf => all_ones(fcmp(x, 0) == Some(zero), size),
                        VcleZf => all_ones(
                            matches!(fcmp(x, 0), Some(o) if o != std::cmp::Ordering::Greater),
                            size,
                        ),
                        VcltZf => all_ones(fcmp(x, 0) == Some(std::cmp::Ordering::Less), size),
                        Vabsf => x & 0x7FFF_FFFF,
                        Vnegf => x ^ 0x8000_0000,
                        Vrecpef => u64::from(recip_estimate(x as u32)),
                        Vrecpeu => u64::from(recip_estimate_u32(x as u32)),
                        VcvtFs => u64::from(vfp::int_to_f32(x as u32, true)),
                        VcvtFu => u64::from(vfp::int_to_f32(x as u32, false)),
                        VcvtSf => u64::from(vfp::f32_to_int(STANDARD_FPSCR, x as u32, true, true)),
                        VcvtUf => u64::from(vfp::f32_to_int(STANDARD_FPSCR, x as u32, false, true)),
                        _ => unreachable!("handled above"),
                    };
                    acc = with_lane(acc, size, i, v);
                }
                acc
            }
        };
    }
    set_qc(cpu, saturated);
    write(cpu, d, &out[..usize::from(r)]);
}

/// VTRN / VUZP / VZIP over the elements of `d` and `m` (both written).
fn permute(cpu: &mut Cpu, op: Misc2, size: Size, q: bool, d: u8, m: u8) {
    let r = regs(q);
    let (dv, mv) = (read(cpu, d, r), read(cpu, m, r));
    let per = size.lanes();
    let count = per * u32::from(r);
    let get = |v: &[u64; 4], i: u32| lane(v[(i / per) as usize], size, i % per);
    let mut nd = [0u64; 2];
    let mut nm = [0u64; 2];
    let put = |v: &mut [u64; 2], i: u32, x: u64| {
        let slot = (i / per) as usize;
        v[slot] = with_lane(v[slot], size, i % per, x);
    };
    for i in 0..count {
        match op {
            Misc2::Vtrn => {
                // Pairs (d[2k+1], m[2k]) swap.
                if i % 2 == 0 {
                    put(&mut nd, i, get(&dv, i));
                    put(&mut nm, i, get(&dv, i + 1));
                } else {
                    put(&mut nd, i, get(&mv, i - 1));
                    put(&mut nm, i, get(&mv, i));
                }
            }
            Misc2::Vuzp => {
                // d gets the even elements of d:m, m the odd ones.
                let j = 2 * i;
                let pick = |k: u32| {
                    if k < count {
                        get(&dv, k)
                    } else {
                        get(&mv, k - count)
                    }
                };
                put(&mut nd, i, pick(j));
                put(&mut nm, i, pick(j + 1));
            }
            _ => {
                // VZIP: interleave; d gets the low half of the interleaving, m the high half.
                let j = i / 2;
                let x = if i % 2 == 0 { get(&dv, j) } else { get(&mv, j) };
                put(&mut nd, i, x);
                let k = (i + count) / 2;
                let y = if i % 2 == 0 { get(&dv, k) } else { get(&mv, k) };
                put(&mut nm, i, y);
            }
        }
    }
    write(cpu, d, &nd[..usize::from(r)]);
    write(cpu, m, &nm[..usize::from(r)]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu() -> (Cpu, GuestMemory) {
        (Cpu::new(), GuestMemory::new(0x1_0000).unwrap())
    }
    fn f2(a: f32, b: f32) -> u64 {
        (u64::from(b.to_bits()) << 32) | u64::from(a.to_bits())
    }

    #[test]
    fn float_lanes_use_the_standard_fpscr() {
        let (mut c, mut m) = cpu();
        c.fpscr = 0; // NEON ignores this: denormals still flush.
        c.d[1] = f2(1.5, 1e-40);
        c.d[2] = f2(2.0, 1.0);
        let op = Neon::Three {
            op: Bin3::Vmulf,
            size: Size::S32,
            unsigned: false,
            q: false,
            d: 0,
            n: 1,
            m: 2,
        };
        exec(&mut c, &mut m, &op).unwrap();
        assert_eq!(c.d[0], f2(3.0, 0.0));
    }

    #[test]
    fn reciprocal_estimate_and_step() {
        // VRECPE.F32 of 2.0 is 0.4990234375 (0x3EFF8000) on hardware.
        assert_eq!(recip_estimate(0x4000_0000), 0x3EFF_8000);
        assert_eq!(recip_estimate(0x3F80_0000), 0x3F7F_8000); // 1.0 -> 0.998046875
        assert_eq!(recip_estimate(0), 0x7F80_0000);
        // VRECPS: 2 - a*b
        assert_eq!(
            recip_step(u64::from(2.0f32.to_bits()), u64::from(0.5f32.to_bits())),
            u64::from(1.0f32.to_bits())
        );
        assert_eq!(
            recip_step(u64::from(f32::INFINITY.to_bits()), 0),
            u64::from(2.0f32.to_bits())
        );
    }

    #[test]
    fn bitwise_select() {
        let (mut c, mut m) = cpu();
        c.d[0] = 0xFF00_FF00_FF00_FF00; // selector
        c.d[1] = 0x1111_1111_1111_1111;
        c.d[2] = 0x2222_2222_2222_2222;
        let op = Neon::Three {
            op: Bin3::Vbsl,
            size: Size::S8,
            unsigned: false,
            q: false,
            d: 0,
            n: 1,
            m: 2,
        };
        exec(&mut c, &mut m, &op).unwrap();
        assert_eq!(c.d[0], 0x1122_1122_1122_1122);
    }

    #[test]
    fn saturating_add_sets_qc() {
        let (mut c, mut m) = cpu();
        c.d[1] = 0x7F;
        c.d[2] = 0x01;
        let op = Neon::Three {
            op: Bin3::Vqadd,
            size: Size::S8,
            unsigned: false,
            q: false,
            d: 0,
            n: 1,
            m: 2,
        };
        exec(&mut c, &mut m, &op).unwrap();
        assert_eq!(c.d[0] & 0xFF, 0x7F);
        assert!(c.fpscr & FPSCR_QC != 0);
    }

    #[test]
    fn structure_loads() {
        let (mut c, mut m) = cpu();
        for i in 0..32u32 {
            m.write_u8(0x100 + i, i as u8).unwrap();
        }
        c.r[0] = 0x100;
        // VLD2.8 {d0, d1}, [r0]! : de-interleave even/odd bytes.
        let op = Neon::ElemMultiple {
            load: true,
            structure: 2,
            regs: 1,
            inc: 1,
            size: Size::S8,
            d: 0,
            rn: 0,
            rm: 13,
        };
        exec(&mut c, &mut m, &op).unwrap();
        assert_eq!(c.d[0], 0x0E0C_0A08_0604_0200);
        assert_eq!(c.d[1], 0x0F0D_0B09_0705_0301);
        assert_eq!(c.r[0], 0x110);
        // VLD1.32 {d2[]}, [r0] : one word to all lanes.
        let op = Neon::ElemAllLanes {
            structure: 1,
            regs: 1,
            inc: 1,
            size: Size::S32,
            d: 2,
            rn: 0,
            rm: 15,
        };
        exec(&mut c, &mut m, &op).unwrap();
        assert_eq!(c.d[2], 0x1312_1110_1312_1110);
    }

    #[test]
    fn long_and_narrow() {
        let (mut c, mut m) = cpu();
        c.d[4] = 0xFFFF_0002_0001_8000; // u16 lanes 0x8000, 1, 2, 0xFFFF
        c.d[5] = 0x0001_0001_0001_0001;
        // VADDL.U16 q8 (d16, d17), d4, d5
        let op = Neon::Long {
            op: Long3::Vaddl,
            size: Size::S16,
            unsigned: true,
            d: 16,
            n: 4,
            m: 5,
        };
        exec(&mut c, &mut m, &op).unwrap();
        assert_eq!(c.d[16], 0x0000_0002_0000_8001);
        assert_eq!(c.d[17], 0x0001_0000_0000_0003);
        // VMOVN.I32 d0, q8 takes the low halves back.
        let op = Neon::Misc {
            op: Misc2::Vmovn,
            size: Size::S16,
            unsigned: false,
            q: false,
            d: 0,
            m: 16,
        };
        exec(&mut c, &mut m, &op).unwrap();
        assert_eq!(c.d[0], 0x0000_0003_0002_8001);
    }

    #[test]
    fn permutes() {
        let (mut c, mut m) = cpu();
        c.d[0] = 0x0706_0504_0302_0100;
        c.d[1] = 0x1716_1514_1312_1110;
        let zip = Neon::Misc {
            op: Misc2::Vzip,
            size: Size::S8,
            unsigned: false,
            q: false,
            d: 0,
            m: 1,
        };
        exec(&mut c, &mut m, &zip).unwrap();
        assert_eq!(c.d[0], 0x1303_1202_1101_1000);
        assert_eq!(c.d[1], 0x1707_1606_1505_1404);
        // VUZP undoes VZIP.
        let uzp = Neon::Misc {
            op: Misc2::Vuzp,
            size: Size::S8,
            unsigned: false,
            q: false,
            d: 0,
            m: 1,
        };
        exec(&mut c, &mut m, &uzp).unwrap();
        assert_eq!(c.d[0], 0x0706_0504_0302_0100);
        assert_eq!(c.d[1], 0x1716_1514_1312_1110);
        // VTRN.8 swaps the odd elements of d with the even elements of m.
        let trn = Neon::Misc {
            op: Misc2::Vtrn,
            size: Size::S8,
            unsigned: false,
            q: false,
            d: 0,
            m: 1,
        };
        exec(&mut c, &mut m, &trn).unwrap();
        assert_eq!(c.d[0], 0x1606_1404_1202_1000);
        assert_eq!(c.d[1], 0x1707_1505_1303_1101);
    }
}
