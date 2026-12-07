//! Thumb / Thumb-2 instruction decoding into IR.
//!
//! Instructions outside the covered set decode as [`Insn::Unsupported`], so the emitter traps instead of producing code with
//! wrong semantics. Encodings follow the ARMv7-A manual (§A5.2 for 16-bit, §A5.3 for 32-bit).

use crate::decode::common::sext;
use crate::ir::{
    AddrMode, AddrOffset, AluOp, BitFieldKind, ExtendOp, Insn, ItState, LaneKind, Lanes, LoadSize,
    Operand2, ParallelOp, Reg, RegList, Shift, ShiftAmount, ShiftKind, StoreSize, ThumbDecoded,
    UnsupportedKind,
};

/// Error returned when a word is not an instruction of the covered set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeError(pub u32);

/// Decode one Thumb instruction at `address`.
pub fn decode_thumb(
    low: u16,
    high: u16,
    address: u32,
    it: ItState,
) -> Result<ThumbDecoded, DecodeError> {
    let cond = if it.remaining > 0 {
        it.condition()
    } else {
        0xE
    };
    let in_it = it.remaining > 0;
    let mut next_it = if in_it {
        it.advance()
    } else {
        ItState::default()
    };

    // 32-bit encodings: bits 15..11 are 11101, 11110 or 11111.
    let (mut insn, size) = if (low >> 11) >= 0b11101 {
        decode_thumb32(low, high, address, cond)?
    } else {
        // Inside an IT block the 16-bit data-processing forms do not set flags (A6.2).
        (decode_thumb16(low, address, cond, !in_it)?, 2)
    };

    if writes_pc_without_branch(&insn) || unpredictable(&insn, low, size) {
        insn = Insn::Unsupported {
            word: (u32::from(low) << 16) | u32::from(high),
            kind: UnsupportedKind::Other,
        };
    }

    match insn {
        // IT starts a block for the instructions that follow; it has no effect of its own. An IT
        // inside a block is UNPREDICTABLE.
        Insn::It { firstcond, mask } if !in_it => next_it = ItState::start(firstcond, mask),
        // These IR forms carry no condition, so inside a block they would run unconditionally.
        // Trap instead of emitting wrong code; they get a condition when real code needs it.
        Insn::It { .. }
        | Insn::Bx { .. }
        | Insn::Push { .. }
        | Insn::Pop { .. }
        | Insn::ComputeAddr { .. }
        | Insn::Table { .. }
            if in_it && cond != 0xE =>
        {
            insn = Insn::Unsupported {
                word: (u32::from(low) << 16) | u32::from(high),
                kind: UnsupportedKind::Other,
            };
        }
        _ => {}
    }
    Ok(ThumbDecoded {
        insn,
        size,
        next_it,
    })
}

/// Whether `insn` writes r15 in a form the IR does not treat as a branch. Loads into PC (LDR,
/// LDM/POP with PC in the list) are interworking branches and are handled; in every other form a
/// PC destination is UNPREDICTABLE in Thumb or a branch the IR does not model, so it traps.
fn writes_pc_without_branch(insn: &Insn) -> bool {
    let pc = Reg::PC;
    match insn {
        Insn::DataProcImm { rd, .. }
        | Insn::DataProcReg { rd, .. }
        | Insn::Multiply { rd, .. }
        | Insn::MultiplySub { rd, .. }
        | Insn::Divide { rd, .. }
        | Insn::BitField { rd, .. }
        | Insn::Imm16 { rd, .. }
        | Insn::ShiftReg { rd, .. }
        | Insn::Shift { rd, .. }
        | Insn::Mov { rd, .. }
        | Insn::Mrs { rd, .. }
        | Insn::Extend { rd, .. }
        | Insn::ExtendAdd { rd, .. }
        | Insn::Parallel { rd, .. }
        | Insn::Select { rd, .. }
        | Insn::ReadTpidruro { rd, .. }
        | Insn::ComputeAddr { rd, .. } => *rd == pc,
        Insn::LongMultiply { lo, hi, .. } => *lo == pc || *hi == pc,
        Insn::Load { rn, mode, .. } => *rn == pc && mode.writeback(),
        Insn::Store { rn, mode, .. } => *rn == pc && mode.writeback(),
        Insn::LoadDual {
            rt, rt2, rn, mode, ..
        } => *rt == pc || *rt2 == pc || (*rn == pc && mode.writeback()),
        Insn::StoreDual { rn, mode, .. } => *rn == pc && mode.writeback(),
        Insn::LoadMultiple { base, .. } | Insn::StoreMultiple { base, .. } => *base == pc,
        _ => false,
    }
}

/// Encodings the manual marks UNPREDICTABLE that Thumb code never contains on purpose; they show
/// up when data (literal pools, tables) is walked as code. They trap instead of being given a
/// meaning.
fn unpredictable(insn: &Insn, low: u16, size: u8) -> bool {
    let count = |regs: &RegList| regs.0.count_ones();
    let has = |regs: &RegList, r: u8| regs.0 & (1 << r) != 0;
    match insn {
        Insn::Push { regs } | Insn::Pop { regs } => regs.0 == 0,
        // BX / BLX Rm: bits 2..0 of the halfword are (0).
        Insn::Bx { .. } | Insn::BlxReg { .. } => size == 2 && low & 0x0007 != 0,
        Insn::StoreMultiple { regs, .. } if size == 4 => {
            count(regs) < 2 || has(regs, 13) || has(regs, 15)
        }
        Insn::LoadMultiple {
            base,
            regs,
            writeback,
            ..
        } if size == 4 => {
            count(regs) < 2
                || has(regs, 13)
                || (has(regs, 14) && has(regs, 15))
                || (*writeback && has(regs, base.0))
        }
        Insn::LoadMultiple { regs, .. } | Insn::StoreMultiple { regs, .. } => regs.0 == 0,
        _ => false,
    }
}

/// LDREX/STREX and their byte, halfword and doubleword forms (A6.3.8), `1110 1000 op1 1 op2 Rn`:
/// op1 = 00 is the word form with `imm8 * 4`; op1 = 01 selects the size from op3 (bits 7..4 of the
/// second halfword: 0100 byte, 0101 halfword, 0111 doubleword). SP or PC as a data register, the
/// status register equal to a data or base register, and LDREXD into one register twice are
/// UNPREDICTABLE and trap.
fn exclusive(lo: u32, hi: u32, cond: u8) -> Insn {
    let word = (lo << 16) | hi;
    let trap = Insn::Unsupported {
        word,
        kind: UnsupportedKind::Other,
    };
    let load = lo & 0x0010 != 0;
    let rn = Reg((lo & 0xF) as u8);
    let rt = Reg(((hi >> 12) & 0xF) as u8);
    let bad = |r: Reg| r == Reg::SP || r == Reg::PC;
    let (size, rt2, rd, offset) = if lo & 0x0080 == 0 {
        // Word: STREX Rd, Rt, [Rn, #imm]: Rd in bits 11..8; LDREX has 1111 there.
        let rd = Reg(((hi >> 8) & 0xF) as u8);
        if load && rd != Reg::PC {
            return trap;
        }
        (4u8, rt, rd, (hi & 0xFF) * 4)
    } else {
        let size = match (hi >> 4) & 0xF {
            0b0100 => 1u8,
            0b0101 => 2,
            0b0111 => 8,
            _ => return trap, // TBB/TBH are decoded before this
        };
        let rt2 = Reg(((hi >> 8) & 0xF) as u8);
        let rd = Reg((hi & 0xF) as u8);
        if load && rd != Reg::PC || size != 8 && rt2 != Reg::PC {
            return trap;
        }
        (size, if size == 8 { rt2 } else { rt }, rd, 0)
    };
    if rn == Reg::PC || bad(rt) || (size == 8 && bad(rt2)) {
        return trap;
    }
    if load {
        if size == 8 && rt == rt2 {
            return trap;
        }
        Insn::LoadExclusive {
            rt,
            rt2,
            rn,
            offset,
            size,
            cond,
        }
    } else {
        if bad(rd) || rd == rn || rd == rt || (size == 8 && rd == rt2) {
            return trap;
        }
        Insn::StoreExclusive {
            rd,
            rt,
            rt2,
            rn,
            offset,
            size,
            cond,
        }
    }
}

#[inline(always)]
fn r3(bits: u32) -> Reg {
    Reg((bits & 7) as u8)
}

/// `Align(PC, 4) - address`, where PC is `address + 4`. Literal-pool addressing starts here.
#[inline(always)]
fn literal_delta(address: u32) -> i32 {
    address.wrapping_add(4).wrapping_sub(address) as i32 - (address & 3) as i32
}

fn decode_thumb16(low: u16, address: u32, cond: u8, setflags: bool) -> Result<Insn, DecodeError> {
    let op = u32::from(low);
    let insn = match op >> 10 {
        // 000 00x / 000 01x / 000 10x: LSL/LSR/ASR Rd, Rm, #imm5 (0 means 32 for LSR/ASR)
        0b000000..=0b000101 => {
            let (kind, mut n) = match (op >> 11) & 0x03 {
                0b00 => (ShiftKind::Lsl, (op >> 6) & 0x1F),
                0b01 => (ShiftKind::Lsr, (op >> 6) & 0x1F),
                _ => (ShiftKind::Asr, (op >> 6) & 0x1F),
            };
            if n == 0 && kind != ShiftKind::Lsl {
                n = 32;
            }
            Insn::Shift {
                kind,
                rd: r3(op),
                rm: r3(op >> 3),
                amount: ShiftAmount::Imm(n),
                s: setflags,
                cond,
            }
        }
        // 000 11x: ADD/SUB (register or imm3)
        0b000110 | 0b000111 => {
            let sub = op & 0x0200 != 0;
            let alu = if sub { AluOp::Sub } else { AluOp::Add };
            let rn = r3(op >> 3);
            let rd = r3(op);
            if op & 0x0400 != 0 {
                Insn::DataProcImm {
                    op: alu,
                    rd,
                    rn,
                    imm: (op >> 6) & 7,
                    carry: None,
                    s: setflags,
                    cond,
                }
            } else {
                Insn::DataProcReg {
                    op: alu,
                    rd,
                    rn,
                    rm: r3(op >> 6),
                    shift: Shift::Lsl(0),
                    s: setflags,
                    cond,
                }
            }
        }
        // 001 00x: MOV Rd, #imm8
        0b001000 | 0b001001 => Insn::Mov {
            rd: r3(op >> 8),
            op2: Operand2::Imm {
                value: op & 0xFF,
                rot: 0,
            },
            s: setflags,
            cond,
        },
        // 001 01x: CMP Rn, #imm8
        0b001010 | 0b001011 => Insn::Cmp {
            rn: r3(op >> 8),
            op2: Operand2::Imm {
                value: op & 0xFF,
                rot: 0,
            },
            cond,
        },
        // 001 10x: ADD Rd, #imm8
        0b001100 | 0b001101 => {
            let rdn = r3(op >> 8);
            Insn::DataProcImm {
                op: AluOp::Add,
                rd: rdn,
                rn: rdn,
                imm: op & 0xFF,
                carry: None,
                s: setflags,
                cond,
            }
        }
        // 001 11x: SUB Rd, #imm8
        0b001110 | 0b001111 => {
            let rdn = r3(op >> 8);
            Insn::DataProcImm {
                op: AluOp::Sub,
                rd: rdn,
                rn: rdn,
                imm: op & 0xFF,
                carry: None,
                s: setflags,
                cond,
            }
        }
        // 010 000: data-processing register (only the non-shifted forms are covered; the shift
        // forms use a register shift amount and are handled by the Unsupported arm for now).
        0b010000 => {
            let rdn = r3(op);
            let rm = r3(op >> 3);
            match (op >> 6) & 0x0F {
                0x0 => Insn::DataProcReg {
                    op: AluOp::And,
                    rd: rdn,
                    rn: rdn,
                    rm,
                    shift: Shift::Lsl(0),
                    s: setflags,
                    cond,
                },
                0x1 => Insn::DataProcReg {
                    op: AluOp::Eor,
                    rd: rdn,
                    rn: rdn,
                    rm,
                    shift: Shift::Lsl(0),
                    s: setflags,
                    cond,
                },
                0x8 => Insn::Tst {
                    rn: rdn,
                    op2: Operand2::ShiftedReg {
                        rm,
                        shift: Shift::Lsl(0),
                    },
                    cond,
                },
                0x9 => Insn::DataProcImm {
                    op: AluOp::Rsb,
                    rd: rdn,
                    rn: rm,
                    imm: 0,
                    carry: None,
                    s: setflags,
                    cond,
                },
                0xA => Insn::Cmp {
                    rn: rdn,
                    op2: Operand2::ShiftedReg {
                        rm,
                        shift: Shift::Lsl(0),
                    },
                    cond,
                },
                0x5 => Insn::DataProcReg {
                    op: AluOp::Adc,
                    rd: rdn,
                    rn: rdn,
                    rm,
                    shift: Shift::Lsl(0),
                    s: setflags,
                    cond,
                },
                0x6 => Insn::DataProcReg {
                    op: AluOp::Sbc,
                    rd: rdn,
                    rn: rdn,
                    rm,
                    shift: Shift::Lsl(0),
                    s: setflags,
                    cond,
                },
                0xB => Insn::Cmn {
                    rn: rdn,
                    op2: Operand2::ShiftedReg {
                        rm,
                        shift: Shift::Lsl(0),
                    },
                    cond,
                },
                0xC => Insn::DataProcReg {
                    op: AluOp::Orr,
                    rd: rdn,
                    rn: rdn,
                    rm,
                    shift: Shift::Lsl(0),
                    s: setflags,
                    cond,
                },
                0xD => Insn::Multiply {
                    rd: rdn,
                    rn: rdn,
                    rm,
                    rs: None,
                    s: setflags,
                    cond,
                },
                0xE => Insn::DataProcReg {
                    op: AluOp::Bic,
                    rd: rdn,
                    rn: rdn,
                    rm,
                    shift: Shift::Lsl(0),
                    s: setflags,
                    cond,
                },
                0xF => Insn::DataProcReg {
                    op: AluOp::Mvn,
                    rd: rdn,
                    rn: rm,
                    rm,
                    shift: Shift::Lsl(0),
                    s: setflags,
                    cond,
                },
                // LSL / LSR / ASR / ROR Rdn, Rm: shift amount is Rm[7:0].
                0x2 | 0x3 | 0x4 | 0x7 => Insn::ShiftReg {
                    kind: match (op >> 6) & 0x0F {
                        0x2 => ShiftKind::Lsl,
                        0x3 => ShiftKind::Lsr,
                        0x4 => ShiftKind::Asr,
                        _ => ShiftKind::Ror,
                    },
                    rd: rdn,
                    rn: rdn,
                    rm,
                    s: setflags,
                    cond,
                },
                _ => unreachable!("all sixteen data-processing opcodes are listed"),
            }
        }
        // 010 001: special data processing and branch/exchange
        0b010001 => {
            let rm = Reg(((op >> 3) & 0x0F) as u8);
            let rd = Reg((((op >> 4) & 0x08) | (op & 0x07)) as u8);
            let op_kind = (op >> 8) & 0x03;
            // ADD Rd, PC: reading PC yields this instruction's address + 4, a constant.
            if op_kind == 0b00 && rm == Reg::PC && rd != Reg::PC && rd != Reg::SP {
                return Ok(Insn::DataProcImm {
                    op: AluOp::Add,
                    rd,
                    rn: rd,
                    imm: address.wrapping_add(4),
                    carry: None,
                    s: false,
                    cond,
                });
            }
            // Writing PC here is a branch, and reading it yields address + 4 otherwise; neither is
            // modelled by the plain register forms, so they trap rather than run wrongly.
            if op_kind != 0b11 && (rd == Reg::PC || rm == Reg::PC) {
                return Ok(Insn::Unsupported {
                    word: op,
                    kind: UnsupportedKind::Other,
                });
            }
            match op_kind {
                0b00 => Insn::DataProcReg {
                    op: AluOp::Add,
                    rd,
                    rn: rd,
                    rm,
                    shift: Shift::Lsl(0),
                    s: false,
                    cond,
                },
                0b01 => Insn::Cmp {
                    rn: rd,
                    op2: Operand2::ShiftedReg {
                        rm,
                        shift: Shift::Lsl(0),
                    },
                    cond,
                },
                0b10 => Insn::Mov {
                    rd,
                    op2: Operand2::ShiftedReg {
                        rm,
                        shift: Shift::Lsl(0),
                    },
                    s: false,
                    cond,
                },
                _ => {
                    if op & 0x0080 != 0 {
                        // BLX Rm: LR = next instruction | 1, then branch to Rm.
                        Insn::BlxReg { rm, cond }
                    } else {
                        Insn::Bx { rm }
                    }
                }
            }
        }
        // 010 01x: LDR Rt, [PC, #imm8*4]
        0b010010 | 0b010011 => Insn::Load {
            rd: r3(op >> 8),
            rn: Reg::PC,
            offset: AddrOffset::Imm(literal_delta(address) + ((op & 0xFF) * 4) as i32),
            mode: AddrMode::Offset,
            size: LoadSize::U32,
            cond,
        },
        // 010 1xx: load/store with register offset
        0b010100..=0b010111 => {
            let rm = r3(op >> 6);
            let rn = r3(op >> 3);
            let rt = r3(op);
            match (op >> 9) & 0x07 {
                0b000 => Insn::Store {
                    rt,
                    rn,
                    offset: AddrOffset::Reg(rm),
                    mode: AddrMode::Offset,
                    size: StoreSize::U32,
                    cond,
                },
                0b001 => Insn::Store {
                    rt,
                    rn,
                    offset: AddrOffset::Reg(rm),
                    mode: AddrMode::Offset,
                    size: StoreSize::U16,
                    cond,
                },
                0b010 => Insn::Store {
                    rt,
                    rn,
                    offset: AddrOffset::Reg(rm),
                    mode: AddrMode::Offset,
                    size: StoreSize::U8,
                    cond,
                },
                0b011 => Insn::Load {
                    rd: rt,
                    rn,
                    offset: AddrOffset::Reg(rm),
                    mode: AddrMode::Offset,
                    size: LoadSize::S8,
                    cond,
                },
                0b100 => Insn::Load {
                    rd: rt,
                    rn,
                    offset: AddrOffset::Reg(rm),
                    mode: AddrMode::Offset,
                    size: LoadSize::U32,
                    cond,
                },
                0b101 => Insn::Load {
                    rd: rt,
                    rn,
                    offset: AddrOffset::Reg(rm),
                    mode: AddrMode::Offset,
                    size: LoadSize::U16,
                    cond,
                },
                0b110 => Insn::Load {
                    rd: rt,
                    rn,
                    offset: AddrOffset::Reg(rm),
                    mode: AddrMode::Offset,
                    size: LoadSize::U8,
                    cond,
                },
                _ => Insn::Load {
                    rd: rt,
                    rn,
                    offset: AddrOffset::Reg(rm),
                    mode: AddrMode::Offset,
                    size: LoadSize::S16,
                    cond,
                },
            }
        }
        // 011 xxx: LDR/STR immediate (word or byte)
        0b011000..=0b011111 => {
            let byte = op & 0x1000 != 0;
            let load = op & 0x0800 != 0;
            let imm = ((op >> 6) & 0x1F) * if byte { 1 } else { 4 };
            let rn = r3(op >> 3);
            let rt = r3(op);
            if load {
                Insn::Load {
                    rd: rt,
                    rn,
                    offset: AddrOffset::Imm(imm as i32),
                    mode: AddrMode::Offset,
                    size: if byte { LoadSize::U8 } else { LoadSize::U32 },
                    cond,
                }
            } else {
                Insn::Store {
                    rt,
                    rn,
                    offset: AddrOffset::Imm(imm as i32),
                    mode: AddrMode::Offset,
                    size: if byte { StoreSize::U8 } else { StoreSize::U32 },
                    cond,
                }
            }
        }
        // 1000 x: STRH/LDRH immediate (bit 11 = load). ARMv7-A A6.2.4: opA = bits 15..12.
        0b100000..=0b100011 => {
            let load = op & 0x0800 != 0;
            let imm = (((op >> 6) & 0x1F) * 2) as i32;
            let rn = r3(op >> 3);
            let rt = r3(op);
            if load {
                Insn::Load {
                    rd: rt,
                    rn,
                    offset: AddrOffset::Imm(imm),
                    mode: AddrMode::Offset,
                    size: LoadSize::U16,
                    cond,
                }
            } else {
                Insn::Store {
                    rt,
                    rn,
                    offset: AddrOffset::Imm(imm),
                    mode: AddrMode::Offset,
                    size: StoreSize::U16,
                    cond,
                }
            }
        }
        // 1001 x: STR/LDR Rt, [SP, #imm8*4]
        0b100100..=0b100111 => {
            let load = op & 0x0800 != 0;
            let imm = ((op & 0xFF) * 4) as i32;
            let rt = r3(op >> 8);
            if load {
                Insn::Load {
                    rd: rt,
                    rn: Reg::SP,
                    offset: AddrOffset::Imm(imm),
                    mode: AddrMode::Offset,
                    size: LoadSize::U32,
                    cond,
                }
            } else {
                Insn::Store {
                    rt,
                    rn: Reg::SP,
                    offset: AddrOffset::Imm(imm),
                    mode: AddrMode::Offset,
                    size: StoreSize::U32,
                    cond,
                }
            }
        }
        // 1010 0: ADR Rd, #imm8*4 (from Align(PC, 4))
        0b101000 | 0b101001 => Insn::ComputeAddr {
            rd: r3(op >> 8),
            base: Reg::PC,
            offset: literal_delta(address) + ((op & 0xFF) * 4) as i32,
        },
        // 1010 1: ADD Rd, SP, #imm8*4
        0b101010 | 0b101011 => Insn::ComputeAddr {
            rd: r3(op >> 8),
            base: Reg::SP,
            offset: ((op & 0xFF) * 4) as i32,
        },
        // 1011: misc (SP adjust, extend, push/pop, rev, CBZ/CBNZ, IT and hints)
        0b101100..=0b101111 => decode_thumb16_misc(op, address, cond)?,
        // 1100 0: STM Rn!, {list}; 1100 1: LDM Rn{!}, {list} (no writeback when Rn is loaded)
        0b110000..=0b110011 => {
            let base = r3(op >> 8);
            let regs = RegList((op & 0xFF) as u16);
            if op & 0x0800 != 0 {
                Insn::LoadMultiple {
                    base,
                    regs,
                    writeback: regs.0 & (1 << base.0) == 0,
                    db: false,
                    cond,
                }
            } else {
                Insn::StoreMultiple {
                    base,
                    regs,
                    writeback: true,
                    db: false,
                    cond,
                }
            }
        }
        // 110 1xx: conditional branch / UDF / SVC. Bits 15..12 = 1101, condition in bits 11..8;
        // 1110 is UDF and 1111 is SVC, which are not branch conditions.
        0b110100..=0b110111 => {
            let c = ((op >> 8) & 0x0F) as u8;
            if c >= 0x0E {
                Insn::Unsupported {
                    word: op,
                    kind: UnsupportedKind::Other,
                }
            } else {
                let offset = sext((op & 0xFF) << 1, 9);
                Insn::BCond {
                    target: address.wrapping_add(4).wrapping_add_signed(offset),
                    cond: c,
                }
            }
        }
        // 111 00x: unconditional branch
        0b111000 | 0b111001 => {
            let offset = sext((op & 0x7FF) << 1, 12);
            Insn::B {
                target: address.wrapping_add(4).wrapping_add_signed(offset),
                cond,
            }
        }
        // 111 01x / 111 10x / 111 11x handled by decode_thumb32.
        _ => return Err(DecodeError(op)),
    };
    Ok(insn)
}

/// The 101xxx misc group: SP adjust, CBZ/CBNZ, extend, PUSH/POP, REV.
fn decode_thumb16_misc(op: u32, address: u32, cond: u8) -> Result<Insn, DecodeError> {
    // 1011 0000 Sxxxxxxx: ADD/SUB SP, SP, #imm7*4
    if op & 0xFF00 == 0xB000 {
        let imm = ((op & 0x7F) * 4) as i32;
        let offset = if op & 0x0080 != 0 { -imm } else { imm };
        return Ok(Insn::ComputeAddr {
            rd: Reg::SP,
            base: Reg::SP,
            offset,
        });
    }
    // 1011 [op]0 [i]1: CBZ / CBNZ
    if op & 0xF500 == 0xB100 {
        let nonzero = op & 0x0800 != 0;
        let i = (op >> 9) & 1;
        let offset = ((i << 6) | (((op >> 3) & 0x1F) << 1)) as i32;
        return Ok(Insn::CompareZeroBranch {
            rn: r3(op),
            nonzero,
            target: address.wrapping_add(4).wrapping_add_signed(offset),
            cond,
        });
    }
    // 1011 0010: SXTH/SXTB/UXTH/UXTB
    if op & 0x0F00 == 0x0200 {
        let extend = match (op >> 6) & 0x03 {
            0b00 => ExtendOp::Sxth(0),
            0b01 => ExtendOp::Sxtb(0),
            0b10 => ExtendOp::Uxth(0),
            _ => ExtendOp::Uxtb(0),
        };
        return Ok(Insn::Extend {
            op: extend,
            rd: r3(op),
            rn: r3(op >> 3),
            rot: 0,
            cond,
        });
    }
    // 1011 0100 / 1011 0101: PUSH
    if op & 0x0E00 == 0x0400 {
        let mut regs = RegList((op & 0xFF) as u16);
        if op & 0x0100 != 0 {
            regs = RegList(regs.0 | (1 << 14));
        }
        return Ok(Insn::Push { regs });
    }
    // 1011 1100 / 1011 1101: POP
    if op & 0x0E00 == 0x0C00 {
        let mut regs = RegList((op & 0xFF) as u16);
        if op & 0x0100 != 0 {
            regs = RegList(regs.0 | (1 << 15));
        }
        return Ok(Insn::Pop { regs });
    }
    // 1011 1111 firstcond mask: IT (mask != 0) or a hint (mask == 0).
    if op & 0xFF00 == 0xBF00 {
        let firstcond = ((op >> 4) & 0x0F) as u8;
        let mask = (op & 0x0F) as u8;
        if mask != 0 {
            // `decode_thumb` turns this into the next instruction's IT state.
            return Ok(Insn::It { firstcond, mask });
        }
        return Ok(match firstcond {
            0 => Insn::Nop { cond },
            // YIELD / WFE / WFI / SEV: no architectural state visible to a user-mode guest.
            1..=4 => Insn::Yield { cond },
            _ => Insn::Unsupported {
                word: op,
                kind: UnsupportedKind::Other,
            },
        });
    }
    // 1011 1010: REV / REV16 / REVSH (op 10 is undefined in ARMv7)
    if op & 0x0F00 == 0x0A00 {
        let extend = match (op >> 6) & 0x03 {
            0b00 => ExtendOp::Rev,
            0b01 => ExtendOp::Rev16,
            0b11 => ExtendOp::RevSh,
            _ => return Err(DecodeError(op)),
        };
        return Ok(Insn::Extend {
            op: extend,
            rd: r3(op),
            rn: r3(op >> 3),
            rot: 0,
            cond,
        });
    }
    Err(DecodeError(op))
}

/// Decode a 32-bit Thumb-2 instruction of the covered set.
fn decode_thumb32(low: u16, high: u16, address: u32, cond: u8) -> Result<(Insn, u8), DecodeError> {
    // Coprocessors 10/11: VFP. Checked first; everything else in the coprocessor space still
    // falls through to the `Unsupported` arms below.
    if let Some(result) = crate::decode::vfp::decode_vfp(low, high, address, cond) {
        return result;
    }
    if let Some(result) = crate::decode::neon::decode_neon(low, high, cond) {
        return result;
    }
    let lo = u32::from(low);
    let hi = u32::from(high);

    // BL / BLX immediate: first halfword 11110 1 imm10, second halfword 11 J1 1 J2 imm11.
    if (lo >> 11) == 0b11110 && (hi >> 14) == 0b11 {
        let s = (lo >> 10) & 1;
        let j1 = (hi >> 13) & 1;
        let j2 = (hi >> 11) & 1;
        let i1 = !(j1 ^ s) & 1;
        let i2 = !(j2 ^ s) & 1;
        let imm =
            (s << 24) | (i1 << 23) | (i2 << 22) | ((lo & 0x03FF) << 12) | ((hi & 0x07FF) << 1);
        let target = address.wrapping_add(4).wrapping_add_signed(sext(imm, 25));
        // Bit 12 of the second halfword clear means BLX (target is ARM); its H bit must be 0.
        if (hi >> 12) & 1 == 0 {
            if hi & 1 != 0 {
                return Ok((unsupported32(lo, hi), 4));
            }
            return Ok((
                Insn::Blx {
                    target: target & !3,
                    arm: true,
                    cond,
                },
                4,
            ));
        }
        return Ok((Insn::Bl { target, cond }, 4));
    }

    // TBB / TBH.
    if lo & 0xFFF0 == 0xE8D0 && (hi & 0xFFF0 == 0xF000 || hi & 0xFFF0 == 0xF010) {
        return Ok((
            Insn::Table {
                rn: Reg((lo & 0xF) as u8),
                rm: Reg((hi & 0xF) as u8),
                halfword: hi & 0x0010 != 0,
                cond,
            },
            4,
        ));
    }

    // Note: `op2` (bits 14..12 of the second halfword) overlaps the Rd/Rt field for most groups,
    // so dispatch uses the *first* halfword's structure and, where needed, bits of the second.
    match lo >> 11 {
        // ---- 11101: load/store multiple, dual, exclusive, DP shifted register ---------
        0b11101 => {
            // LDM/STM: 1110100 00x (bit 7 of the first halfword is 0). LDRD/STRD: bit 7 set.
            if lo & 0xFE00 == 0xE800 {
                let rn = Reg((lo & 0x0F) as u8);
                // lo bit 6 = 0 is a block transfer (LDM/STM); within the 0xE8xx half of the group
                // (P = 0), bit 6 = 1 with W = 0 (bit 5 = 0) is load/store exclusive or TBB/TBH;
                // bit 6 = 1 with W = 1 (0xE86x / 0xE8Ex) is post-indexed LDRD/STRD.
                if lo & 0x0100 == 0 && lo & 0x0040 != 0 && lo & 0x0020 == 0 {
                    return Ok((exclusive(lo, hi, cond), 4));
                }
                // Bit 6 separates the two families: 0 = LDM/STM (0xE8xx), 1 = LDRD/STRD (0xE9xx).
                if lo & 0x0040 == 0 {
                    // LDM/STM: bit 4 = L (load), bit 5 = W (writeback), bit 8 = DB.
                    let load = lo & 0x0010 != 0;
                    let wb = lo & 0x0020 != 0;
                    let db = lo & 0x0100 != 0;
                    let regs = RegList((hi & 0xFFFF) as u16);
                    return Ok(if load {
                        (
                            Insn::LoadMultiple {
                                base: rn,
                                regs,
                                writeback: wb,
                                db,
                                cond,
                            },
                            4,
                        )
                    } else {
                        (
                            Insn::StoreMultiple {
                                base: rn,
                                regs,
                                writeback: wb,
                                db,
                                cond,
                            },
                            4,
                        )
                    });
                }
                // LDRD/STRD: P = bit 8, U = bit 7 is set (always add for this form), W = bit 5,
                // L = bit 4.
                let p = lo & 0x0100 != 0;
                let u = lo & 0x0080 != 0;
                let w = lo & 0x0020 != 0;
                let load = lo & 0x0010 != 0;
                let rt = Reg(((hi >> 12) & 0x0F) as u8);
                let rt2 = Reg(((hi >> 8) & 0x0F) as u8);
                let imm = ((hi & 0xFF) * 4) as i32;
                let mut delta = if u { imm } else { -imm };
                // LDRD (literal) addresses from Align(PC, 4).
                if lo & 0x0F == 0x0F && !w {
                    delta += literal_delta(address);
                }
                let offset = AddrOffset::Imm(delta);
                let mode = match (p, w) {
                    (true, false) => AddrMode::Offset,
                    (true, true) => AddrMode::PreIndexed,
                    (false, true) => AddrMode::PostIndexed,
                    (false, false) => return Err(DecodeError(lo | (hi << 16))),
                };
                return Ok(if load {
                    (
                        Insn::LoadDual {
                            rt,
                            rt2,
                            rn,
                            offset,
                            mode,
                            cond,
                        },
                        4,
                    )
                } else {
                    (
                        Insn::StoreDual {
                            rt,
                            rt2,
                            rn,
                            offset,
                            mode,
                            cond,
                        },
                        4,
                    )
                });
            }
            // 1110101 ...: data-processing (shifted register).
            if lo & 0xFE00 == 0xEA00 {
                return data_processing_shifted(lo, hi, cond);
            }
            // MRC p15, 0, Rt, c13, c0, 3 (TPIDRURO): `1110 1110 0001 1101 | Rt 1111 0111 0000`.
            if lo == 0xEE1D && hi & 0x0FFF == 0x0F70 {
                let rd = Reg(((hi >> 12) & 0xF) as u8);
                if rd != Reg::PC {
                    return Ok((Insn::ReadTpidruro { rd, cond }, 4));
                }
            }
            // 111011x: coprocessor, Advanced SIMD and FP — not in the covered set yet. Report the
            // proper size so the walker advances correctly, and let the emitter trap.
            if lo & 0xF000 == 0xE000 || lo & 0xFE00 == 0xEC00 || lo & 0xFE00 == 0xEE00 {
                return Ok((
                    Insn::Unsupported {
                        word: lo | (hi << 16),
                        kind: UnsupportedKind::Vfp,
                    },
                    4,
                ));
            }
            Err(DecodeError(lo | (hi << 16)))
        }

        // ---- 11110: DP immediate / branches and miscellaneous control ----------------
        0b11110 => {
            // Miscellaneous control (A6.3.4): `1111 0011 1011 1111 | 1000 1111 op 1111`. CLREX is
            // op 0010; the barriers (DSB/DMB/ISB) are not used by this game and trap for now.
            if lo & 0xFFF0 == 0xF3B0 && hi & 0xFF00 == 0x8F00 {
                return Ok((
                    match (hi >> 4) & 0xF {
                        0b0010 => Insn::ClearExclusive { cond },
                        // DSB, DMB, ISB.
                        0b0100..=0b0110 => Insn::Barrier { cond },
                        _ => Insn::Unsupported {
                            word: (lo << 16) | hi,
                            kind: UnsupportedKind::Other,
                        },
                    },
                    4,
                ));
            }
            // Branches: second halfword 10xx. hi[12] = 0 -> B<c>.W, hi[12] = 1 -> B.W.
            if (hi >> 14) == 0b10 {
                if (hi >> 12) & 1 == 0 {
                    let c = ((lo >> 6) & 0x0F) as u8;
                    if c >= 0x0E {
                        return Err(DecodeError(lo | (hi << 16)));
                    }
                    let offset = thumb_cond_branch_offset(lo, hi);
                    return Ok((
                        Insn::BCond {
                            target: address.wrapping_add(4).wrapping_add_signed(offset),
                            cond: c,
                        },
                        4,
                    ));
                }
                let offset = thumb_branch_offset(lo, hi);
                return Ok((
                    Insn::B {
                        target: address.wrapping_add(4).wrapping_add_signed(offset),
                        cond,
                    },
                    4,
                ));
            }
            if lo & 0x0200 == 0 {
                return data_processing_modified_imm(lo, hi, cond);
            }
            plain_binary_immediate(lo, hi, address, cond)
        }

        // ---- 11111: load/store single, DP register, coprocessor, SIMD ----------------
        0b11111 => {
            // 1111 1001 xxx0: Advanced SIMD element or structure load/store.
            if lo & 0xFF10 == 0xF900 {
                return Ok((
                    Insn::Unsupported {
                        word: lo | (hi << 16),
                        kind: UnsupportedKind::Vfp,
                    },
                    4,
                ));
            }
            if lo & 0xFE00 == 0xF800 {
                let rn = Reg((lo & 0x0F) as u8);
                let rt = Reg(((hi >> 12) & 0x0F) as u8);
                return load_store_single(lo, hi, rn, rt, address, cond);
            }
            // 1111101x: data-processing (register) — multiply, add/sub, shifts by register.
            if lo & 0xFE00 == 0xFA00 {
                return data_processing_register(lo, hi, cond);
            }
            // Coprocessor / Advanced SIMD / FP: out of the current set, but sized correctly so
            // the walker advances. The emitter traps on these.
            Ok((
                Insn::Unsupported {
                    word: lo | (hi << 16),
                    kind: UnsupportedKind::Vfp,
                },
                4,
            ))
        }

        _ => Err(DecodeError(lo | (hi << 16))),
    }
}

/// 16-bit immediate for MOVW/MOVT: `i:imm4:imm3:imm8`, where imm4 is bits 3..0 of the first
/// halfword, imm3 bits 14..12 of the second, imm8 bits 7..0 of the second, and `i` bit 10 of the
/// first halfword.
fn thumb_imm16(lo: u32, hi: u32) -> u16 {
    let i = (lo >> 10) & 1;
    let imm4 = lo & 0x0F;
    let imm3 = (hi >> 12) & 0x07;
    let imm8 = hi & 0xFF;
    ((i << 11) | (imm4 << 12) | (imm3 << 8) | imm8) as u16
}

/// 12-bit immediate for ADDW/SUBW/ADR: i:imm3:imm8.
fn thumb_imm12(lo: u32, hi: u32) -> u32 {
    let i = (lo >> 10) & 1;
    let imm3 = (hi >> 12) & 0x07;
    let imm8 = hi & 0xFF;
    (i << 11) | (imm3 << 8) | imm8
}

/// Wide conditional branch offset (B<c>.W, T3).
fn thumb_cond_branch_offset(lo: u32, hi: u32) -> i32 {
    let s = (lo >> 10) & 1;
    let j2 = (hi >> 11) & 1;
    let j1 = (hi >> 13) & 1;
    let imm6 = lo & 0x3F;
    let imm11 = hi & 0x7FF;
    let imm = (s << 20) | (j2 << 19) | (j1 << 18) | (imm6 << 12) | (imm11 << 1);
    sext(imm, 21)
}

/// Wide unconditional branch offset (B, T4).
fn thumb_branch_offset(lo: u32, hi: u32) -> i32 {
    let s = (lo >> 10) & 1;
    let i1 = !(((hi >> 13) & 1) ^ s) & 1;
    let i2 = !(((hi >> 11) & 1) ^ s) & 1;
    let imm10 = lo & 0x03FF;
    let imm11 = hi & 0x07FF;
    let imm = (s << 24) | (i1 << 23) | (i2 << 22) | (imm10 << 12) | (imm11 << 1);
    sext(imm, 25)
}

/// Data-processing (modified immediate), A6.3.1: `11110 i 0 op(4) S Rn | 0 imm3 Rd imm8`.
///
/// Rd = PC with S set selects the flag-only forms (TST, TEQ, CMN, CMP); Rn = PC turns ORR into
/// MOV and ORN into MVN. Logical operations take C from `ThumbExpandImm_C`.
fn data_processing_modified_imm(lo: u32, hi: u32, cond: u8) -> Result<(Insn, u8), DecodeError> {
    let rn = Reg((lo & 0x0F) as u8);
    let rd = Reg(((hi >> 8) & 0x0F) as u8);
    let s = lo & 0x0010 != 0;
    let opcode = (lo >> 5) & 0x0F;
    let (imm, imm_carry) = thumb_expand_imm_c(lo, hi);
    let op2 = Operand2::ImmCarry {
        value: imm,
        carry: imm_carry,
    };
    let flag_only = rd == Reg::PC && s;
    let dp = |op: AluOp, logical: bool| Insn::DataProcImm {
        op,
        rd,
        rn,
        imm,
        carry: if logical { imm_carry } else { None },
        s,
        cond,
    };
    let insn = match opcode {
        0b0000 if flag_only => Insn::Tst { rn, op2, cond },
        0b0000 => dp(AluOp::And, true),
        0b0001 => dp(AluOp::Bic, true),
        0b0010 if rn == Reg::PC => Insn::Mov { rd, op2, s, cond },
        0b0010 => dp(AluOp::Orr, true),
        0b0011 if rn == Reg::PC => dp(AluOp::Mvn, true),
        0b0011 => dp(AluOp::Orn, true),
        // TEQ has no flag-only IR form yet.
        0b0100 if flag_only => unsupported32(lo, hi),
        0b0100 => dp(AluOp::Eor, true),
        0b1000 if flag_only => Insn::Cmn { rn, op2, cond },
        0b1000 => dp(AluOp::Add, false),
        0b1010 => dp(AluOp::Adc, false),
        0b1011 => dp(AluOp::Sbc, false),
        0b1101 if flag_only => Insn::Cmp { rn, op2, cond },
        0b1101 => dp(AluOp::Sub, false),
        0b1110 => dp(AluOp::Rsb, false),
        _ => return Err(DecodeError(lo | (hi << 16))),
    };
    // Rn = PC outside MOV/MVN is UNPREDICTABLE in these encodings.
    if rn == Reg::PC && !matches!(opcode, 0b0010 | 0b0011) {
        return Ok((unsupported32(lo, hi), 4));
    }
    Ok((insn, 4))
}

/// An encoding that decodes but has no IR form yet; the emitter traps on it.
fn unsupported32(lo: u32, hi: u32) -> Insn {
    Insn::Unsupported {
        word: (lo << 16) | hi,
        kind: UnsupportedKind::Other,
    }
}

/// Data-processing (plain binary immediate), A6.3.3: `11110 i 1 op(5) Rn | 0 imm3 Rd imm8`.
fn plain_binary_immediate(
    lo: u32,
    hi: u32,
    address: u32,
    cond: u8,
) -> Result<(Insn, u8), DecodeError> {
    let rn = Reg((lo & 0x0F) as u8);
    let rd = Reg(((hi >> 8) & 0x0F) as u8);
    let opcode = (lo >> 4) & 0x1F;
    let imm12 = thumb_imm12(lo, hi);
    Ok(match opcode {
        // ADDW / SUBW; with Rn = PC these are ADR.W, relative to Align(PC, 4).
        0x00 | 0x0A if rn == Reg::PC => {
            let delta = if opcode == 0x00 {
                imm12 as i32
            } else {
                -(imm12 as i32)
            };
            (
                Insn::ComputeAddr {
                    rd,
                    base: Reg::PC,
                    offset: literal_delta(address) + delta,
                },
                4,
            )
        }
        0x00 | 0x0A => (
            Insn::DataProcImm {
                op: if opcode == 0x00 {
                    AluOp::Add
                } else {
                    AluOp::Sub
                },
                rd,
                rn,
                imm: imm12,
                carry: None,
                s: false,
                cond,
            },
            4,
        ),
        // MOVW / MOVT.
        0x04 | 0x0C => (
            Insn::Imm16 {
                rd,
                value: thumb_imm16(lo, hi),
                top: opcode == 0x0C,
                cond,
            },
            4,
        ),
        // SBFX (0x14), BFI/BFC (0x16), UBFX (0x1C). lsb = imm3:imm2; BFI/BFC encode the msb in
        // bits 4..0 of the second halfword, the extracts encode width - 1 there.
        0x14 | 0x16 | 0x1C => {
            let lsb = ((((hi >> 12) & 0x07) << 2) | ((hi >> 6) & 0x03)) as u8;
            let field = (hi & 0x1F) as u8;
            let (kind, width) = match opcode {
                0x16 => {
                    let kind = if rn == Reg::PC {
                        BitFieldKind::Clear
                    } else {
                        BitFieldKind::Insert
                    };
                    // msb < lsb is UNPREDICTABLE.
                    if field < lsb {
                        return Ok((unsupported32(lo, hi), 4));
                    }
                    (kind, field + 1 - lsb)
                }
                0x14 => (BitFieldKind::SignedExtract, field + 1),
                _ => (BitFieldKind::UnsignedExtract, field + 1),
            };
            (
                Insn::BitField {
                    kind,
                    rd,
                    rn,
                    lsb,
                    width,
                    cond,
                },
                4,
            )
        }
        // SSAT / SSAT16 / USAT / USAT16: decoded, not translated yet.
        0x10 | 0x12 | 0x18 | 0x1A => (unsupported32(lo, hi), 4),
        _ => return Err(DecodeError(lo | (hi << 16))),
    })
}

/// `ThumbExpandImm_C` (A6.3.2): the immediate `i:imm3:imm8` and the carry it produces.
///
/// `i` is bit 10 of the first halfword. When `imm12[11:10]` is zero the byte is replicated in one
/// of four patterns and C is unchanged; otherwise `1:imm12[6:0]` is rotated right by `imm12[11:7]`
/// and C is bit 31 of the result.
fn thumb_expand_imm_c(lo: u32, hi: u32) -> (u32, Option<bool>) {
    let imm12 = ((lo >> 10) & 1) << 11 | ((hi >> 12) & 0x07) << 8 | (hi & 0xFF);
    let imm8 = imm12 & 0xFF;
    if imm12 >> 10 == 0 {
        let value = match (imm12 >> 8) & 0x03 {
            0b00 => imm8,
            0b01 => (imm8 << 16) | imm8,
            0b10 => (imm8 << 24) | (imm8 << 8),
            _ => imm8 * 0x0101_0101,
        };
        return (value, None);
    }
    let value = (0x80 | (imm12 & 0x7F)).rotate_right(imm12 >> 7);
    (value, Some(value & 0x8000_0000 != 0))
}

/// `1111100 ...`: load/store single data item, A6.3.7–A6.3.10.
///
/// First halfword `11111 00 S U size L Rn`: S (bit 8) sign-extends a load, size (bits 6..5) is
/// byte/half/word, L (bit 4) loads. U (bit 7) selects the positive 12-bit offset form; with U
/// clear, bit 11 of the second halfword selects `1 P U W imm8` and otherwise the register form
/// `000000 imm2 Rm`. Rn = PC is the literal form, `[Align(PC, 4) ± imm12]` with bit 7 as U.
fn load_store_single(
    lo: u32,
    hi: u32,
    rn: Reg,
    rt: Reg,
    address: u32,
    cond: u8,
) -> Result<(Insn, u8), DecodeError> {
    let word = lo | (hi << 16);
    let signed = lo & 0x0100 != 0;
    let load = lo & 0x0010 != 0;
    let size = (lo >> 5) & 0x03;
    if size == 0b11 || (signed && !load) {
        return Err(DecodeError(word));
    }
    let load_size = match (size, signed) {
        (0b00, false) => LoadSize::U8,
        (0b00, true) => LoadSize::S8,
        (0b01, false) => LoadSize::U16,
        (0b01, true) => LoadSize::S16,
        (_, false) => LoadSize::U32,
        // LDRS with word size does not exist.
        (_, true) => return Err(DecodeError(word)),
    };
    let store_size = match size {
        0b00 => StoreSize::U8,
        0b01 => StoreSize::U16,
        _ => StoreSize::U32,
    };
    // A byte or halfword load into PC is a preload hint (PLD/PLI), which has no effect here.
    let preload = load && rt == Reg::PC && size != 0b10;

    let (offset, mode) = if rn == Reg::PC {
        if !load {
            return Err(DecodeError(word));
        }
        let imm12 = (hi & 0x0FFF) as i32;
        let delta = if lo & 0x0080 != 0 { imm12 } else { -imm12 };
        (
            AddrOffset::Imm(literal_delta(address) + delta),
            AddrMode::Offset,
        )
    } else if lo & 0x0080 != 0 {
        (AddrOffset::Imm((hi & 0x0FFF) as i32), AddrMode::Offset)
    } else if hi & 0x0800 != 0 {
        // `1 P U W imm8`. P=1 U=1 W=0 is the unprivileged LDRT/STRT, which behaves as a plain
        // offset access in user mode.
        let p = hi & 0x0400 != 0;
        let u = hi & 0x0200 != 0;
        let w = hi & 0x0100 != 0;
        let imm8 = (hi & 0xFF) as i32;
        let mode = match (p, w) {
            (true, false) => AddrMode::Offset,
            (true, true) => AddrMode::PreIndexed,
            (false, true) => AddrMode::PostIndexed,
            (false, false) => return Err(DecodeError(word)),
        };
        (AddrOffset::Imm(if u { imm8 } else { -imm8 }), mode)
    } else if (hi >> 6) & 0x3F == 0 {
        (
            AddrOffset::ShiftedReg {
                rm: Reg((hi & 0x0F) as u8),
                shift: Shift::Lsl((hi >> 4) & 0x03),
            },
            AddrMode::Offset,
        )
    } else {
        return Err(DecodeError(word));
    };

    if preload {
        // PLD/PLI have no writeback forms; with one this is UNPREDICTABLE.
        let insn = if mode.writeback() {
            unsupported32(lo, hi)
        } else {
            Insn::Nop { cond }
        };
        return Ok((insn, 4));
    }
    let insn = if load {
        Insn::Load {
            rd: rt,
            rn,
            offset,
            mode,
            size: load_size,
            cond,
        }
    } else {
        Insn::Store {
            rt,
            rn,
            offset,
            mode,
            size: store_size,
            cond,
        }
    };
    Ok((insn, 4))
}

/// `11111 01x ...`: data-processing (register) A6.3.12, parallel and miscellaneous operations
/// A6.3.13–A6.3.15, multiply A6.3.16, long multiply and divide A6.3.17.
fn data_processing_register(lo: u32, hi: u32, cond: u8) -> Result<(Insn, u8), DecodeError> {
    let word = lo | (hi << 16);
    let rn = Reg((lo & 0x0F) as u8);
    let rd = Reg(((hi >> 8) & 0x0F) as u8);
    let rm = Reg((hi & 0x0F) as u8);
    let op2 = (hi >> 4) & 0x0F;

    // 1111 1010 ...: data-processing (register).
    if lo & 0xFF00 == 0xFA00 {
        if hi & 0xF000 != 0xF000 {
            return Err(DecodeError(word));
        }
        let op1 = (lo >> 4) & 0x0F;
        // Register-controlled shifts: op1 = 0 type S, op2 = 0000.
        if lo & 0x0080 == 0 && op2 == 0 {
            let kind = match (lo >> 5) & 0x03 {
                0b00 => ShiftKind::Lsl,
                0b01 => ShiftKind::Lsr,
                0b10 => ShiftKind::Asr,
                _ => ShiftKind::Ror,
            };
            let insn = Insn::ShiftReg {
                kind,
                rd,
                rn,
                rm,
                s: lo & 0x0010 != 0,
                cond,
            };
            return Ok((insn, 4));
        }
        // Extends: op1 = 0000..0101, op2 = 1 (0) rotate(2). With Rn = PC it is the plain extend;
        // otherwise it is the extend-and-add form, which has no IR yet.
        if op1 <= 0b0101 && op2 & 0b1000 != 0 {
            if op1 & 0b1110 == 0b0010 {
                // The 16-bit-lane forms (SXTB16/UXTB16, SXTAB16/UXTAB16).
                return Ok((unsupported32(lo, hi), 4));
            }
            let rotation = (op2 & 0x03) * 8;
            let op = match op1 {
                0b0000 => ExtendOp::Sxth(rotation),
                0b0001 => ExtendOp::Uxth(rotation),
                0b0100 => ExtendOp::Sxtb(rotation),
                _ => ExtendOp::Uxtb(rotation),
            };
            if rn != Reg::PC {
                // SXTAB/SXTAH/UXTAB/UXTAH.
                return Ok((
                    Insn::ExtendAdd {
                        op,
                        rd,
                        rn,
                        rm,
                        cond,
                    },
                    4,
                ));
            }
            let insn = Insn::Extend {
                op,
                rd,
                rn: rm,
                rot: rotation,
                cond,
            };
            return Ok((insn, 4));
        }
        // Miscellaneous: op1 = 10xx, op2 = 10xx. REV/REV16/RBIT/REVSH (op1 = 1001) and CLZ
        // (op1 = 1011, op2 = 1000) read Rm; Rn must repeat it.
        if op1 & 0b1100 == 0b1000 && op2 & 0b1100 == 0b1000 {
            let op = match (op1 & 0x03, op2 & 0x03) {
                (0b01, 0b00) => ExtendOp::Rev,
                (0b01, 0b01) => ExtendOp::Rev16,
                (0b01, 0b10) => ExtendOp::Rbit,
                (0b01, 0b11) => ExtendOp::RevSh,
                (0b11, 0b00) => ExtendOp::Clz,
                (0b10, 0b00) => {
                    return Ok((Insn::Select { rd, rn, rm, cond }, 4));
                }
                // QADD/QSUB/QDADD/QDSUB.
                _ => return Ok((unsupported32(lo, hi), 4)),
            };
            if rn != rm {
                return Ok((unsupported32(lo, hi), 4));
            }
            let insn = Insn::Extend {
                op,
                rd,
                rn: rm,
                rot: 0,
                cond,
            };
            return Ok((insn, 4));
        }
        // Parallel add/subtract (op1 = 1xxx, op2 = 0xxx): op1[2:0] names the lanes, op2[2] says
        // unsigned, op2[1:0] modulo (00), saturating (01) or halving (10).
        if op1 & 0b1000 != 0 && op2 & 0b1000 == 0 {
            let lanes = match op1 & 0b111 {
                0b000 => Lanes::Add8,
                0b001 => Lanes::Add16,
                0b010 => Lanes::Asx,
                0b110 => Lanes::Sax,
                0b101 => Lanes::Sub16,
                0b100 => Lanes::Sub8,
                _ => return Err(DecodeError(word)),
            };
            let kind = match op2 & 0b11 {
                0b00 => LaneKind::Modulo,
                0b01 => LaneKind::Saturating,
                0b10 => LaneKind::Halving,
                _ => return Err(DecodeError(word)),
            };
            let op = ParallelOp {
                lanes,
                kind,
                signed: op2 & 0b100 == 0,
            };
            return Ok((
                Insn::Parallel {
                    op,
                    rd,
                    rn,
                    rm,
                    cond,
                },
                4,
            ));
        }
        return Err(DecodeError(word));
    }

    // 1111 1011 0 op1(3) Rn | Ra Rd 00 op2(2) Rm: multiply, multiply-accumulate.
    if lo & 0xFF80 == 0xFB00 {
        let op1 = (lo >> 4) & 0x07;
        let ra = Reg(((hi >> 12) & 0x0F) as u8);
        if op1 == 0 && (hi >> 4) & 0x0F == 0b0000 {
            let insn = Insn::Multiply {
                rd,
                rn,
                rm,
                rs: (ra != Reg::PC).then_some(ra),
                s: false,
                cond,
            };
            return Ok((insn, 4));
        }
        if op1 == 0 && (hi >> 4) & 0x0F == 0b0001 {
            let insn = Insn::MultiplySub {
                rd,
                rn,
                rm,
                ra,
                cond,
            };
            return Ok((insn, 4));
        }
        // The signed halfword/dual multiplies: decoded, not translated yet.
        return Ok((unsupported32(lo, hi), 4));
    }

    // 1111 1011 1 op1(3) Rn | RdLo RdHi op2(4) Rm: long multiply and divide.
    if lo & 0xFF80 == 0xFB80 {
        let op1 = (lo >> 4) & 0x07;
        let rd_lo = Reg(((hi >> 12) & 0x0F) as u8);
        let rd_hi = rd;
        let insn = match (op1, op2) {
            (0b001 | 0b011, 0b1111) => {
                if hi & 0xF000 != 0xF000 {
                    return Err(DecodeError(word));
                }
                Insn::Divide {
                    signed: op1 == 0b001,
                    rd,
                    rn,
                    rm,
                    cond,
                }
            }
            (0b000 | 0b010 | 0b100 | 0b110, 0b0000) => Insn::LongMultiply {
                lo: rd_lo,
                hi: rd_hi,
                rn,
                rm,
                signed: op1 & 0b010 == 0,
                accumulate: op1 & 0b100 != 0,
                cond,
            },
            // UMAAL, SMLALxy, SMLALD, SMLSLD.
            _ => unsupported32(lo, hi),
        };
        return Ok((insn, 4));
    }
    Err(DecodeError(word))
}

/// Data-processing (shifted register), A6.3.11: `1110101 op(4) S Rn | 0 imm3 Rd imm2 type Rm`.
fn data_processing_shifted(lo: u32, hi: u32, cond: u8) -> Result<(Insn, u8), DecodeError> {
    let rn = Reg((lo & 0x0F) as u8);
    let rd = Reg(((hi >> 8) & 0x0F) as u8);
    let rm = Reg((hi & 0x0F) as u8);
    let s = lo & 0x0010 != 0;
    let opcode = (lo >> 5) & 0x0F;
    let amount = (((hi >> 12) & 0x07) << 2) | ((hi >> 6) & 0x03);
    // DecodeImmShift: LSR/ASR #0 mean 32, ROR #0 means RRX.
    let shift = match (hi >> 4) & 0x03 {
        0b00 => Shift::Lsl(amount),
        0b01 => Shift::Lsr(if amount == 0 { 32 } else { amount }),
        0b10 => Shift::Asr(if amount == 0 { 32 } else { amount }),
        _ if amount == 0 => Shift::Rrx,
        _ => Shift::Ror(amount),
    };
    let op2 = Operand2::ShiftedReg { rm, shift };
    let flag_only = rd == Reg::PC && s;
    let dp = |op: AluOp| Insn::DataProcReg {
        op,
        rd,
        rn,
        rm,
        shift,
        s,
        cond,
    };
    let insn = match opcode {
        0b0000 if flag_only => Insn::Tst { rn, op2, cond },
        0b0000 => dp(AluOp::And),
        0b0001 => dp(AluOp::Bic),
        // MOV, and the immediate shifts, are ORR with Rn = PC.
        0b0010 if rn == Reg::PC => Insn::Mov { rd, op2, s, cond },
        0b0010 => dp(AluOp::Orr),
        0b0011 if rn == Reg::PC => dp(AluOp::Mvn),
        0b0011 => dp(AluOp::Orn),
        0b0100 if flag_only => unsupported32(lo, hi), // TEQ
        0b0100 => dp(AluOp::Eor),
        0b0110 => unsupported32(lo, hi), // PKHBT / PKHTB
        0b1000 if flag_only => Insn::Cmn { rn, op2, cond },
        0b1000 => dp(AluOp::Add),
        0b1010 => dp(AluOp::Adc),
        0b1011 => dp(AluOp::Sbc),
        0b1101 if flag_only => Insn::Cmp { rn, op2, cond },
        0b1101 => dp(AluOp::Sub),
        0b1110 => dp(AluOp::Rsb),
        _ => return Err(DecodeError(lo | (hi << 16))),
    };
    // Rn = PC outside MOV/MVN is UNPREDICTABLE in these encodings.
    let reads_pc_operand = rn == Reg::PC && !matches!(opcode, 0b0010 | 0b0011);
    Ok((
        if reads_pc_operand {
            unsupported32(lo, hi)
        } else {
            insn
        },
        4,
    ))
}
