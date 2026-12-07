//! VFPv3 scalar instructions (coprocessors 10 and 11) in Thumb-2, ARMv7-A A7.5–A7.9.
//!
//! A 32-bit Thumb VFP instruction, read as `first_halfword << 16 | second_halfword`, has the same
//! field layout as the ARM encoding with `1110` in the condition position, so the fields below
//! are named after the ARM bit positions. Register numbers are the usual trap: a single register
//! is `Vx:X` (the extra bit is the *low* bit), a double is `X:Vx` (the extra bit is the high bit).
//!
//! Instructions outside the scalar set — half-precision and fixed-point conversions, the VFPv4
//! fused forms, 8/16-bit lane moves, VDUP, system registers other than FPSCR — decode as
//! [`Insn::Unsupported`] with their correct size, so generated code traps on them.

use crate::decode::thumb::DecodeError;
use crate::ir::{Insn, Reg, UnsupportedKind, VCvtOp, VOp, VReg, VUnaryOp};

/// Decode a VFP instruction, or `None` when the word is not in the VFP encoding space.
pub fn decode_vfp(
    lo: u16,
    hi: u16,
    address: u32,
    cond: u8,
) -> Option<Result<(Insn, u8), DecodeError>> {
    let w = (u32::from(lo) << 16) | u32::from(hi);
    if w >> 28 != 0xE || (w >> 9) & 0x7 != 0b101 {
        return None;
    }
    let insn = match (w >> 24) & 0xF {
        0xC | 0xD => load_store(w, address, cond),
        0xE if w & 0x10 == 0 => data_processing(w, cond),
        0xE => transfer(w, cond),
        _ => return None,
    };
    Some(insn.map(|insn| (insn, 4)))
}

fn bit(w: u32, n: u32) -> u32 {
    (w >> n) & 1
}

/// `Vx:X` for a single, `X:Vx` for a double, from a 4-bit field at `field` and the extra bit.
fn vreg(w: u32, field: u32, extra: u32, double: bool) -> VReg {
    let v = (w >> field) & 0xF;
    let x = bit(w, extra);
    let n = if double { (x << 4) | v } else { (v << 1) | x };
    VReg { n: n as u8, double }
}

fn vd(w: u32, double: bool) -> VReg {
    vreg(w, 12, 22, double)
}
fn vn(w: u32, double: bool) -> VReg {
    vreg(w, 16, 7, double)
}
fn vm(w: u32, double: bool) -> VReg {
    vreg(w, 0, 5, double)
}

fn unsupported(w: u32) -> Insn {
    Insn::Unsupported {
        word: w,
        kind: UnsupportedKind::Vfp,
    }
}

/// Extension register load/store (A7.6), including the 64-bit core transfers (A7.9).
fn load_store(w: u32, address: u32, cond: u8) -> Result<Insn, DecodeError> {
    let double = bit(w, 8) == 1;
    let rn = Reg(((w >> 16) & 0xF) as u8);
    let (p, u, wb, load) = (bit(w, 24), bit(w, 23), bit(w, 21), bit(w, 20) == 1);

    // 0010x: VMOV between two core registers and a double, or a pair of singles.
    if (w >> 21) & 0xF == 0b0010 {
        if (w >> 4) & 0b1101 != 0b0001 {
            return Err(DecodeError(w));
        }
        let rt = Reg(((w >> 12) & 0xF) as u8);
        let rt2 = rn;
        let m = vm(w, double);
        let bad_pair = !double && m.n == 31;
        if rt == Reg::PC || rt2 == Reg::PC || (load && rt == rt2) || bad_pair {
            return Ok(unsupported(w));
        }
        return Ok(Insn::VMovCorePair {
            to_core: load,
            rt,
            rt2,
            vm: m,
            cond,
        });
    }

    let imm8 = w & 0xFF;
    // P = 1, W = 0: VLDR / VSTR with a word-scaled offset; a PC base is the literal form.
    if p == 1 && wb == 0 {
        let scaled = (imm8 * 4) as i32;
        let mut offset = if u == 1 { scaled } else { -scaled };
        if rn == Reg::PC {
            if !load {
                return Ok(unsupported(w));
            }
            // Align(PC, 4) relative to the instruction's own address.
            offset += 4 - (address & 3) as i32;
        }
        let vd = vd(w, double);
        return Ok(if load {
            Insn::VLoad {
                vd,
                rn,
                offset,
                cond,
            }
        } else {
            Insn::VStore {
                vd,
                rn,
                offset,
                cond,
            }
        });
    }

    // VLDM / VSTM: increment-after (P = 0, U = 1) or decrement-before with writeback.
    if !((p == 0 && u == 1) || (p == 1 && u == 0 && wb == 1)) {
        return Err(DecodeError(w));
    }
    let first = vd(w, double);
    // An odd count with doubles is the deprecated FLDMX/FSTMX.
    if double && imm8 & 1 == 1 {
        return Ok(unsupported(w));
    }
    let count = if double { imm8 / 2 } else { imm8 };
    let limit = if double { 16 } else { 32 };
    if count == 0 || count > limit || u32::from(first.n) + count > 32 || rn == Reg::PC {
        return Ok(unsupported(w));
    }
    Ok(Insn::VTransferMultiple {
        load,
        rn,
        first,
        count: count as u8,
        writeback: wb == 1,
        db: p == 1,
        cond,
    })
}

/// VFP data-processing (A7.5).
fn data_processing(w: u32, cond: u8) -> Result<Insn, DecodeError> {
    let double = bit(w, 8) == 1;
    let (d, n, m) = (vd(w, double), vn(w, double), vm(w, double));
    let op6 = bit(w, 6);
    let arith = |op: VOp| {
        Ok(Insn::VArith {
            op,
            vd: d,
            vn: n,
            vm: m,
            cond,
        })
    };
    // opc1 is bits 23, 21, 20 (bit 22 is D).
    match ((w >> 20) & 0b1011, op6) {
        (0b0000, 0) => arith(VOp::Mla),
        (0b0000, _) => arith(VOp::Mls),
        (0b0001, 0) => arith(VOp::Nmls),
        (0b0001, _) => arith(VOp::Nmla),
        (0b0010, 0) => arith(VOp::Mul),
        (0b0010, _) => arith(VOp::Nmul),
        (0b0011, 0) => arith(VOp::Add),
        (0b0011, _) => arith(VOp::Sub),
        (0b1000, 0) => arith(VOp::Div),
        (0b1011, _) => other(w, cond),
        // VFNMA/VFNMS/VFMA/VFMS are VFPv4; the PS Vita's Cortex-A9 has VFPv3.
        (0b1001 | 0b1010, _) => Ok(unsupported(w)),
        _ => Err(DecodeError(w)),
    }
}

/// The `opc1 = 1x11` group: VMOV immediate/register, VABS, VNEG, VSQRT, VCMP, VCVT.
fn other(w: u32, cond: u8) -> Result<Insn, DecodeError> {
    let double = bit(w, 8) == 1;
    let d = vd(w, double);
    let m = vm(w, double);
    if bit(w, 6) == 0 {
        // VMOV (immediate), VFPExpandImm of imm4H:imm4L. Bits 7..4 are (0)0(0)0.
        if w & 0xF0 != 0 {
            return Err(DecodeError(w));
        }
        let imm8 = (((w >> 16) & 0xF) << 4 | (w & 0xF)) as u8;
        let bits = if double {
            divax_rt::vfp::expand_imm64(imm8)
        } else {
            u64::from(divax_rt::vfp::expand_imm32(imm8))
        };
        return Ok(Insn::VMovImm { vd: d, bits, cond });
    }
    let op7 = bit(w, 7);
    let unary = |op: VUnaryOp| {
        Ok(Insn::VUnary {
            op,
            vd: d,
            vm: m,
            cond,
        })
    };
    let cvt = |op: VCvtOp, vd: VReg, vm: VReg| Ok(Insn::VCvt { op, vd, vm, cond });
    match (w >> 16) & 0xF {
        0b0000 if op7 == 0 => unary(VUnaryOp::Mov),
        0b0000 => unary(VUnaryOp::Abs),
        0b0001 if op7 == 0 => unary(VUnaryOp::Neg),
        0b0001 => unary(VUnaryOp::Sqrt),
        0b0100 => Ok(Insn::VCmp {
            vd: d,
            vm: Some(m),
            cond,
        }),
        0b0101 => {
            if w & 0x2F != 0 {
                return Err(DecodeError(w));
            }
            Ok(Insn::VCmp {
                vd: d,
                vm: None,
                cond,
            })
        }
        // Between precisions: sz names the source.
        0b0111 if op7 == 1 => {
            if double {
                cvt(VCvtOp::F64ToF32, vd(w, false), m)
            } else {
                cvt(VCvtOp::F32ToF64, vd(w, true), m)
            }
        }
        // Integer to float: the source is always a single register.
        0b1000 => cvt(VCvtOp::FromInt { signed: op7 == 1 }, d, vm(w, false)),
        // Float to integer: the destination is always a single register. Bit 16 = signed,
        // bit 7 = round toward zero (VCVT) rather than by FPSCR (VCVTR).
        0b1100 | 0b1101 => cvt(
            VCvtOp::ToInt {
                signed: bit(w, 16) == 1,
                round_zero: op7 == 1,
            },
            vd(w, false),
            m,
        ),
        // VCVTB/VCVTT: half precision in the bottom (T = bit 7 clear) or top half of a single;
        // only single precision (sz = 0) is defined in VFPv3.
        0b0010 if !double => cvt(VCvtOp::HalfToF32 { top: op7 == 1 }, d, m),
        0b0011 if !double => cvt(VCvtOp::F32ToHalf { top: op7 == 1 }, d, m),
        0b0010 | 0b0011 => Err(DecodeError(w)),
        // The fixed-point VCVTs.
        0b1010 | 0b1011 | 0b1110 | 0b1111 => Ok(unsupported(w)),
        _ => Err(DecodeError(w)),
    }
}

/// 8, 16 and 32-bit transfers between core and extension registers (A7.8).
fn transfer(w: u32, cond: u8) -> Result<Insn, DecodeError> {
    let to_core = bit(w, 20) == 1;
    let c = bit(w, 8);
    let a = (w >> 21) & 0x7;
    let rt = Reg(((w >> 12) & 0xF) as u8);
    match (c, a) {
        // VMOV between a core register and a single.
        (0, 0b000) => {
            if rt == Reg::PC {
                return Ok(unsupported(w));
            }
            Ok(Insn::VMovCore {
                to_core,
                rt,
                sn: vn(w, false).n,
                cond,
            })
        }
        // VMSR / VMRS. Only FPSCR (reg 0001) is a user-mode register.
        (0, 0b111) => {
            if (w >> 16) & 0xF != 0b0001 {
                return Ok(unsupported(w));
            }
            if to_core {
                Ok(Insn::Vmrs { rt, cond })
            } else if rt == Reg::PC {
                Ok(unsupported(w))
            } else {
                Ok(Insn::Vmsr { rt, cond })
            }
        }
        // VMOV.32 between a core register and a scalar d`n`[x]: opc1 = bits 22..21 (0x for a
        // word lane, bit 21 = x), opc2 = bits 6..5 = 00, bit 23 clear (set is VDUP, or U when
        // reading, which a word lane does not have).
        (1, _) if (w >> 22) & 1 == 0 && (w >> 5) & 0x3 == 0 && w & 0xF == 0 && bit(w, 23) == 0 => {
            if rt == Reg::PC {
                return Ok(unsupported(w));
            }
            let dn = (bit(w, 7) << 4) | ((w >> 16) & 0xF);
            Ok(Insn::VMovLane {
                to_core,
                rt,
                dn: dn as u8,
                lane: bit(w, 21) as u8,
                cond,
            })
        }
        // VDUP (core register) and the 8/16-bit lane moves.
        (1, _) => Ok(neon_transfer(w, cond).unwrap_or_else(|| unsupported(w))),
        _ => Err(DecodeError(w)),
    }
}

/// VDUP from a core register, and VMOV between a core register and an 8- or 16-bit scalar
/// (A7.8). `None` for encodings that are undefined or UNPREDICTABLE.
fn neon_transfer(w: u32, cond: u8) -> Option<Insn> {
    use divax_rt::neon::{Neon, Size};
    let to_core = bit(w, 20) == 1;
    let rt = ((w >> 12) & 0xF) as u8;
    let d = ((bit(w, 7) << 4) | ((w >> 16) & 0xF)) as u8;
    // Bits 3..0 are (0) in every form here, and bit 6 too for VDUP.
    if rt == 15 || w & 0xF != 0 {
        return None;
    }
    if !to_core && bit(w, 23) == 1 {
        if bit(w, 6) != 0 {
            return None;
        }
        let size = match (bit(w, 22), bit(w, 5)) {
            (0, 0) => Size::S32,
            (0, 1) => Size::S16,
            (1, 0) => Size::S8,
            _ => return None,
        };
        let q = bit(w, 21) == 1;
        if q && d & 1 == 1 {
            return None;
        }
        return Some(Insn::Neon {
            op: Neon::DupCore { size, q, d, rt },
            cond,
        });
    }
    let opc1 = (w >> 21) & 3;
    let opc2 = (w >> 5) & 3;
    let (size, index) = if opc1 & 2 != 0 {
        (Size::S8, ((opc1 & 1) << 2) | opc2)
    } else if opc2 & 1 != 0 {
        (Size::S16, ((opc1 & 1) << 1) | (opc2 >> 1))
    } else {
        return None; // the 32-bit form is VMovLane
    };
    Some(Insn::Neon {
        op: Neon::LaneMove {
            to_core,
            unsigned: bit(w, 23) == 1,
            size,
            d,
            index: index as u8,
            rt,
        },
        cond,
    })
}
