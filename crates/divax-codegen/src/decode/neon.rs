//! Advanced SIMD (NEON) in Thumb-2, ARMv7-A A7.4 (data processing) and A7.7 (element and
//! structure load/store).
//!
//! Thumb `111U 1111 xxxx xxxx` is the ARM data-processing word `1111 001U xxxx xxxx`, and Thumb
//! `1111 1001 xxx0` is the ARM load/store word `1111 0100 xxx0`, with the low 24 bits identical.
//! The functions below convert to the ARM layout and decode from the manual's tables. Forms
//! without semantics yet (saturating shifts and doubling multiplies, half precision, fixed-point
//! conversion, VRSQRTE) decode as [`Insn::Unsupported`] so generated code traps on them.

use crate::decode::thumb::DecodeError;
use crate::ir::{Insn, UnsupportedKind};
use divax_rt::neon::{Bin3, ImmOp, Long3, Misc2, Neon, ScOp, ShOp, Size};

/// Decode an Advanced SIMD instruction, or `None` when the word is not in that space.
pub fn decode_neon(lo: u16, hi: u16, cond: u8) -> Option<Result<(Insn, u8), DecodeError>> {
    let (lo, hi) = (u32::from(lo), u32::from(hi));
    let (arm, data) = if lo & 0xEF00 == 0xEF00 {
        let u = (lo >> 12) & 1;
        (0xF200_0000 | (u << 24) | ((lo & 0xFF) << 16) | hi, true)
    } else if lo & 0xFF10 == 0xF900 {
        (0xF400_0000 | ((lo & 0xFF) << 16) | hi, false)
    } else {
        return None;
    };
    let thumb_word = (lo << 16) | hi;
    let result = if data {
        data_processing(arm)
    } else {
        load_store(arm)
    };
    Some(match result {
        Ok(Some(op)) => Ok((Insn::Neon { op, cond }, 4)),
        Ok(None) => Ok((
            Insn::Unsupported {
                word: thumb_word,
                kind: UnsupportedKind::Vfp,
            },
            4,
        )),
        Err(()) => Err(DecodeError(thumb_word)),
    })
}

/// `Ok(Some)`: translated; `Ok(None)`: a valid encoding without semantics yet; `Err`: undefined.
type Decoded = Result<Option<Neon>, ()>;

fn bit(w: u32, n: u32) -> u32 {
    (w >> n) & 1
}
fn field(w: u32, lo: u32, len: u32) -> u32 {
    (w >> lo) & ((1 << len) - 1)
}
fn reg_d(w: u32) -> u8 {
    ((bit(w, 22) << 4) | field(w, 12, 4)) as u8
}
fn reg_n(w: u32) -> u8 {
    ((bit(w, 7) << 4) | field(w, 16, 4)) as u8
}
fn reg_m(w: u32) -> u8 {
    ((bit(w, 5) << 4) | field(w, 0, 4)) as u8
}

/// A quadword operand must be an even d-register.
fn q_ok(q: bool, regs: &[u8]) -> bool {
    !q || regs.iter().all(|r| r & 1 == 0)
}

fn data_processing(w: u32) -> Decoded {
    let u = bit(w, 24);
    let a = field(w, 19, 5);
    let b = field(w, 8, 4);
    let c = field(w, 4, 4);
    if a & 0b10000 == 0 {
        return three_same(w);
    }
    if a & 0b10111 == 0b10000 && c & 0b1001 == 0b0001 {
        return one_register_immediate(w);
    }
    if c & 0b0001 == 0b0001 {
        return two_registers_shift(w);
    }
    if a & 0b10110 != 0b10110 {
        return if c & 0b0101 == 0 {
            three_different(w)
        } else if c & 0b0101 == 0b0100 {
            two_registers_scalar(w)
        } else {
            Err(())
        };
    }
    // A = 1x11x
    if u == 0 {
        return if c & 1 == 0 { vext(w) } else { Err(()) };
    }
    if b & 0b1000 == 0 && c & 1 == 0 {
        return two_registers_misc(w);
    }
    if b & 0b1100 == 0b1000 && c & 1 == 0 {
        // VTBL / VTBX
        let len = (field(w, 8, 2) + 1) as u8;
        let n = reg_n(w);
        if u32::from(n) + u32::from(len) > 32 {
            return Err(());
        }
        return Ok(Some(Neon::Tbl {
            extension: bit(w, 6) == 1,
            d: reg_d(w),
            n,
            len,
            m: reg_m(w),
        }));
    }
    if b == 0b1100 && c & 0b1001 == 0 {
        // VDUP (scalar)
        let imm4 = field(w, 16, 4);
        let (size, index) = if imm4 & 1 == 1 {
            (Size::S8, imm4 >> 1)
        } else if imm4 & 3 == 2 {
            (Size::S16, imm4 >> 2)
        } else if imm4 & 7 == 4 {
            (Size::S32, imm4 >> 3)
        } else {
            return Err(());
        };
        let q = bit(w, 6) == 1;
        if !q_ok(q, &[reg_d(w)]) {
            return Err(());
        }
        return Ok(Some(Neon::DupScalar {
            size,
            q,
            d: reg_d(w),
            m: reg_m(w),
            index: index as u8,
        }));
    }
    Err(())
}

fn three_same(w: u32) -> Decoded {
    use Bin3::*;
    let u = bit(w, 24) == 1;
    let a = field(w, 8, 4);
    let b = bit(w, 4);
    let c = field(w, 20, 2);
    let q = bit(w, 6) == 1;
    let (d, n, m) = (reg_d(w), reg_n(w), reg_m(w));
    if !q_ok(q, &[d, n, m]) {
        return Err(());
    }
    let size = Size::from_bits(c);
    let float = |op: Bin3| (op, Size::S32, false);
    let (op, size, unsigned) = match (a, b) {
        (0b0000, 0) => (Vhadd, size, u),
        (0b0000, _) => (Vqadd, size, u),
        (0b0001, 0) => (Vrhadd, size, u),
        (0b0001, _) => {
            let op = match (u, c) {
                (false, 0) => Vand,
                (false, 1) => Vbic,
                (false, 2) => Vorr,
                (false, _) => Vorn,
                (true, 0) => Veor,
                (true, 1) => Vbsl,
                (true, 2) => Vbit,
                (true, _) => Vbif,
            };
            (op, Size::S64, false)
        }
        (0b0010, 0) => (Vhsub, size, u),
        (0b0010, _) => (Vqsub, size, u),
        (0b0011, 0) => (Vcgt, size, u),
        (0b0011, _) => (Vcge, size, u),
        (0b0100, 0) => (Vshl, size, u),
        (0b0101, 0) => (Vrshl, size, u),
        (0b0100 | 0b0101, _) => return Ok(None), // VQSHL / VQRSHL (register)
        (0b0110, 0) => (Vmax, size, u),
        (0b0110, _) => (Vmin, size, u),
        (0b0111, 0) => (Vabd, size, u),
        (0b0111, _) => (Vaba, size, u),
        (0b1000, 0) => (if u { Vsub } else { Vadd }, size, false),
        (0b1000, _) => (if u { Vceq } else { Vtst }, size, false),
        (0b1001, 0) => (if u { Vmls } else { Vmla }, size, false),
        (0b1001, _) if u => {
            if c != 0 {
                return Err(());
            }
            (Vmulp, size, false)
        }
        (0b1001, _) => (Vmul, size, false),
        (0b1010, _) => {
            if q {
                return Err(());
            }
            (if b == 0 { Vpmax } else { Vpmin }, size, u)
        }
        (0b1011, 0) => {
            if c == 0 || c == 3 {
                return Err(());
            }
            (if u { Vqrdmulh } else { Vqdmulh }, size, false)
        }
        (0b1011, _) => {
            if u || q {
                return Err(());
            }
            (Vpadd, size, false)
        }
        _ => {
            // Single-precision forms: bit 20 (sz) must be clear.
            if c & 1 == 1 {
                return Err(());
            }
            let hi = c & 2 != 0;
            match (a, b, u, hi) {
                (0b1101, 0, false, false) => float(Vaddf),
                (0b1101, 0, false, true) => float(Vsubf),
                (0b1101, 0, true, false) => float(Vpaddf),
                (0b1101, 0, true, true) => float(Vabdf),
                (0b1101, 1, false, false) => float(Vmlaf),
                (0b1101, 1, false, true) => float(Vmlsf),
                (0b1101, 1, true, false) => float(Vmulf),
                (0b1110, 0, false, false) => float(Vceqf),
                (0b1110, 0, true, false) => float(Vcgef),
                (0b1110, 0, true, true) => float(Vcgtf),
                (0b1110, 1, true, false) => float(Vacgef),
                (0b1110, 1, true, true) => float(Vacgtf),
                (0b1111, 0, false, false) => float(Vmaxf),
                (0b1111, 0, false, true) => float(Vminf),
                (0b1111, 0, true, false) => float(Vpmaxf),
                (0b1111, 0, true, true) => float(Vpminf),
                (0b1111, 1, false, false) => float(Vrecpsf),
                (0b1111, 1, false, true) => float(Vrsqrtsf),
                _ => return Err(()),
            }
        }
    };
    if matches!(op, Vpaddf | Vpmaxf | Vpminf) && q {
        return Err(());
    }
    // 64-bit elements exist only for the add/subtract and shift families.
    let allows_64 = matches!(op, Vqadd | Vqsub | Vadd | Vsub | Vshl | Vrshl)
        || matches!(op, Vand | Vbic | Vorr | Vorn | Veor | Vbsl | Vbit | Vbif);
    if size == Size::S64 && !allows_64 {
        return Err(());
    }
    Ok(Some(Neon::Three {
        op,
        size,
        unsigned,
        q,
        d,
        n,
        m,
    }))
}

/// `AdvSIMDExpandImm(op, cmode, imm8)`.
fn expand_imm(op: u32, cmode: u32, imm8: u32) -> Option<u64> {
    let imm = u64::from(imm8);
    let rep32 = |x: u64| x | (x << 32);
    let rep16 = |x: u64| x | (x << 16) | (x << 32) | (x << 48);
    Some(match cmode >> 1 {
        0b000 => rep32(imm),
        0b001 => rep32(imm << 8),
        0b010 => rep32(imm << 16),
        0b011 => rep32(imm << 24),
        0b100 => rep16(imm),
        0b101 => rep16(imm << 8),
        0b110 => {
            if cmode & 1 == 0 {
                rep32((imm << 8) | 0xFF)
            } else {
                rep32((imm << 16) | 0xFFFF)
            }
        }
        _ => {
            if cmode & 1 == 0 {
                if op == 0 {
                    imm * 0x0101_0101_0101_0101
                } else {
                    (0..8).fold(0u64, |v, i| {
                        if (imm >> i) & 1 == 1 {
                            v | (0xFF << (i * 8))
                        } else {
                            v
                        }
                    })
                }
            } else if op == 0 {
                rep32(u64::from(divax_rt::vfp::expand_imm32(imm8 as u8)))
            } else {
                return None;
            }
        }
    })
}

fn one_register_immediate(w: u32) -> Decoded {
    let imm8 = (bit(w, 24) << 7) | (field(w, 16, 3) << 4) | field(w, 0, 4);
    let cmode = field(w, 8, 4);
    let op = bit(w, 5);
    let q = bit(w, 6) == 1;
    let d = reg_d(w);
    if !q_ok(q, &[d]) {
        return Err(());
    }
    let value = expand_imm(op, cmode, imm8).ok_or(())?;
    let kind = match (op, cmode) {
        (0, c) if c & 0b1001 == 0b0001 || c & 0b1101 == 0b1001 => ImmOp::ImmOrr,
        (0, _) => ImmOp::ImmMov,
        (1, c) if c & 0b1001 == 0b0001 || c & 0b1101 == 0b1001 => ImmOp::ImmBic,
        (1, 0b1110) => ImmOp::ImmMov,
        (1, _) => ImmOp::ImmMvn,
        _ => unreachable!("op is one bit"),
    };
    // VMVN's value is the complement of the expanded immediate; ORR/BIC use it as is.
    Ok(Some(Neon::Imm {
        op: kind,
        q,
        d,
        value,
    }))
}

fn two_registers_shift(w: u32) -> Decoded {
    let u = bit(w, 24) == 1;
    let a = field(w, 8, 4);
    let l = bit(w, 7);
    let q = bit(w, 6) == 1;
    let imm6 = field(w, 16, 6);
    let (d, m) = (reg_d(w), reg_m(w));
    let (size, esize) = if l == 1 {
        (Size::S64, 64)
    } else if imm6 & 0b100000 != 0 {
        (Size::S32, 32)
    } else if imm6 & 0b010000 != 0 {
        (Size::S16, 16)
    } else if imm6 & 0b001000 != 0 {
        (Size::S8, 8)
    } else {
        return Err(());
    };
    let right = if l == 1 { 64 - imm6 } else { 2 * esize - imm6 };
    let left = if l == 1 { imm6 } else { imm6 - esize };
    let plain = |op: ShOp, shift: u32| -> Decoded {
        if !q_ok(q, &[d, m]) {
            return Err(());
        }
        Ok(Some(Neon::Shift {
            op,
            size,
            unsigned: u,
            q,
            d,
            m,
            shift: shift as u8,
        }))
    };
    match a {
        0b0000 => plain(ShOp::Vshr, right),
        0b0001 => plain(ShOp::Vsra, right),
        0b0010 => plain(ShOp::Vrshr, right),
        0b0011 => plain(ShOp::Vrsra, right),
        0b0100 if u => plain(ShOp::Vsri, right),
        0b0101 => plain(if u { ShOp::Vsli } else { ShOp::VshlImm }, left),
        0b0110 | 0b0111 | 0b1001 => Ok(None), // VQSHL{U} (immediate), VQ{R}SHRN
        0b1000 if !u && l == 0 => {
            // VSHRN / VRSHRN (bit 6 selects rounding): Q m to D d. The size implied by imm6 is
            // the narrow element, and the right-shift amount is computed against it.
            if m & 1 == 1 {
                return Err(());
            }
            Ok(Some(Neon::Shift {
                op: if q { ShOp::Vrshrn } else { ShOp::Vshrn },
                size,
                unsigned: false,
                q: false,
                d,
                m,
                shift: right as u8,
            }))
        }
        0b1000 => Ok(None), // VQSHRUN / VQRSHRUN
        0b1010 if l == 0 && !q => {
            // VSHLL / VMOVL: D m to Q d, the encoded size is the narrow element.
            if d & 1 == 1 {
                return Err(());
            }
            Ok(Some(Neon::Shift {
                op: ShOp::Vshll,
                size,
                unsigned: u,
                q: false,
                d,
                m,
                shift: left as u8,
            }))
        }
        0b1110 | 0b1111 if l == 0 => Ok(None), // VCVT fixed point
        _ => Err(()),
    }
}

fn three_different(w: u32) -> Decoded {
    use Long3::*;
    let u = bit(w, 24) == 1;
    let a = field(w, 8, 4);
    let size = Size::from_bits(field(w, 20, 2));
    let (d, n, m) = (reg_d(w), reg_n(w), reg_m(w));
    let op = match a {
        0b0000 => Vaddl,
        0b0001 => Vaddw,
        0b0010 => Vsubl,
        0b0011 => Vsubw,
        0b0100 => {
            if u {
                Vraddhn
            } else {
                Vaddhn
            }
        }
        0b0101 => Vabal,
        0b0110 => {
            if u {
                Vrsubhn
            } else {
                Vsubhn
            }
        }
        0b0111 => Vabdl,
        0b1000 => Vmlal,
        0b1010 => Vmlsl,
        0b1100 => Vmull,
        0b1110 => {
            if u || size != Size::S8 {
                return Err(());
            }
            Vmullp
        }
        0b1001 | 0b1011 | 0b1101 => return Ok(None), // VQDMLAL / VQDMLSL / VQDMULL
        _ => return Err(()),
    };
    let narrow_out = matches!(op, Vaddhn | Vraddhn | Vsubhn | Vrsubhn);
    let ok = if narrow_out {
        n & 1 == 0 && m & 1 == 0
    } else {
        d & 1 == 0 && (!matches!(op, Vaddw | Vsubw) || n & 1 == 0)
    };
    if !ok {
        return Err(());
    }
    // `size` is the narrow element: the output of VADDHN & co., the inputs of the rest.
    Ok(Some(Neon::Long {
        op,
        size,
        unsigned: u,
        d,
        n,
        m,
    }))
}

fn two_registers_scalar(w: u32) -> Decoded {
    use ScOp::*;
    let bit24 = bit(w, 24) == 1;
    let a = field(w, 8, 4);
    let size = Size::from_bits(field(w, 20, 2));
    let (d, n) = (reg_d(w), reg_n(w));
    let (m, index) = match size {
        Size::S16 => (field(w, 0, 3) as u8, ((bit(w, 5) << 1) | bit(w, 3)) as u8),
        Size::S32 => (field(w, 0, 4) as u8, bit(w, 5) as u8),
        _ => return Err(()),
    };
    let float = a & 1 == 1;
    let (op, long) = match a {
        0b0000 => (ScMla, false),
        0b0001 => (ScMlaf, false),
        0b0100 => (ScMls, false),
        0b0101 => (ScMlsf, false),
        0b1000 => (ScMul, false),
        0b1001 => (ScMulf, false),
        0b0010 => (ScMlal, true),
        0b0110 => (ScMlsl, true),
        0b1010 => (ScMull, true),
        0b0011 | 0b0111 | 0b1011 | 0b1100 | 0b1101 => return Ok(None),
        _ => return Err(()),
    };
    if float && size != Size::S32 {
        return Err(());
    }
    // For the plain forms bit 24 is Q; for the long forms it is U.
    let (q, unsigned) = if long { (false, bit24) } else { (bit24, false) };
    let ok = if long { d & 1 == 0 } else { q_ok(q, &[d, n]) };
    if !ok {
        return Err(());
    }
    Ok(Some(Neon::Scalar {
        op,
        size,
        unsigned,
        q,
        d,
        n,
        m,
        index,
    }))
}

fn vext(w: u32) -> Decoded {
    let q = bit(w, 6) == 1;
    let imm = field(w, 8, 4);
    let (d, n, m) = (reg_d(w), reg_n(w), reg_m(w));
    if (!q && imm > 7) || !q_ok(q, &[d, n, m]) {
        return Err(());
    }
    Ok(Some(Neon::Ext {
        q,
        d,
        n,
        m,
        imm: imm as u8,
    }))
}

fn two_registers_misc(w: u32) -> Decoded {
    use Misc2::*;
    let size_bits = field(w, 18, 2);
    let size = Size::from_bits(size_bits);
    let a = field(w, 16, 2);
    let b = field(w, 6, 5); // includes Q in bit 0
    let q = bit(w, 6) == 1;
    let (d, m) = (reg_d(w), reg_m(w));
    let op7 = bit(w, 7) == 1;
    let plain = |op: Misc2, unsigned: bool| -> Decoded {
        if !q_ok(q, &[d, m]) {
            return Err(());
        }
        Ok(Some(Neon::Misc {
            op,
            size,
            unsigned,
            q,
            d,
            m,
        }))
    };
    match a {
        0b00 => match b >> 1 {
            0b0000 => {
                if size_bits < 3 {
                    plain(Vrev64, false)
                } else {
                    Err(())
                }
            }
            0b0001 => {
                if size_bits < 2 {
                    plain(Vrev32, false)
                } else {
                    Err(())
                }
            }
            0b0010 => {
                if size_bits < 1 {
                    plain(Vrev16, false)
                } else {
                    Err(())
                }
            }
            0b0100 | 0b0101 => {
                if size_bits < 3 {
                    plain(Vpaddl, op7)
                } else {
                    Err(())
                }
            }
            0b1000 => plain(Vcls, false),
            0b1001 => plain(Vclz, false),
            0b1010 => {
                if size_bits == 0 {
                    plain(Vcnt, false)
                } else {
                    Err(())
                }
            }
            0b1011 => {
                if size_bits == 0 {
                    plain(Vmvn, false)
                } else {
                    Err(())
                }
            }
            0b1100 | 0b1101 => {
                if size_bits < 3 {
                    plain(Vpadal, op7)
                } else {
                    Err(())
                }
            }
            0b1110 => plain(Vqabs, false),
            0b1111 => plain(Vqneg, false),
            _ => Err(()),
        },
        0b01 => {
            let f = bit(w, 10) == 1;
            if f && size != Size::S32 || size == Size::S64 {
                return Err(());
            }
            let op = match (field(w, 7, 3), f) {
                (0b000, false) => VcgtZ,
                (0b001, false) => VcgeZ,
                (0b010, false) => VceqZ,
                (0b011, false) => VcleZ,
                (0b100, false) => VcltZ,
                (0b110, false) => Vabs,
                (0b111, false) => Vneg,
                (0b000, true) => VcgtZf,
                (0b001, true) => VcgeZf,
                (0b010, true) => VceqZf,
                (0b011, true) => VcleZf,
                (0b100, true) => VcltZf,
                (0b110, true) => Vabsf,
                (0b111, true) => Vnegf,
                _ => return Err(()),
            };
            plain(op, false)
        }
        0b10 => match b {
            0b00000 | 0b00001 => plain(Vswp, false),
            0b00010 | 0b00011 => plain(Vtrn, false),
            0b00100 | 0b00101 => plain(Vuzp, false),
            0b00110 | 0b00111 => plain(Vzip, false),
            0b01000..=0b01011 => {
                // VMOVN / VQMOVUN / VQMOVN: Q m to D d; the encoded size is the narrow element.
                if m & 1 == 1 || size == Size::S64 {
                    return Err(());
                }
                let (op, unsigned) = match field(w, 6, 2) {
                    0b00 => (Vmovn, false),
                    0b01 => (Vqmovun, false),
                    0b10 => (Vqmovn, false),
                    _ => (Vqmovn, true),
                };
                Ok(Some(Neon::Misc {
                    op,
                    size,
                    unsigned,
                    q: false,
                    d,
                    m,
                }))
            }
            0b01100 => {
                if d & 1 == 1 || size == Size::S64 {
                    return Err(());
                }
                Ok(Some(Neon::Misc {
                    op: VshllMax,
                    size,
                    unsigned: false,
                    q: false,
                    d,
                    m,
                }))
            }
            0b11000 | 0b11100 => Ok(None), // VCVT half precision
            _ => Err(()),
        },
        _ => {
            if size != Size::S32 {
                return Err(());
            }
            match b >> 1 {
                0b1000 | 0b1010 => plain(if bit(w, 8) == 1 { Vrecpef } else { Vrecpeu }, false),
                0b1001 | 0b1011 => Ok(None), // VRSQRTE
                0b1100..=0b1111 => {
                    let op = match field(w, 7, 2) {
                        0b00 => VcvtFs,
                        0b01 => VcvtFu,
                        0b10 => VcvtSf,
                        _ => VcvtUf,
                    };
                    plain(op, false)
                }
                _ => Err(()),
            }
        }
    }
}

/// Element and structure load/store (A7.7).
fn load_store(w: u32) -> Decoded {
    let load = bit(w, 21) == 1;
    let rn = field(w, 16, 4) as u8;
    let rm = field(w, 0, 4) as u8;
    let d = reg_d(w);
    if rn == 15 {
        return Ok(None); // UNPREDICTABLE
    }
    if bit(w, 23) == 0 {
        let size = Size::from_bits(field(w, 6, 2));
        let (structure, regs, inc) = match field(w, 8, 4) {
            0b0111 => (1, 1, 1),
            0b1010 => (1, 2, 1),
            0b0110 => (1, 3, 1),
            0b0010 => (1, 4, 1),
            0b1000 => (2, 1, 1),
            0b1001 => (2, 1, 2),
            0b0011 => (2, 2, 2),
            0b0100 => (3, 1, 1),
            0b0101 => (3, 1, 2),
            0b0000 => (4, 1, 1),
            0b0001 => (4, 1, 2),
            _ => return Err(()),
        };
        if structure > 1 && size == Size::S64 {
            return Err(());
        }
        // Alignment encodings the manual makes UNDEFINED for each form.
        let align = field(w, 4, 2);
        let bad_align = match (structure, regs) {
            (1, 1) | (1, 3) | (3, _) => align & 2 != 0,
            (1, 2) => align == 3,
            (2, 1) => align == 3,
            _ => false,
        };
        if bad_align {
            return Err(());
        }
        let last = u32::from(d) + (regs - 1) + (structure - 1) * inc;
        if last > 31 {
            return Ok(None);
        }
        return Ok(Some(Neon::ElemMultiple {
            load,
            structure: structure as u8,
            regs: regs as u8,
            inc: inc as u8,
            size,
            d,
            rn,
            rm,
        }));
    }
    let structure = field(w, 8, 2) + 1;
    let size_bits = field(w, 10, 2);
    if size_bits == 3 {
        // To all lanes (load only).
        if !load {
            return Err(());
        }
        let t = bit(w, 5);
        let mut size_all = field(w, 6, 2);
        if size_all == 3 {
            // Only VLD4 has the 32-bit, 128-bit-aligned form, and it needs a = 1.
            if structure != 4 || bit(w, 4) == 0 {
                return Err(());
            }
            size_all = 2;
        }
        // VLD3 (all lanes) has no alignment; VLD1 with 8-bit elements cannot be aligned.
        if (structure == 3 && bit(w, 4) == 1) || (structure == 1 && size_all == 0 && bit(w, 4) == 1)
        {
            return Err(());
        }
        let (regs, inc) = if structure == 1 {
            (t + 1, 1)
        } else {
            (1, t + 1)
        };
        if u32::from(d) + (regs - 1) + (structure - 1) * inc > 31 {
            return Ok(None);
        }
        return Ok(Some(Neon::ElemAllLanes {
            structure: structure as u8,
            regs: regs as u8,
            inc: inc as u8,
            size: Size::from_bits(size_all),
            d,
            rn,
            rm,
        }));
    }
    let size = Size::from_bits(size_bits);
    let ia = field(w, 4, 4);
    // index_align values the manual makes UNDEFINED, per structure size and element size.
    let bad = match (structure, size) {
        (1, Size::S8) => ia & 1 != 0,
        (1, Size::S16) => ia & 2 != 0,
        (1, _) => ia & 4 != 0 || !(ia & 3 == 0 || ia & 3 == 3),
        (2, Size::S32) => ia & 2 != 0,
        (3, Size::S32) => ia & 3 != 0,
        (3, _) => ia & 1 != 0,
        (4, Size::S32) => ia & 3 == 3,
        _ => false,
    };
    if bad {
        return Err(());
    }
    let (index, inc) = match size {
        Size::S8 => (ia >> 1, 1),
        Size::S16 => (ia >> 2, if ia & 2 == 0 { 1 } else { 2 }),
        _ => (ia >> 3, if ia & 4 == 0 { 1 } else { 2 }),
    };
    let inc = if structure == 1 { 1 } else { inc };
    if u32::from(d) + (structure - 1) * inc > 31 {
        return Ok(None);
    }
    Ok(Some(Neon::ElemLane {
        load,
        structure: structure as u8,
        inc: inc as u8,
        size,
        index: index as u8,
        d,
        rn,
        rm,
    }))
}
