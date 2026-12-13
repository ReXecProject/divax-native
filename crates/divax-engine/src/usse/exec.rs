//! Runs decoded programs: one [`Machine`] per vertex or fragment. Registers hold raw 32-bit words;
//! types say how a word is split. What this does not model (per-component predicates, derivatives,
//! stores, indexed registers, gathers) stops the program with an error instead of guessing.

use super::constants;
use super::*;

/// Registers per bank; numbers stay far below.
const BANK: usize = 256;
const STEP_LIMIT: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    Unsupported(&'static str),
    Register(Bank, i32),
    Memory(u32),
    Steps,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fault::Unsupported(what) => write!(f, "not executed: {what}"),
            Fault::Register(bank, n) => write!(f, "{bank:?} {n} missing"),
            Fault::Memory(a) => write!(f, "memory 0x{a:x}"),
            Fault::Steps => write!(f, "step limit"),
        }
    }
}

/// What a program reaches outside its registers.
pub trait Outside {
    /// The word at a byte address formed from a buffer pointer register.
    fn load(&self, address: u32) -> Option<u32>;
    /// A texel of the sampler whose words start at SA `register`, and its natural type.
    fn sample(&self, register: u16, coord: [f32; 3]) -> Option<([f32; 4], Type)>;
    /// The derivative (`Dsx`/`Dsy`) of `operand`'s lane at instruction `pc` in `machine`:
    /// the value the same operand holds for the neighbouring pixel, minus `machine`'s own.
    /// Only a per-pixel caller (the software rasteriser) can answer this; elsewhere a
    /// derivative is unsupported rather than guessed.
    fn derivative(
        &self,
        _machine: &Machine,
        _operand: &Operand,
        _shift: i32,
        _lane: usize,
        _x: bool,
        _pc: usize,
    ) -> Result<f32, Fault> {
        Err(Fault::Unsupported("derivative"))
    }
}

#[derive(Clone)]
pub struct Machine {
    pub temp: [u32; BANK],
    pub pa: [u32; BANK],
    pub sa: [u32; BANK],
    pub out: [u32; BANK],
    pub internal: [u32; 16],
    pub predicate: [bool; 4],
    /// The fragment was discarded.
    pub killed: bool,
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            temp: [0; BANK],
            pa: [0; BANK],
            sa: [0; BANK],
            out: [0; BANK],
            internal: [0; 16],
            predicate: [false; 4],
            killed: false,
        }
    }
}

pub fn f32_to_half(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let magnitude = bits & 0x7FFF_FFFF;
    if magnitude > 0x7F80_0000 {
        return sign | 0x7E00;
    }
    let a = f32::from_bits(magnitude);
    if a >= 65520.0 {
        return sign | 0x7C00;
    }
    if a < 2f32.powi(-14) {
        // Denormal halves count units of 2^-24; exact in f32, so this rounds to nearest even.
        return sign | (a * 2f32.powi(24)).round_ties_even() as u16;
    }
    let exp = (magnitude >> 23) as i32 - 127;
    let units = (a * 2f32.powi(10 - exp)).round_ties_even() as u32;
    let (exp, units) = if units == 2048 {
        (exp + 1, 1024)
    } else {
        (exp, units)
    };
    sign | (((exp + 15) as u16) << 10) | (units as u16 & 0x3FF)
}

/// Components in a register, and bits per component.
pub(crate) fn packing(ty: Type) -> (u32, u32) {
    match ty {
        Type::C10 => (3, 10),
        Type::I8 | Type::U8 | Type::O8 => (4, 8),
        Type::I16 | Type::U16 | Type::F16 => (2, 16),
        _ => (1, 32),
    }
}

/// A component's stored bits as a number.
fn unpack(bits: u32, ty: Type) -> f32 {
    match ty {
        Type::F32 | Type::Sampler => f32::from_bits(bits),
        Type::F16 => crate::texture::half(bits as u16),
        Type::C10 => {
            let v = ((bits << 22) as i32) >> 22;
            (v as f32 / 255.0).max(-2.0)
        }
        Type::I8 => f32::from(bits as i8),
        Type::U8 | Type::O8 => f32::from(bits as u8),
        Type::I16 => f32::from(bits as i16),
        Type::U16 => f32::from(bits as u16),
        Type::I32 => bits as i32 as f32,
        Type::U32 => bits as f32,
    }
}

/// And back. Integer types take the number truncated, as a conversion without scaling does.
fn pack(v: f32, ty: Type) -> u32 {
    match ty {
        Type::F32 | Type::Sampler => v.to_bits(),
        Type::F16 => u32::from(f32_to_half(v)),
        Type::C10 => ((v.clamp(-2.0, 2.0) * 255.0).round_ties_even() as i32 as u32) & 0x3FF,
        Type::I8 => u32::from(v as i8 as u8),
        Type::U8 | Type::O8 => u32::from(v as u8),
        Type::I16 => u32::from(v as i16 as u16),
        Type::U16 => u32::from(v as u16),
        Type::I32 => v as i32 as u32,
        Type::U32 => v as u32,
    }
}

/// The full scale of a normalised integer type.
pub(crate) fn scale_of(ty: Type) -> f32 {
    match ty {
        Type::I8 => 127.0,
        Type::U8 | Type::O8 | Type::C10 => 255.0,
        Type::I16 => 32767.0,
        Type::U16 => 65535.0,
        _ => 1.0,
    }
}

impl Machine {
    /// Write `values` as consecutive components of `ty` from PA or SA register `register` on.
    pub fn put(
        &mut self,
        bank: Bank,
        register: u32,
        ty: Type,
        values: &[f32],
    ) -> Result<(), Fault> {
        for (i, v) in values.iter().enumerate() {
            self.write_bits(bank, register as i32, i as u32, ty, pack(*v, ty))?;
        }
        Ok(())
    }

    /// Component `c` of `ty` from a register, as a number (normalised integers as 0..1).
    pub fn component(&self, bank: Bank, register: u32, c: u32, ty: Type) -> Result<f32, Fault> {
        let v = unpack(self.read_bits(bank, register as i32, c, ty)?, ty);
        Ok(match ty {
            Type::U8 | Type::I8 | Type::U16 | Type::I16 => v / scale_of(ty),
            _ => v,
        })
    }

    fn bank(&mut self, bank: Bank) -> Option<&mut [u32]> {
        Some(match bank {
            Bank::Temp => &mut self.temp,
            Bank::PrimAttr => &mut self.pa,
            Bank::SecAttr => &mut self.sa,
            Bank::Output => &mut self.out,
            Bank::Internal => &mut self.internal,
            _ => return None,
        })
    }

    fn word(&self, bank: Bank, n: i32) -> Result<u32, Fault> {
        let b: &[u32] = match bank {
            Bank::Temp => &self.temp,
            Bank::PrimAttr => &self.pa,
            Bank::SecAttr => &self.sa,
            Bank::Output => &self.out,
            Bank::Internal => &self.internal,
            _ => return Err(Fault::Unsupported("register bank")),
        };
        usize::try_from(n)
            .ok()
            .and_then(|n| b.get(n))
            .copied()
            .ok_or(Fault::Register(bank, n))
    }

    /// Component `c` of `ty` counted from register `n`.
    fn read_bits(&self, bank: Bank, n: i32, c: u32, ty: Type) -> Result<u32, Fault> {
        let (per, bits) = packing(ty);
        let word = self.word(bank, n + (c / per) as i32)?;
        if bits == 32 {
            return Ok(word);
        }
        Ok((word >> (c % per * bits)) & ((1 << bits) - 1))
    }

    fn write_bits(
        &mut self,
        bank: Bank,
        n: i32,
        c: u32,
        ty: Type,
        value: u32,
    ) -> Result<(), Fault> {
        let (per, bits) = packing(ty);
        let at = n + (c / per) as i32;
        let old = self.word(bank, at)?;
        let word = if bits == 32 {
            value
        } else {
            let shift = c % per * bits;
            let mask = ((1u32 << bits) - 1) << shift;
            (old & !mask) | ((value << shift) & mask)
        };
        if let Some(b) = self.bank(bank) {
            b[at as usize] = word;
        }
        Ok(())
    }

    /// Internal registers are four full words each and never pack.
    pub(crate) fn place(op: &Operand, shift: i32) -> (i32, Type) {
        if op.bank != Bank::Internal {
            return (i32::from(op.num) + shift, op.ty);
        }
        let ty = match op.ty {
            Type::I8 | Type::I16 => Type::I32,
            Type::U8 | Type::U16 => Type::U32,
            Type::F16 => Type::F32,
            other => other,
        };
        ((i32::from(op.num) + shift) * 4, ty)
    }

    /// Operand component `i` through the swizzle, as stored bits and their type. `None` for a
    /// constant channel, returned as a number.
    fn fetch(&self, op: &Operand, i: usize, shift: i32) -> Result<Result<(u32, Type), f32>, Fault> {
        let c = match op.swizzle[i] {
            Chan::X => 0,
            Chan::Y => 1,
            Chan::Z => 2,
            Chan::W => 3,
            Chan::Zero => return Ok(Err(0.0)),
            Chan::One => return Ok(Err(1.0)),
            Chan::Two => return Ok(Err(2.0)),
            Chan::Half => return Ok(Err(0.5)),
            Chan::Undefined => return Err(Fault::Unsupported("undefined swizzle")),
        };
        match op.bank {
            Bank::Constant => {
                let n = usize::from(op.num);
                let bits = match op.ty {
                    Type::F32 | Type::U32 | Type::I32 if c == 1 => constants::F32_Y.get(n),
                    Type::F32 | Type::U32 | Type::I32 => constants::F32_X.get(n),
                    Type::F16 => constants::F16[c as usize].get(n),
                    _ => return Err(Fault::Unsupported("constant type")),
                };
                let bits = *bits.ok_or(Fault::Register(op.bank, i32::from(op.num)))?;
                let ty = if op.ty == Type::F16 { Type::F32 } else { op.ty };
                Ok(Ok((bits, ty)))
            }
            Bank::Immediate => Ok(if op.ty.is_float() {
                Err(f32::from(op.num))
            } else {
                Ok((u32::from(op.num), op.ty))
            }),
            Bank::Global => Err(Fault::Unsupported("global register")),
            _ => {
                let (n, ty) = Self::place(op, shift);
                Ok(Ok((self.read_bits(op.bank, n, c, ty)?, ty)))
            }
        }
    }

    pub(crate) fn float(&self, op: &Operand, i: usize, shift: i32) -> Result<f32, Fault> {
        let v = match self.fetch(op, i, shift)? {
            Ok((bits, ty)) => unpack(bits, ty),
            Err(v) => v,
        };
        let v = if op.abs { v.abs() } else { v };
        Ok(if op.neg { -v } else { v })
    }

    fn int(&self, op: &Operand, i: usize, shift: i32) -> Result<u32, Fault> {
        let v = match self.fetch(op, i, shift)? {
            Ok((bits, ty)) => match ty {
                Type::I8 => bits as i8 as i32 as u32,
                Type::I16 => bits as i16 as i32 as u32,
                _ => bits,
            },
            Err(v) => v as u32,
        };
        Ok(if op.neg { v.wrapping_neg() } else { v })
    }

    /// Store a number, or (`raw`) bits, into component `i` of a destination.
    fn store(&mut self, op: &Operand, i: usize, shift: i32, v: f32) -> Result<(), Fault> {
        let (n, ty) = Self::place(op, shift);
        self.write_bits(op.bank, n, i as u32, ty, pack(v, ty))
    }

    fn store_bits(&mut self, op: &Operand, i: usize, shift: i32, v: u32) -> Result<(), Fault> {
        let (n, ty) = Self::place(op, shift);
        let (_, bits) = packing(ty);
        let v = if bits == 32 { v } else { v & ((1 << bits) - 1) };
        self.write_bits(op.bank, n, i as u32, ty, v)
    }
}

/// Register steps per repeat, as SMLSI and SMBO set them.
pub(crate) type Steps = [[i32; 17]; 4];

pub(crate) fn default_steps() -> Steps {
    [std::array::from_fn(|i| i as i32); 4]
}

/// How far operand `slot` moves on repeat `i`.
pub(crate) fn step(inst: &Inst, op: &Operand, slot: usize, i: u8, steps: &Steps) -> i32 {
    let n = i32::from(i);
    let internal = op.bank == Bank::Internal;
    match inst.repeat.mode {
        RepeatMode::Internal | RepeatMode::Both if internal => n,
        _ if op.gpi => 0,
        RepeatMode::External | RepeatMode::Both => n * if internal { 1 } else { 4 },
        RepeatMode::Internal => 0,
        RepeatMode::Slmsi => {
            let scaled = matches!(
                op.bank,
                Bank::Temp | Bank::PrimAttr | Bank::Output | Bank::SecAttr
            );
            steps[slot][usize::from(i)]
                * if scaled {
                    i32::from(inst.repeat.scale[slot])
                } else {
                    1
                }
        }
    }
}

pub(crate) fn set_steps(op: &Op, steps: &mut Steps) {
    match op {
        Op::Smlsi { dest, src } => {
            for (slot, inc) in [(3, dest), (0, &src[0]), (1, &src[1]), (2, &src[2])] {
                for (i, s) in steps[slot].iter_mut().enumerate() {
                    match inc {
                        Increment::Step(v) => *s = i as i32 * i32::from(*v),
                        Increment::Offsets(o) if i < 4 => *s = i32::from(o[i]),
                        Increment::Offsets(_) => {}
                    }
                }
            }
        }
        Op::Smbo { dest, src } => {
            for (slot, base) in [(3, dest), (0, &src[0]), (1, &src[1]), (2, &src[2])] {
                for (i, s) in steps[slot].iter_mut().enumerate() {
                    *s = i as i32 + i32::from(*base);
                }
            }
        }
        _ => {}
    }
}

fn compare(cond: Cond, a: f32, b: f32) -> bool {
    match cond {
        Cond::Ne => a != b,
        Cond::Eq => a == b,
        Cond::Lt => a < b,
        Cond::Le => a <= b,
        Cond::Gt => a > b,
        Cond::Ge => a >= b,
    }
}

/// The components an instruction writes.
pub(crate) fn lanes(mask: u8) -> impl Iterator<Item = usize> {
    (0..4usize).filter(move |i| mask & (1 << i) != 0)
}

/// The float result of a one- or two-source operation on one component.
fn alu(op: Alu, a: f32, b: f32) -> Result<f32, Fault> {
    Ok(match op {
        Alu::Mul => a * b,
        Alu::Add => a + b,
        Alu::Sub => a - b,
        Alu::Frc | Alu::SubFlr => a - b.floor(),
        Alu::Min => a.min(b),
        Alu::Max => a.max(b),
        Alu::Rcp => 1.0 / a,
        Alu::Rsq => 1.0 / a.sqrt(),
        Alu::Log => a.log2(),
        // exp2 of NaN is 1 on this hardware.
        Alu::Exp if a.is_nan() => 1.0,
        Alu::Exp => a.exp2(),
        Alu::Mov => a,
        _ => return Err(Fault::Unsupported("operation")),
    })
}

/// The sources of an ALU instruction in order: the decoder leaves unused slots empty.
pub(crate) fn operands(inst: &Inst) -> impl Iterator<Item = (usize, &Operand)> {
    inst.src
        .iter()
        .enumerate()
        .filter_map(|(slot, s)| s.as_ref().map(|s| (slot, s)))
}

/// One ALU instruction's results for the components of its mask.
fn alu_result(
    m: &Machine,
    inst: &Inst,
    op: Alu,
    i: u8,
    steps: &Steps,
    outside: &dyn Outside,
    pc: usize,
) -> Result<[f32; 4], Fault> {
    let mut src: [Option<(&Operand, i32)>; 3] = [None; 3];
    for (o, (slot, s)) in src.iter_mut().zip(operands(inst)) {
        *o = Some((s, step(inst, s, slot, i, steps)));
    }
    let get = |n: usize, lane: usize| -> Result<f32, Fault> {
        match src[n] {
            Some((s, shift)) => m.float(s, lane, shift),
            None => Err(Fault::Unsupported("missing source")),
        }
    };
    let mut out = [0f32; 4];
    match op {
        Alu::Dsx | Alu::Dsy => {
            // The derivative of the first source: the neighbouring pixel's value of the same
            // operand at this instruction, minus ours (the caller's quad semantics).
            let (s, shift) = src[0].ok_or(Fault::Unsupported("missing source"))?;
            for lane in lanes(inst.src_mask) {
                out[lane] = outside.derivative(m, s, shift, lane, op == Alu::Dsx, pc)?;
            }
        }
        Alu::Dot | Alu::Ssq => {
            let mut sum = 0.0;
            for lane in lanes(inst.src_mask) {
                let a = get(0, lane)?;
                sum += a * if op == Alu::Ssq { a } else { get(1, lane)? };
            }
            out = [sum; 4];
        }
        Alu::Mad => {
            for lane in lanes(inst.src_mask) {
                out[lane] = get(0, lane)?.mul_add(get(1, lane)?, get(2, lane)?);
            }
        }
        Alu::Rcp | Alu::Rsq | Alu::Log | Alu::Exp => {
            // Scalar: one source component for every written one.
            let lane = lanes(inst.src_mask).next().unwrap_or(0);
            out = [alu(op, get(0, lane)?, 0.0)?; 4];
        }
        _ => {
            let two = src[1].is_some();
            for lane in lanes(inst.src_mask) {
                let b = if two { get(1, lane)? } else { 0.0 };
                out[lane] = alu(op, get(0, lane)?, b)?;
            }
            // A scalar half of a dual instruction fills what it writes.
            if inst.src_mask == 1 {
                out = [out[0]; 4];
            }
        }
    }
    Ok(out)
}

/// A program ready to run.
#[derive(Debug, Clone, Default)]
pub struct Code(pub Vec<Inst>);

impl Code {
    pub fn decode(words: &[u64], secondary: bool) -> Result<Self, Error> {
        words
            .iter()
            .map(|w| decode(*w, secondary))
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

pub fn run(code: &Code, m: &mut Machine, outside: &dyn Outside) -> Result<(), Fault> {
    run_inner(code, m, outside, None)
}

/// Run until the instruction at `stop_pc` (which is not executed), leaving `m` in the state
/// the neighbouring pixel's run has at that point — for derivative evaluation.
pub fn run_until(
    code: &Code,
    m: &mut Machine,
    outside: &dyn Outside,
    stop_pc: usize,
) -> Result<(), Fault> {
    run_inner(code, m, outside, Some(stop_pc))
}

fn run_inner(
    code: &Code,
    m: &mut Machine,
    outside: &dyn Outside,
    stop_pc: Option<usize>,
) -> Result<(), Fault> {
    let mut steps = default_steps();
    let mut pc = 0usize;
    let mut budget = STEP_LIMIT;
    while let Some(inst) = code.0.get(pc) {
        if stop_pc == Some(pc) {
            return Ok(());
        }
        budget = budget.checked_sub(1).ok_or(Fault::Steps)?;
        pc += 1;
        let go = match inst.pred {
            Pred::Always => true,
            Pred::If(p) => m.predicate[usize::from(p)],
            Pred::IfNot(p) => !m.predicate[usize::from(p)],
            Pred::PerComponent => return Err(Fault::Unsupported("per-component predicate")),
        };
        if !go {
            continue;
        }
        match &inst.op {
            Op::Branch { offset, link } => {
                if *link {
                    return Err(Fault::Unsupported("branch with link"));
                }
                let target = pc as i64 - 1 + i64::from(*offset);
                pc = usize::try_from(target).map_err(|_| Fault::Unsupported("branch target"))?;
            }
            Op::Kill => {
                m.killed = true;
                return Ok(());
            }
            Op::Smlsi { .. } | Op::Smbo { .. } => set_steps(&inst.op, &mut steps),
            Op::Phase | Op::Nop | Op::Spec => {}
            _ => execute(inst, m, outside, &steps, pc - 1)?,
        }
    }
    Ok(())
}

fn execute(
    inst: &Inst,
    m: &mut Machine,
    outside: &dyn Outside,
    steps: &Steps,
    pc: usize,
) -> Result<(), Fault> {
    if let Op::Dual { first, second } = &inst.op {
        let mut results = [[0f32; 4]; 2];
        for (r, half) in results.iter_mut().zip([first, second]) {
            let Op::Alu { op, .. } = half.op else {
                return Err(Fault::Unsupported("dual-issue operation"));
            };
            *r = alu_result(m, half, op, 0, steps, outside, pc)?;
        }
        for (r, half) in results.iter().zip([first, second]) {
            if let Some(d) = &half.dest {
                for lane in lanes(half.mask) {
                    m.store(d, lane, 0, r[lane])?;
                }
            }
        }
        return Ok(());
    }
    let mut mask = inst.mask;
    for i in 0..inst.repeat.count {
        let shift = |op: &Operand, slot: usize| step(inst, op, slot, i, steps);
        let dest = inst.dest.as_ref();
        match &inst.op {
            Op::Alu { op, .. } => {
                let r = alu_result(m, inst, *op, i, steps, outside, pc)?;
                if let Some(d) = dest {
                    for lane in lanes(mask) {
                        m.store(d, lane, shift(d, 3), r[lane])?;
                    }
                }
            }
            Op::DotRotate { .. } => {
                let r = alu_result(m, inst, Alu::Dot, i, steps, outside, pc)?;
                if let Some(d) = dest {
                    for lane in lanes(mask) {
                        m.store(d, lane, 0, r[lane])?;
                    }
                }
                mask = ((mask << 1) | (mask >> 3)) & 0xF;
            }
            Op::Move { select } => {
                let (Some(d), Some(a)) = (dest, &inst.src[1]) else {
                    return Err(Fault::Unsupported("move"));
                };
                // Copied before any write: source and destination may overlap.
                let mut picked = [None; 4];
                for lane in lanes(mask) {
                    let mut from = (a, 1);
                    if let (Some(cond), Some(t), Some(b)) = (select, &inst.src[0], &inst.src[2])
                        && !compare(*cond, m.float(t, lane, shift(t, 0))?, 0.0)
                    {
                        from = (b, 2);
                    }
                    let (s, slot) = from;
                    picked[lane] = Some(if s.ty.is_float() {
                        Ok(m.float(s, lane, shift(s, slot))?)
                    } else {
                        Err(m.int(s, lane, shift(s, slot))?)
                    });
                }
                for lane in lanes(mask) {
                    match picked[lane] {
                        Some(Ok(v)) => m.store(d, lane, shift(d, 3), v)?,
                        Some(Err(v)) => m.store_bits(d, lane, shift(d, 3), v)?,
                        None => {}
                    }
                }
            }
            Op::Pack { scale, use_src2 } => pack_op(inst, m, mask, *scale, *use_src2, &shift)?,
            Op::Test {
                alu: op,
                cond,
                predicate,
                channel,
            } => {
                let (Some(a), Some(b)) = (&inst.src[1], &inst.src[2]) else {
                    return Err(Fault::Unsupported("test"));
                };
                let lane = usize::from(*channel);
                let holds = if *op == Alu::Dot {
                    // A test's dot product is always of four components.
                    let mut sum = 0f32;
                    for lane in 0..4 {
                        sum += m.float(a, lane, 0)? * m.float(b, lane, 0)?;
                    }
                    compare(*cond, sum, 0.0)
                } else if a.ty.is_float() {
                    let (x, y) = (m.float(a, lane, 0)?, m.float(b, lane, 0)?);
                    if *op == Alu::Sub {
                        compare(*cond, x, y)
                    } else {
                        compare(*cond, alu(*op, x, y)?, 0.0)
                    }
                } else {
                    let (x, y) = (m.int(a, lane, 0)?, m.int(b, lane, 0)?);
                    let signed = matches!(a.ty, Type::I8 | Type::I16 | Type::I32);
                    let wide = |v: u32| {
                        if signed {
                            i64::from(v as i32)
                        } else {
                            i64::from(v)
                        }
                    };
                    let (l, r) = match op {
                        Alu::Sub => (wide(x), wide(y)),
                        Alu::Add => (wide(x.wrapping_add(y)), 0),
                        Alu::And => (wide(x & y), 0),
                        Alu::Or => (wide(x | y), 0),
                        Alu::Xor => (wide(x ^ y), 0),
                        _ => return Err(Fault::Unsupported("integer test")),
                    };
                    match cond {
                        Cond::Ne => l != r,
                        Cond::Eq => l == r,
                        Cond::Lt => l < r,
                        Cond::Le => l <= r,
                        Cond::Gt => l > r,
                        Cond::Ge => l >= r,
                    }
                };
                m.predicate[usize::from(*predicate)] = holds;
            }
            Op::Bitwise {
                op,
                immediate,
                rotate,
                invert,
            } => {
                let (Some(d), Some(a)) = (dest, &inst.src[1]) else {
                    return Err(Fault::Unsupported("bitwise operation"));
                };
                let half = d.ty == Type::U16;
                let x = m.int(a, 0, shift(a, 1))?;
                let y = match (immediate, &inst.src[2]) {
                    (Some(v), _) => *v,
                    (None, Some(b)) => {
                        let v = m.int(b, 0, shift(b, 2))?;
                        let v = if half {
                            u32::from((v as u16).rotate_left(u32::from(*rotate) & 15))
                        } else {
                            v.rotate_left(u32::from(*rotate))
                        };
                        if *invert { !v } else { v }
                    }
                    _ => return Err(Fault::Unsupported("bitwise operation")),
                };
                let r = match op {
                    Alu::And => x & y,
                    Alu::Or => x | y,
                    Alu::Xor => x ^ y,
                    Alu::Shl => x.checked_shl(y).unwrap_or(0),
                    Alu::Shr => x.checked_shr(y).unwrap_or(0),
                    Alu::Asr => ((x as i32) >> y.min(31)) as u32,
                    Alu::Rol => x.rotate_left(y),
                    _ => return Err(Fault::Unsupported("bitwise operation")),
                };
                m.store_bits(d, 0, shift(d, 3), r)?;
            }
            Op::IMad { high, .. } => {
                let (Some(d), Some(a), Some(b), Some(c)) =
                    (dest, &inst.src[0], &inst.src[1], &inst.src[2])
                else {
                    return Err(Fault::Unsupported("integer multiply"));
                };
                let x = m.int(a, usize::from(high[0]), shift(a, 0))?;
                let y = m.int(b, usize::from(high[1]), shift(b, 1))?;
                let z = m.int(c, usize::from(high[2]), shift(c, 2))?;
                m.store_bits(d, 0, shift(d, 3), x.wrapping_mul(y).wrapping_add(z))?;
            }
            Op::Load { count, moe_expand } => {
                let (Some(d), [Some(a), Some(b), Some(c)]) = (dest, &inst.src) else {
                    return Err(Fault::Unsupported("load"));
                };
                // An offset in a register counts from 0x10000.
                let bias = if b.bank == Bank::Immediate {
                    0
                } else {
                    0x1_0000
                };
                let base = m
                    .int(a, 0, 0)?
                    .wrapping_add(m.int(b, 0, 0)?)
                    .wrapping_sub(bias)
                    .wrapping_add(m.int(c, 0, 0)?)
                    .wrapping_add(if *moe_expand { 0 } else { 4 });
                if d.ty.size() != 4 {
                    return Err(Fault::Unsupported("load format"));
                }
                for k in 0..u32::from(*count) {
                    let address = base.wrapping_add(4 * k);
                    let v = outside.load(address).ok_or(Fault::Memory(address))?;
                    m.store_bits(d, 0, k as i32, v)?;
                }
            }
            Op::Sample {
                dim,
                lod_mode: _,
                sb_mode,
            } => {
                let (Some(d), Some(a), Some(s)) = (dest, &inst.src[0], &inst.src[1]) else {
                    return Err(Fault::Unsupported("sampling"));
                };
                if *sb_mode != 0 {
                    return Err(Fault::Unsupported("sampling mode"));
                }
                let mut coord = [0f32; 3];
                for (lane, c) in coord.iter_mut().enumerate().take(usize::from(*dim)) {
                    *c = m.float(a, lane, 0)?;
                }
                let (texel, natural) = outside
                    .sample(s.num, coord)
                    .ok_or(Fault::Unsupported("sampler"))?;
                let mut d = *d;
                if d.ty == Type::Sampler {
                    d.ty = natural;
                }
                for (lane, v) in texel.into_iter().enumerate() {
                    // Integer texels keep their stored range.
                    let v = if d.ty.is_float() {
                        v
                    } else {
                        (v * scale_of(d.ty)).round_ties_even()
                    };
                    m.store(&d, lane, 0, v)?;
                }
            }
            Op::LoadImmediate { value } => {
                if let Some(d) = dest {
                    m.store_bits(d, 0, 0, *value)?;
                }
            }
            _ => return Err(Fault::Unsupported(inst.form)),
        }
    }
    Ok(())
}

fn pack_op(
    inst: &Inst,
    m: &mut Machine,
    mask: u8,
    scale: bool,
    use_src2: bool,
    shift: &dyn Fn(&Operand, usize) -> i32,
) -> Result<(), Fault> {
    let (Some(d), Some(a)) = (&inst.dest, &inst.src[1]) else {
        return Err(Fault::Unsupported("conversion"));
    };
    let mut values = [Ok(0f32); 4];
    for lane in lanes(mask) {
        // With two sources, x and y come from the first and z and w are the second's x and y.
        let mut from = (*a, 1);
        if use_src2
            && let Some(b) = &inst.src[2]
            && matches!(a.swizzle[lane], Chan::Z | Chan::W)
        {
            let mut b = *b;
            b.swizzle[lane] = if a.swizzle[lane] == Chan::Z {
                Chan::X
            } else {
                Chan::Y
            };
            from = (b, 2);
        }
        let (s, slot) = from;
        values[lane] = if s.ty.is_float() || d.ty.is_float() {
            let v = m.float(&s, lane, shift(&s, slot))?;
            Ok(match (s.ty.is_float(), d.ty.is_float()) {
                (false, true) if scale => (v / scale_of(s.ty)).max(-1.0),
                (true, false) if scale => {
                    let low = if matches!(d.ty, Type::I8 | Type::I16) {
                        -1.0
                    } else {
                        0.0
                    };
                    (v.clamp(low, 1.0) * scale_of(d.ty)).round_ties_even()
                }
                _ => v,
            })
        } else {
            Err(m.int(&s, lane, shift(&s, slot))?)
        };
    }
    for lane in lanes(mask) {
        match values[lane] {
            Ok(v) => m.store(d, lane, shift(d, 3), v)?,
            Err(v) => m.store_bits(d, lane, shift(d, 3), v)?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Nothing;
    impl Outside for Nothing {
        fn load(&self, _: u32) -> Option<u32> {
            None
        }
        fn sample(&self, _: u16, _: [f32; 3]) -> Option<([f32; 4], Type)> {
            None
        }
    }

    #[test]
    fn halves_round_to_even() {
        for h in [0u16, 0x3C00, 0xC000, 0x0001, 0x03FF, 0x0400, 0x7BFF, 0x7C00] {
            assert_eq!(f32_to_half(crate::texture::half(h)), h);
        }
        assert_eq!(f32_to_half(1.0 + 2f32.powi(-11)), 0x3C00);
        assert_eq!(f32_to_half(1.0 + 3.0 * 2f32.powi(-11)), 0x3C02);
        assert_eq!(f32_to_half(65519.0), 0x7BFF);
        assert_eq!(f32_to_half(65520.0), 0x7C00);
    }

    /// A position times a matrix, as the game's vertex programs do it: the repeated dot product
    /// whose write mask rotates over the output's components.
    #[test]
    fn repeated_dot_product_is_a_matrix_transform() {
        let code = Code::decode(&[0x4080_0D9C_AF81_8002, 0x1890_3081_C03D_A200], false).unwrap();
        let mut m = Machine::default();
        m.put(Bank::PrimAttr, 0, Type::F32, &[2.0, 3.0, 4.0])
            .unwrap();
        // Rows: scale by 10, 100, 1000 with translations 1, 2, 3; w = 1.
        let rows = [
            [10.0, 0.0, 0.0, 1.0],
            [0.0, 100.0, 0.0, 2.0],
            [0.0, 0.0, 1000.0, 3.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        for (i, row) in rows.iter().enumerate() {
            m.put(Bank::SecAttr, 4 * i as u32, Type::F32, row).unwrap();
        }
        run(&code, &mut m, &Nothing).unwrap();
        let out: Vec<f32> = m.out[..4].iter().map(|b| f32::from_bits(*b)).collect();
        assert_eq!(out, [21.0, 302.0, 4003.0, 1.0]);
    }

    #[test]
    fn packed_components_share_registers() {
        let mut m = Machine::default();
        m.put(Bank::PrimAttr, 0, Type::F16, &[1.0, 2.0, 3.0])
            .unwrap();
        assert_eq!(m.pa[0], 0x4000_3C00);
        m.put(Bank::PrimAttr, 0, Type::U8, &[1.0, 255.0]).unwrap();
        assert_eq!(m.pa[0], 0x4000_FF01);
    }
}
