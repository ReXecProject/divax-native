//! IR executor: runs [`crate::ir::Insn`] on a [`divax_rt::Cpu`].
//!
//! Semantic definition of the IR: every variant of [`Insn`] has exactly one execution here.
//! Used by the golden tests (compared against [`crate::interp`]).

use crate::ir::*;
use divax_rt::alu::{self, Op, Output, ShiftType};
use divax_rt::ops::{self, Bf, Ext, Width};
use divax_rt::vfp;
use divax_rt::{Cpu, GuestMemory};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecError {
    Unsupported(u32),
    OutOfBounds { addr: u32, len: u32 },
    DivideByZero,
    UndefinedCondition(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecResult {
    Next,
    Branched { target: u32 },
    Returned,
}

pub struct Exec<'m> {
    cpu: &'m mut Cpu,
    mem: &'m mut GuestMemory,
    pc: u32,
}

impl<'m> Exec<'m> {
    pub fn new(cpu: &'m mut Cpu, mem: &'m mut GuestMemory, pc: u32) -> Self {
        Self { cpu, mem, pc }
    }

    #[inline(always)]
    fn r(&self, reg: Reg) -> u32 {
        if reg == Reg::PC {
            // Generated code and the reference interpreter agree: reading r15 yields the address
            // of the instruction being executed (callers add the pipeline offset in the decoder).
            return self.pc;
        }
        self.cpu.r[reg.0 as usize]
    }
    #[inline(always)]
    fn w(&mut self, reg: Reg, value: u32) {
        self.cpu.r[reg.0 as usize] = value;
    }

    pub fn exec(&mut self, insn: &Insn) -> Result<ExecResult, ExecError> {
        use Insn::*;
        match insn {
            DataProcImm {
                op,
                rd,
                rn,
                imm,
                carry,
                s,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let rn = self.r(*rn);
                let out = data_processing(*op, rn, *imm, self.cpu.carry(), *carry);
                self.w(*rd, out.value);
                if *s {
                    self.cpu.set_flags(out);
                }
                Ok(ExecResult::Next)
            }
            DataProcReg {
                op,
                rd,
                rn,
                rm,
                shift,
                s,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let rn = self.r(*rn);
                let rm = self.r(*rm);
                let (shifted, carry) = shift_operand(rm, *shift, self.cpu.flag(Cpu::C));
                let out = data_processing(*op, rn, shifted, self.cpu.carry(), carry);
                self.w(*rd, out.value);
                if *s {
                    self.cpu.set_flags(out);
                }
                Ok(ExecResult::Next)
            }
            Multiply {
                rd,
                rn,
                rm,
                rs,
                s,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let rn = self.r(*rn) as i32;
                let rm = self.r(*rm) as i32;
                let mut result = (rn.wrapping_mul(rm)) as u32;
                if let Some(rs) = rs {
                    result = result.wrapping_add(self.r(*rs));
                }
                self.w(*rd, result);
                if *s {
                    self.cpu.set_nz(result);
                }
                Ok(ExecResult::Next)
            }
            Divide {
                signed,
                rd,
                rn,
                rm,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let rn = self.r(*rn);
                let rm = self.r(*rm);
                let result = ops::divide(rn, rm, *signed);
                self.w(*rd, result);
                Ok(ExecResult::Next)
            }
            Load {
                rd,
                rn,
                offset,
                mode,
                size,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let (after, addr) = self.effective_address(*rn, offset, *mode)?;
                let value = load_value(self.mem, addr, *size)?;
                if mode.writeback() {
                    self.w(*rn, after);
                }
                self.w(*rd, value);
                if *rd == Reg::PC {
                    // LoadWritePC: an interworking branch to the loaded address.
                    return Ok(self.branch_to_r15());
                }
                Ok(ExecResult::Next)
            }
            Store {
                rt,
                rn,
                offset,
                mode,
                size,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let (after, addr) = self.effective_address(*rn, offset, *mode)?;
                store_value(self.mem, addr, *size, self.r(*rt))?;
                if mode.writeback() {
                    self.w(*rn, after);
                }
                Ok(ExecResult::Next)
            }
            LoadDual {
                rt,
                rt2,
                rn,
                offset,
                mode,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let (after, addr) = self.effective_address(*rn, offset, *mode)?;
                let first = load_value(self.mem, addr, LoadSize::U32)?;
                let second = load_value(self.mem, addr.wrapping_add(4), LoadSize::U32)?;
                if mode.writeback() {
                    self.w(*rn, after);
                }
                self.w(*rt, first);
                self.w(*rt2, second);
                Ok(ExecResult::Next)
            }
            StoreDual {
                rt,
                rt2,
                rn,
                offset,
                mode,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let (after, addr) = self.effective_address(*rn, offset, *mode)?;
                store_value(self.mem, addr, StoreSize::U32, self.r(*rt))?;
                store_value(self.mem, addr.wrapping_add(4), StoreSize::U32, self.r(*rt2))?;
                if mode.writeback() {
                    self.w(*rn, after);
                }
                Ok(ExecResult::Next)
            }
            LongMultiply {
                lo,
                hi,
                rn,
                rm,
                signed,
                accumulate,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let acc = (u64::from(self.r(*hi)) << 32) | u64::from(self.r(*lo));
                let result = ops::long_multiply(
                    self.r(*rn),
                    self.r(*rm),
                    *signed,
                    accumulate.then_some(acc),
                );
                self.w(*lo, result as u32);
                self.w(*hi, (result >> 32) as u32);
                Ok(ExecResult::Next)
            }
            BitField {
                kind,
                rd,
                rn,
                lsb,
                width,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let value = ops::bitfield(
                    bitfield_op(*kind),
                    self.r(*rd),
                    self.r(*rn),
                    u32::from(*lsb),
                    u32::from(*width),
                );
                self.w(*rd, value);
                Ok(ExecResult::Next)
            }
            Imm16 {
                rd,
                value,
                top,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let new = ops::imm16(self.r(*rd), *value, *top);
                self.w(*rd, new);
                Ok(ExecResult::Next)
            }
            ShiftReg {
                kind,
                rd,
                rn,
                rm,
                s,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let value = self.r(*rn);
                let amount = self.r(*rm) & 0xFF;
                let (result, carry) = shift_with_carry(value, *kind, amount, self.cpu.flag(Cpu::C));
                self.w(*rd, result);
                if *s {
                    self.apply_logic_flags(result, carry);
                }
                Ok(ExecResult::Next)
            }
            LoadMultiple {
                base,
                regs,
                writeback,
                db,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                ops::ldm(self.cpu, self.mem, base.0 as usize, regs.0, *writeback, *db)
                    .map_err(fault)?;
                if regs.contains(Reg::PC) {
                    return Ok(self.branch_to_r15());
                }
                Ok(ExecResult::Next)
            }
            StoreMultiple {
                base,
                regs,
                writeback,
                db,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                ops::stm(self.cpu, self.mem, base.0 as usize, regs.0, *writeback, *db)
                    .map_err(fault)?;
                Ok(ExecResult::Next)
            }
            Bl { target, cond } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                // Thumb BL/BLX: LR = address of the next instruction with bit 0 set.
                self.w(Reg::LR, self.pc.wrapping_add(4) | 1);
                self.cpu.set_pc(*target);
                Ok(ExecResult::Branched { target: *target })
            }
            B { target, cond } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                self.cpu.set_pc(*target);
                Ok(ExecResult::Branched { target: *target })
            }
            BCond { target, cond } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                self.cpu.set_pc(*target);
                Ok(ExecResult::Branched { target: *target })
            }
            Blx {
                target,
                arm: _,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                // Thumb BL/BLX: LR = address of the next instruction with bit 0 set.
                self.w(Reg::LR, self.pc.wrapping_add(4) | 1);
                self.cpu.set_pc(*target);
                Ok(ExecResult::Branched { target: *target })
            }
            BlxReg { rm, cond } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                // Read the target before LR is written: `blx lr` is legal.
                let target = self.r(*rm) & !1;
                self.w(Reg::LR, self.pc.wrapping_add(2) | 1);
                self.cpu.set_pc(target);
                Ok(ExecResult::Branched { target })
            }
            VLoad {
                vd,
                rn,
                offset,
                cond,
            } => {
                if self.cpu.condition(*cond) {
                    let addr = self.r(*rn).wrapping_add(*offset as u32);
                    vfp::vldr(self.cpu, self.mem, addr, vd.n, vd.double).map_err(fault)?;
                }
                Ok(ExecResult::Next)
            }
            VStore {
                vd,
                rn,
                offset,
                cond,
            } => {
                if self.cpu.condition(*cond) {
                    let addr = self.r(*rn).wrapping_add(*offset as u32);
                    vfp::vstr(self.cpu, self.mem, addr, vd.n, vd.double).map_err(fault)?;
                }
                Ok(ExecResult::Next)
            }
            VTransferMultiple {
                load,
                rn,
                first,
                count,
                writeback,
                db,
                cond,
            } => {
                if self.cpu.condition(*cond) {
                    vfp::transfer_multiple(
                        self.cpu,
                        self.mem,
                        rn.0 as usize,
                        first.n,
                        *count,
                        first.double,
                        *load,
                        *writeback,
                        *db,
                    )
                    .map_err(fault)?;
                }
                Ok(ExecResult::Next)
            }
            VArith {
                op,
                vd,
                vn,
                vm,
                cond,
            } => {
                if self.cpu.condition(*cond) {
                    vfp::op(self.cpu, *op, vd.n, vn.n, vm.n, vd.double);
                }
                Ok(ExecResult::Next)
            }
            VUnary { op, vd, vm, cond } => {
                if self.cpu.condition(*cond) {
                    vfp::unary_op(self.cpu, *op, vd.n, vm.n, vd.double);
                }
                Ok(ExecResult::Next)
            }
            VMovImm { vd, bits, cond } => {
                if self.cpu.condition(*cond) {
                    vfp::write(self.cpu, vd.n, vd.double, *bits);
                }
                Ok(ExecResult::Next)
            }
            VCmp { vd, vm, cond } => {
                if self.cpu.condition(*cond) {
                    vfp::compare_op(self.cpu, vd.n, vm.map(|v| v.n), vd.double);
                }
                Ok(ExecResult::Next)
            }
            VCvt { op, vd, vm, cond } => {
                if self.cpu.condition(*cond) {
                    vfp::convert_op(self.cpu, *op, vd.n, vd.double, vm.n, vm.double);
                }
                Ok(ExecResult::Next)
            }
            VMovCore {
                to_core,
                rt,
                sn,
                cond,
            } => {
                if self.cpu.condition(*cond) {
                    if *to_core {
                        let value = self.cpu.s(*sn);
                        self.w(*rt, value);
                    } else {
                        let value = self.r(*rt);
                        self.cpu.set_s(*sn, value);
                    }
                }
                Ok(ExecResult::Next)
            }
            VMovCorePair {
                to_core,
                rt,
                rt2,
                vm,
                cond,
            } => {
                if self.cpu.condition(*cond) {
                    vfp::move_pair(self.cpu, *to_core, rt.0, rt2.0, vm.n, vm.double);
                }
                Ok(ExecResult::Next)
            }
            VMovLane {
                to_core,
                rt,
                dn,
                lane,
                cond,
            } => {
                if self.cpu.condition(*cond) {
                    let s = dn * 2 + lane;
                    if *to_core {
                        let value = self.cpu.s(s);
                        self.w(*rt, value);
                    } else {
                        let value = self.r(*rt);
                        self.cpu.set_s(s, value);
                    }
                }
                Ok(ExecResult::Next)
            }
            Vmrs { rt, cond } => {
                if self.cpu.condition(*cond) {
                    if *rt == Reg::PC {
                        self.cpu.vmrs_flags();
                    } else {
                        let value = self.cpu.fpscr;
                        self.w(*rt, value);
                    }
                }
                Ok(ExecResult::Next)
            }
            Vmsr { rt, cond } => {
                if self.cpu.condition(*cond) {
                    self.cpu.fpscr = self.r(*rt);
                }
                Ok(ExecResult::Next)
            }
            Neon { op, cond } => {
                if self.cpu.condition(*cond) {
                    divax_rt::neon::exec(self.cpu, self.mem, op).map_err(fault)?;
                }
                Ok(ExecResult::Next)
            }
            LoadExclusive {
                rt,
                rt2,
                rn,
                offset,
                size,
                cond,
            } => {
                if self.cpu.condition(*cond) {
                    let addr = self.r(*rn).wrapping_add(*offset);
                    let value = ops::load_exclusive(self.cpu, self.mem, addr, u32::from(*size))
                        .map_err(fault)?;
                    self.w(*rt, value as u32);
                    if *size == 8 {
                        self.w(*rt2, (value >> 32) as u32);
                    }
                }
                Ok(ExecResult::Next)
            }
            StoreExclusive {
                rd,
                rt,
                rt2,
                rn,
                offset,
                size,
                cond,
            } => {
                if self.cpu.condition(*cond) {
                    let addr = self.r(*rn).wrapping_add(*offset);
                    let value = u64::from(self.r(*rt)) | (u64::from(self.r(*rt2)) << 32);
                    let status =
                        ops::store_exclusive(self.cpu, self.mem, addr, u32::from(*size), value)
                            .map_err(fault)?;
                    self.w(*rd, status);
                }
                Ok(ExecResult::Next)
            }
            ClearExclusive { cond } => {
                if self.cpu.condition(*cond) {
                    ops::clear_exclusive(self.cpu);
                }
                Ok(ExecResult::Next)
            }
            MultiplySub {
                rd,
                rn,
                rm,
                ra,
                cond,
            } => {
                if self.cpu.condition(*cond) {
                    let product = self.r(*rn).wrapping_mul(self.r(*rm));
                    let value = self.r(*ra).wrapping_sub(product);
                    self.w(*rd, value);
                }
                Ok(ExecResult::Next)
            }
            It { .. } => Ok(ExecResult::Next),
            Bx { rm } => {
                let target = self.r(*rm) & !1;
                // Bit 0 of the register selects the instruction set; architectural r15 is aligned.
                self.cpu.set_pc(target);
                Ok(ExecResult::Branched { target })
            }
            Return { cond } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                // BX LR: bit 0 selects Thumb, the architectural PC is aligned.
                self.cpu.set_pc(self.r(Reg::LR) & !1);
                Ok(ExecResult::Returned)
            }
            Cmp { rn, op2, cond } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let rn = self.r(*rn);
                let op2 = self.operand2_value(op2)?;
                let out = alu::alu(Op::Sub, rn, op2, self.cpu.carry(), None);
                self.cpu.set_flags(out);
                Ok(ExecResult::Next)
            }
            Cmn { rn, op2, cond } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let rn = self.r(*rn);
                let op2 = self.operand2_value(op2)?;
                let out = alu::alu(Op::Add, rn, op2, self.cpu.carry(), None);
                self.cpu.set_flags(out);
                Ok(ExecResult::Next)
            }
            Tst { rn, op2, cond } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let rn = self.r(*rn);
                // TST takes C from the shifter, like every logical operation.
                let (op2, carry) = self.operand2_with_carry(op2)?;
                let out = alu::alu(Op::And, rn, op2, self.cpu.carry(), carry);
                self.cpu.set_flags(out);
                Ok(ExecResult::Next)
            }
            Msr { mask, value, cond } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let value = self.operand2_value(value)?;
                let mut cpsr = self.cpu.cpsr;
                if *mask & 0x01 != 0 {
                    cpsr = (cpsr & !0xFF) | (value & 0xFF);
                }
                if *mask & 0x02 != 0 {
                    cpsr = (cpsr & !0xFF00) | (value & 0xFF00);
                }
                if *mask & 0x04 != 0 {
                    cpsr = (cpsr & !0xFF0000) | (value & 0xFF0000);
                }
                if *mask & 0x08 != 0 {
                    cpsr = (cpsr & !0xFF000000) | (value & 0xFF000000);
                }
                self.cpu.cpsr = cpsr;
                Ok(ExecResult::Next)
            }
            Mrs { rd, cond } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                self.w(*rd, self.cpu.cpsr);
                Ok(ExecResult::Next)
            }
            Mov { rd, op2, s, cond } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let (value, carry) = self.operand2_with_carry(op2)?;
                self.w(*rd, value);
                if *s {
                    self.apply_logic_flags(value, carry);
                }
                Ok(ExecResult::Next)
            }
            Extend {
                op,
                rd,
                rn,
                rot: _,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let (ext, rotation) = extend_op(*op);
                let result = ops::extend(ext, self.r(*rn), rotation);
                self.w(*rd, result);
                Ok(ExecResult::Next)
            }
            ExtendAdd {
                op,
                rd,
                rn,
                rm,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let (ext, rotation) = extend_op(*op);
                let result = ops::extend_add(ext, self.r(*rn), self.r(*rm), rotation);
                self.w(*rd, result);
                Ok(ExecResult::Next)
            }
            Parallel {
                op,
                rd,
                rn,
                rm,
                cond,
            } => {
                if self.cpu.condition(*cond) {
                    ops::parallel_op(self.cpu, *op, rd.0, rn.0, rm.0);
                }
                Ok(ExecResult::Next)
            }
            Select { rd, rn, rm, cond } => {
                if self.cpu.condition(*cond) {
                    let value = ops::select(self.cpu.cpsr, self.r(*rn), self.r(*rm));
                    self.w(*rd, value);
                }
                Ok(ExecResult::Next)
            }
            Barrier { cond } => {
                if self.cpu.condition(*cond) {
                    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                }
                Ok(ExecResult::Next)
            }
            ReadTpidruro { rd, cond } => {
                if self.cpu.condition(*cond) {
                    let value = self.cpu.tpidruro;
                    self.w(*rd, value);
                }
                Ok(ExecResult::Next)
            }
            Push { regs } => {
                ops::push(self.cpu, self.mem, regs.0).map_err(fault)?;
                Ok(ExecResult::Next)
            }
            Pop { regs } => {
                ops::pop(self.cpu, self.mem, regs.0).map_err(fault)?;
                if regs.contains(Reg::PC) {
                    return Ok(self.branch_to_r15());
                }
                Ok(ExecResult::Next)
            }
            ComputeAddr { rd, base, offset } => {
                let value = self.r(*base).wrapping_add(*offset as u32);
                self.w(*rd, value);
                Ok(ExecResult::Next)
            }
            Shift {
                kind,
                rd,
                rm,
                amount,
                s,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let value = self.r(*rm);
                let n = match amount {
                    ShiftAmount::Imm(n) => *n,
                    ShiftAmount::Reg(reg) => self.r(*reg) & 0xFF,
                };
                let (result, carry) = shift_with_carry(value, *kind, n, self.cpu.flag(Cpu::C));
                self.w(*rd, result);
                if *s {
                    self.apply_logic_flags(result, carry);
                }
                Ok(ExecResult::Next)
            }
            CompareZeroBranch {
                rn,
                nonzero,
                target,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let is_zero = self.r(*rn) == 0;
                if is_zero != *nonzero {
                    self.cpu.set_pc(*target);
                    return Ok(ExecResult::Branched { target: *target });
                }
                Ok(ExecResult::Next)
            }
            Nop { .. } | Yield { .. } => Ok(ExecResult::Next),
            Unsupported { word, .. } => Err(ExecError::Unsupported(*word)),
            Table {
                rn,
                rm,
                halfword,
                cond,
            } => {
                if !self.cpu.condition(*cond) {
                    return Ok(ExecResult::Next);
                }
                let target = ops::table_target(self.cpu, self.mem, self.pc, rn.0, rm.0, *halfword)
                    .map_err(fault)?;
                self.cpu.set_pc(target);
                Ok(ExecResult::Branched { target })
            }
        }
    }

    /// Compute the writeback value and the address actually accessed.
    fn effective_address(
        &self,
        rn: Reg,
        offset: &AddrOffset,
        mode: AddrMode,
    ) -> Result<(u32, u32), ExecError> {
        let base = self.r(rn);
        let raw = self.offset_value(offset)?;
        match mode {
            // Pre-indexed and plain offsets access base+offset and write that back.
            AddrMode::Offset | AddrMode::PreIndexed => {
                let effective = base.wrapping_add(raw);
                Ok((effective, effective))
            }
            // Post-indexed accesses the unmodified base and then adds the offset.
            AddrMode::PostIndexed => Ok((base.wrapping_add(raw), base)),
        }
    }

    fn offset_value(&self, offset: &AddrOffset) -> Result<u32, ExecError> {
        match offset {
            AddrOffset::Imm(imm) => Ok(*imm as u32),
            AddrOffset::Reg(rm) => Ok(self.r(*rm)),
            AddrOffset::ShiftedReg { rm, shift } => {
                Ok(shift_operand(self.r(*rm), *shift, self.cpu.flag(Cpu::C)).0)
            }
        }
    }

    fn operand2_value(&self, op2: &Operand2) -> Result<u32, ExecError> {
        Ok(self.operand2_with_carry(op2)?.0)
    }

    fn operand2_with_carry(&self, op2: &Operand2) -> Result<(u32, Option<bool>), ExecError> {
        match op2 {
            Operand2::Imm { value, rot } => Ok((expand_imm(*value, *rot), None)),
            Operand2::ImmCarry { value, carry } => Ok((*value, *carry)),
            Operand2::ShiftedReg { rm, shift } => {
                Ok(shift_operand(self.r(*rm), *shift, self.cpu.flag(Cpu::C)))
            }
        }
    }

    /// BXWritePC after a load into r15: bit 0 selects Thumb, the architectural PC is aligned.
    fn branch_to_r15(&mut self) -> ExecResult {
        let target = self.cpu.pc() & !1;
        self.cpu.set_pc(target);
        ExecResult::Branched { target }
    }

    /// Set flags for a logical result: N/Z always, C only if the shifter produced one, V untouched.
    fn apply_logic_flags(&mut self, result: u32, carry: Option<bool>) {
        self.cpu.set_flag(Cpu::N, result & 0x8000_0000 != 0);
        self.cpu.set_flag(Cpu::Z, result == 0);
        if let Some(c) = carry {
            self.cpu.set_flag(Cpu::C, c);
        }
    }
}

/// A data-processing op on resolved operands, through the shared semantic core.
fn data_processing(op: AluOp, a: u32, b: u32, carry: bool, shifter: Option<bool>) -> Output {
    let shift = |ty| {
        let (value, c) = alu::shift_c(a, ty, b, carry);
        Output { value, c, v: None }
    };
    let op = match op {
        AluOp::And | AluOp::AndTst => Op::And,
        AluOp::Eor | AluOp::Teq => Op::Eor,
        AluOp::Sub | AluOp::TstCmp => Op::Sub,
        AluOp::Rsb => Op::Rsb,
        AluOp::Add => Op::Add,
        AluOp::Adc => Op::Adc,
        AluOp::Sbc => Op::Sbc,
        AluOp::Rsc => Op::Rsc,
        AluOp::Orr => Op::Orr,
        AluOp::Orn => Op::Orn,
        AluOp::Mov => Op::Mov,
        AluOp::Bic => Op::Bic,
        AluOp::Mvn => Op::Mvn,
        AluOp::LslImm => return shift(ShiftType::Lsl),
        AluOp::LsrImm => return shift(ShiftType::Lsr),
        AluOp::AsrImm => return shift(ShiftType::Asr),
        AluOp::RorImm => return shift(ShiftType::Ror),
    };
    alu::alu(op, a, b, carry, shifter)
}

/// Apply a named shift with an explicit amount. `n` is the raw amount; 32 and above are legal for
/// LSR/ASR (encoded as 32). The returned carry is `Some(bit)` when the shifter produces one.
fn shift_with_carry(value: u32, kind: ShiftKind, n: u32, carry_in: bool) -> (u32, Option<bool>) {
    alu::shift_c(value, shift_type(kind), n, carry_in)
}

/// The IR's shift kind as the semantic core's.
pub(crate) fn shift_type(kind: ShiftKind) -> ShiftType {
    match kind {
        ShiftKind::Lsl => ShiftType::Lsl,
        ShiftKind::Lsr => ShiftType::Lsr,
        ShiftKind::Asr => ShiftType::Asr,
        ShiftKind::Ror => ShiftType::Ror,
        ShiftKind::Rrx => ShiftType::Rrx,
    }
}

/// Shifter entry point used by operand decoding.
fn shift_operand(value: u32, shift: Shift, carry_in: bool) -> (u32, Option<bool>) {
    match shift {
        Shift::Lsl(n) => shift_with_carry(value, ShiftKind::Lsl, n, carry_in),
        Shift::Lsr(n) => shift_with_carry(value, ShiftKind::Lsr, n, carry_in),
        Shift::Asr(n) => shift_with_carry(value, ShiftKind::Asr, n, carry_in),
        Shift::Ror(n) => shift_with_carry(value, ShiftKind::Ror, n, carry_in),
        Shift::Rrx => shift_with_carry(value, ShiftKind::Rrx, 1, carry_in),
    }
}

fn load_value(mem: &GuestMemory, addr: u32, size: LoadSize) -> Result<u32, ExecError> {
    ops::load(mem, addr, load_width(size)).map_err(fault)
}

fn store_value(
    mem: &mut GuestMemory,
    addr: u32,
    size: StoreSize,
    value: u32,
) -> Result<(), ExecError> {
    ops::store(mem, addr, store_width(size), value).map_err(fault)
}

/// A memory error from the shared core. The access length is not reported by the core.
fn fault(addr: u32) -> ExecError {
    ExecError::OutOfBounds { addr, len: 0 }
}

pub(crate) fn load_width(size: LoadSize) -> Width {
    match size {
        LoadSize::U8 => Width::U8,
        LoadSize::S8 => Width::S8,
        LoadSize::U16 => Width::U16,
        LoadSize::S16 => Width::S16,
        LoadSize::U32 => Width::U32,
    }
}

pub(crate) fn store_width(size: StoreSize) -> Width {
    match size {
        StoreSize::U8 => Width::U8,
        StoreSize::U16 => Width::U16,
        StoreSize::U32 => Width::U32,
    }
}

pub(crate) fn extend_op(op: ExtendOp) -> (Ext, u32) {
    match op {
        ExtendOp::Clz => (Ext::Clz, 0),
        ExtendOp::Rev => (Ext::Rev, 0),
        ExtendOp::Rev16 => (Ext::Rev16, 0),
        ExtendOp::RevSh => (Ext::RevSh, 0),
        ExtendOp::Rbit => (Ext::Rbit, 0),
        ExtendOp::Sxtb(rot) => (Ext::Sxtb, rot),
        ExtendOp::Sxth(rot) => (Ext::Sxth, rot),
        ExtendOp::Uxtb(rot) => (Ext::Uxtb, rot),
        ExtendOp::Uxth(rot) => (Ext::Uxth, rot),
    }
}

pub(crate) fn bitfield_op(kind: BitFieldKind) -> Bf {
    match kind {
        BitFieldKind::Clear => Bf::Clear,
        BitFieldKind::Insert => Bf::Insert,
        BitFieldKind::UnsignedExtract => Bf::UnsignedExtract,
        BitFieldKind::SignedExtract => Bf::SignedExtract,
    }
}

pub(crate) fn expand_imm(imm8: u32, rot: u32) -> u32 {
    imm8.rotate_right(rot.wrapping_mul(2) & 0x1E)
}

#[cfg(test)]
mod tests {
    use super::*;
    use divax_rt::GuestMemory;

    #[test]
    fn add_immediate() {
        let mut cpu = Cpu::new();
        let mut mem = GuestMemory::new(0x4000).unwrap();
        let mut ex = Exec::new(&mut cpu, &mut mem, 0);
        let result = ex
            .exec(&Insn::DataProcImm {
                op: AluOp::Add,
                rd: Reg(0),
                rn: Reg(1),
                imm: 5,
                carry: None,
                s: true,
                cond: 0xE,
            })
            .unwrap();
        assert_eq!(result, ExecResult::Next);
        assert_eq!(cpu.read_reg(Reg(0)), 5);
        assert!(!cpu.flag(Cpu::Z));
    }

    #[test]
    fn load_store_round_trip() {
        let mut cpu = Cpu::new();
        let mut mem = GuestMemory::new(0x4000).unwrap();
        cpu.write_reg(Reg::SP, 0x1000);
        cpu.write_reg(Reg(0), 0xDEAD_BEEF);
        {
            let mut ex = Exec::new(&mut cpu, &mut mem, 0);
            ex.exec(&Insn::Store {
                rt: Reg(0),
                rn: Reg::SP,
                offset: AddrOffset::Imm(0),
                mode: AddrMode::Offset,
                size: StoreSize::U32,
                cond: 0xE,
            })
            .unwrap();
        }
        let mut ex2 = Exec::new(&mut cpu, &mut mem, 0);
        ex2.exec(&Insn::Load {
            rd: Reg(1),
            rn: Reg::SP,
            offset: AddrOffset::Imm(0),
            mode: AddrMode::Offset,
            size: LoadSize::U32,
            cond: 0xE,
        })
        .unwrap();
        assert_eq!(cpu.read_reg(Reg(1)), 0xDEAD_BEEF);
    }

    #[test]
    fn conditional_branch_taken() {
        let mut cpu = Cpu::new();
        let mut mem = GuestMemory::new(0x4000).unwrap();
        cpu.set_flag(Cpu::Z, true);
        let mut ex = Exec::new(&mut cpu, &mut mem, 0);
        let result = ex
            .exec(&Insn::BCond {
                target: 0x1000,
                cond: 0x0,
            })
            .unwrap();
        assert!(matches!(result, ExecResult::Branched { target: 0x1000 }));
        assert_eq!(cpu.pc(), 0x1000);
    }

    #[test]
    fn conditional_branch_not_taken() {
        let mut cpu = Cpu::new();
        let mut mem = GuestMemory::new(0x4000).unwrap();
        cpu.set_flag(Cpu::Z, false);
        let mut ex = Exec::new(&mut cpu, &mut mem, 0);
        let result = ex
            .exec(&Insn::BCond {
                target: 0x1000,
                cond: 0x0,
            })
            .unwrap();
        assert_eq!(result, ExecResult::Next);
        assert_eq!(cpu.pc(), 0);
    }

    #[test]
    fn divide_by_zero_yields_zero() {
        let mut cpu = Cpu::new();
        let mut mem = GuestMemory::new(0x4000).unwrap();
        cpu.write_reg(Reg(0), 10);
        cpu.write_reg(Reg(1), 0);
        let mut ex = Exec::new(&mut cpu, &mut mem, 0);
        ex.exec(&Insn::Divide {
            signed: false,
            rd: Reg(2),
            rn: Reg(0),
            rm: Reg(1),
            cond: 0xE,
        })
        .unwrap();
        assert_eq!(cpu.read_reg(Reg(2)), 0);
    }

    #[test]
    fn push_pop_round_trip() {
        let mut cpu = Cpu::new();
        let mut mem = GuestMemory::new(0x4000).unwrap();
        cpu.write_reg(Reg::SP, 0x2000);
        cpu.write_reg(Reg(0), 0x1111_1111);
        cpu.write_reg(Reg(1), 0x2222_2222);
        let mut ex = Exec::new(&mut cpu, &mut mem, 0);
        ex.exec(&Insn::Push {
            regs: RegList(0b11),
        })
        .unwrap();
        assert_eq!(cpu.read_reg(Reg::SP), 0x2000 - 8);
        let mut ex2 = Exec::new(&mut cpu, &mut mem, 0);
        ex2.exec(&Insn::Pop {
            regs: RegList(0b11),
        })
        .unwrap();
        assert_eq!(cpu.read_reg(Reg::SP), 0x2000);
        assert_eq!(cpu.read_reg(Reg(0)), 0x1111_1111);
        assert_eq!(cpu.read_reg(Reg(1)), 0x2222_2222);
    }
}
