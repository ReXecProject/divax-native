//! Non-ALU instruction semantics shared by the IR executor and generated guest code: memory
//! access widths, block transfers, extends, bitfields, long multiply and divide.
//!
//! Like [`crate::alu`], these are the single definition both sides call. Memory errors come back
//! as `Err(address)`; the executor turns that into an error value and generated code into a guest
//! fault, but neither re-implements the access itself.

use crate::{Cpu, GuestMemory};

/// Access width of a single load or store; loads of the signed forms sign-extend to 32 bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Width {
    U8,
    S8,
    U16,
    S16,
    U32,
}

/// Load one value. `Err` carries the faulting guest address.
#[inline]
pub fn load(mem: &GuestMemory, addr: u32, width: Width) -> Result<u32, u32> {
    let value = match width {
        Width::U8 => mem.read_u8(addr).map(u32::from),
        Width::S8 => mem.read_u8(addr).map(|v| v as i8 as i32 as u32),
        Width::U16 => mem.read_u16(addr).map(u32::from),
        Width::S16 => mem.read_u16(addr).map(|v| v as i16 as i32 as u32),
        Width::U32 => mem.read_u32(addr),
    };
    value.ok_or(addr)
}

/// Store the low `width` bits of `value`. Signed widths store like their unsigned forms.
#[inline]
pub fn store(mem: &mut GuestMemory, addr: u32, width: Width, value: u32) -> Result<(), u32> {
    let done = match width {
        Width::U8 | Width::S8 => mem.write_u8(addr, value as u8),
        Width::U16 | Width::S16 => mem.write_u16(addr, value as u16),
        Width::U32 => mem.write_u32(addr, value),
    };
    done.ok_or(addr)
}

/// Lowest address and written-back base of a block transfer of `regs` (IA or DB).
#[inline]
fn block_range(base: u32, regs: u16, db: bool) -> (u32, u32) {
    let bytes = regs.count_ones() * 4;
    if db {
        let lowest = base.wrapping_sub(bytes);
        (lowest, lowest)
    } else {
        (base, base.wrapping_add(bytes))
    }
}

/// LDM{IA,DB}: registers in ascending order from ascending addresses. The base is written back
/// after the loads, so with `writeback` it wins over a loaded value for the same register.
#[inline]
pub fn ldm(
    cpu: &mut Cpu,
    mem: &GuestMemory,
    base: usize,
    regs: u16,
    writeback: bool,
    db: bool,
) -> Result<(), u32> {
    let (mut addr, after) = block_range(cpu.r[base], regs, db);
    for (reg, r) in cpu.r.iter_mut().enumerate().take(16) {
        if regs & (1 << reg) != 0 {
            *r = load(mem, addr, Width::U32)?;
            addr = addr.wrapping_add(4);
        }
    }
    if writeback {
        cpu.r[base] = after;
    }
    Ok(())
}

/// STM{IA,DB}: registers in ascending order to ascending addresses, values read before writeback.
#[inline]
pub fn stm(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    base: usize,
    regs: u16,
    writeback: bool,
    db: bool,
) -> Result<(), u32> {
    let (mut addr, after) = block_range(cpu.r[base], regs, db);
    for (reg, &r) in cpu.r.iter().enumerate().take(16) {
        if regs & (1 << reg) != 0 {
            store(mem, addr, Width::U32, r)?;
            addr = addr.wrapping_add(4);
        }
    }
    if writeback {
        cpu.r[base] = after;
    }
    Ok(())
}

/// PUSH = STMDB SP!.
#[inline]
pub fn push(cpu: &mut Cpu, mem: &mut GuestMemory, regs: u16) -> Result<(), u32> {
    stm(cpu, mem, 13, regs, true, true)
}

/// POP = LDMIA SP!. A popped PC is left in r15 as loaded; the caller branches to it.
#[inline]
pub fn pop(cpu: &mut Cpu, mem: &GuestMemory, regs: u16) -> Result<(), u32> {
    ldm(cpu, mem, 13, regs, true, false)
}

/// Extend and byte-reverse operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ext {
    Clz,
    Rev,
    Rev16,
    RevSh,
    Rbit,
    Sxtb,
    Sxth,
    Uxtb,
    Uxth,
}

/// `Rd = op(Rm)`. For the extends, `rotation` (0, 8, 16 or 24) rotates Rm right first:
/// `SXTB Rd, Rm, ROR #n` is `SignExtend(ROR(Rm, n)<7:0>)`.
#[inline]
pub fn extend(op: Ext, value: u32, rotation: u32) -> u32 {
    let rotated = value.rotate_right(rotation & 0x1F);
    match op {
        Ext::Clz => value.leading_zeros(),
        Ext::Rev => value.swap_bytes(),
        Ext::Rev16 => ((value & 0x00FF_00FF) << 8) | ((value & 0xFF00_FF00) >> 8),
        Ext::RevSh => (value as u16).swap_bytes() as i16 as i32 as u32,
        Ext::Rbit => value.reverse_bits(),
        Ext::Sxtb => rotated as u8 as i8 as i32 as u32,
        Ext::Sxth => rotated as u16 as i16 as i32 as u32,
        Ext::Uxtb => rotated & 0xFF,
        Ext::Uxth => rotated & 0xFFFF,
    }
}

/// SXTAB/SXTAH/UXTAB/UXTAH: `rn + extend(rotate(rm))`.
#[inline]
pub fn extend_add(op: Ext, rn: u32, rm: u32, rotation: u32) -> u32 {
    rn.wrapping_add(extend(op, rm, rotation))
}

/// The lanes and operation of a parallel add/subtract (ARMv7-A A6.3.13/14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lanes {
    Add8,
    Add16,
    /// High half: Rn.hi + Rm.lo; low half: Rn.lo - Rm.hi.
    Asx,
    /// High half: Rn.hi - Rm.lo; low half: Rn.lo + Rm.hi.
    Sax,
    Sub8,
    Sub16,
}

/// How a lane's result is formed: modulo with GE flags (SADD8, UADD8, ...), saturating (QADD8,
/// UQADD8, ...) or halving (SHADD8, UHADD8, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneKind {
    Modulo,
    Saturating,
    Halving,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parallel {
    pub lanes: Lanes,
    pub kind: LaneKind,
    pub signed: bool,
}

/// A parallel add/subtract: the result and, for the modulo forms, the new GE[3:0]. A byte lane
/// sets its GE bit, a halfword lane its two; the bit means "≥ 0" for signed lanes and "no carry
/// out of a subtraction / a carry out of an addition" for unsigned ones.
pub fn parallel(op: Parallel, rn: u32, rm: u32) -> (u32, Option<u32>) {
    let byte = matches!(op.lanes, Lanes::Add8 | Lanes::Sub8);
    let (width, count) = if byte { (8, 4) } else { (16, 2) };
    let mask = (1u32 << width) - 1;
    let lane = |v: u32, i: u32| -> i64 {
        let raw = (v >> (i * width)) & mask;
        if op.signed {
            // Sign-extend the lane.
            ((raw << (32 - width)) as i32 >> (32 - width)) as i64
        } else {
            i64::from(raw)
        }
    };
    let (lo, hi) = if op.signed {
        (-(1i64 << (width - 1)), (1i64 << (width - 1)) - 1)
    } else {
        (0, i64::from(mask))
    };
    let mut result = 0u32;
    let mut ge = 0u32;
    for i in 0..count {
        // Which operand lane pairs with lane i, and whether it adds.
        let (a, b, add) = match op.lanes {
            Lanes::Add8 | Lanes::Add16 => (lane(rn, i), lane(rm, i), true),
            Lanes::Sub8 | Lanes::Sub16 => (lane(rn, i), lane(rm, i), false),
            Lanes::Asx => (lane(rn, i), lane(rm, 1 - i), i == 1),
            Lanes::Sax => (lane(rn, i), lane(rm, 1 - i), i == 0),
        };
        let exact = if add { a + b } else { a - b };
        let value = match op.kind {
            LaneKind::Modulo => exact,
            LaneKind::Saturating => exact.clamp(lo, hi),
            LaneKind::Halving => exact >> 1,
        };
        result |= ((value as u32) & mask) << (i * width);
        let flag = if op.signed || !add {
            exact >= 0
        } else {
            exact > i64::from(mask)
        };
        if flag {
            ge |= if byte { 1 << i } else { 0b11 << (2 * i) };
        }
    }
    (result, (op.kind == LaneKind::Modulo).then_some(ge))
}

/// SEL: each byte from `rn` where its GE bit is set, else from `rm`.
#[inline]
pub fn select(cpsr: u32, rn: u32, rm: u32) -> u32 {
    let ge = (cpsr >> Cpu::GE_SHIFT) & 0xF;
    let mut mask = 0u32;
    for i in 0..4 {
        if ge & (1 << i) != 0 {
            mask |= 0xFF << (8 * i);
        }
    }
    (rn & mask) | (rm & !mask)
}

/// Run a parallel add/subtract on the CPU: `rd = op(rn, rm)`, GE updated by the modulo forms.
#[inline]
pub fn parallel_op(cpu: &mut Cpu, op: Parallel, rd: u8, rn: u8, rm: u8) {
    let (value, ge) = parallel(op, cpu.r[usize::from(rn)], cpu.r[usize::from(rm)]);
    if let Some(ge) = ge {
        cpu.cpsr = (cpu.cpsr & !(0xF << Cpu::GE_SHIFT)) | (ge << Cpu::GE_SHIFT);
    }
    cpu.r[usize::from(rd)] = value;
}

/// Bitfield operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bf {
    Clear,
    Insert,
    UnsignedExtract,
    SignedExtract,
}

/// BFC/BFI write `width` bits of `dst` at `lsb`; UBFX/SBFX read them from `src`.
#[inline]
pub fn bitfield(op: Bf, dst: u32, src: u32, lsb: u32, width: u32) -> u32 {
    let mask_of = |bits: u32| {
        if bits >= 32 {
            u32::MAX
        } else {
            (1u32 << bits) - 1
        }
    };
    if lsb >= 32 {
        return match op {
            Bf::Clear | Bf::Insert => dst,
            _ => 0,
        };
    }
    let width = width.min(32 - lsb);
    let field = mask_of(width) << lsb;
    match op {
        Bf::Clear => dst & !field,
        Bf::Insert => (dst & !field) | ((src << lsb) & field),
        Bf::UnsignedExtract | Bf::SignedExtract if width == 0 => 0,
        Bf::UnsignedExtract => (src >> lsb) & mask_of(width),
        Bf::SignedExtract => {
            let raw = (src >> lsb) & mask_of(width);
            let unused = 32 - width;
            (((raw << unused) as i32) >> unused) as u32
        }
    }
}

/// UMULL/SMULL (and with `accumulate`, UMLAL/SMLAL) as a 64-bit value: `acc + a * b`.
#[inline]
pub fn long_multiply(a: u32, b: u32, signed: bool, accumulate: Option<u64>) -> u64 {
    let product = if signed {
        (i64::from(a as i32) * i64::from(b as i32)) as u64
    } else {
        u64::from(a) * u64::from(b)
    };
    accumulate.map_or(product, |acc| acc.wrapping_add(product))
}

/// SDIV/UDIV with the ARMv7 convention that division by zero yields zero.
#[inline]
pub fn divide(a: u32, b: u32, signed: bool) -> u32 {
    if b == 0 {
        0
    } else if signed {
        (a as i32).wrapping_div(b as i32) as u32
    } else {
        a / b
    }
}

/// MOVW writes a zero-extended halfword; MOVT replaces the top half and keeps the bottom.
#[inline]
pub fn imm16(old: u32, value: u16, top: bool) -> u32 {
    if top {
        (u32::from(value) << 16) | (old & 0xFFFF)
    } else {
        u32::from(value)
    }
}

/// LDREX / LDREXB / LDREXH / LDREXD: load `size` bytes (1, 2, 4 or 8) and reserve the address.
/// An unaligned address is an alignment fault on the hardware, reported here as a fault.
pub fn load_exclusive(cpu: &mut Cpu, mem: &GuestMemory, addr: u32, size: u32) -> Result<u64, u32> {
    if !addr.is_multiple_of(size) {
        return Err(addr);
    }
    let value = match size {
        1 => mem.read_u8(addr).map(u64::from),
        2 => mem.read_u16(addr).map(u64::from),
        4 => mem.read_u32(addr).map(u64::from),
        _ => mem.read_u64(addr),
    }
    .ok_or(addr)?;
    cpu.exclusive = crate::cpu::Exclusive { addr, size, value };
    Ok(value)
}

/// STREX & co.: store `value` if this CPU still holds a reservation for exactly `addr`/`size`
/// and the memory still holds what LDREX read, as one atomic compare-and-swap, so another guest
/// thread's store in between makes it fail as the global monitor would. Returns the status
/// register's value (0 stored, 1 not); the reservation is released either way.
pub fn store_exclusive(
    cpu: &mut Cpu,
    mem: &GuestMemory,
    addr: u32,
    size: u32,
    value: u64,
) -> Result<u32, u32> {
    if !addr.is_multiple_of(size) || !mem.contains(addr, size) {
        return Err(addr);
    }
    let reservation = std::mem::take(&mut cpu.exclusive);
    if reservation.size != size || reservation.addr != addr {
        return Ok(1);
    }
    let stored = mem
        .compare_exchange(addr, size, reservation.value, value)
        .ok_or(addr)?;
    Ok(if stored { 0 } else { 1 })
}

/// TBB/TBH at `address`: the branch target `PC + 2 * entry`, where PC = `address + 4` and the
/// entry is the byte at `Rn + Rm` (TBB) or the halfword at `Rn + 2 * Rm` (TBH). Rn may be PC.
pub fn table_target(
    cpu: &Cpu,
    mem: &GuestMemory,
    address: u32,
    rn: u8,
    rm: u8,
    halfword: bool,
) -> Result<u32, u32> {
    let pc = address.wrapping_add(4);
    let base = if rn == 15 { pc } else { cpu.r[usize::from(rn)] };
    let index = cpu.r[usize::from(rm)];
    let entry = if halfword {
        load(mem, base.wrapping_add(index.wrapping_mul(2)), Width::U16)?
    } else {
        load(mem, base.wrapping_add(index), Width::U8)?
    };
    Ok(pc.wrapping_add(entry * 2))
}

/// CLREX: release the reservation.
pub fn clear_exclusive(cpu: &mut Cpu) {
    cpu.exclusive = crate::cpu::Exclusive::default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotated_extends_follow_the_manual() {
        // SXTB r0, r1, ROR #8 on 0x0000_8000 extends byte 1 (0x80) to 0xFFFF_FF80.
        assert_eq!(extend(Ext::Sxtb, 0x0000_8000, 8), 0xFFFF_FF80);
        assert_eq!(extend(Ext::Uxth, 0x1234_5678, 16), 0x1234);
    }

    #[test]
    fn bitfields() {
        assert_eq!(bitfield(Bf::Clear, 0xFFFF_FFFF, 0, 4, 8), 0xFFFF_F00F);
        assert_eq!(bitfield(Bf::Insert, 0, 0xAB, 4, 8), 0xAB0);
        assert_eq!(bitfield(Bf::UnsignedExtract, 0, 0xAB0, 4, 8), 0xAB);
        assert_eq!(bitfield(Bf::SignedExtract, 0, 0x800, 4, 8), 0xFFFF_FF80);
        assert_eq!(
            bitfield(Bf::UnsignedExtract, 0, 0xFFFF_FFFF, 0, 32),
            0xFFFF_FFFF
        );
    }

    #[test]
    fn exclusive_pair() {
        let mut cpu = Cpu::new();
        let mut mem = GuestMemory::new(0x1000).unwrap();
        mem.write_u32(0x100, 5).unwrap();
        // The usual atomic increment succeeds when nothing intervenes.
        let v = load_exclusive(&mut cpu, &mem, 0x100, 4).unwrap();
        assert_eq!(store_exclusive(&mut cpu, &mem, 0x100, 4, v + 1), Ok(0));
        assert_eq!(mem.read_u32(0x100), Some(6));
        // Another writer between them makes it fail and leaves memory alone.
        let v = load_exclusive(&mut cpu, &mem, 0x100, 4).unwrap();
        mem.write_u32(0x100, 42).unwrap();
        assert_eq!(store_exclusive(&mut cpu, &mem, 0x100, 4, v + 1), Ok(1));
        assert_eq!(mem.read_u32(0x100), Some(42));
        // No reservation (consumed above), a different address or size, or CLREX: fails.
        assert_eq!(store_exclusive(&mut cpu, &mem, 0x100, 4, 7), Ok(1));
        load_exclusive(&mut cpu, &mem, 0x100, 4).unwrap();
        assert_eq!(store_exclusive(&mut cpu, &mem, 0x104, 4, 7), Ok(1));
        load_exclusive(&mut cpu, &mem, 0x100, 4).unwrap();
        clear_exclusive(&mut cpu);
        assert_eq!(store_exclusive(&mut cpu, &mem, 0x100, 4, 7), Ok(1));
        // Bytes and doublewords; unaligned addresses fault.
        let b = load_exclusive(&mut cpu, &mem, 0x101, 1).unwrap();
        assert_eq!(store_exclusive(&mut cpu, &mem, 0x101, 1, b ^ 0xFF), Ok(0));
        assert_eq!(load_exclusive(&mut cpu, &mem, 0x102, 4), Err(0x102));
        let d = load_exclusive(&mut cpu, &mem, 0x200, 8).unwrap();
        assert_eq!(
            store_exclusive(&mut cpu, &mem, 0x200, 8, d | (1 << 63)),
            Ok(0)
        );
        assert_eq!(mem.read_u64(0x200), Some(1 << 63));
    }

    #[test]
    fn exclusive_is_atomic_across_threads() {
        // Four threads each add 1 000 times through LDREX/STREX retry loops on one counter.
        let mem = std::sync::Arc::new(GuestMemory::new(0x1000).unwrap());
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let mem = std::sync::Arc::clone(&mem);
                std::thread::spawn(move || {
                    let mut cpu = Cpu::new();
                    for _ in 0..1000 {
                        loop {
                            let v = load_exclusive(&mut cpu, &mem, 0x40, 4).unwrap();
                            if store_exclusive(&mut cpu, &mem, 0x40, 4, v + 1) == Ok(0) {
                                break;
                            }
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(mem.read_u32(0x40), Some(4000));
    }

    #[test]
    fn block_transfers() {
        let mut cpu = Cpu::new();
        let mut mem = GuestMemory::new(0x1000).unwrap();
        cpu.r[13] = 0x800;
        cpu.r[4] = 4;
        cpu.r[14] = 14;
        push(&mut cpu, &mut mem, (1 << 4) | (1 << 14)).unwrap();
        assert_eq!(cpu.r[13], 0x7F8);
        assert_eq!(mem.read_u32(0x7F8), Some(4));
        assert_eq!(mem.read_u32(0x7FC), Some(14));
        cpu.r[4] = 0;
        pop(&mut cpu, &mem, (1 << 4) | (1 << 15)).unwrap();
        assert_eq!((cpu.r[4], cpu.r[15], cpu.r[13]), (4, 14, 0x800));
    }
}

#[cfg(test)]
mod parallel_tests {
    use super::*;

    fn op(lanes: Lanes, kind: LaneKind, signed: bool) -> Parallel {
        Parallel {
            lanes,
            kind,
            signed,
        }
    }

    #[test]
    fn uqsub8_saturates_at_zero() {
        let (r, ge) = parallel(
            op(Lanes::Sub8, LaneKind::Saturating, false),
            0x1020_FF05,
            0x2010_0106,
        );
        assert_eq!(r, 0x0010_FE00);
        assert_eq!(ge, None);
    }

    #[test]
    fn uadd8_sets_ge_on_carry_and_sel_picks_by_it() {
        let (r, ge) = parallel(
            op(Lanes::Add8, LaneKind::Modulo, false),
            0xFF01_80FF,
            0x0101_8001,
        );
        assert_eq!(r, 0x0002_0000);
        assert_eq!(ge, Some(0b1011));
        assert_eq!(
            select(0b1011 << Cpu::GE_SHIFT, 0xAABB_CCDD, 0x1122_3344),
            0xAA22_CCDD
        );
    }

    #[test]
    fn signed_halfword_forms() {
        // SSUB16: GE pairs from the sign of each difference.
        let (r, ge) = parallel(
            op(Lanes::Sub16, LaneKind::Modulo, true),
            0x0001_0005,
            0x0002_0003,
        );
        assert_eq!(r, 0xFFFF_0002);
        assert_eq!(ge, Some(0b0011));
        // QADD16 saturates, SHADD16 halves, SASX crosses the halves.
        let (r, _) = parallel(
            op(Lanes::Add16, LaneKind::Saturating, true),
            0x7FFF_8000,
            0x0001_FFFF,
        );
        assert_eq!(r, 0x7FFF_8000);
        let (r, _) = parallel(
            op(Lanes::Add16, LaneKind::Halving, true),
            0x0003_FFFF,
            0x0001_FFFD,
        );
        assert_eq!(r, 0x0002_FFFE);
        let (r, _) = parallel(
            op(Lanes::Asx, LaneKind::Modulo, true),
            0x0010_0020,
            0x0003_0005,
        );
        assert_eq!(r, 0x0015_001D);
    }

    #[test]
    fn extend_add_rotates_then_adds() {
        assert_eq!(extend_add(Ext::Sxth, 10, 0xFFFE_0000, 16), 8);
        assert_eq!(extend_add(Ext::Uxtb, 1, 0x0000_FF00, 8), 0x100);
    }
}
