//! Just enough ARMv7 and Thumb-2 decoding to follow control flow.
//!
//! The analyser does not need operands or semantics — the code generator will need those, and will
//! grow its own decoder. It needs to know one thing per instruction: how many bytes it occupies and
//! where it can go next. That is small enough to write from the architecture manual, and it keeps the
//! boundary between "which code exists" and "what the code means" honest.

/// Where control can go after an instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Falls through to the next instruction.
    Next,
    /// A call: control returns, so the walk continues after it.
    Call { target: u32, arm: bool },
    /// A branch. `conditional` branches also fall through.
    Branch { target: u32, conditional: bool },
    /// Returns to the caller (`bx lr`, `pop {pc}`, `mov pc, lr`).
    Return,
    /// A jump table: `entry_size`-byte unsigned offsets at `base`, each scaled by two, forward from
    /// `base`. The walker reads the entries and continues at every target.
    Table { base: u32, entry_size: u8 },
    /// Ends the block with no static target: an indirect branch, an undefined instruction, or the
    /// end of the text segment.
    Stop,
}

/// One decoded instruction: its size and its effect on control flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoded {
    pub size: u8,
    pub flow: Flow,
}

const NEXT_16: Decoded = Decoded {
    size: 2,
    flow: Flow::Next,
};
const NEXT_32: Decoded = Decoded {
    size: 4,
    flow: Flow::Next,
};
const STOP_16: Decoded = Decoded {
    size: 2,
    flow: Flow::Stop,
};
const STOP_32: Decoded = Decoded {
    size: 4,
    flow: Flow::Stop,
};
const RETURN_16: Decoded = Decoded {
    size: 2,
    flow: Flow::Return,
};

/// Sign-extend the low `bits` bits of `value`.
fn sext(value: u32, bits: u32) -> i32 {
    ((value << (32 - bits)) as i32) >> (32 - bits)
}

/// Decode one Thumb instruction from its two halfwords. `high` is only read for 32-bit encodings.
pub fn thumb(low: u16, high: u16, address: u32) -> Decoded {
    // 32-bit encodings: everything from 0xE800 up.
    if low >= 0xE800 {
        return thumb32(low, high, address);
    }
    match low {
        // B<c> — the low nibble of the first byte is the condition; 0xE and 0xF are UDF and SVC.
        0xD000..=0xDFFF => match low & 0x0F00 {
            0x0E00 => STOP_16, // UDF
            0x0F00 => NEXT_16, // SVC
            _ => {
                let offset = sext(u32::from(low & 0x00FF) << 1, 9);
                Decoded {
                    size: 2,
                    flow: Flow::Branch {
                        target: address.wrapping_add(4).wrapping_add_signed(offset),
                        conditional: true,
                    },
                }
            }
        },
        // B — unconditional.
        0xE000..=0xE7FF => {
            let offset = sext(u32::from(low & 0x07FF) << 1, 12);
            Decoded {
                size: 2,
                flow: Flow::Branch {
                    target: address.wrapping_add(4).wrapping_add_signed(offset),
                    conditional: false,
                },
            }
        }
        // BX / BLX register.
        0x4700..=0x47FF => {
            let register = (low >> 3) & 0x0F;
            if low & 0x0080 != 0 {
                // BLX Rm: an indirect call. It returns, so the walk continues after it.
                NEXT_16
            } else if register == 14 {
                RETURN_16 // BX LR
            } else {
                STOP_16
            }
        }
        // CBZ / CBNZ.
        0xB100..=0xB9FF if low & 0x0500 == 0x0100 => {
            let offset = (u32::from((low >> 9) & 1) << 6) | (u32::from((low >> 3) & 0x1F) << 1);
            Decoded {
                size: 2,
                flow: Flow::Branch {
                    target: address.wrapping_add(4).wrapping_add(offset),
                    conditional: true,
                },
            }
        }
        // POP {..., pc} returns; POP without pc falls through.
        0xBC00..=0xBDFF => {
            if low & 0x0100 != 0 {
                RETURN_16
            } else {
                NEXT_16
            }
        }
        _ => NEXT_16,
    }
}

fn thumb32(low: u16, high: u16, address: u32) -> Decoded {
    let low = u32::from(low);
    let high = u32::from(high);
    // TBB / TBH [Rn, Rm]: a jump table right after the instruction, at the aligned pc.
    if low & 0xFFF0 == 0xE8D0 && (high & 0xFFF0 == 0xF000 || high & 0xFFF0 == 0xF010) {
        return Decoded {
            size: 4,
            flow: Flow::Table {
                base: address.wrapping_add(4) & !3,
                entry_size: if high & 0xFFF0 == 0xF000 { 1 } else { 2 },
            },
        };
    }
    // LDR.W pc, [...] — an indirect branch (return or case dispatch). Only the word load: a byte
    // or halfword load into pc is the PLD/PLI hint, which falls through.
    if low & 0xFE70 == 0xF850 && (high >> 12) & 0x0F == 0x0F {
        return STOP_32;
    }
    // B<c>.W (T3): `11110 S cond imm6 | 10 J1 0 J2 imm11`, imm32 = SignExtend(S:J2:J1:imm6:imm11:0).
    // A condition of 111x is not a branch: that space holds MSR/MRS, hints and barriers.
    if low & 0xF800 == 0xF000 && high & 0xD000 == 0x8000 {
        if (low >> 7) & 0x7 == 0x7 {
            return NEXT_32;
        }
        let offset = (((low >> 10) & 1) << 20)
            | (((high >> 11) & 1) << 19)
            | (((high >> 13) & 1) << 18)
            | ((low & 0x3F) << 12)
            | ((high & 0x07FF) << 1);
        return Decoded {
            size: 4,
            flow: Flow::Branch {
                target: address
                    .wrapping_add(4)
                    .wrapping_add_signed(sext(offset, 21)),
                conditional: true,
            },
        };
    }
    if low & 0xF800 == 0xF000 {
        let sign = (low >> 10) & 1;
        let j1 = (high >> 13) & 1;
        let j2 = (high >> 11) & 1;
        let i1 = !(j1 ^ sign) & 1;
        let i2 = !(j2 ^ sign) & 1;
        let offset = (sign << 24)
            | (i1 << 23)
            | (i2 << 22)
            | ((low & 0x03FF) << 12)
            | ((high & 0x07FF) << 1);
        let offset = sext(offset, 25);
        match high & 0xD000 {
            0xD000 => {
                // BL: a call that returns.
                return Decoded {
                    size: 4,
                    flow: Flow::Call {
                        target: address.wrapping_add(4).wrapping_add_signed(offset),
                        arm: false,
                    },
                };
            }
            0xC000 => {
                // BLX immediate: a call into ARM code.
                let base = address.wrapping_add(4) & !3;
                return Decoded {
                    size: 4,
                    flow: Flow::Call {
                        target: base.wrapping_add_signed(offset),
                        arm: true,
                    },
                };
            }
            0x9000 => {
                return Decoded {
                    size: 4,
                    flow: Flow::Branch {
                        target: address.wrapping_add(4).wrapping_add_signed(offset),
                        conditional: false,
                    },
                };
            }
            _ => {}
        }
    }
    // LDMIA.W / POP.W (`11101 00x1x0x Rn`, reglist): loading the pc ends the function, like the
    // 16-bit pop above. Without this the walk falls through the literal pool after the pop and
    // claims the next stub (`bx lr` thunks sit right behind epilogues) as part of this body, so a
    // vtable pointer to that stub is then never made an entry of its own.
    if low & 0xFE00 == 0xE800 && low & 0x0040 == 0 && low & 0x0010 != 0 && high & 0x8000 != 0 {
        return Decoded {
            size: 4,
            flow: Flow::Return,
        };
    }
    NEXT_32
}

/// Decode one ARM instruction.
pub fn arm(word: u32, address: u32) -> Decoded {
    let condition = word >> 28;
    if condition == 0x0F {
        // Unconditional space: BLX immediate and B live here.
        // BLX (immediate) from ARM calls Thumb code: imm32 = SignExtend(imm24:H:'0').
        if word & 0xFE00_0000 == 0xFA00_0000 {
            let offset = sext((word & 0x00FF_FFFF) << 2, 26) + ((((word >> 24) & 1) << 1) as i32);
            return Decoded {
                size: 4,
                flow: Flow::Call {
                    target: address.wrapping_add(8).wrapping_add_signed(offset),
                    arm: false,
                },
            };
        }
        if word & 0x0E00_0000 == 0x0A00_0000 {
            let offset = sext((word & 0x00FF_FFFF) << 2, 26);
            return Decoded {
                size: 4,
                flow: Flow::Branch {
                    target: address.wrapping_add(8).wrapping_add_signed(offset),
                    conditional: false,
                },
            };
        }
        return STOP_32;
    }
    if word & 0x0E00_0000 == 0x0A00_0000 {
        let offset = sext((word & 0x00FF_FFFF) << 2, 26);
        let target = address.wrapping_add(8).wrapping_add_signed(offset);
        // BL from ARM stays in ARM.
        if word & 0x0100_0000 != 0 {
            return Decoded {
                size: 4,
                flow: Flow::Call { target, arm: true },
            };
        }
        return Decoded {
            size: 4,
            flow: Flow::Branch {
                target,
                conditional: condition != 0x0E,
            },
        };
    }
    if word == 0xE12F_FF1E || word == 0xE1A0_F00E {
        // bx lr / mov pc, lr
        return RETURN_32;
    }
    // LDM/LDMIA with pc in the list: returns (or dispatches through a saved pc).
    if word & 0x0E00_0000 == 0x0800_0000 && word & 0x0000_8000 != 0 {
        return if condition == 0x0E {
            RETURN_32
        } else {
            NEXT_32
        };
    }
    // Any load into pc is a branch this decoder does not follow (ARM switches use
    // `ldr pc, [pc, rN, lsl #2]`), and UDF is how compilers mark unreachable space.
    if word & 0x0C10_0000 == 0x0410_0000 && (word >> 12) & 0x0F == 0x0F {
        return STOP_32;
    }
    if word & 0x0FF0_00F0 == 0x07F0_00F0 {
        return STOP_32;
    }
    NEXT_32
}

const RETURN_32: Decoded = Decoded {
    size: 4,
    flow: Flow::Return,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumb_conditional_branch_target() {
        // beq +4: 0xD0 0x02 -> target = address + 4 + 4
        let decoded = thumb(0xD002, 0, 0x8100_0000);
        assert_eq!(decoded.size, 2);
        assert_eq!(
            decoded.flow,
            Flow::Branch {
                target: 0x8100_0008,
                conditional: true
            }
        );
    }

    #[test]
    fn thumb_unconditional_branch_backwards() {
        // b .: 0xE7FE at 0x8100_0100 -> 0x8100_0100 + 4 - 4
        let decoded = thumb(0xE7FE, 0, 0x8100_0100);
        assert_eq!(
            decoded.flow,
            Flow::Branch {
                target: 0x8100_0100,
                conditional: false
            }
        );
    }

    #[test]
    fn thumb_bl_is_a_call() {
        // bl +0: f000 f800
        let decoded = thumb(0xF000, 0xF800, 0x8100_0000);
        assert_eq!(decoded.size, 4);
        assert_eq!(
            decoded.flow,
            Flow::Call {
                target: 0x8100_0004,
                arm: false
            }
        );
    }

    #[test]
    fn thumb_blx_immediate_is_an_arm_call() {
        // blx +0: f000 e800
        let decoded = thumb(0xF000, 0xE800, 0x8100_0000);
        assert_eq!(
            decoded.flow,
            Flow::Call {
                target: 0x8100_0004,
                arm: true
            }
        );
    }

    #[test]
    fn thumb_jump_tables_report_their_base() {
        // tbb [pc, r0]: 0xE8DF 0xF000 at 0x8100_0130 -> table at 0x8100_0134
        assert_eq!(
            thumb(0xE8DF, 0xF000, 0x8100_0130).flow,
            Flow::Table {
                base: 0x8100_0134,
                entry_size: 1
            }
        );
        // tbh [pc, r0]: 0xE8DF 0xF010
        assert_eq!(
            thumb(0xE8DF, 0xF010, 0x8100_0132).flow,
            Flow::Table {
                base: 0x8100_0134,
                entry_size: 2
            }
        );
    }

    #[test]
    fn thumb_returns_and_stops() {
        assert_eq!(thumb(0x4770, 0, 0).flow, Flow::Return); // bx lr
        assert_eq!(thumb(0xBD10, 0, 0).flow, Flow::Return); // pop {r4, pc}
        assert_eq!(thumb(0xE8BD, 0x87F0, 0).flow, Flow::Return); // pop.w {r4-r10, pc}
        assert_eq!(thumb(0xE8BD, 0x07F0, 0).flow, Flow::Next); // ldmia.w sp!, {r4-r10}
        assert_eq!(thumb(0x4780, 0, 0).flow, Flow::Next); // blx r0: an indirect call returns
        // Thumb-2 conditional branch: beq.w +0x108 from 0x8100_0996 -> 0x8100_0aa2.
        assert_eq!(
            thumb(0xF000, 0x8084, 0x8100_0996).flow,
            Flow::Branch {
                target: 0x8100_0AA2,
                conditional: true
            }
        );
        // pld [r0, #-0x60] is a hint, not a load into pc.
        assert_eq!(thumb(0xF810, 0xFC60, 0).flow, Flow::Next);
        assert_eq!(thumb(0xDE00, 0, 0).flow, Flow::Stop); // udf #0
        assert_eq!(thumb(0xBF00, 0, 0).flow, Flow::Next); // nop
        assert_eq!(thumb(0xF8DF, 0xF000, 0).flow, Flow::Stop); // ldr.w r0, [pc] is not a table
    }

    #[test]
    fn thumb_cbz_and_pop_without_pc() {
        // cbz r0, +8: 0xB122 (i = 0, imm5 = 4 -> 8 past pc)
        assert_eq!(
            thumb(0xB122, 0, 0x8100_0000).flow,
            Flow::Branch {
                target: 0x8100_000C,
                conditional: true
            }
        );
        assert_eq!(thumb(0xBC10, 0, 0).flow, Flow::Next);
    }

    #[test]
    fn arm_branches_calls_and_returns() {
        // b . (0xEAFFFFFE) from 0x8100_0000 -> 0x8100_0000
        assert_eq!(
            arm(0xEAFF_FFFE, 0x8100_0000).flow,
            Flow::Branch {
                target: 0x8100_0000,
                conditional: false
            }
        );
        // bl +0x10 (0xEB000004) -> 0x8100_0018, an ARM target
        assert_eq!(
            arm(0xEB00_0004, 0x8100_0000).flow,
            Flow::Call {
                target: 0x8100_0018,
                arm: true
            }
        );
        // beq +4 (0x0A000001: imm24 = 1 -> 4)
        assert_eq!(
            arm(0x0A00_0001, 0x8100_0000).flow,
            Flow::Branch {
                target: 0x8100_000C,
                conditional: true
            }
        );
        assert_eq!(arm(0xE12F_FF1E, 0).flow, Flow::Return); // bx lr
        assert_eq!(arm(0xE1A0_F00E, 0).flow, Flow::Return); // mov pc, lr
        assert_eq!(arm(0xE8BD_8000, 0).flow, Flow::Return); // pop {pc}
        assert_eq!(arm(0xE7F0_00F0, 0).flow, Flow::Stop); // udf
    }

    #[test]
    fn arm_blx_immediate_targets_thumb_code() {
        // blx +0x10 (0xFA000004) calls Thumb code; with H set (0xFB000004) two bytes further.
        assert_eq!(
            arm(0xFA00_0004, 0x8100_0000).flow,
            Flow::Call {
                target: 0x8100_0018,
                arm: false
            }
        );
        assert_eq!(
            arm(0xFB00_0004, 0x8100_0000).flow,
            Flow::Call {
                target: 0x8100_001A,
                arm: false
            }
        );
    }
}
