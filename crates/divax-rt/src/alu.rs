//! Integer ALU semantics shared by the IR executor and by generated guest code.
//!
//! There is exactly one definition of what an ARM data-processing instruction computes, and it is
//! this module: `divax-codegen`'s executor calls it while interpreting IR, and the Rust that
//! `divax-codegen` emits calls the same functions. The two can therefore not drift apart, and the
//! independent reference interpreter in `divax-codegen::interp` checks this one implementation.
//!
//! Each function follows the ARMv7-A pseudocode it is named after (A2.2.1 and A8.4.3).

use crate::Cpu;

/// Shift type, as in the manual's `SRType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftType {
    Lsl,
    Lsr,
    Asr,
    Ror,
    Rrx,
}

/// `Shift_C(value, type, amount, carry_in)`.
///
/// `amount` is the architectural amount: an immediate shift has already had its encoding decoded
/// (LSR/ASR #0 encode 32), and a register shift passes `Rs[7:0]`, which may be anything up to 255.
/// The carry is `None` when the shifter leaves C alone, which is exactly when `amount` is zero
/// (RRX always produces one).
#[inline]
pub fn shift_c(value: u32, ty: ShiftType, amount: u32, carry_in: bool) -> (u32, Option<bool>) {
    if ty == ShiftType::Rrx {
        return (
            (value >> 1) | (u32::from(carry_in) << 31),
            Some(value & 1 != 0),
        );
    }
    if amount == 0 {
        return (value, None);
    }
    match ty {
        ShiftType::Lsl => match amount {
            1..=31 => (value << amount, Some((value >> (32 - amount)) & 1 != 0)),
            32 => (0, Some(value & 1 != 0)),
            _ => (0, Some(false)),
        },
        ShiftType::Lsr => match amount {
            1..=31 => (value >> amount, Some((value >> (amount - 1)) & 1 != 0)),
            32 => (0, Some(value & 0x8000_0000 != 0)),
            _ => (0, Some(false)),
        },
        ShiftType::Asr => {
            // Every amount from 32 up fills with the sign bit and shifts it out into C.
            let n = amount.min(32);
            let result = if n == 32 {
                ((value as i32) >> 31) as u32
            } else {
                ((value as i32) >> n) as u32
            };
            (result, Some((value >> (n - 1)) & 1 != 0))
        }
        ShiftType::Ror => {
            let result = value.rotate_right(amount % 32);
            (result, Some(result & 0x8000_0000 != 0))
        }
        ShiftType::Rrx => unreachable!("handled above"),
    }
}

/// `AddWithCarry(x, y, carry_in)`: the result, the carry out and the signed overflow.
#[inline]
pub fn add_with_carry(x: u32, y: u32, carry_in: bool) -> (u32, bool, bool) {
    let (partial, c1) = x.overflowing_add(y);
    let (result, c2) = partial.overflowing_add(u32::from(carry_in));
    // Overflow: both operands have the same sign and the result's sign differs.
    let overflow = (!(x ^ y) & (x ^ result)) & 0x8000_0000 != 0;
    (result, c1 || c2, overflow)
}

/// The data-processing operations, after the IR has resolved its operand forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    And,
    Eor,
    Orr,
    Orn,
    Bic,
    Mov,
    Mvn,
    Add,
    Adc,
    Sub,
    Sbc,
    Rsb,
    Rsc,
}

impl Op {
    /// Logical operations take C from the shifter and leave V alone.
    #[inline]
    pub fn is_logical(self) -> bool {
        matches!(
            self,
            Op::And | Op::Eor | Op::Orr | Op::Orn | Op::Bic | Op::Mov | Op::Mvn
        )
    }
}

/// A result and the flags it would set. `c`/`v` are `None` when the operation leaves them alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Output {
    pub value: u32,
    pub c: Option<bool>,
    pub v: Option<bool>,
}

/// Compute `a op b`. `carry` is the current C flag; `shifter_carry` is what the shifter produced
/// for `b` (only logical operations use it).
#[inline]
pub fn alu(op: Op, a: u32, b: u32, carry: bool, shifter_carry: Option<bool>) -> Output {
    let logic = |value| Output {
        value,
        c: shifter_carry,
        v: None,
    };
    let arith = |(value, c, v): (u32, bool, bool)| Output {
        value,
        c: Some(c),
        v: Some(v),
    };
    match op {
        Op::And => logic(a & b),
        Op::Eor => logic(a ^ b),
        Op::Orr => logic(a | b),
        Op::Orn => logic(a | !b),
        Op::Bic => logic(a & !b),
        Op::Mov => logic(b),
        Op::Mvn => logic(!b),
        Op::Add => arith(add_with_carry(a, b, false)),
        Op::Adc => arith(add_with_carry(a, b, carry)),
        Op::Sub => arith(add_with_carry(a, !b, true)),
        Op::Sbc => arith(add_with_carry(a, !b, carry)),
        Op::Rsb => arith(add_with_carry(!a, b, true)),
        Op::Rsc => arith(add_with_carry(!a, b, carry)),
    }
}

impl Cpu {
    /// Apply an [`Output`]'s flags: N and Z from the value, C and V where the operation set them.
    #[inline]
    pub fn set_flags(&mut self, out: Output) {
        self.set_nz(out.value);
        if let Some(c) = out.c {
            self.set_flag(Self::C, c);
        }
        if let Some(v) = out.v {
            self.set_flag(Self::V, v);
        }
    }

    /// The C flag, as the `carry_in` the functions above take.
    #[inline(always)]
    pub fn carry(&self) -> bool {
        self.flag(Self::C)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_with_carry_edges() {
        assert_eq!(add_with_carry(0xFFFF_FFFF, 0, true), (0, true, false));
        assert_eq!(
            add_with_carry(0x7FFF_FFFF, 1, false),
            (0x8000_0000, false, true)
        );
        assert_eq!(
            add_with_carry(0x8000_0000, 0x8000_0000, false),
            (0, true, true)
        );
        // SBC with rm = 0xFFFFFFFF and C = 1: a - b exactly, the carry must not be lost.
        let out = alu(Op::Sbc, 5, 0xFFFF_FFFF, true, None);
        assert_eq!((out.value, out.c, out.v), (6, Some(false), Some(false)));
        // SBC with C = 0 subtracts one more.
        assert_eq!(alu(Op::Sbc, 5, 3, false, None).value, 1);
        assert_eq!(alu(Op::Sbc, 5, 3, true, None).value, 2);
    }

    #[test]
    fn shifter_edges() {
        assert_eq!(
            shift_c(0x8000_0001, ShiftType::Lsl, 0, true),
            (0x8000_0001, None)
        );
        assert_eq!(shift_c(1, ShiftType::Lsl, 32, false), (0, Some(true)));
        assert_eq!(shift_c(1, ShiftType::Lsl, 33, true), (0, Some(false)));
        assert_eq!(
            shift_c(0x8000_0000, ShiftType::Lsr, 32, false),
            (0, Some(true))
        );
        assert_eq!(
            shift_c(0x8000_0000, ShiftType::Asr, 200, false),
            (0xFFFF_FFFF, Some(true))
        );
        assert_eq!(
            shift_c(0x8000_0001, ShiftType::Ror, 32, false),
            (0x8000_0001, Some(true))
        );
        assert_eq!(
            shift_c(3, ShiftType::Rrx, 1, true),
            (0x8000_0001, Some(true))
        );
    }
}
