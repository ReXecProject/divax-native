//! The guest CPU register file: r0–r15 plus CPSR, and ARM condition evaluation.
//!
//! Generated code works directly on this struct (`#[inline(always)]` accessors), so it stays a
//! plain, `Copy`-friendly layout. r15 is the program counter; bit 0 of a value written to r15 by
//! BX/BL/BLX/LDM carries the Thumb state, exactly like the hardware.

/// A guest register: r0-r15. r15 is PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reg(pub u8);

impl Reg {
    pub const LR: Reg = Reg(14);
    pub const PC: Reg = Reg(15);
    pub const SP: Reg = Reg(13);
}

/// Guest CPU state: general registers and the CPSR.
#[derive(Clone, Debug)]
pub struct Cpu {
    /// r0–r15. `r[15]` is the program counter (bit 0 = Thumb state when written by a branch).
    pub r: [u32; 16],
    /// CPSR: N = bit 31, Z = 30, C = 29, V = 28, Q = 27. Mode/geometry bits are owned by the
    /// kernel layer (M4); until then they stay zero.
    pub cpsr: u32,
    /// VFP/NEON register file: d0–d31. Single-precision s(2n) is the low word of d(n) and
    /// s(2n+1) the high word, as on the hardware.
    pub d: [u64; 32],
    /// FPSCR: N/Z/C/V in bits 31..28, DN = bit 25, FZ = bit 24, RMode = bits 23..22.
    pub fpscr: u32,
    /// The exclusive monitor: what the last LDREX read (`size` 0 = open, no reservation).
    pub exclusive: Exclusive,
    /// TPIDRURO (CP15 c13, opc2 3), the user read-only thread register: on the Vita, the
    /// address of the thread's program TLS block. Set by the kernel layer per thread.
    pub tpidruro: u32,
}

/// An exclusive reservation: address, size in bytes and the value LDREX saw there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Exclusive {
    pub addr: u32,
    pub size: u32,
    pub value: u64,
}

impl Cpu {
    pub const N: u32 = 1 << 31;
    pub const Z: u32 = 1 << 30;
    pub const C: u32 = 1 << 29;
    pub const V: u32 = 1 << 28;
    pub const Q: u32 = 1 << 27;
    /// GE[3:0], set by the parallel add/subtract instructions and read by SEL.
    pub const GE_SHIFT: u32 = 16;

    /// A CPU with every register and flag cleared.
    pub fn new() -> Self {
        Self {
            r: [0; 16],
            cpsr: 0,
            d: [0; 32],
            fpscr: 0,
            exclusive: Exclusive::default(),
            tpidruro: 0,
        }
    }

    /// Read a register by number.
    #[inline(always)]
    pub fn read_reg(&self, reg: Reg) -> u32 {
        self.r[reg.0 as usize]
    }

    /// Write a register by number.
    #[inline(always)]
    pub fn write_reg(&mut self, reg: Reg, value: u32) {
        self.r[reg.0 as usize] = value;
    }

    /// The program counter (r15), alignment bit included.
    #[inline(always)]
    pub fn pc(&self) -> u32 {
        self.r[15]
    }

    #[inline(always)]
    pub fn set_pc(&mut self, pc: u32) {
        self.r[15] = pc;
    }

    /// Whether r15's bit 0 marks Thumb code.
    #[inline(always)]
    pub fn thumb(&self) -> bool {
        self.r[15] & 1 != 0
    }

    #[inline(always)]
    pub fn flag(&self, mask: u32) -> bool {
        self.cpsr & mask != 0
    }

    #[inline(always)]
    pub fn set_flag(&mut self, mask: u32, on: bool) {
        if on {
            self.cpsr |= mask;
        } else {
            self.cpsr &= !mask;
        }
    }

    /// Set N and Z from a 32-bit result (the common case for every instruction).
    #[inline(always)]
    pub fn set_nz(&mut self, result: u32) {
        self.set_flag(Self::N, result & 0x8000_0000 != 0);
        self.set_flag(Self::Z, result == 0);
    }

    /// Set all four flags at once.
    #[inline(always)]
    pub fn set_nzcv(&mut self, n: bool, z: bool, c: bool, v: bool) {
        self.set_flag(Self::N, n);
        self.set_flag(Self::Z, z);
        self.set_flag(Self::C, c);
        self.set_flag(Self::V, v);
    }

    /// Set the saturation (Q) flag.
    #[inline(always)]
    pub fn set_q(&mut self) {
        self.cpsr |= Self::Q;
    }

    /// Evaluate an ARM condition code (0x0–0xE) against the current flags. `0xF` is not a
    /// condition (it is the unconditional encoding space) and evaluates to `false`.
    #[inline]
    pub fn condition(&self, cond: u8) -> bool {
        // Nearly every instruction is unconditional.
        if cond & 0x0F == 0xE {
            return true;
        }
        let n = self.flag(Self::N);
        let z = self.flag(Self::Z);
        let c = self.flag(Self::C);
        let v = self.flag(Self::V);
        match cond & 0x0F {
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
            0xE => true,
            _ => false,
        }
    }
}

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_round_trip() {
        let mut cpu = Cpu::new();
        cpu.set_nzcv(true, false, true, false);
        assert!(cpu.flag(Cpu::N) && !cpu.flag(Cpu::Z) && cpu.flag(Cpu::C) && !cpu.flag(Cpu::V));
        cpu.set_nz(0);
        assert!(cpu.flag(Cpu::Z) && !cpu.flag(Cpu::N));
        assert!(cpu.flag(Cpu::C)); // set_nz leaves C alone
    }

    #[test]
    fn condition_table() {
        let mut cpu = Cpu::new();
        // Z=1, C=1, N=0, V=0
        cpu.set_nzcv(false, true, true, false);
        assert!(cpu.condition(0x0)); // EQ
        assert!(!cpu.condition(0x1)); // NE
        assert!(cpu.condition(0x2)); // CS
        assert!(!cpu.condition(0x8)); // HI = C && !Z = false
        assert!(cpu.condition(0x9)); // LS = !C || Z
        assert!(cpu.condition(0xE)); // AL
        assert!(!cpu.condition(0xF)); // not a condition
        // GE: N == V -> true
        assert!(cpu.condition(0xA));
        cpu.set_flag(Cpu::N, true);
        assert!(cpu.condition(0xB)); // LT: N != V
        assert!(!cpu.condition(0xA)); // GE broken
    }

    #[test]
    fn pc_and_thumb_bit() {
        let mut cpu = Cpu::new();
        cpu.set_pc(0x8100_0001);
        assert!(cpu.thumb());
        assert_eq!(cpu.pc(), 0x8100_0001);
        cpu.set_pc(0x8100_0000);
        assert!(!cpu.thumb());
    }
}
