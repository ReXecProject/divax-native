//! Independent reference interpreter over raw 16-bit Thumb halfwords.
//!
//! This is the oracle for the golden tests. It re-derives every bit field from the architecture
//! manual instead of going through [`crate::decode`], so a bug shared by the decoder and the IR
//! executor still shows up as a divergence. It covers exactly the same instruction set as the
//! decoder: the 16-bit integer core.

use divax_rt::{Cpu, GuestMemory};

/// A trap from the reference interpreter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpError {
    UndefinedInstruction(u32),
    MemoryFault(u32),
}

const NF: u32 = 1 << 31;
const ZF: u32 = 1 << 30;
const CF: u32 = 1 << 29;
const VF: u32 = 1 << 28;

/// Run one 16-bit Thumb instruction at `address`. Returns the size in bytes and whether control
/// was transferred.
pub fn step16(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    address: u32,
) -> Result<(u8, bool), InterpError> {
    let op = u32::from(read_half(mem, address)?);

    // 32-bit encodings are out of scope for the reference set.
    if (op >> 11) >= 0b11101 {
        return Err(InterpError::UndefinedInstruction(op));
    }

    let mut next_pc = address.wrapping_add(2);
    let mut branched = false;

    // Fields, re-derived independently of the decoder.
    let rd3 = (op & 0x7) as usize;
    let rn3 = ((op >> 3) & 0x7) as usize;
    let rm3 = ((op >> 6) & 0x7) as usize;
    let imm8 = op & 0xFF;
    let imm5 = (op >> 6) & 0x1F;

    let c = cpu.cpsr & CF != 0;

    match op >> 10 {
        // 000 00x: LSL (immediate)
        0b000000 | 0b000001 => {
            let (v, carry) = shift_carry(cpu.r[rn3], ShiftOp::Lsl, imm5, c);
            cpu.r[rd3] = v;
            set_logic(cpu, v, carry);
        }
        // 000 01x: LSR (immediate), 0 means 32
        0b000010 | 0b000011 => {
            let n = if imm5 == 0 { 32 } else { imm5 };
            let (v, carry) = shift_carry(cpu.r[rn3], ShiftOp::Lsr, n, c);
            cpu.r[rd3] = v;
            set_logic(cpu, v, carry);
        }
        // 000 10x: ASR (immediate), 0 means 32
        0b000100 | 0b000101 => {
            let n = if imm5 == 0 { 32 } else { imm5 };
            let (v, carry) = shift_carry(cpu.r[rn3], ShiftOp::Asr, n, c);
            cpu.r[rd3] = v;
            set_logic(cpu, v, carry);
        }
        // 000 11x: ADD/SUB register or imm3
        0b000110 | 0b000111 => {
            let sub = op & 0x0200 != 0;
            let a = cpu.r[rn3];
            let b = if op & 0x0400 != 0 {
                (op >> 6) & 0x7
            } else {
                cpu.r[rm3]
            };
            let (v, n, z, cf, vf) = if sub {
                sub_flags(a, b)
            } else {
                add_flags(a, b)
            };
            cpu.r[rd3] = v;
            set_nzcv(cpu, n, z, cf, vf);
        }
        // 001 00x: MOV Rd, #imm8
        0b001000 | 0b001001 => {
            let d = ((op >> 8) & 0x7) as usize;
            cpu.r[d] = imm8;
            set_logic(cpu, imm8, None);
        }
        // 001 01x: CMP Rn, #imm8
        0b001010 | 0b001011 => {
            let n = ((op >> 8) & 0x7) as usize;
            let (_, _, z, cf, vf) = sub_flags(cpu.r[n], imm8);
            let v = cpu.r[n].wrapping_sub(imm8);
            set_nzcv(cpu, v & NF != 0, z, cf, vf);
        }
        // 001 10x: ADD Rd, #imm8
        0b001100 | 0b001101 => {
            let d = ((op >> 8) & 0x7) as usize;
            let (v, n, z, cf, vf) = add_flags(cpu.r[d], imm8);
            cpu.r[d] = v;
            set_nzcv(cpu, n, z, cf, vf);
        }
        // 001 11x: SUB Rd, #imm8
        0b001110 | 0b001111 => {
            let d = ((op >> 8) & 0x7) as usize;
            let (v, n, z, cf, vf) = sub_flags(cpu.r[d], imm8);
            cpu.r[d] = v;
            set_nzcv(cpu, n, z, cf, vf);
        }
        // 010 000: data-processing register (only the plain forms are in the covered set)
        0b010000 => {
            let d = (op & 0x7) as usize;
            let m = ((op >> 3) & 0x7) as usize;
            match (op >> 6) & 0xF {
                0x2 | 0x3 | 0x4 | 0x7 => {
                    let kind = match (op >> 6) & 0xF {
                        0x2 => ShiftOp::Lsl,
                        0x3 => ShiftOp::Lsr,
                        0x4 => ShiftOp::Asr,
                        _ => ShiftOp::Ror,
                    };
                    let (v, carry) = shift_carry(cpu.r[d], kind, cpu.r[m] & 0xFF, c);
                    cpu.r[d] = v;
                    set_logic(cpu, v, carry);
                }
                0x0 => {
                    let v = cpu.r[d] & cpu.r[m];
                    cpu.r[d] = v;
                    set_logic(cpu, v, None);
                }
                0x1 => {
                    let v = cpu.r[d] ^ cpu.r[m];
                    cpu.r[d] = v;
                    set_logic(cpu, v, None);
                }
                0x8 => {
                    let v = cpu.r[d] & cpu.r[m];
                    set_logic(cpu, v, None);
                }
                // ADC / SBC: AddWithCarry(Rdn, Rm or NOT Rm, C) from the manual's pseudocode.
                0x5 | 0x6 => {
                    let b = if (op >> 6) & 0xF == 0x5 {
                        cpu.r[m]
                    } else {
                        !cpu.r[m]
                    };
                    let (v, n, z, cf, vf) = add_with_carry(cpu.r[d], b, c);
                    cpu.r[d] = v;
                    set_nzcv(cpu, n, z, cf, vf);
                }
                0x9 => {
                    // NEG Rd, Rm == RSB Rd, Rm, #0
                    let (v, n, z, cf, vf) = sub_flags(0, cpu.r[m]);
                    cpu.r[d] = v;
                    set_nzcv(cpu, n, z, cf, vf);
                }
                0xA => {
                    let a = cpu.r[d];
                    let b = cpu.r[m];
                    let v = a.wrapping_sub(b);
                    let (_, _, z, cf, vf) = sub_flags(a, b);
                    set_nzcv(cpu, v & NF != 0, z, cf, vf);
                }
                0xB => {
                    // CMN Rn, Rm: flags from Rn + Rm, no writeback
                    let (_, n, z, cf, vf) = add_flags(cpu.r[d], cpu.r[m]);
                    set_nzcv(cpu, n, z, cf, vf);
                }
                0xC => {
                    let v = cpu.r[d] | cpu.r[m];
                    cpu.r[d] = v;
                    set_logic(cpu, v, None);
                }
                0xD => {
                    let v = cpu.r[d].wrapping_mul(cpu.r[m]);
                    cpu.r[d] = v;
                    set_logic(cpu, v, None);
                }
                0xE => {
                    let v = cpu.r[d] & !cpu.r[m];
                    cpu.r[d] = v;
                    set_logic(cpu, v, None);
                }
                0xF => {
                    let v = !cpu.r[m];
                    cpu.r[d] = v;
                    set_logic(cpu, v, None);
                }
                _ => unreachable!("every 4-bit opcode is listed"),
            }
        }
        // 010 001: high-register operations, BX
        0b010001 => {
            let m = ((op >> 3) & 0xF) as usize;
            let d = (((op >> 4) & 0x8) | (op & 0x7)) as usize;
            let opc = (op >> 8) & 0x3;
            // ADD Rd, PC adds this instruction's address + 4 (A8.8.6: PC reads as address + 4).
            if opc == 0b00 && m == 15 && d != 15 && d != 13 {
                cpu.r[d] = cpu.r[d].wrapping_add(address.wrapping_add(4));
                cpu.r[15] = address.wrapping_add(2);
                return Ok((2, false));
            }
            // Other uses of PC as a source or destination of ADD/CMP/MOV are outside the
            // reference set.
            if opc != 0b11 && (d == 15 || m == 15) {
                return Err(InterpError::UndefinedInstruction(op));
            }
            // BX/BLX: bits 2..0 are (0); anything else is UNPREDICTABLE.
            if opc == 0b11 && op & 0x7 != 0 {
                return Err(InterpError::UndefinedInstruction(op));
            }
            match opc {
                0b00 => cpu.r[d] = cpu.r[d].wrapping_add(cpu.r[m]),
                0b01 => {
                    let a = cpu.r[d];
                    let b = cpu.r[m];
                    let (_, _, z, cf, vf) = sub_flags(a, b);
                    let v = a.wrapping_sub(b);
                    set_nzcv(cpu, v & NF != 0, z, cf, vf);
                }
                0b10 => cpu.r[d] = cpu.r[m],
                _ => {
                    let target = cpu.r[m] & !1;
                    if op & 0x0080 != 0 {
                        // BLX Rm: LR = next instruction | 1 (target was read first).
                        cpu.r[14] = address.wrapping_add(2) | 1;
                    }
                    next_pc = target;
                    branched = true;
                }
            }
        }
        // 010 01x: LDR Rt, [PC, #imm8*4]
        0b010010 | 0b010011 => {
            let t = ((op >> 8) & 0x7) as usize;
            let base = address.wrapping_add(4) & !3;
            cpu.r[t] = read_word(mem, base.wrapping_add(imm8 * 4))?;
        }
        // 010 1xx: load/store with register offset
        0b010100..=0b010111 => {
            let m = ((op >> 6) & 0x7) as usize;
            let n = ((op >> 3) & 0x7) as usize;
            let t = (op & 0x7) as usize;
            let addr = cpu.r[n].wrapping_add(cpu.r[m]);
            match (op >> 9) & 0x7 {
                0b000 => write_word(mem, addr, cpu.r[t])?,
                0b001 => write_half(mem, addr, cpu.r[t] as u16)?,
                0b010 => write_byte(mem, addr, cpu.r[t] as u8)?,
                0b011 => cpu.r[t] = read_byte(mem, addr)? as i8 as i32 as u32,
                0b100 => cpu.r[t] = read_word(mem, addr)?,
                0b101 => cpu.r[t] = u32::from(read_half(mem, addr)?),
                0b110 => cpu.r[t] = u32::from(read_byte(mem, addr)?),
                _ => cpu.r[t] = u32::from(read_half(mem, addr)?) as i16 as i32 as u32,
            }
        }
        // 011 xxx: LDR/STR immediate (word or byte)
        0b011000..=0b011111 => {
            let byte = op & 0x1000 != 0;
            let load = op & 0x0800 != 0;
            let off = if byte { imm5 } else { imm5 * 4 };
            let n = ((op >> 3) & 0x7) as usize;
            let t = (op & 0x7) as usize;
            let addr = cpu.r[n].wrapping_add(off);
            if load {
                cpu.r[t] = if byte {
                    u32::from(read_byte(mem, addr)?)
                } else {
                    read_word(mem, addr)?
                };
            } else if byte {
                write_byte(mem, addr, cpu.r[t] as u8)?;
            } else {
                write_word(mem, addr, cpu.r[t])?;
            }
        }
        // opA 1000: STRH (bit 11 clear) / LDRH (bit 11 set), imm5*2
        0b100000..=0b100011 => {
            let load = op & 0x0800 != 0;
            let n = ((op >> 3) & 0x7) as usize;
            let t = (op & 0x7) as usize;
            let addr = cpu.r[n].wrapping_add(imm5 * 2);
            if load {
                cpu.r[t] = u32::from(read_half(mem, addr)?);
            } else {
                write_half(mem, addr, cpu.r[t] as u16)?;
            }
        }
        // opA 1001: STR / LDR Rt, [SP, #imm8*4]
        0b100100..=0b100111 => {
            let load = op & 0x0800 != 0;
            let t = ((op >> 8) & 0x7) as usize;
            let addr = cpu.r[13].wrapping_add(imm8 * 4);
            if load {
                cpu.r[t] = read_word(mem, addr)?;
            } else {
                write_word(mem, addr, cpu.r[t])?;
            }
        }
        // 10100: ADR Rd, #imm8*4
        0b101000 | 0b101001 => {
            let t = ((op >> 8) & 0x7) as usize;
            let base = address.wrapping_add(4) & !3;
            cpu.r[t] = base.wrapping_add(imm8 * 4);
        }
        // 10101: ADD Rd, SP, #imm8*4
        0b101010 | 0b101011 => {
            let t = ((op >> 8) & 0x7) as usize;
            cpu.r[t] = cpu.r[13].wrapping_add(imm8 * 4);
        }
        // 1011: miscellaneous 16-bit instructions (A6.2.5)
        0b101100..=0b101111 => {
            let result = misc(cpu, mem, op, address)?;
            next_pc = result.0;
            branched = result.1;
        }
        // 11000: STMIA Rn!; 11001: LDMIA Rn{!} (writeback unless Rn is in the list)
        0b110000..=0b110011 => {
            if op & 0xFF == 0 {
                // An empty register list is UNPREDICTABLE.
                return Err(InterpError::UndefinedInstruction(op));
            }
            let n = ((op >> 8) & 0x7) as usize;
            let load = op & 0x0800 != 0;
            let in_list = op & (1 << n) != 0;
            let mut addr = cpu.r[n];
            for (i, r) in cpu.r.iter_mut().enumerate().take(8) {
                if op & (1 << i) != 0 {
                    if load {
                        *r = read_word(mem, addr)?;
                    } else {
                        write_word(mem, addr, *r)?;
                    }
                    addr = addr.wrapping_add(4);
                }
            }
            if !(load && in_list) {
                cpu.r[n] = addr;
            }
        }
        // 110 1xx: conditional branch (cond >= 0xE is UDF/SVC, outside the reference set)
        0b110100..=0b110111 => {
            let cond = ((op >> 8) & 0xF) as u8;
            if cond >= 0x0E {
                return Err(InterpError::UndefinedInstruction(op));
            }
            let raw = (op & 0xFF) << 1;
            let offset = sign_extend(raw, 9);
            if eval_cond(cpu, cond) {
                next_pc = address.wrapping_add(4).wrapping_add_signed(offset);
                branched = true;
            }
        }
        // 111 00x: unconditional branch
        0b111000 | 0b111001 => {
            let offset = sign_extend((op & 0x7FF) << 1, 12);
            next_pc = address.wrapping_add(4).wrapping_add_signed(offset);
            branched = true;
        }
        _ => return Err(InterpError::UndefinedInstruction(op)),
    }

    if !branched {
        next_pc = address.wrapping_add(2);
    }
    cpu.r[15] = next_pc;
    Ok((2, branched))
}

/// The 101xxx group. Returns the next PC and whether control was transferred.
fn misc(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    op: u32,
    address: u32,
) -> Result<(u32, bool), InterpError> {
    let mut next_pc = address.wrapping_add(2);
    let mut branched = false;

    // 1011 0000 S imm7: ADD/SUB SP, SP, #imm7*4
    if (op >> 8) == 0b1011_0000 {
        let imm = (op & 0x7F) * 4;
        cpu.r[13] = if op & 0x0080 != 0 {
            cpu.r[13].wrapping_sub(imm)
        } else {
            cpu.r[13].wrapping_add(imm)
        };
        return Ok((next_pc, false));
    }
    // 1011 [op]0 [i]1: CBZ / CBNZ
    if op & 0xF500 == 0xB100 {
        let nonzero = op & 0x0800 != 0;
        let i = (op >> 9) & 1;
        let offset = ((i << 6) | (((op >> 3) & 0x1F) << 1)) as i32;
        let t = (op & 0x7) as usize;
        let take = if nonzero {
            cpu.r[t] != 0
        } else {
            cpu.r[t] == 0
        };
        if take {
            next_pc = address.wrapping_add(4).wrapping_add_signed(offset);
            branched = true;
        }
        return Ok((next_pc, branched));
    }
    // 1011 0010: extend
    if op & 0x0F00 == 0x0200 {
        let m = ((op >> 3) & 0x7) as usize;
        let d = (op & 0x7) as usize;
        cpu.r[d] = match (op >> 6) & 0x3 {
            0b00 => cpu.r[m] as i16 as i32 as u32,
            0b01 => cpu.r[m] as i8 as i32 as u32,
            0b10 => cpu.r[m] & 0xFFFF,
            _ => cpu.r[m] & 0xFF,
        };
        return Ok((next_pc, false));
    }
    // PUSH / POP with an empty list are UNPREDICTABLE.
    if op & 0x0600 == 0x0400 && op & 0x01FF == 0 {
        return Err(InterpError::UndefinedInstruction(op));
    }
    // 1011 0100: PUSH
    if op & 0x0E00 == 0x0400 {
        let mut regs: Vec<usize> = (0..8).filter(|i| op & (1 << i) != 0).collect();
        if op & 0x0100 != 0 {
            regs.push(14);
        }
        let mut sp = cpu.r[13];
        for i in regs.iter().rev() {
            sp = sp.wrapping_sub(4);
            write_word(mem, sp, cpu.r[*i])?;
        }
        cpu.r[13] = sp;
        return Ok((next_pc, false));
    }
    // 1011 1100: POP
    if op & 0x0E00 == 0x0C00 {
        let mut regs: Vec<usize> = (0..8).filter(|i| op & (1 << i) != 0).collect();
        let pop_pc = op & 0x0100 != 0;
        if pop_pc {
            regs.push(15);
        }
        let mut sp = cpu.r[13];
        for i in regs {
            cpu.r[i] = read_word(mem, sp)?;
            sp = sp.wrapping_add(4);
        }
        cpu.r[13] = sp;
        if pop_pc {
            next_pc = cpu.r[15] & !1;
            branched = true;
        }
        return Ok((next_pc, branched));
    }
    // 1011 1111: IT (mask != 0) and the hints NOP/YIELD/WFE/WFI/SEV. The ITSTATE an IT sets is
    // the caller's concern; for a single step all of these leave the register state alone.
    if (op >> 8) == 0b1011_1111 {
        let hint = (op >> 4) & 0xF;
        if op & 0xF == 0 && hint > 4 {
            return Err(InterpError::UndefinedInstruction(op));
        }
        return Ok((next_pc, false));
    }
    // 1011 1010: REV / REV16 / REVSH (opc 10 is undefined)
    if op & 0x0F00 == 0x0A00 {
        let m = ((op >> 3) & 0x7) as usize;
        let d = (op & 0x7) as usize;
        cpu.r[d] = match (op >> 6) & 0x3 {
            0b00 => cpu.r[m].swap_bytes(),
            0b01 => {
                let v = cpu.r[m];
                ((v & 0x00FF_00FF) << 8) | ((v & 0xFF00_FF00) >> 8)
            }
            0b11 => (cpu.r[m] as u16).swap_bytes() as i16 as i32 as u32,
            _ => return Err(InterpError::UndefinedInstruction(op)),
        };
        return Ok((next_pc, false));
    }
    Err(InterpError::UndefinedInstruction(op))
}

#[derive(Clone, Copy)]
enum ShiftOp {
    Lsl,
    Lsr,
    Asr,
    Ror,
}

fn shift_carry(value: u32, kind: ShiftOp, n: u32, _carry_in: bool) -> (u32, Option<bool>) {
    match kind {
        ShiftOp::Lsl => {
            if n == 0 {
                (value, None)
            } else if n < 32 {
                (value << n, Some((value >> (32 - n)) & 1 != 0))
            } else if n == 32 {
                (0, Some(value & 1 != 0))
            } else {
                (0, Some(false))
            }
        }
        ShiftOp::Lsr => {
            if n == 0 {
                (value, None)
            } else if n < 32 {
                (value >> n, Some((value >> (n - 1)) & 1 != 0))
            } else if n == 32 {
                (0, Some(value & 0x8000_0000 != 0))
            } else {
                (0, Some(false))
            }
        }
        ShiftOp::Ror => {
            // A zero amount leaves value and carry alone; a multiple of 32 keeps the value and
            // copies bit 31 into C.
            if n == 0 {
                (value, None)
            } else {
                let v = value.rotate_right(n % 32);
                (v, Some(v & 0x8000_0000 != 0))
            }
        }
        ShiftOp::Asr => {
            if n == 0 {
                (value, None)
            } else if n < 32 {
                (
                    ((value as i32) >> n) as u32,
                    Some((value >> (n - 1)) & 1 != 0),
                )
            } else {
                (
                    ((value as i32) >> 31) as u32,
                    Some(value & 0x8000_0000 != 0),
                )
            }
        }
    }
}

fn set_logic(cpu: &mut Cpu, result: u32, carry: Option<bool>) {
    let mut cpsr = cpu.cpsr & !(NF | ZF);
    if result & NF != 0 {
        cpsr |= NF;
    }
    if result == 0 {
        cpsr |= ZF;
    }
    if let Some(c) = carry {
        cpsr &= !CF;
        if c {
            cpsr |= CF;
        }
    }
    cpu.cpsr = cpsr;
}

fn set_nzcv(cpu: &mut Cpu, n: bool, z: bool, c: bool, v: bool) {
    let mut cpsr = cpu.cpsr & !(NF | ZF | CF | VF);
    if n {
        cpsr |= NF;
    }
    if z {
        cpsr |= ZF;
    }
    if c {
        cpsr |= CF;
    }
    if v {
        cpsr |= VF;
    }
    cpu.cpsr = cpsr;
}

fn add_flags(a: u32, b: u32) -> (u32, bool, bool, bool, bool) {
    let (v, carry) = a.overflowing_add(b);
    let overflow = ((a ^ v) & (b ^ v) & 0x8000_0000) != 0;
    (v, v & NF != 0, v == 0, carry, overflow)
}

/// `AddWithCarry(x, y, carry_in)` (ARMv7-A A2.2.1), computed on the unsigned and signed sums.
fn add_with_carry(x: u32, y: u32, carry_in: bool) -> (u32, bool, bool, bool, bool) {
    let unsigned_sum = u64::from(x) + u64::from(y) + u64::from(carry_in);
    let signed_sum = i64::from(x as i32) + i64::from(y as i32) + i64::from(carry_in);
    let result = unsigned_sum as u32;
    let carry_out = u64::from(result) != unsigned_sum;
    let overflow = i64::from(result as i32) != signed_sum;
    (result, result & NF != 0, result == 0, carry_out, overflow)
}

fn sub_flags(a: u32, b: u32) -> (u32, bool, bool, bool, bool) {
    let v = a.wrapping_sub(b);
    let overflow = ((a ^ b) & (a ^ v) & 0x8000_0000) != 0;
    (v, v & NF != 0, v == 0, a >= b, overflow)
}

fn eval_cond(cpu: &Cpu, cond: u8) -> bool {
    let n = cpu.cpsr & NF != 0;
    let z = cpu.cpsr & ZF != 0;
    let c = cpu.cpsr & CF != 0;
    let v = cpu.cpsr & VF != 0;
    match cond {
        0x0 => z,
        0x1 => !z,
        0x2 => c,
        0x3 => !c,
        0x4 => n,
        0x5 => !n,
        0x6 => v,
        0x7 => !v,
        0x8 => c && !z,
        0x9 => !c || z,
        0xA => n == v,
        0xB => n != v,
        0xC => !z && n == v,
        0xD => z || n != v,
        _ => true,
    }
}

fn sign_extend(value: u32, bits: u32) -> i32 {
    ((value << (32 - bits)) as i32) >> (32 - bits)
}

fn read_half(mem: &GuestMemory, addr: u32) -> Result<u16, InterpError> {
    mem.read_u16(addr).ok_or(InterpError::MemoryFault(addr))
}
fn read_word(mem: &GuestMemory, addr: u32) -> Result<u32, InterpError> {
    mem.read_u32(addr).ok_or(InterpError::MemoryFault(addr))
}
fn read_byte(mem: &GuestMemory, addr: u32) -> Result<u8, InterpError> {
    mem.read_u8(addr).ok_or(InterpError::MemoryFault(addr))
}
fn write_word(mem: &mut GuestMemory, addr: u32, v: u32) -> Result<(), InterpError> {
    mem.write_u32(addr, v).ok_or(InterpError::MemoryFault(addr))
}
fn write_half(mem: &mut GuestMemory, addr: u32, v: u16) -> Result<(), InterpError> {
    mem.write_u16(addr, v).ok_or(InterpError::MemoryFault(addr))
}
fn write_byte(mem: &mut GuestMemory, addr: u32, v: u8) -> Result<(), InterpError> {
    mem.write_u8(addr, v).ok_or(InterpError::MemoryFault(addr))
}
