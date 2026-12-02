//! Intermediate representation: one `Insn` per decoded ARM/Thumb-2 instruction.
//!
//! The first M3 pass covers the integer core: data-processing, multiply/divide,
//! saturating/signed/unsigned-extending helpers, loads/stores, LDM/STM, all branches and calls.
//! VFP/NEON and coprocessor instructions decode as [`Insn::Unsupported`] and are flagged at emit
//! time instead of silently producing wrong code.
//!
//! Every instruction is self-contained: all operands, all addresses and all condition codes needed
//! to execute it are stored inline. The IR is decoded from both ARM and Thumb-2 encodings, so a
//! single IR form feeds both the reference executor ([`crate::exec`]) and the Rust emitter
//! ([`crate::emit`]).

pub use divax_rt::Reg;

/// A decoded instruction in IR form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Insn {
    /// Data-processing with an immediate second operand: `Rd = Rn op imm`.
    DataProcImm {
        op: AluOp,
        rd: Reg,
        rn: Reg,
        imm: u32,
        /// The carry an expanded immediate produces for logical operations with S
        /// (`ThumbExpandImm_C`); `None` leaves C unchanged.
        carry: Option<bool>,
        s: bool,
        cond: u8,
    },
    /// Data-processing with a shifted register second operand: `Rd = Rn op shift(Rm, amt)`.
    DataProcReg {
        op: AluOp,
        rd: Reg,
        rn: Reg,
        rm: Reg,
        shift: Shift,
        s: bool,
        cond: u8,
    },
    /// Multiply: `Rd = Rn * Rm`; with `acc` it is `Rd = Rd + Rn * Rm` (MLA).
    Multiply {
        rd: Reg,
        rn: Reg,
        rm: Reg,
        rs: Option<Reg>, // Some(rs) => MLA: Rd = Rd + Rn * Rm, None => MUL
        s: bool,
        cond: u8,
    },
    /// Signed or unsigned divide: `Rd = Rn / Rm`; division by zero yields 0 (ARMv7).
    Divide {
        signed: bool,
        rd: Reg,
        rn: Reg,
        rm: Reg,
        cond: u8,
    },
    /// Load register (byte/half/word, sign-extending or not): `Rd = mem[Rn + offset]`.
    Load {
        rd: Reg,
        rn: Reg,
        offset: AddrOffset,
        mode: AddrMode,
        size: LoadSize,
        cond: u8,
    },
    /// Store register: `mem[Rn + offset] = Rt`.
    Store {
        rt: Reg,
        rn: Reg,
        offset: AddrOffset,
        mode: AddrMode,
        size: StoreSize,
        cond: u8,
    },
    /// LDRD: load two consecutive words into `rt` and `rt2`.
    LoadDual {
        rt: Reg,
        rt2: Reg,
        rn: Reg,
        offset: AddrOffset,
        mode: AddrMode,
        cond: u8,
    },
    /// STRD: store two consecutive words from `rt` and `rt2`.
    StoreDual {
        rt: Reg,
        rt2: Reg,
        rn: Reg,
        offset: AddrOffset,
        mode: AddrMode,
        cond: u8,
    },
    /// Long multiply (UMULL/SMULL/UMLAL/SMLAL): `RdHi:RdLo +=/-+= Rn * Rm`. `lo`/`hi` name the
    /// destination register pair; `accumulate` selects the *LAL form, `signed` selects SM*.
    LongMultiply {
        lo: Reg,
        hi: Reg,
        rn: Reg,
        rm: Reg,
        signed: bool,
        accumulate: bool,
        cond: u8,
    },
    /// Bitfield insert/clear and extract: `BFC`/`BFI`/`UBFX`/`SBFX`.
    BitField {
        kind: BitFieldKind,
        rd: Reg,
        rn: Reg,
        lsb: u8,
        width: u8,
        cond: u8,
    },
    /// MOVW / MOVT: write the bottom or top halfword of `rd`.
    Imm16 {
        rd: Reg,
        value: u16,
        top: bool,
        cond: u8,
    },
    /// Shift by a register amount: `Rd = shift(Rn, Rm & 0xFF)`.
    ShiftReg {
        kind: ShiftKind,
        rd: Reg,
        rn: Reg,
        rm: Reg,
        s: bool,
        cond: u8,
    },
    /// Load multiple: registers from `regs` loaded from consecutive addresses starting at Rn.
    /// `writeback` updates Rn after the transfer; `db` selects decrement-before addressing.
    LoadMultiple {
        base: Reg,
        regs: RegList,
        writeback: bool,
        db: bool,
        cond: u8,
    },
    /// Store multiple: stores `regs` to consecutive addresses starting at Rn.
    StoreMultiple {
        base: Reg,
        regs: RegList,
        writeback: bool,
        db: bool,
        cond: u8,
    },
    /// Unconditional branch with link: `R14 = PC + 4; PC = target`.
    Bl {
        target: u32,
        cond: u8,
    },
    /// Unconditional branch: `PC = target`.
    B {
        target: u32,
        cond: u8,
    },
    /// Conditional branch.
    BCond {
        target: u32,
        cond: u8,
    },
    /// Branch and link with exchange: `R14 = PC + 4; PC = target; Thumb = arm`.
    Blx {
        target: u32,
        arm: bool,
        cond: u8,
    },
    /// Branch and link to a register: `R14 = (PC + 2) | 1; PC = Rm; Thumb = bit0(Rm)`.
    BlxReg {
        rm: Reg,
        cond: u8,
    },
    /// IT: makes the next one to four instructions conditional. The decoder folds the condition
    /// into those instructions' `cond`, so executing IT itself does nothing.
    It {
        firstcond: u8,
        mask: u8,
    },
    /// Exchange: `PC = Rm; Thumb = bit0(Rm)`.
    Bx {
        rm: Reg,
    },
    /// Return: `PC = LR; Thumb = bit0(LR)`.
    Return {
        cond: u8,
    },
    /// Compare: sets flags from `Rn - op2` without writing a destination.
    Cmp {
        rn: Reg,
        op2: Operand2,
        cond: u8,
    },
    /// Compare negative (CMN): sets flags from `Rn + op2` without writing a destination.
    Cmn {
        rn: Reg,
        op2: Operand2,
        cond: u8,
    },
    /// Test: sets flags from `Rn & op2` without writing a destination.
    Tst {
        rn: Reg,
        op2: Operand2,
        cond: u8,
    },
    /// Move to / from CPSR (MSR / MRS).
    Msr {
        mask: u32,
        value: Operand2,
        cond: u8,
    },
    Mrs {
        rd: Reg,
        cond: u8,
    },
    /// Move-not / move / bitwise with optional shift and flag update.
    Mov {
        rd: Reg,
        op2: Operand2,
        s: bool,
        cond: u8,
    },
    /// Bitfield / sign/zero extend helpers: SXTB, SXTH, UXTB, UXTH, REV, RBIT, CLZ.
    Extend {
        op: ExtendOp,
        rd: Reg,
        rn: Reg,
        rot: u32,
        cond: u8,
    },
    /// SXTAB/SXTAH/UXTAB/UXTAH: `rd = rn + extend(rotate(rm))` (`op` carries the rotation).
    ExtendAdd {
        op: ExtendOp,
        rd: Reg,
        rn: Reg,
        rm: Reg,
        cond: u8,
    },
    /// Parallel add/subtract on bytes or halfwords (SADD8, UQSUB8, SHASX, ...).
    Parallel {
        op: ParallelOp,
        rd: Reg,
        rn: Reg,
        rm: Reg,
        cond: u8,
    },
    /// SEL: bytes of `rn` or `rm` by the GE flags.
    Select {
        rd: Reg,
        rn: Reg,
        rm: Reg,
        cond: u8,
    },
    /// DMB/DSB/ISB: a full memory barrier between guest threads.
    Barrier {
        cond: u8,
    },
    /// MRC p15, 0, Rt, c13, c0, 3: read TPIDRURO, the thread's TLS pointer.
    ReadTpidruro {
        rd: Reg,
        cond: u8,
    },
    /// Stack push/pop with optional PC / LR handling.
    Push {
        regs: RegList,
    },
    Pop {
        regs: RegList,
    },
    /// No operation.
    Nop {
        cond: u8,
    },
    /// Yield / WFI / WFE — treated as a no-op here.
    Yield {
        cond: u8,
    },
    /// Undefined / coprocessor / VFP / NEON: generated code must trap here.
    Unsupported {
        word: u32,
        kind: UnsupportedKind,
    },
    /// Jump table, TBB/TBH: branch to `PC + 2 * entry`, the entry being the byte (or halfword)
    /// at `Rn + Rm` (or `Rn + 2 * Rm`); PC reads as the instruction's address + 4.
    Table {
        rn: Reg,
        rm: Reg,
        halfword: bool,
        cond: u8,
    },
    /// Address computation: `Rd = base + offset` (ADD/SUB with SP/PC base).
    ComputeAddr {
        rd: Reg,
        base: Reg,
        offset: i32,
    },
    /// Shift by immediate or register: `Rd = shift(Rm, amount)`. With `s`, N/Z are set and C is
    /// the bit shifted out (unchanged for a zero shift).
    Shift {
        kind: ShiftKind,
        rd: Reg,
        rm: Reg,
        amount: ShiftAmount,
        s: bool,
        cond: u8,
    },
    /// VLDR / VSTR: `vd` from or to `[rn + offset]` (a PC base is already literal-adjusted).
    VLoad {
        vd: VReg,
        rn: Reg,
        offset: i32,
        cond: u8,
    },
    VStore {
        vd: VReg,
        rn: Reg,
        offset: i32,
        cond: u8,
    },
    /// VLDM / VSTM / VPUSH / VPOP: `count` registers from `first`.
    VTransferMultiple {
        load: bool,
        rn: Reg,
        first: VReg,
        count: u8,
        writeback: bool,
        db: bool,
        cond: u8,
    },
    /// Two-operand VFP arithmetic, including the chained multiply-accumulate forms where `vd`
    /// is also an input.
    VArith {
        op: VOp,
        vd: VReg,
        vn: VReg,
        vm: VReg,
        cond: u8,
    },
    /// VMOV (register) / VABS / VNEG / VSQRT.
    VUnary {
        op: VUnaryOp,
        vd: VReg,
        vm: VReg,
        cond: u8,
    },
    /// VMOV (immediate): the expanded constant's bits.
    VMovImm {
        vd: VReg,
        bits: u64,
        cond: u8,
    },
    /// VCMP{E}: compare `vd` with `vm`, or with +0.0 when `vm` is `None`; sets FPSCR flags.
    VCmp {
        vd: VReg,
        vm: Option<VReg>,
        cond: u8,
    },
    /// VCVT between precisions and to/from 32-bit integers.
    VCvt {
        op: VCvtOp,
        vd: VReg,
        vm: VReg,
        cond: u8,
    },
    /// VMOV between a core register and a single-precision register.
    VMovCore {
        to_core: bool,
        rt: Reg,
        sn: u8,
        cond: u8,
    },
    /// VMOV between two core registers and a double (or the single pair `vm`, `vm + 1`).
    VMovCorePair {
        to_core: bool,
        rt: Reg,
        rt2: Reg,
        vm: VReg,
        cond: u8,
    },
    /// VMOV.32 between a core register and lane `lane` of d`dn`.
    VMovLane {
        to_core: bool,
        rt: Reg,
        dn: u8,
        lane: u8,
        cond: u8,
    },
    /// VMRS: read FPSCR into `rt`, or with `rt` = PC copy its N/Z/C/V into the CPSR.
    Vmrs {
        rt: Reg,
        cond: u8,
    },
    /// VMSR: write `rt` to FPSCR.
    Vmsr {
        rt: Reg,
        cond: u8,
    },
    /// MLS: `Rd = Ra - Rn * Rm` (low 32 bits; flags untouched).
    MultiplySub {
        rd: Reg,
        rn: Reg,
        rm: Reg,
        ra: Reg,
        cond: u8,
    },
    /// LDREX{B,H,D}: load `size` bytes (1, 2, 4, 8) from `rn + offset` and reserve the address.
    /// A doubleword fills `rt` (low) and `rt2` (high).
    LoadExclusive {
        rt: Reg,
        rt2: Reg,
        rn: Reg,
        offset: u32,
        size: u8,
        cond: u8,
    },
    /// STREX{B,H,D}: store if the reservation holds; `rd` = 0 on success, 1 otherwise.
    StoreExclusive {
        rd: Reg,
        rt: Reg,
        rt2: Reg,
        rn: Reg,
        offset: u32,
        size: u8,
        cond: u8,
    },
    /// CLREX.
    ClearExclusive {
        cond: u8,
    },
    /// An Advanced SIMD instruction, described by the semantic core's own type.
    Neon {
        op: divax_rt::neon::Neon,
        cond: u8,
    },
    /// CBZ / CBNZ: branch to `target` when `rn` is (or is not) zero.
    CompareZeroBranch {
        rn: Reg,
        nonzero: bool,
        target: u32,
        cond: u8,
    },
}

/// A VFP register operand: s`n` (`double` false) or d`n`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VReg {
    pub n: u8,
    pub double: bool,
}

/// The VFP operation kinds are the semantic core's own types, so the executor and emitted code
/// name exactly the functions that implement them.
pub use divax_rt::ops::{LaneKind, Lanes, Parallel as ParallelOp};
pub use divax_rt::vfp::{Cvt as VCvtOp, Op as VOp, Unary as VUnaryOp};

/// ARM ALU operations (with optional S flag form).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AluOp {
    And,
    Eor,
    Sub,
    Rsb,
    Add,
    Adc,
    Sbc,
    Rsc,
    AndTst,
    Teq,
    TstCmp,
    Orr,
    Orn,
    Mov,
    Bic,
    Mvn,
    LslImm,
    LsrImm,
    AsrImm,
    RorImm,
}

/// Which bitfield operation [`Insn::BitField`] performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitFieldKind {
    /// BFC: clear bits [lsb, lsb+width) of Rd.
    Clear,
    /// BFI: insert bits [0, width) of Rn into Rd at lsb.
    Insert,
    /// UBFX: extract `width` bits from Rn starting at lsb, zero-extended.
    UnsignedExtract,
    /// SBFX: extract `width` bits from Rn starting at lsb, sign-extended.
    SignedExtract,
}

/// Shift kind for [`Insn::Shift`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftKind {
    Lsl,
    Lsr,
    Asr,
    Ror,
    Rrx,
}

/// How much to shift: an immediate, or a register amount (low byte).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftAmount {
    Imm(u32),
    Reg(Reg),
}

/// Shift applied to a register operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shift {
    Lsl(u32),
    Lsr(u32),
    Asr(u32),
    Ror(u32),
    Rrx,
}

/// Second operand of an ALU instruction: an immediate, or a shifted register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operand2 {
    Imm {
        value: u32,
        rot: u32,
    },
    /// An already expanded immediate and the shifter carry it produces (`None`: C unchanged).
    ImmCarry {
        value: u32,
        carry: Option<bool>,
    },
    ShiftedReg {
        rm: Reg,
        shift: Shift,
    },
}

/// How a load/store uses its offset: plain offset, pre-indexed (writeback before), or
/// post-indexed (writeback of the unmodified base).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddrMode {
    /// `[Rn + offset]`, no writeback.
    Offset,
    /// `[Rn + offset]!`, Rn is updated to the effective address.
    PreIndexed,
    /// `[Rn], offset`, Rn is updated while the access uses the unmodified base.
    PostIndexed,
}

impl AddrMode {
    pub fn writeback(self) -> bool {
        !matches!(self, AddrMode::Offset)
    }
}

/// Address offset for load/store: immediate, or register (optionally shifted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddrOffset {
    Imm(i32),
    Reg(Reg),
    ShiftedReg { rm: Reg, shift: Shift },
}

/// Sizes for loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadSize {
    U8,
    S8,
    U16,
    S16,
    U32,
}

/// Sizes for stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreSize {
    U8,
    U16,
    U32,
}

/// Bitfield / sign-extend / reverse / count-leading-zeros operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtendOp {
    Clz,
    Rev,
    Rev16,
    RevSh,
    Rbit,
    Sxtb(u32),
    Sxth(u32),
    Uxtb(u32),
    Uxth(u32),
}

/// Which registers are in a register list (used by LDM/STM/PUSH/POP).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegList(pub u16);

impl RegList {
    pub fn empty() -> Self {
        Self(0)
    }
    pub fn contains(self, reg: Reg) -> bool {
        self.0 & (1 << reg.0 as u16) != 0
    }
    pub fn iter(self) -> impl Iterator<Item = Reg> {
        (0..16).filter(move |i| self.contains(Reg(*i))).map(Reg)
    }
    pub fn count(self) -> usize {
        self.iter().count()
    }
}

/// Kind of an unsupported instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsupportedKind {
    Coprocessor,
    Vfp,
    Neon,
    Other,
}

/// Result of decoding one instruction into IR plus its size in bytes.
#[derive(Debug, Clone)]
pub struct Decoded {
    pub insn: Insn,
    pub size: u8,
}

/// Full decode result for Thumb: the IR plus any updated IT-block state.
#[derive(Debug, Clone)]
pub struct ThumbDecoded {
    pub insn: Insn,
    pub size: u8,
    pub next_it: ItState,
}

/// IT-block state carried across the Thumb decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ItState {
    /// Remaining number of IT-blocked instructions (0..=4).
    pub remaining: u8,
    /// Condition pattern bits for the remaining instructions (MSB first).
    pub mask: u8,
    /// The block's base condition (the low bit is flipped by the pattern).
    pub base: u8,
}

impl ItState {
    /// Start an IT block from the first halfword: `cond` is bits 7..4, `mask` is bits 3..0.
    ///
    /// Table A7-1 of the ARMv7-A manual gives the mask field for every block shape; the number of
    /// blocked instructions is `4 - trailing_zeros(mask)`, and instruction `i` uses the condition
    /// directly when bit `3 - i` of the mask is set, and its inverse when it is clear.
    pub fn start(cond: u8, mask: u8) -> Self {
        let count = 4u32.saturating_sub(mask.trailing_zeros());
        Self {
            remaining: count as u8,
            mask,
            base: cond,
        }
    }

    /// Number of instructions in the block this state describes.
    fn count(&self) -> u32 {
        4u32.saturating_sub(self.mask.trailing_zeros())
    }

    /// The condition for the instruction currently being decoded inside the block.
    ///
    /// The first instruction uses the block condition unchanged. Each later one replaces the
    /// condition's least significant bit with the next mask bit, counting down from bit 3, which is
    /// exactly what the architectural ITSTATE shift does.
    pub fn condition(&self) -> u8 {
        if self.remaining == 0 {
            return 0xE; // outside any IT block
        }
        let index = self.count().saturating_sub(u32::from(self.remaining));
        if index == 0 {
            return self.base;
        }
        let bit = (self.mask >> (4 - index)) & 1;
        (self.base & 0xE) | bit
    }

    /// Advance to the next instruction of the block; the last instruction clears the state.
    pub fn advance(self) -> Self {
        if self.remaining <= 1 {
            Self::default()
        } else {
            Self {
                remaining: self.remaining - 1,
                ..self
            }
        }
    }
}

#[cfg(test)]
mod it_tests {
    use super::ItState;

    /// Every mask shape from ARMv7-A Table A7-1, expressed as the then/else pattern it encodes.
    #[test]
    fn it_block_conditions_match_the_architecture_table() {
        // (mask, expected "T"/"E" sequence) with base condition EQ (0b0000).
        let table: &[(u8, &str)] = &[
            (0x8, "T"),
            (0x4, "TT"),
            (0xC, "TE"),
            (0x2, "TTT"),
            (0x6, "TTE"),
            (0xA, "TET"),
            (0xE, "TEE"),
            (0x1, "TTTT"),
            (0x3, "TTTE"),
            (0x5, "TTET"),
            (0x7, "TTEE"),
            (0x9, "TETT"),
            (0xB, "TETE"),
            (0xD, "TEET"),
            (0xF, "TEEE"),
        ];
        for (mask, pattern) in table {
            let mut state = ItState::start(0b0000, *mask);
            let mut seen = String::new();
            for _ in 0..pattern.len() {
                seen.push(if state.condition() == 0b0000 {
                    'T'
                } else {
                    'E'
                });
                state = state.advance();
            }
            assert_eq!(&seen, pattern, "mask 0x{mask:02x}");
            assert_eq!(
                state,
                ItState::default(),
                "block must end after mask 0x{mask:02x}"
            );
        }
    }
}
