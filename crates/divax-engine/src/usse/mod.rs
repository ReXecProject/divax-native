//! USSE, the instruction set of the PS Vita's GPU shaders (PowerVR SGX543).
//!
//! [`raw`] holds the encodings, [`decode()`] turns a word into operands and an operation, and
//! [`Inst`]'s `Display` is the disassembly. The rules follow Vita3K's shader translator
//! (`shader/src/usse_decode_helpers.cpp`, `translator/*.cpp`). Forms without semantics here are an
//! error, never a guess.

mod check;
pub(crate) mod constants;
mod decode;
pub mod exec;
pub mod raw;

pub use check::{Report, check};
pub use decode::{Error, decode};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Bank {
    Temp,
    PrimAttr,
    Output,
    SecAttr,
    /// The four internal 128-bit registers.
    Internal,
    Global,
    /// The hardware constant table.
    Constant,
    Immediate,
    Index,
    Indexed1,
    Indexed2,
    Predicate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Type {
    I8,
    I16,
    I32,
    C10,
    F16,
    F32,
    U8,
    U16,
    U32,
    O8,
    /// The sampler decides (SMP without conversion).
    Sampler,
}

impl Type {
    pub fn is_float(self) -> bool {
        matches!(self, Type::C10 | Type::F16 | Type::F32)
    }

    /// Bytes per component.
    pub fn size(self) -> u32 {
        match self {
            Type::I8 | Type::U8 | Type::O8 | Type::C10 => 1,
            Type::I16 | Type::U16 | Type::F16 => 2,
            _ => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Chan {
    X,
    Y,
    Z,
    W,
    Zero,
    One,
    Two,
    Half,
    Undefined,
}

pub type Swizzle = [Chan; 4];
pub const XYZW: Swizzle = [Chan::X, Chan::Y, Chan::Z, Chan::W];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Operand {
    pub bank: Bank,
    pub num: u16,
    pub swizzle: Swizzle,
    pub neg: bool,
    pub abs: bool,
    pub ty: Type,
    /// A general purpose internal register operand: never offset by external repeats.
    pub gpi: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pred {
    Always,
    If(u8),
    IfNot(u8),
    /// Per-component predicate.
    PerComponent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatMode {
    External,
    Internal,
    Both,
    /// By the increments of the last SMLSI/SMBO.
    Slmsi,
}

/// How often the instruction runs and how its registers advance: multipliers for src0, src1,
/// src2 and the destination in `Slmsi` mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Repeat {
    pub count: u8,
    pub mode: RepeatMode,
    pub scale: [u8; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cond {
    Ne,
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alu {
    Mul,
    Add,
    Sub,
    Frc,
    Dsx,
    Dsy,
    Min,
    Max,
    Dot,
    Rcp,
    Rsq,
    Log,
    Exp,
    Mad,
    /// Sum of squares.
    Ssq,
    Mov,
    /// `a - floor(b)`.
    SubFlr,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    Asr,
    Rol,
}

/// One increment of SMLSI: a step per repeat, or explicit offsets for four repeats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Increment {
    Step(i8),
    Offsets([u8; 4]),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// Component-wise arithmetic; `Dot` and `Ssq` produce one value for every written component.
    Alu {
        op: Alu,
        components: u8,
    },
    /// Dot product whose write mask rotates left on each repeat (VDP).
    DotRotate {
        components: u8,
    },
    /// Move; with `Some`, per component src0 `cond` 0 picks src1, else src2.
    Move {
        select: Option<Cond>,
    },
    /// Conversion; `src1` and (when used) `src2` each give two F32 components.
    Pack {
        scale: bool,
        use_src2: bool,
    },
    /// Compare `alu(src1, src2)` with zero (for `Sub`: src1 with src2) into a predicate.
    Test {
        alu: Alu,
        cond: Cond,
        predicate: u8,
        channel: u8,
    },
    /// Load `count` values of the destination type from `src0 + src1 + src2 (+4 unless moe)`.
    Load {
        count: u8,
        moe_expand: bool,
    },
    Store {
        count: u8,
        moe_expand: bool,
    },
    /// Sample: coordinates in src0, sampler in src1, LOD or gradients in src2.
    Sample {
        dim: u8,
        lod_mode: u8,
        sb_mode: u8,
    },
    /// Integer multiply-add of 16-bit halves (`high` picks the upper half per source).
    IMad {
        high: [bool; 3],
        saturate: bool,
    },
    /// Bitwise operation; `src2` is rotated left and inverted first.
    Bitwise {
        op: Alu,
        immediate: Option<u32>,
        rotate: u8,
        invert: bool,
    },
    LoadImmediate {
        value: u32,
    },
    /// Two operations issued together: sources read before either result is written.
    Dual {
        first: Box<Inst>,
        second: Box<Inst>,
    },
    Branch {
        offset: i32,
        link: bool,
    },
    Kill,
    Smlsi {
        dest: Increment,
        src: [Increment; 3],
    },
    Smbo {
        dest: u16,
        src: [u16; 3],
    },
    /// Phase setup, scheduling and other words with no effect on values.
    Phase,
    Nop,
    Spec,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Inst {
    pub word: u64,
    pub form: &'static str,
    pub op: Op,
    pub pred: Pred,
    pub dest: Option<Operand>,
    /// src0, src1, src2 as the encoding names them.
    pub src: [Option<Operand>; 3],
    /// Destination components written.
    pub mask: u8,
    /// Source components read.
    pub src_mask: u8,
    pub repeat: Repeat,
}

impl std::fmt::Display for Operand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self.bank {
            Bank::Temp => "r",
            Bank::PrimAttr => "pa",
            Bank::Output => "o",
            Bank::SecAttr => "sa",
            Bank::Internal => "i",
            Bank::Global => "g",
            Bank::Constant => "c",
            Bank::Immediate => "#",
            Bank::Index => "idx",
            Bank::Indexed1 => "ix1:",
            Bank::Indexed2 => "ix2:",
            Bank::Predicate => "p",
        };
        let (neg, abs) = (
            if self.neg { "-" } else { "" },
            if self.abs { "|" } else { "" },
        );
        write!(f, "{neg}{abs}{name}{}{abs}", self.num)
    }
}

/// An operand with the components `mask` selects, for disassembly.
struct Masked<'a>(&'a Operand, u8);

impl std::fmt::Display for Masked<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)?;
        if self.0.bank == Bank::Immediate {
            return Ok(());
        }
        f.write_str(".")?;
        for i in (0..4).filter(|i| self.1 & (1 << i) != 0) {
            f.write_str(match self.0.swizzle[i] {
                Chan::X => "x",
                Chan::Y => "y",
                Chan::Z => "z",
                Chan::W => "w",
                Chan::Zero => "0",
                Chan::One => "1",
                Chan::Two => "2",
                Chan::Half => "H",
                Chan::Undefined => "?",
            })?;
        }
        Ok(())
    }
}

impl std::fmt::Display for Inst {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.pred {
            Pred::Always => {}
            Pred::If(n) => write!(f, "p{n} ")?,
            Pred::IfNot(n) => write!(f, "!p{n} ")?,
            Pred::PerComponent => write!(f, "pN ")?,
        }
        match &self.op {
            Op::Alu { op, .. } => write!(f, "{}.{op:?}", self.form)?,
            Op::Dual { .. } => write!(f, "VDUAL")?,
            Op::Load { count, .. } => write!(f, "LDR x{count}")?,
            Op::Store { count, .. } => write!(f, "STR x{count}")?,
            Op::Branch { offset, .. } => write!(f, "BR {offset:+}")?,
            Op::LoadImmediate { value } => write!(f, "LIMM 0x{value:x}")?,
            Op::Test {
                alu,
                cond,
                predicate,
                ..
            } => {
                write!(f, "TST.{alu:?}.{cond:?} p{predicate}")?;
            }
            Op::Bitwise { op, .. } => write!(f, "VBW.{op:?}")?,
            Op::Smlsi { dest, src } => write!(f, "SMLSI {dest:?} {src:?}")?,
            _ => write!(f, "{}", self.form)?,
        }
        if let Some(d) = &self.dest {
            write!(f, ".{:?} {}", d.ty, Masked(d, self.mask))?;
        }
        for s in self.src.iter().flatten() {
            write!(f, " {}", Masked(s, self.src_mask))?;
        }
        if let Op::Bitwise {
            immediate: Some(v), ..
        } = &self.op
        {
            write!(f, " 0x{v:x}")?;
        }
        if self.repeat.count > 1 {
            write!(f, " rpt{}", self.repeat.count)?;
        }
        if let Op::Dual { first, second } = &self.op {
            write!(f, " {first} + {second}")?;
        }
        Ok(())
    }
}
