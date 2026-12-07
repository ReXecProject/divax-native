//! Shared decode helpers used by both the ARM and Thumb-2 decoders.

use crate::ir::{Reg, Shift};

/// Sign-extend the low `bits` bits of `value`.
pub fn sext(value: u32, bits: u32) -> i32 {
    ((value << (32 - bits)) as i32) >> (32 - bits)
}

/// Rotate right a 32-bit value by `r` bits (r in 0..32).
pub fn ror32(value: u32, r: u32) -> u32 {
    value.rotate_right(r)
}

/// Expand a Thumb immediate / rotate: 8-bit value rotated right by `2 * rot`.
pub fn expand_imm(imm8: u32, rot: u32) -> u32 {
    ror32(imm8, rot * 2)
}

/// Decode an ARM register field (0..=15).
#[inline(always)]
pub fn reg(bits: u32) -> Reg {
    Reg(bits as u8 & 0x0F)
}

/// Decode a 5-bit shift amount from an immediate shift field: `imm5` bits 0..4.
pub fn shift_imm5(imm5: u32) -> u32 {
    imm5 & 0x1F
}

/// Decode the shift type field: 00 = LSL, 01 = LSR, 10 = ASR, 11 = ROR/RRX.
pub fn shift_type(ty: u32, imm: u32) -> Option<Shift> {
    match ty {
        0b00 => Some(Shift::Lsl(imm)),
        0b01 => Some(Shift::Lsr(imm)),
        0b10 => Some(Shift::Asr(imm)),
        0b11 => Some(Shift::Ror(imm)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sext_works() {
        assert_eq!(sext(0x80, 8), -128);
        assert_eq!(sext(0x7F, 8), 127);
        assert_eq!(sext(0x01, 1), -1);
        assert_eq!(sext(0x00, 1), 0);
    }

    #[test]
    fn expand_imm_works() {
        // imm8=0x01, rot=1 => 0x8000_0000? rotate right by 2 => 0x4000_0000
        assert_eq!(expand_imm(0x01, 1), 0x4000_0000);
        assert_eq!(expand_imm(0xFF, 0), 0xFF);
    }

    #[test]
    fn shift_type_works() {
        assert_eq!(shift_type(0, 3), Some(Shift::Lsl(3)));
        assert_eq!(shift_type(3, 0), Some(Shift::Ror(0)));
    }
}
