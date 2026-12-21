//! The static recompiler: whole modules to Rust that runs without an interpreter.
//!
//! [`crate::emit`] writes what the executor does, instruction by instruction, for checking. This
//! module writes code meant to be fast, with the same meaning:
//!
//! - A function is everything reachable from its entry by branches, up to other entries (a branch
//!   to one is a tail call). Entries are the module's exports, every address its relocations take,
//!   and every call target, so nothing is missing that can be reached at run time.
//! - Control flow is structured (`loop` and labelled blocks, by the dominator-tree method of
//!   Ramsey's "Beyond Relooper"), so the compiler sees the guest's own loops. Functions whose flow
//!   is not reducible become a `loop` over a `match` on the block number.
//! - Flags live in locals, only those something reads are computed, and a condition right after the
//!   comparison it tests is written as a comparison. By the ABI no flag survives a call or return;
//!   [`Report`] counts the places where code would read one that did.
//! - Literal-pool loads of read-only code become constants.

use crate::decode::decode_thumb;
use crate::exec::{expand_imm, extend_op};
use crate::ir::*;
use divax_rt::neon::{self, Neon};
use divax_rt::ops::Ext;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

/// A module to translate, at the addresses it runs at.
pub struct Module<'a> {
    /// Its relocated bytes.
    pub read: &'a (dyn Fn(u32) -> Option<u16> + Sync),
    /// Its code, `[lo, hi)`.
    pub code: (u32, u32),
    /// Where its read-only segment ends: literals below it are constants.
    pub constant_end: u32,
    /// Words the loader patches at boot (imported variables): neither constants nor plain code.
    pub patched: HashSet<u32>,
    /// Known function entries (exports, calls, relocation targets).
    pub entries: Vec<u32>,
    /// Candidate entries (prologues, leaf heuristics, unverified pointers) promoted only if not
    /// already inside a walked function body.
    pub weak_entries: Vec<u32>,
}

/// What a translation met.
#[derive(Debug, Default, Clone)]
pub struct Report {
    pub functions: usize,
    pub instructions: usize,
    pub irreducible: usize,
    /// Places a flag would be read that a call or a function entry left undefined.
    pub foreign_flags: Vec<u32>,
    /// Instructions with no translation, by kind; reaching one stops the thread.
    pub traps: BTreeMap<String, Vec<u32>>,
    /// Advanced SIMD instructions left to the general implementation.
    pub simd_calls: BTreeMap<String, usize>,
    /// Branches through registers or memory that are neither calls nor returns.
    pub indirect_jumps: usize,
    pub fpscr_writes: usize,
}

impl Report {
    fn merge(&mut self, other: Report) {
        self.functions += other.functions;
        self.instructions += other.instructions;
        self.irreducible += other.irreducible;
        self.foreign_flags.extend(other.foreign_flags);
        for (kind, addrs) in other.traps {
            self.traps.entry(kind).or_default().extend(addrs);
        }
        for (form, count) in other.simd_calls {
            *self.simd_calls.entry(form).or_default() += count;
        }
        self.indirect_jumps += other.indirect_jumps;
        self.fpscr_writes += other.fpscr_writes;
    }
}

/// One translated function: its Rust source and the other functions it calls by name.
pub struct Function {
    pub address: u32,
    pub source: String,
    pub calls: BTreeSet<u32>,
    pub size: usize,
}

/// The Rust name of the function at `address`.
pub fn name(address: u32) -> String {
    format!("g_{address:08x}")
}

const N: u8 = 1;
const Z: u8 = 2;
const C: u8 = 4;
const V: u8 = 8;
const ALL: u8 = 15;

/// Translate every function reachable from the module's entries.
pub fn translate(module: &Module) -> (Vec<Function>, Report) {
    let mut report = Report::default();
    let mut entries: BTreeSet<u32> = module
        .entries
        .iter()
        .map(|e| e & !1)
        .filter(|e| module.in_code(*e))
        .collect();
    // Every call target is an entry, and finding them takes a walk of every function: until no
    // walk finds a new one.
    let mut queue: VecDeque<u32> = entries.iter().copied().collect();
    while let Some(entry) = queue.pop_front() {
        let body = module.walk(entry, &entries);
        for insn in body.insns.values() {
            if let Insn::Bl { target, .. }
            | Insn::Blx {
                target, arm: false, ..
            } = insn.insn
            {
                let target = target & !1;
                if module.in_code(target) && entries.insert(target) {
                    queue.push_back(target);
                }
            }
        }
    }
    // Collect every instruction halfword belonging to strong functions so linear-scanned weak
    // entries (e.g. mid-function `push` or 32-bit halfwords matching `0xb5xx`) never split one.
    let mut covered: HashSet<u32> = HashSet::new();
    let mark = |body: &Body, covered: &mut HashSet<u32>| {
        for (&addr, op) in &body.insns {
            covered.insert(addr);
            if op.size == 4 {
                covered.insert(addr.wrapping_add(2));
            }
        }
    };
    for &entry in &entries {
        let body = module.walk(entry, &entries);
        mark(&body, &mut covered);
    }
    for &raw in &module.weak_entries {
        let w = raw & !1;
        if !module.in_code(w) || entries.contains(&w) || covered.contains(&w) {
            continue;
        }
        entries.insert(w);
        let mut wq = VecDeque::from([w]);
        while let Some(entry) = wq.pop_front() {
            let body = module.walk(entry, &entries);
            mark(&body, &mut covered);
            for insn in body.insns.values() {
                if let Insn::Bl { target, .. }
                | Insn::Blx {
                    target, arm: false, ..
                } = insn.insn
                {
                    let target = target & !1;
                    if module.in_code(target) && entries.insert(target) {
                        wq.push_back(target);
                    }
                }
            }
        }
    }
    let entry_vec: Vec<u32> = entries.iter().copied().collect();
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(entry_vec.len().max(1));
    let bodies: Vec<(u32, Body)> = if workers <= 1 || entry_vec.len() < 64 {
        entry_vec
            .iter()
            .map(|&entry| (entry, module.walk(entry, &entries)))
            .collect()
    } else {
        let chunk_size = entry_vec.len().div_ceil(workers);
        let chunks: Vec<Vec<(u32, Body)>> = std::thread::scope(|s| {
            let handles: Vec<_> = entry_vec
                .chunks(chunk_size)
                .map(|chunk| {
                    let entries = &entries;
                    s.spawn(move || {
                        chunk
                            .iter()
                            .map(|&entry| (entry, module.walk(entry, entries)))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("recomp walk thread panicked"))
                .collect()
        });
        chunks.into_iter().flatten().collect()
    };
    // Pass 1: find every entry point whose entry reads CPSR flags before defining them, iterating
    // across tail calls so caller chains also propagate live flags into `c.cpsr`.
    let mut flag_entries: HashMap<u32, u8> = HashMap::new();
    loop {
        let mut changed = false;
        let mut sink = Report::default();
        for &(entry, ref body) in &bodies {
            let emitter = Emitter::new(module, &entries, &flag_entries, entry, body, &mut sink);
            let live_in = emitter.entry_live_in();
            if live_in != 0 && flag_entries.get(&entry).copied() != Some(live_in) {
                flag_entries.insert(entry, live_in);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let functions = if workers <= 1 || bodies.len() < 64 {
        bodies
            .into_iter()
            .map(|(entry, body)| {
                Emitter::new(module, &entries, &flag_entries, entry, &body, &mut report).function()
            })
            .collect()
    } else {
        let chunk_size = bodies.len().div_ceil(workers);
        let results: Vec<(Vec<Function>, Report)> = std::thread::scope(|s| {
            let handles: Vec<_> = bodies
                .chunks(chunk_size)
                .map(|chunk| {
                    let entries = &entries;
                    let flag_entries = &flag_entries;
                    s.spawn(move || {
                        let mut local_report = Report::default();
                        let out = chunk
                            .iter()
                            .map(|&(entry, ref body)| {
                                Emitter::new(
                                    module,
                                    entries,
                                    flag_entries,
                                    entry,
                                    body,
                                    &mut local_report,
                                )
                                .function()
                            })
                            .collect::<Vec<_>>();
                        (out, local_report)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("recomp emit thread panicked"))
                .collect()
        });
        let mut all_functions = Vec::with_capacity(bodies.len());
        for (funcs, local_report) in results {
            all_functions.extend(funcs);
            report.merge(local_report);
        }
        report.foreign_flags.sort_unstable();
        all_functions
    };
    (functions, report)
}

#[derive(Clone)]
struct Op {
    insn: Insn,
    size: u32,
}

struct Body {
    insns: BTreeMap<u32, Op>,
    leaders: BTreeSet<u32>,
}

impl Module<'_> {
    fn in_code(&self, address: u32) -> bool {
        self.code.0 <= address && address < self.code.1
    }

    fn decode(&self, address: u32, it: ItState) -> Option<(Op, ItState)> {
        let low = (self.read)(address)?;
        let high = (self.read)(address.wrapping_add(2)).unwrap_or(0);
        let size = if low >> 11 >= 0b11101 { 4 } else { 2 };
        Some(match decode_thumb(low, high, address, it) {
            Ok(d) => (
                Op {
                    insn: d.insn,
                    size: u32::from(d.size),
                },
                d.next_it,
            ),
            Err(_) => (
                Op {
                    insn: Insn::Unsupported {
                        word: (u32::from(low) << 16) | u32::from(high),
                        kind: UnsupportedKind::Other,
                    },
                    size,
                },
                it.advance(),
            ),
        })
    }

    /// Everything reachable from `entry` without leaving the function.
    fn walk(&self, entry: u32, entries: &BTreeSet<u32>) -> Body {
        let mut body = Body {
            insns: BTreeMap::new(),
            leaders: BTreeSet::from([entry]),
        };
        let mut queue = vec![entry];
        while let Some(start) = queue.pop() {
            let mut address = start;
            let mut it = ItState::default();
            loop {
                if !self.in_code(address) || (address != entry && entries.contains(&address)) {
                    break;
                }
                if body.insns.contains_key(&address) {
                    body.leaders.insert(address);
                    break;
                }
                let Some((op, next_it)) = self.decode(address, it) else {
                    break;
                };
                let next = address.wrapping_add(op.size);
                let mut targets = Vec::new();
                let ends = match &op.insn {
                    Insn::Table { rn, halfword, .. } if rn.0 == 15 => {
                        targets = self.table(address, *halfword);
                        true
                    }
                    insn => {
                        targets.extend(branch_target(insn));
                        ends_block(insn)
                    }
                };
                let branches = !targets.is_empty();
                let falls = !ends || conditional(&op.insn);
                let is_branch = ends || branches;
                for target in targets {
                    if self.in_code(target) && (target == entry || !entries.contains(&target)) {
                        body.leaders.insert(target);
                        queue.push(target);
                    }
                }
                body.insns.insert(address, op);
                if !falls {
                    break;
                }
                if is_branch {
                    body.leaders.insert(next);
                }
                address = next;
                it = next_it;
            }
        }
        // A leader nothing was decoded at lies outside the function.
        body.leaders.retain(|l| body.insns.contains_key(l));
        body
    }

    /// The cases of a jump table right after its TBB/TBH: entries up to the first case.
    fn table(&self, address: u32, halfword: bool) -> Vec<u32> {
        let pc = address.wrapping_add(4);
        let size = if halfword { 2 } else { 1 };
        let mut cases = Vec::new();
        let mut first = u32::MAX;
        let mut i = 0u32;
        while i < 1024 && pc + i * size < first {
            let entry = if halfword {
                (self.read)(pc + i * 2).map(u32::from)
            } else {
                (self.read)((pc + i) & !1)
                    .map(|h| u32::from(if i & 1 == 0 { h & 0xFF } else { h >> 8 }))
            };
            let Some(entry) = entry else { break };
            let target = pc + entry * 2;
            // A zero entry would branch into the table itself: padding after the last case.
            if entry * 2 <= i * size && entry != 0 {
                break;
            }
            first = first.min(target.max(pc + 1));
            cases.push(target);
            i += 1;
        }
        cases
    }

    /// A literal word, if it can be read now.
    fn constant(&self, address: u32) -> Option<u32> {
        if address & 3 != 0
            || address < self.code.0
            || address.wrapping_add(4) > self.constant_end
            || self.patched.contains(&address)
        {
            return None;
        }
        Some(u32::from((self.read)(address)?) | (u32::from((self.read)(address + 2)?) << 16))
    }
}

/// The static target of a branch that may stay inside the function.
fn branch_target(insn: &Insn) -> Option<u32> {
    match insn {
        Insn::B { target, .. }
        | Insn::BCond { target, .. }
        | Insn::CompareZeroBranch { target, .. } => Some(*target & !1),
        _ => None,
    }
}

/// Whether control never simply falls through (unless the instruction is conditional).
fn ends_block(insn: &Insn) -> bool {
    match insn {
        Insn::B { .. }
        | Insn::BCond { .. }
        | Insn::Bx { .. }
        | Insn::Return { .. }
        | Insn::Unsupported { .. }
        | Insn::Table { .. } => true,
        Insn::Pop { regs } | Insn::LoadMultiple { regs, .. } => regs.contains(Reg::PC),
        Insn::Load { rd, .. } => *rd == Reg::PC,
        _ => writes_pc(insn),
    }
}

/// Arithmetic into r15, which nothing here translates.
fn writes_pc(insn: &Insn) -> bool {
    match insn {
        Insn::DataProcImm { rd, .. }
        | Insn::DataProcReg { rd, .. }
        | Insn::Mov { rd, .. }
        | Insn::Shift { rd, .. }
        | Insn::ComputeAddr { rd, .. } => *rd == Reg::PC,
        _ => false,
    }
}

fn condition_of(insn: &Insn) -> u8 {
    use Insn::*;
    match insn {
        DataProcImm { cond, .. }
        | DataProcReg { cond, .. }
        | Multiply { cond, .. }
        | Divide { cond, .. }
        | Load { cond, .. }
        | Store { cond, .. }
        | LoadDual { cond, .. }
        | StoreDual { cond, .. }
        | LongMultiply { cond, .. }
        | BitField { cond, .. }
        | Imm16 { cond, .. }
        | ShiftReg { cond, .. }
        | LoadMultiple { cond, .. }
        | StoreMultiple { cond, .. }
        | Bl { cond, .. }
        | B { cond, .. }
        | BCond { cond, .. }
        | Blx { cond, .. }
        | BlxReg { cond, .. }
        | Return { cond }
        | Cmp { cond, .. }
        | Cmn { cond, .. }
        | Tst { cond, .. }
        | Msr { cond, .. }
        | Mrs { cond, .. }
        | Mov { cond, .. }
        | Extend { cond, .. }
        | ExtendAdd { cond, .. }
        | Parallel { cond, .. }
        | Select { cond, .. }
        | Barrier { cond }
        | ReadTpidruro { cond, .. }
        | Nop { cond }
        | Yield { cond }
        | Table { cond, .. }
        | Shift { cond, .. }
        | VLoad { cond, .. }
        | VStore { cond, .. }
        | VTransferMultiple { cond, .. }
        | VArith { cond, .. }
        | VUnary { cond, .. }
        | VMovImm { cond, .. }
        | VCmp { cond, .. }
        | VCvt { cond, .. }
        | VMovCore { cond, .. }
        | VMovCorePair { cond, .. }
        | VMovLane { cond, .. }
        | Vmrs { cond, .. }
        | Vmsr { cond, .. }
        | MultiplySub { cond, .. }
        | LoadExclusive { cond, .. }
        | StoreExclusive { cond, .. }
        | ClearExclusive { cond }
        | Neon { cond, .. }
        | CompareZeroBranch { cond, .. } => *cond,
        It { .. }
        | Bx { .. }
        | Push { .. }
        | Pop { .. }
        | Unsupported { .. }
        | ComputeAddr { .. } => 0xE,
    }
}

/// Whether control can also go on to the next instruction.
fn conditional(insn: &Insn) -> bool {
    condition_of(insn) != 0xE
}

fn condition_flags(cond: u8) -> u8 {
    match cond {
        0x0 | 0x1 => Z,
        0x2 | 0x3 => C,
        0x4 | 0x5 => N,
        0x6 | 0x7 => V,
        0x8 | 0x9 => C | Z,
        0xA | 0xB => N | V,
        0xC | 0xD => N | Z | V,
        _ => 0,
    }
}

fn is_call(insn: &Insn) -> bool {
    matches!(
        insn,
        Insn::Bl { .. } | Insn::Blx { .. } | Insn::BlxReg { .. }
    )
}

/// Flags an instruction reads besides its condition.
fn reads_flags(insn: &Insn) -> u8 {
    let shift_reads = |s: &Shift| if matches!(s, Shift::Rrx) { C } else { 0 };
    let op2_reads = |o: &Operand2| match o {
        Operand2::ShiftedReg { shift, .. } => shift_reads(shift),
        _ => 0,
    };
    let offset_reads = |o: &AddrOffset| match o {
        AddrOffset::ShiftedReg { shift, .. } => shift_reads(shift),
        _ => 0,
    };
    match insn {
        Insn::DataProcImm {
            op: AluOp::Adc | AluOp::Sbc | AluOp::Rsc,
            ..
        } => C,
        Insn::DataProcImm { .. } => 0,
        Insn::DataProcReg { op, shift, .. } => {
            shift_reads(shift)
                | match op {
                    AluOp::Adc | AluOp::Sbc | AluOp::Rsc => C,
                    _ => 0,
                }
        }
        Insn::Shift {
            kind: ShiftKind::Rrx,
            ..
        }
        | Insn::ShiftReg {
            kind: ShiftKind::Rrx,
            ..
        } => C,
        Insn::Cmp { op2, .. }
        | Insn::Cmn { op2, .. }
        | Insn::Tst { op2, .. }
        | Insn::Mov { op2, .. } => op2_reads(op2),
        Insn::Load { offset, .. }
        | Insn::Store { offset, .. }
        | Insn::LoadDual { offset, .. }
        | Insn::StoreDual { offset, .. } => offset_reads(offset),
        Insn::Mrs { .. } | Insn::Msr { .. } => ALL,
        _ => 0,
    }
}

fn logical(op: AluOp) -> bool {
    matches!(
        op,
        AluOp::And
            | AluOp::AndTst
            | AluOp::Eor
            | AluOp::Teq
            | AluOp::Orr
            | AluOp::Orn
            | AluOp::Mov
            | AluOp::Bic
            | AluOp::Mvn
    )
}

/// Whether the shifter produces a carry.
fn shift_carries(shift: &Shift) -> bool {
    match shift {
        Shift::Lsl(n) | Shift::Lsr(n) | Shift::Asr(n) | Shift::Ror(n) => *n != 0,
        Shift::Rrx => true,
    }
}

fn op2_carries(op2: &Operand2) -> bool {
    match op2 {
        Operand2::Imm { .. } => false,
        Operand2::ImmCarry { carry, .. } => carry.is_some(),
        Operand2::ShiftedReg { shift, .. } => shift_carries(shift),
    }
}

/// Flags an instruction may write.
fn writes_flags(insn: &Insn) -> u8 {
    let nz_c = |carries: bool| N | Z | if carries { C } else { 0 };
    match insn {
        Insn::DataProcImm {
            op, carry, s: true, ..
        } => match op {
            AluOp::LslImm | AluOp::LsrImm | AluOp::AsrImm | AluOp::RorImm => N | Z | C,
            op if logical(*op) => nz_c(carry.is_some()),
            _ => ALL,
        },
        Insn::DataProcReg {
            op, shift, s: true, ..
        } => match op {
            AluOp::LslImm | AluOp::LsrImm | AluOp::AsrImm | AluOp::RorImm => N | Z | C,
            op if logical(*op) => nz_c(shift_carries(shift)),
            _ => ALL,
        },
        Insn::Multiply { s: true, .. } => N | Z,
        Insn::ShiftReg { s: true, .. } => N | Z | C,
        Insn::Shift { s: true, .. } => N | Z | C,
        Insn::Cmp { .. } | Insn::Cmn { .. } => ALL,
        Insn::Tst { op2, .. } => nz_c(op2_carries(op2)),
        Insn::Mov { op2, s: true, .. } => nz_c(op2_carries(op2)),
        Insn::Msr { .. } => ALL,
        Insn::Vmrs { rt, .. } if *rt == Reg::PC => ALL,
        _ => 0,
    }
}

/// Flags an instruction certainly replaces: a register shift by zero keeps C.
fn kills_flags(insn: &Insn) -> u8 {
    if conditional(insn) {
        return 0;
    }
    if is_call(insn) {
        return ALL;
    }
    match insn {
        Insn::ShiftReg { .. } => writes_flags(insn) & !C,
        Insn::Shift {
            amount: ShiftAmount::Reg(_) | ShiftAmount::Imm(0),
            kind,
            ..
        } if *kind != ShiftKind::Rrx => writes_flags(insn) & !C,
        Insn::DataProcImm { op, .. } | Insn::DataProcReg { op, .. }
            if matches!(
                op,
                AluOp::LslImm | AluOp::LsrImm | AluOp::AsrImm | AluOp::RorImm
            ) =>
        {
            writes_flags(insn) & !C
        }
        Insn::Msr { .. } => 0,
        _ => writes_flags(insn),
    }
}

/// What a condition can be read from directly, instead of from the flags.
#[derive(Clone, Copy, PartialEq)]
enum Source {
    /// `a{i} - b{i}`.
    Compare(u32),
    /// The sign and zeroness of `x{i}`.
    Result(u32),
    /// The floating-point comparison of `p{i}` with `w{i}`.
    Float(u32),
}

fn fused(source: Source, cond: u8) -> Option<String> {
    Some(match source {
        Source::Compare(i) => {
            let (a, b) = (format!("a{i:x}"), format!("b{i:x}"));
            let signed = |op: &str| format!("({a} as i32) {op} ({b} as i32)");
            match cond {
                0x0 => format!("{a} == {b}"),
                0x1 => format!("{a} != {b}"),
                0x2 => format!("{a} >= {b}"),
                0x3 => format!("{a} < {b}"),
                0x4 => format!("({a}.wrapping_sub({b}) as i32) < 0"),
                0x5 => format!("({a}.wrapping_sub({b}) as i32) >= 0"),
                0x8 => format!("{a} > {b}"),
                0x9 => format!("{a} <= {b}"),
                0xA => signed(">="),
                0xB => signed("<"),
                0xC => signed(">"),
                0xD => signed("<="),
                _ => return None,
            }
        }
        Source::Result(i) => match cond {
            0x0 => format!("x{i:x} == 0"),
            0x1 => format!("x{i:x} != 0"),
            0x4 => format!("(x{i:x} as i32) < 0"),
            0x5 => format!("(x{i:x} as i32) >= 0"),
            _ => return None,
        },
        Source::Float(i) => {
            let (a, b) = (format!("p{i:x}"), format!("w{i:x}"));
            match cond {
                0x0 => format!("{a} == {b}"),
                0x1 => format!("{a} != {b}"),
                0x2 | 0x5 => format!("!({a} < {b})"),
                0x3 | 0x4 => format!("{a} < {b}"),
                0x6 => format!("({a}.is_nan() || {b}.is_nan())"),
                0x7 => format!("!({a}.is_nan() || {b}.is_nan())"),
                0x8 => format!("!({a} <= {b})"),
                0x9 => format!("{a} <= {b}"),
                0xA => format!("{a} >= {b}"),
                0xB => format!("!({a} >= {b})"),
                0xC => format!("{a} > {b}"),
                0xD => format!("!({a} > {b})"),
                _ => return None,
            }
        }
    })
}

/// The condition from the flag locals.
fn from_flags(cond: u8) -> String {
    match cond {
        0x0 => "fz",
        0x1 => "!fz",
        0x2 => "fc",
        0x3 => "!fc",
        0x4 => "fn_",
        0x5 => "!fn_",
        0x6 => "fv",
        0x7 => "!fv",
        0x8 => "fc && !fz",
        0x9 => "!fc || fz",
        0xA => "fn_ == fv",
        0xB => "fn_ != fv",
        0xC => "!fz && fn_ == fv",
        0xD => "fz || fn_ != fv",
        0xE => "true",
        _ => "false",
    }
    .to_string()
}

/// How a block ends.
#[derive(Clone)]
enum End {
    /// Straight on to a block.
    Go(usize),
    /// Out of the function at `address`: a tail call.
    Leave(u32),
    /// On a condition (already Rust), one way or the other.
    If(String, Box<End>, Box<End>),
    /// By a jump table: cases by the value of a register.
    Switch(u8, u32, Vec<End>),
    /// The block's own code returns or stops.
    Done,
}

struct Block {
    ops: Vec<(u32, Op)>,
    /// Where it falls through to.
    next: u32,
}

struct Emitter<'a, 'm> {
    module: &'a Module<'m>,
    entries: &'a BTreeSet<u32>,
    flag_entries: &'a HashMap<u32, u8>,
    entry: u32,
    blocks: Vec<Block>,
    index: HashMap<u32, usize>,
    calls: BTreeSet<u32>,
    report: &'a mut Report,
    /// Flag locals the function uses.
    flags: u8,
    /// Flags live on entry (read from `c.cpsr`).
    entry_flags: bool,
}

impl<'a, 'm> Emitter<'a, 'm> {
    fn new(
        module: &'a Module<'m>,
        entries: &'a BTreeSet<u32>,
        flag_entries: &'a HashMap<u32, u8>,
        entry: u32,
        body: &Body,
        report: &'a mut Report,
    ) -> Self {
        let mut blocks: Vec<Block> = Vec::new();
        let mut index = HashMap::new();
        let mut expected = None;
        for (&address, op) in &body.insns {
            // A gap (data between ranges) also starts a block.
            if body.leaders.contains(&address) || expected != Some(address) {
                index.insert(address, blocks.len());
                blocks.push(Block {
                    ops: Vec::new(),
                    next: address,
                });
            }
            let next = address.wrapping_add(op.size);
            let ends = ends_block(&op.insn) || branch_target(&op.insn).is_some();
            let block = blocks.last_mut().expect("a block was started");
            block.ops.push((address, op.clone()));
            block.next = next;
            expected = (!ends).then_some(next);
        }
        Self {
            module,
            entries,
            flag_entries,
            entry,
            blocks,
            index,
            calls: BTreeSet::new(),
            report,
            flags: 0,
            entry_flags: false,
        }
    }

    /// CPSR flags read on entry to this function before being overwritten.
    fn entry_live_in(&self) -> u8 {
        if self.blocks.is_empty() {
            return 0;
        }
        let fusions: Vec<Vec<Option<String>>> =
            (0..self.blocks.len()).map(|b| self.fuse(b)).collect();
        self.compute_liveness(&fusions).1
    }

    fn function(mut self) -> Function {
        self.report.functions += 1;
        let size: usize = self.blocks.iter().map(|b| b.ops.len()).sum();
        self.report.instructions += size;
        let mut source = String::new();
        let _ = writeln!(
            source,
            "#[unsafe(no_mangle)]\npub unsafe fn {}(c: &mut Cpu, m: &mut GuestMemory) {{",
            name(self.entry)
        );
        if self.blocks.is_empty() {
            let _ = writeln!(source, "trap(c, 0x{:x}, 0);\n}}", self.entry);
        } else {
            let body = self.body();
            source.push_str("let b = m.base();\n");
            for (bit, local, shift) in [(N, "fn_", 31), (Z, "fz", 30), (C, "fc", 29), (V, "fv", 28)]
            {
                if self.flags & bit != 0 {
                    let init = if self.entry_flags {
                        format!("(c.cpsr >> {shift}) & 1 != 0")
                    } else {
                        "false".into()
                    };
                    let _ = writeln!(source, "let mut {local} = {init};");
                }
            }
            source.push_str(&body);
            source.push_str("}\n");
        }
        Function {
            address: self.entry,
            source,
            calls: self.calls,
            size,
        }
    }

    /// Rust for every block, then for the control flow between them.
    fn body(&mut self) -> String {
        // Which conditions read a comparison directly, per block and instruction.
        let fusions: Vec<Vec<Option<String>>> =
            (0..self.blocks.len()).map(|b| self.fuse(b)).collect();
        let live = self.liveness(&fusions);
        let mut code = Vec::with_capacity(self.blocks.len());
        for b in 0..self.blocks.len() {
            code.push(self.block(b, &fusions[b], live[b]));
        }
        let entry = self.index[&self.entry];
        let shape = Shape::new(&code, entry);
        if shape.reducible {
            let mut out = String::new();
            shape.tree(entry, &code, self, &mut out);
            out
        } else {
            self.report.irreducible += 1;
            let mut out = format!("let mut k = {entry}u32;\nloop {{ match k {{\n");
            for (i, (text, end)) in code.iter().enumerate() {
                if shape.order[i].is_none() {
                    continue;
                }
                let _ = writeln!(out, "{i} => {{\n{text}");
                self.dispatch(end, &mut out);
                out.push_str("}\n");
            }
            out.push_str("_ => unsafe { std::hint::unreachable_unchecked() }\n} }\n");
            out
        }
    }

    /// An ending in the `loop`/`match` form.
    fn dispatch(&mut self, end: &End, out: &mut String) {
        match end {
            End::Go(b) => {
                let _ = writeln!(out, "k = {b}; continue;");
            }
            End::Leave(target) => {
                let text = self.leave(*target);
                out.push_str(&text);
            }
            End::If(cond, yes, no) => {
                let _ = writeln!(out, "if {cond} {{");
                self.dispatch(yes, out);
                out.push_str("}\n");
                self.dispatch(no, out);
            }
            End::Switch(reg, at, cases) => {
                let _ = writeln!(out, "match c.r[{reg}] {{");
                for (i, case) in cases.iter().enumerate() {
                    let _ = writeln!(out, "{i} => {{");
                    self.dispatch(case, out);
                    out.push_str("}\n");
                }
                let _ = writeln!(out, "_ => trap(c, 0x{at:x}, 0),\n}}");
            }
            End::Done => {}
        }
    }

    /// A tail call out of the function.
    fn leave(&mut self, target: u32) -> String {
        let target = target & !1;
        let call = self.call_text(target);
        if self.flag_entries.contains_key(&target) {
            let flush = self.flush_cpsr();
            format!("{flush} {call} return;\n")
        } else {
            format!("{call} return;\n")
        }
    }

    fn flush_cpsr(&mut self) -> String {
        self.flags |= ALL;
        "c.cpsr = (c.cpsr & 0x0fff_ffff) | nzcv(fn_, fz, fc, fv);".into()
    }

    fn call_text(&mut self, target: u32) -> String {
        let target = target & !1;
        if self.entries.contains(&target) {
            self.calls.insert(target);
            format!("{}(c, m);", name(target))
        } else {
            format!("call(c, m, 0x{target:x});")
        }
    }

    /// When flags survive a call, flush them to `c.cpsr` before calling and reload them after.
    fn wrap_call_flags(&mut self, call: String, live: u8) -> String {
        if live == 0 {
            return call;
        }
        self.flags |= ALL;
        let mut out = format!("c.cpsr = (c.cpsr & 0x0fff_ffff) | nzcv(fn_, fz, fc, fv); {call}");
        for (bit, local, shift) in [(N, "fn_", 31), (Z, "fz", 30), (C, "fc", 29), (V, "fv", 28)] {
            if live & bit != 0 {
                let _ = write!(out, " {local} = (c.cpsr >> {shift}) & 1 != 0;");
            }
        }
        out
    }

    fn goto(&self, target: u32) -> End {
        let target = target & !1;
        if target != self.entry && self.entries.contains(&target) {
            return End::Leave(target);
        }
        match self.index.get(&target) {
            Some(b) => End::Go(*b),
            None => End::Leave(target),
        }
    }

    /// For each instruction of a block, the direct form of its condition if it has one.
    fn fuse(&self, block: usize) -> Vec<Option<String>> {
        let mut source: Option<Source> = None;
        let mut float: Option<u32> = None;
        let mut out = Vec::new();
        for (i, (_, op)) in self.blocks[block].ops.iter().enumerate() {
            let i = i as u32;
            let cond = condition_of(&op.insn);
            out.push(if cond == 0xE {
                None
            } else {
                source.and_then(|s| fused(s, cond))
            });
            if is_call(&op.insn) {
                source = None;
                float = None;
                continue;
            }
            if let Insn::VCmp { cond, .. } = &op.insn {
                float = (*cond == 0xE).then_some(i);
            }
            if matches!(op.insn, Insn::Vmsr { .. }) {
                float = None;
            }
            if writes_flags(&op.insn) == 0 {
                continue;
            }
            source = if cond != 0xE {
                None
            } else {
                match &op.insn {
                    Insn::Cmp { .. } => Some(Source::Compare(i)),
                    Insn::DataProcImm { op: AluOp::Sub, .. }
                    | Insn::DataProcReg { op: AluOp::Sub, .. } => Some(Source::Compare(i)),
                    Insn::Vmrs { .. } => float.map(Source::Float),
                    Insn::Msr { .. } => None,
                    _ => Some(Source::Result(i)),
                }
            };
        }
        out
    }

    /// Compute `(live_out, entry_live_in)` across blocks without side effects.
    fn compute_liveness(&self, fusions: &[Vec<Option<String>>]) -> (Vec<u8>, u8) {
        let count = self.blocks.len();
        let mut live_in = vec![0u8; count];
        let mut live_out = vec![0u8; count];
        let successors: Vec<Vec<usize>> = (0..count).map(|b| self.successors(b)).collect();
        let leave_flags: Vec<u8> = (0..count).map(|b| self.leave_flags(b)).collect();
        let indirect_live = self.flag_entries.values().copied().fold(0u8, |a, b| a | b);
        loop {
            let mut changed = false;
            for b in (0..count).rev() {
                let out = successors[b]
                    .iter()
                    .fold(leave_flags[b], |acc, &s| acc | live_in[s]);
                let mut live = out;
                for (i, (_, op)) in self.blocks[b].ops.iter().enumerate().rev() {
                    live =
                        flags_before_with(&op.insn, fusions[b][i].is_some(), live, indirect_live);
                }
                if out != live_out[b] || live != live_in[b] {
                    changed = true;
                    live_out[b] = out;
                    live_in[b] = live;
                }
            }
            if !changed {
                break;
            }
        }
        let entry = self.index[&self.entry];
        (live_out, live_in[entry])
    }

    /// Flags live at the end of each block.
    fn liveness(&mut self, fusions: &[Vec<Option<String>>]) -> Vec<u8> {
        let count = self.blocks.len();
        let indirect_live = self.flag_entries.values().copied().fold(0u8, |a, b| a | b);
        let (live_out, entry_live) = self.compute_liveness(fusions);
        if entry_live != 0 {
            self.entry_flags = true;
            self.flags |= entry_live;
            self.report.foreign_flags.push(self.entry);
        }
        for b in 0..count {
            let mut live = live_out[b];
            for (i, (address, op)) in self.blocks[b].ops.iter().enumerate().rev() {
                if is_call(&op.insn) && live != 0 {
                    self.report.foreign_flags.push(*address);
                }
                live = flags_before_with(&op.insn, fusions[b][i].is_some(), live, indirect_live);
            }
        }
        live_out
    }

    /// CPSR flags required by tail-call targets reachable from block `b`.
    fn leave_flags(&self, b: usize) -> u8 {
        let block = &self.blocks[b];
        let Some((address, op)) = block.ops.last() else {
            return 0;
        };
        let mut flags = 0u8;
        let mut add = |end: End| {
            let mut leaves = Vec::new();
            collect_leaves(&end, &mut leaves);
            for target in leaves {
                flags |= self.flag_entries.get(&(target & !1)).copied().unwrap_or(0);
            }
        };
        match &op.insn {
            Insn::Table { rn, halfword, .. } if rn.0 == 15 => {
                for t in self.module.table(*address, *halfword) {
                    add(self.goto(t));
                }
            }
            Insn::B { target, .. } | Insn::BCond { target, .. } => add(self.goto(*target)),
            Insn::CompareZeroBranch { target, .. } => {
                add(self.goto(*target));
                add(self.goto(block.next));
                return flags;
            }
            _ => {}
        }
        if !ends_block(&op.insn) || conditional(&op.insn) {
            add(self.goto(block.next));
        }
        flags
    }

    fn successors(&self, b: usize) -> Vec<usize> {
        let block = &self.blocks[b];
        let mut out = Vec::new();
        let Some((address, op)) = block.ops.last() else {
            return out;
        };
        let mut add = |end: End| {
            if let End::Go(t) = end {
                out.push(t);
            }
        };
        match &op.insn {
            Insn::Table { rn, halfword, .. } if rn.0 == 15 => {
                for t in self.module.table(*address, *halfword) {
                    add(self.goto(t));
                }
            }
            insn => {
                if let Some(t) = branch_target(insn) {
                    add(self.goto(t));
                }
            }
        }
        if !ends_block(&op.insn) || conditional(&op.insn) {
            add(self.goto(block.next));
        }
        out
    }

    /// A block's straight-line code and how it ends.
    fn block(&mut self, b: usize, fusions: &[Option<String>], live_out: u8) -> (String, End) {
        let ops = self.blocks[b].ops.clone();
        let next = self.blocks[b].next;
        let indirect_live = self.flag_entries.values().copied().fold(0u8, |a, b| a | b);
        // Flags live after each instruction, and which comparisons a later condition reads.
        let mut live_after = vec![0u8; ops.len()];
        let mut live = live_out;
        for (i, (_, op)) in ops.iter().enumerate().rev() {
            live_after[i] = live;
            live = flags_before_with(&op.insn, fusions[i].is_some(), live, indirect_live);
        }
        let mut out = String::new();
        let mut end = None;
        for (i, (address, op)) in ops.iter().enumerate() {
            let cond = condition_of(&op.insn);
            let test = match (&fusions[i], cond) {
                (_, 0xE) => None,
                (Some(text), _) => Some(text.clone()),
                (None, _) => {
                    self.flags |= condition_flags(cond);
                    Some(from_flags(cond))
                }
            };
            let last = i + 1 == ops.len();
            if last && let Some(e) = self.branch(*address, &op.insn, next) {
                end = Some(match test {
                    Some(test) => End::If(test, Box::new(e), Box::new(self.goto(next))),
                    None => e,
                });
                break;
            }
            // A VCMP whose flags are read by a VMRS in this block needs no FPSCR write.
            let float_flags = match &op.insn {
                Insn::VCmp { .. } => {
                    conditional(&op.insn)
                        || !ops[i + 1..]
                            .iter()
                            .take_while(|(_, o)| {
                                !is_call(&o.insn)
                                    && !matches!(o.insn, Insn::VCmp { .. } | Insn::Vmsr { .. })
                            })
                            .any(|(_, o)| {
                                matches!(&o.insn, Insn::Vmrs { rt, cond: 0xE } if *rt == Reg::PC)
                            })
                }
                _ => false,
            };
            let float = match &op.insn {
                Insn::Vmrs { .. } => ops[..i]
                    .iter()
                    .enumerate()
                    .rev()
                    .take_while(|(_, (_, o))| {
                        !is_call(&o.insn) && !matches!(o.insn, Insn::Vmsr { .. })
                    })
                    .find(|(_, (_, o))| matches!(o.insn, Insn::VCmp { .. }))
                    .filter(|(_, (_, o))| !conditional(&o.insn))
                    .map(|(j, _)| j as u32),
                _ => None,
            };
            let ctx = Ctx {
                i: i as u32,
                at: *address,
                live: live_after[i],
                float_flags,
                float,
            };
            let text = self.insn(&op.insn, &ctx);
            let done = ends_block(&op.insn);
            match test {
                Some(test) => {
                    let _ = writeln!(out, "if {test} {{ {text} }}");
                }
                None => {
                    out.push_str(&text);
                    out.push('\n');
                    if done {
                        end = Some(End::Done);
                    }
                }
            }
        }
        let end = end.unwrap_or_else(|| self.goto(next));
        (out, end)
    }

    /// The ending a branch instruction makes when its condition holds.
    fn branch(&mut self, address: u32, insn: &Insn, next: u32) -> Option<End> {
        match insn {
            Insn::B { target, .. } | Insn::BCond { target, .. } => Some(self.goto(*target)),
            Insn::CompareZeroBranch {
                rn,
                nonzero,
                target,
                ..
            } => Some(End::If(
                format!(
                    "{} {} 0",
                    reg(*rn, address),
                    if *nonzero { "!=" } else { "==" }
                ),
                Box::new(self.goto(*target)),
                Box::new(self.goto(next)),
            )),
            Insn::Table {
                rn, rm, halfword, ..
            } if rn.0 == 15 => {
                let cases = self.module.table(address, *halfword);
                Some(End::Switch(
                    rm.0,
                    address,
                    cases.into_iter().map(|t| self.goto(t)).collect(),
                ))
            }
            _ => None,
        }
    }

    fn trap(&mut self, kind: &str, at: u32, word: u32) -> String {
        self.report
            .traps
            .entry(kind.to_string())
            .or_default()
            .push(at);
        format!("trap(c, 0x{at:x}, 0x{word:x});")
    }

    /// Statements for the live flags of `x = …`, N and Z from the value.
    fn set_nz(&mut self, x: &str, live: u8) -> String {
        let mut out = String::new();
        self.flags |= live & (N | Z);
        if live & N != 0 {
            let _ = write!(out, " fn_ = ({x} as i32) < 0;");
        }
        if live & Z != 0 {
            let _ = write!(out, " fz = {x} == 0;");
        }
        out
    }

    fn set_cv(&mut self, c: Option<String>, v: Option<String>, live: u8) -> String {
        let mut out = String::new();
        if let Some(c) = c
            && live & C != 0
        {
            self.flags |= C;
            let _ = write!(out, " fc = {c};");
        }
        if let Some(v) = v
            && live & V != 0
        {
            self.flags |= V;
            let _ = write!(out, " fv = {v};");
        }
        out
    }

    /// A second operand's value and shifter carry.
    fn op2(&mut self, op2: &Operand2, at: u32) -> (String, Option<String>) {
        match op2 {
            Operand2::Imm { value, rot } => (imm(expand_imm(*value, *rot)), None),
            Operand2::ImmCarry { value, carry } => (imm(*value), carry.map(|c| c.to_string())),
            Operand2::ShiftedReg { rm, shift } => self.shifted(&reg(*rm, at), shift),
        }
    }

    fn shifted(&mut self, v: &str, shift: &Shift) -> (String, Option<String>) {
        let bit = |n: u32| Some(format!("({v} >> {n}) & 1 != 0"));
        match *shift {
            Shift::Lsl(0) | Shift::Lsr(0) | Shift::Asr(0) | Shift::Ror(0) => (v.to_string(), None),
            Shift::Lsl(n @ 1..=31) => (format!("({v} << {n})"), bit(32 - n)),
            Shift::Lsl(_) => ("0u32".into(), bit(0)),
            Shift::Lsr(n @ 1..=31) => (format!("({v} >> {n})"), bit(n - 1)),
            Shift::Lsr(_) => ("0u32".into(), bit(31)),
            Shift::Asr(n) => {
                let n = n.min(32);
                (
                    format!("((({v} as i32) >> {}) as u32)", n.min(31)),
                    bit(n - 1),
                )
            }
            Shift::Ror(n) => (
                format!("{v}.rotate_right({})", n & 31),
                bit((n.wrapping_sub(1)) & 31),
            ),
            Shift::Rrx => {
                self.flags |= C;
                (
                    format!("(({v} >> 1) | (u32::from(fc) << 31))"),
                    Some(format!("{v} & 1 != 0")),
                )
            }
        }
    }

    /// `rd = a op b`, with flags when `s`.
    #[allow(clippy::too_many_arguments)]
    fn alu(
        &mut self,
        op: AluOp,
        rd: Option<Reg>,
        a: String,
        b: String,
        carry: Option<String>,
        s: bool,
        ctx: &Ctx,
    ) -> String {
        let i = ctx.i;
        let write = |v: &str| match rd {
            Some(rd) => format!(" c.r[{}] = {v};", rd.0),
            None => String::new(),
        };
        let expression = |a: &str, b: &str| -> Option<String> {
            Some(match op {
                AluOp::And | AluOp::AndTst => format!("{a} & {b}"),
                AluOp::Eor | AluOp::Teq => format!("{a} ^ {b}"),
                AluOp::Orr => format!("{a} | {b}"),
                AluOp::Orn => format!("{a} | !({b})"),
                AluOp::Bic => format!("{a} & !({b})"),
                AluOp::Mov => b.to_string(),
                AluOp::Mvn => format!("!({b})"),
                AluOp::Add => format!("{a}.wrapping_add({b})"),
                AluOp::Sub | AluOp::TstCmp => format!("{a}.wrapping_sub({b})"),
                AluOp::Rsb => format!("{b}.wrapping_sub({a})"),
                AluOp::LslImm => format!("lsl({a}, {b})"),
                AluOp::LsrImm => format!("lsr({a}, {b})"),
                AluOp::AsrImm => format!("asr({a}, {b})"),
                AluOp::RorImm => format!("ror({a}, {b})"),
                AluOp::Adc | AluOp::Sbc | AluOp::Rsc => return None,
            })
        };
        if let AluOp::Adc | AluOp::Sbc | AluOp::Rsc = op {
            self.flags |= C;
            let args = match op {
                AluOp::Adc => format!("{a}, {b}"),
                AluOp::Sbc => format!("{a}, !({b})"),
                _ => format!("!({a}), {b}"),
            };
            let mut out =
                format!("let (x{i:x}, h{i:x}, o{i:x}) = alu::add_with_carry({args}, fc);");
            out.push_str(&write(&format!("x{i:x}")));
            if s {
                out.push_str(&self.set_nz(&format!("x{i:x}"), ctx.live));
                out.push_str(&self.set_cv(
                    Some(format!("h{i:x}")),
                    Some(format!("o{i:x}")),
                    ctx.live,
                ));
            }
            return out;
        }
        if !s {
            return write(&expression(&a, &b).expect("every other operation has one"));
        }
        if let AluOp::LslImm | AluOp::LsrImm | AluOp::AsrImm | AluOp::RorImm = op {
            let ty = match op {
                AluOp::LslImm => "Lsl",
                AluOp::LsrImm => "Lsr",
                AluOp::AsrImm => "Asr",
                _ => "Ror",
            };
            return self.shift_with_flags(ty, &a, &b, rd, ctx);
        }
        let (an, bn, x) = (format!("a{i:x}"), format!("b{i:x}"), format!("x{i:x}"));
        let mut out = format!(
            "let {an}: u32 = {a}; let {bn}: u32 = {b}; let {x}: u32 = {};",
            expression(&an, &bn).expect("as above")
        );
        // The shifter's carry reads its register before the result replaces it.
        let carry = if logical(op) {
            carry.filter(|_| ctx.live & C != 0).map(|c| {
                let _ = write!(out, " let h{i:x} = {c};");
                format!("h{i:x}")
            })
        } else {
            None
        };
        out.push_str(&write(&x));
        out.push_str(&self.set_nz(&x, ctx.live));
        let (c, v) = match op {
            AluOp::Add => (
                Some(format!("{x} < {an}")),
                Some(format!("((({an} ^ {x}) & ({bn} ^ {x})) as i32) < 0")),
            ),
            AluOp::Sub | AluOp::TstCmp => (
                Some(format!("{an} >= {bn}")),
                Some(format!("((({an} ^ {bn}) & ({an} ^ {x})) as i32) < 0")),
            ),
            AluOp::Rsb => (
                Some(format!("{bn} >= {an}")),
                Some(format!("((({bn} ^ {an}) & ({bn} ^ {x})) as i32) < 0")),
            ),
            _ => (carry, None),
        };
        out.push_str(&self.set_cv(c, v, ctx.live));
        out
    }

    fn shift_with_flags(
        &mut self,
        ty: &str,
        v: &str,
        n: &str,
        rd: Option<Reg>,
        ctx: &Ctx,
    ) -> String {
        let i = ctx.i;
        let mut out = format!(
            "let (x{i:x}, h{i:x}) = alu::shift_c({v}, ShiftType::{ty}, {n}, {});",
            if ty == "Rrx" {
                self.flags |= C;
                "fc"
            } else {
                "false"
            }
        );
        if let Some(rd) = rd {
            let _ = write!(out, " c.r[{}] = x{i:x};", rd.0);
        }
        out.push_str(&self.set_nz(&format!("x{i:x}"), ctx.live));
        if ctx.live & C != 0 {
            self.flags |= C;
            let _ = write!(out, " if let Some(h) = h{i:x} {{ fc = h; }}");
        }
        out
    }

    /// Address computations of a load or store: statements, the address, and the written-back
    /// base's value.
    fn address(
        &mut self,
        rn: Reg,
        offset: &AddrOffset,
        mode: AddrMode,
        ctx: &Ctx,
    ) -> (String, String) {
        let i = ctx.i;
        let base = reg(rn, ctx.at);
        let off = match offset {
            AddrOffset::Imm(0) => None,
            AddrOffset::Imm(n) => Some(imm(*n as u32)),
            AddrOffset::Reg(rm) => Some(reg(*rm, ctx.at)),
            AddrOffset::ShiftedReg { rm, shift } => Some(self.shifted(&reg(*rm, ctx.at), shift).0),
        };
        let sum = match (off, rn) {
            (None, _) => base.clone(),
            (Some(_), r) if r == Reg::PC && matches!(offset, AddrOffset::Imm(_)) => {
                let AddrOffset::Imm(n) = offset else {
                    unreachable!()
                };
                imm(ctx.at.wrapping_add(*n as u32))
            }
            (Some(off), _) => format!("{base}.wrapping_add({off})"),
        };
        match mode {
            AddrMode::Offset => (format!("let e{i:x} = {sum};"), String::new()),
            AddrMode::PreIndexed => (
                format!("let e{i:x} = {sum};"),
                format!(" c.r[{}] = e{i:x};", rn.0),
            ),
            AddrMode::PostIndexed => (
                format!("let e{i:x} = {base}; let y{i:x} = {sum};"),
                format!(" c.r[{}] = y{i:x};", rn.0),
            ),
        }
    }

    fn insn(&mut self, insn: &Insn, ctx: &Ctx) -> String {
        let at = ctx.at;
        let i = ctx.i;
        let r = |x: Reg| reg(x, at);
        match insn {
            _ if writes_pc(insn) => {
                // `mov pc, rN`: a computed jump out, as far as anyone can tell statically.
                if let Insn::Mov {
                    op2: Operand2::ShiftedReg { rm, shift },
                    ..
                } = insn
                    && !shift_carries(shift)
                {
                    self.report.indirect_jumps += 1;
                    if *rm == Reg::LR {
                        return "return;".into();
                    }
                    let flush = if self.flag_entries.is_empty() {
                        String::new()
                    } else {
                        format!("{} ", self.flush_cpsr())
                    };
                    return format!("{flush}let t = {}; call(c, m, t); return;", r(*rm));
                }
                self.trap("write to pc", at, 0)
            }
            Insn::DataProcImm {
                op,
                rd,
                rn,
                imm: value,
                carry,
                s,
                ..
            } => self.alu(
                *op,
                Some(*rd),
                r(*rn),
                imm(*value),
                carry.map(|c| c.to_string()),
                *s,
                ctx,
            ),
            Insn::DataProcReg {
                op,
                rd,
                rn,
                rm,
                shift,
                s,
                ..
            } => {
                let (b, carry) = self.shifted(&r(*rm), shift);
                self.alu(*op, Some(*rd), r(*rn), b, carry, *s, ctx)
            }
            Insn::Cmp { rn, op2, .. } => {
                let (b, _) = self.op2(op2, at);
                let (an, bn) = (format!("a{i:x}"), format!("b{i:x}"));
                let mut out = format!("let {an}: u32 = {}; let {bn}: u32 = {b};", r(*rn));
                if ctx.live & (N | V | Z) != 0 {
                    let _ = write!(out, " let x{i:x} = {an}.wrapping_sub({bn});");
                    out.push_str(&self.set_nz(&format!("x{i:x}"), ctx.live));
                }
                out.push_str(&self.set_cv(
                    Some(format!("{an} >= {bn}")),
                    Some(format!("((({an} ^ {bn}) & ({an} ^ x{i:x})) as i32) < 0")),
                    ctx.live,
                ));
                out
            }
            Insn::Cmn { rn, op2, .. } => {
                let (b, _) = self.op2(op2, at);
                self.alu(AluOp::Add, None, r(*rn), b, None, true, ctx)
            }
            Insn::Tst { rn, op2, .. } => {
                let (b, carry) = self.op2(op2, at);
                self.alu(AluOp::And, None, r(*rn), b, carry, true, ctx)
            }
            Insn::Mov { rd, op2, s, .. } => {
                let (b, carry) = self.op2(op2, at);
                self.alu(AluOp::Mov, Some(*rd), "0u32".into(), b, carry, *s, ctx)
            }
            Insn::Multiply {
                rd, rn, rm, rs, s, ..
            } => {
                let mut x = format!("{}.wrapping_mul({})", r(*rn), r(*rm));
                if let Some(rs) = rs {
                    x = format!("{x}.wrapping_add({})", r(*rs));
                }
                let mut out = format!("let x{i:x} = {x}; c.r[{}] = x{i:x};", rd.0);
                if *s {
                    out.push_str(&self.set_nz(&format!("x{i:x}"), ctx.live));
                }
                out
            }
            Insn::MultiplySub { rd, rn, rm, ra, .. } => format!(
                "c.r[{}] = {}.wrapping_sub({}.wrapping_mul({}));",
                rd.0,
                r(*ra),
                r(*rn),
                r(*rm)
            ),
            Insn::Divide {
                signed, rd, rn, rm, ..
            } => format!(
                "c.r[{}] = ops::divide({}, {}, {signed});",
                rd.0,
                r(*rn),
                r(*rm)
            ),
            Insn::LongMultiply {
                lo,
                hi,
                rn,
                rm,
                signed,
                accumulate,
                ..
            } => {
                let product = if *signed {
                    format!(
                        "(i64::from({} as i32) * i64::from({} as i32)) as u64",
                        r(*rn),
                        r(*rm)
                    )
                } else {
                    format!("u64::from({}) * u64::from({})", r(*rn), r(*rm))
                };
                let sum = if *accumulate {
                    format!(
                        "((u64::from(c.r[{}]) << 32) | u64::from(c.r[{}])).wrapping_add({product})",
                        hi.0, lo.0
                    )
                } else {
                    product
                };
                format!(
                    "let x{i:x} = {sum}; c.r[{}] = x{i:x} as u32; c.r[{}] = (x{i:x} >> 32) as u32;",
                    lo.0, hi.0
                )
            }
            Insn::BitField {
                kind,
                rd,
                rn,
                lsb,
                width,
                ..
            } => {
                let lsb = u32::from(*lsb);
                let width = u32::from(*width).min(32 - lsb.min(31));
                let mask = if width >= 32 {
                    u32::MAX
                } else {
                    (1u32 << width) - 1
                };
                let field = mask << lsb;
                let d = rd.0;
                match kind {
                    BitFieldKind::Clear => format!("c.r[{d}] &= 0x{:x};", !field),
                    BitFieldKind::Insert => format!(
                        "c.r[{d}] = (c.r[{d}] & 0x{:x}) | (({} << {lsb}) & 0x{field:x});",
                        !field,
                        r(*rn)
                    ),
                    BitFieldKind::UnsignedExtract => {
                        format!("c.r[{d}] = ({} >> {lsb}) & 0x{mask:x};", r(*rn))
                    }
                    BitFieldKind::SignedExtract => {
                        let up = 32 - width - lsb;
                        format!(
                            "c.r[{d}] = ((({} << {up}) as i32) >> {}) as u32;",
                            r(*rn),
                            32 - width
                        )
                    }
                }
            }
            Insn::Imm16 { rd, value, top, .. } => {
                let d = rd.0;
                if self.module.patched.contains(&at) {
                    return if *top {
                        format!(
                            "c.r[{d}] = (c.r[{d}] & 0xffff) | (u32::from(patched_immediate(b, 0x{at:x})) << 16);"
                        )
                    } else {
                        format!("c.r[{d}] = u32::from(patched_immediate(b, 0x{at:x}));")
                    };
                }
                if *top {
                    format!(
                        "c.r[{d}] = (c.r[{d}] & 0xffff) | 0x{:x};",
                        u32::from(*value) << 16
                    )
                } else {
                    format!("c.r[{d}] = 0x{value:x};")
                }
            }
            Insn::ShiftReg {
                kind,
                rd,
                rn,
                rm,
                s,
                ..
            } => self.shift(
                *kind,
                *rd,
                &r(*rn),
                &format!("({} & 0xff)", r(*rm)),
                None,
                *s,
                ctx,
            ),
            Insn::Shift {
                kind,
                rd,
                rm,
                amount,
                s,
                ..
            } => match amount {
                ShiftAmount::Imm(n) => {
                    self.shift(*kind, *rd, &r(*rm), &n.to_string(), Some(*n), *s, ctx)
                }
                ShiftAmount::Reg(n) => self.shift(
                    *kind,
                    *rd,
                    &r(*rm),
                    &format!("({} & 0xff)", r(*n)),
                    None,
                    *s,
                    ctx,
                ),
            },
            Insn::ComputeAddr { rd, base, offset } => {
                if *base == Reg::PC {
                    format!("c.r[{}] = {};", rd.0, imm(at.wrapping_add(*offset as u32)))
                } else {
                    format!(
                        "c.r[{}] = {}.wrapping_add({});",
                        rd.0,
                        r(*base),
                        imm(*offset as u32)
                    )
                }
            }
            Insn::Extend { op, rd, rn, .. } => {
                let (ext, rot) = extend_op(*op);
                format!("c.r[{}] = {};", rd.0, extend(ext, &r(*rn), rot))
            }
            Insn::ExtendAdd { op, rd, rn, rm, .. } => {
                let (ext, rot) = extend_op(*op);
                format!(
                    "c.r[{}] = {}.wrapping_add({});",
                    rd.0,
                    r(*rn),
                    extend(ext, &r(*rm), rot)
                )
            }
            Insn::Parallel { op, rd, rn, rm, .. } => format!(
                "ops::parallel_op(c, ops::Parallel {{ lanes: ops::Lanes::{:?}, kind: ops::LaneKind::{:?}, signed: {} }}, {}, {}, {});",
                op.lanes, op.kind, op.signed, rd.0, rn.0, rm.0
            ),
            Insn::Select { rd, rn, rm, .. } => format!(
                "c.r[{}] = ops::select(c.cpsr, {}, {});",
                rd.0,
                r(*rn),
                r(*rm)
            ),
            Insn::Barrier { .. } => {
                "std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);".into()
            }
            Insn::ReadTpidruro { rd, .. } => format!("c.r[{}] = c.tpidruro;", rd.0),
            Insn::Msr { .. } => self.trap("msr", at, 0),
            Insn::Mrs { rd, .. } => {
                self.flags |= ALL;
                format!(
                    "c.r[{}] = (c.cpsr & 0x0fff_ffff) | nzcv(fn_, fz, fc, fv);",
                    rd.0
                )
            }
            Insn::Nop { .. } | Insn::Yield { .. } | Insn::It { .. } => String::new(),
            Insn::Unsupported { word, kind } => {
                let kind = format!("{kind:?}");
                self.trap(&kind, at, *word)
            }
            Insn::Table { .. } => self.trap("table", at, 0),
            Insn::B { .. } | Insn::BCond { .. } | Insn::CompareZeroBranch { .. } => {
                unreachable!("a branch ends its block")
            }
            Insn::Bl { target, .. } | Insn::Blx { target, .. } => {
                let call = self.call_text(*target);
                self.wrap_call_flags(
                    format!("c.r[14] = 0x{:x}; {call}", at.wrapping_add(4) | 1),
                    ctx.live,
                )
            }
            Insn::BlxReg { rm, .. } => self.wrap_call_flags(
                format!(
                    "let t{i:x} = {}; c.r[14] = 0x{:x}; call(c, m, t{i:x});",
                    r(*rm),
                    at.wrapping_add(2) | 1
                ),
                ctx.live,
            ),
            Insn::Bx { rm } if *rm == Reg::LR => "return;".into(),
            Insn::Bx { rm } => {
                self.report.indirect_jumps += 1;
                let flush = if self.flag_entries.is_empty() {
                    String::new()
                } else {
                    format!("{} ", self.flush_cpsr())
                };
                format!(
                    "{flush}let t{i:x} = {}; call(c, m, t{i:x}); return;",
                    r(*rm)
                )
            }
            Insn::Return { .. } => "return;".into(),
            Insn::Load {
                rd,
                rn,
                offset,
                mode,
                size,
                ..
            } => {
                if *rn == Reg::PC
                    && *size == LoadSize::U32
                    && *rd != Reg::PC
                    && let (AddrOffset::Imm(n), AddrMode::Offset) = (offset, mode)
                    && let Some(value) = self.module.constant(at.wrapping_add(*n as u32))
                {
                    return format!("c.r[{}] = {};", rd.0, imm(value));
                }
                let (mut out, writeback) = self.address(*rn, offset, *mode, ctx);
                let sfx = if *rn == Reg::SP || *rn == Reg::PC {
                    "_local"
                } else {
                    ""
                };
                let value = match size {
                    LoadSize::U8 => format!("u32::from(ld8{sfx}(b, e{i:x}))"),
                    LoadSize::S8 => format!("ld8{sfx}(b, e{i:x}) as i8 as i32 as u32"),
                    LoadSize::U16 => format!("u32::from(ld16{sfx}(b, e{i:x}))"),
                    LoadSize::S16 => format!("ld16{sfx}(b, e{i:x}) as i16 as i32 as u32"),
                    LoadSize::U32 => format!("ld32{sfx}(b, e{i:x})"),
                };
                if *rd == Reg::PC {
                    if *rn == Reg::SP {
                        // `pop {pc}`.
                        out.push_str(&writeback);
                        out.push_str(" return;");
                    } else {
                        self.report.indirect_jumps += 1;
                        let flush = if self.flag_entries.is_empty() {
                            String::new()
                        } else {
                            format!("{} ", self.flush_cpsr())
                        };
                        let _ = write!(
                            out,
                            " {flush}let t{i:x} = {value};{writeback} call(c, m, t{i:x}); return;"
                        );
                    }
                    return out;
                }
                if writeback.is_empty() {
                    let _ = write!(out, " c.r[{}] = {value};", rd.0);
                } else {
                    let _ = write!(
                        out,
                        " let z{i:x} = {value};{writeback} c.r[{}] = z{i:x};",
                        rd.0
                    );
                }
                out
            }
            Insn::Store {
                rt,
                rn,
                offset,
                mode,
                size,
                ..
            } => {
                let (mut out, writeback) = self.address(*rn, offset, *mode, ctx);
                let v = r(*rt);
                let _ = match size {
                    StoreSize::U8 => write!(out, " st8(b, e{i:x}, {v} as u8);"),
                    StoreSize::U16 => write!(out, " st16(b, e{i:x}, {v} as u16);"),
                    StoreSize::U32 => write!(out, " st32(b, e{i:x}, {v});"),
                };
                out.push_str(&writeback);
                out
            }
            Insn::LoadDual {
                rt,
                rt2,
                rn,
                offset,
                mode,
                ..
            } => {
                let (mut out, writeback) = self.address(*rn, offset, *mode, ctx);
                let ld = if *rn == Reg::SP || *rn == Reg::PC {
                    "ld32_local"
                } else {
                    "ld32"
                };
                let _ = write!(
                    out,
                    " let z{i:x} = {ld}(b, e{i:x}); let u{i:x} = {ld}(b, e{i:x}.wrapping_add(4));{writeback} c.r[{}] = z{i:x}; c.r[{}] = u{i:x};",
                    rt.0, rt2.0
                );
                out
            }
            Insn::StoreDual {
                rt,
                rt2,
                rn,
                offset,
                mode,
                ..
            } => {
                let (mut out, writeback) = self.address(*rn, offset, *mode, ctx);
                let _ = write!(
                    out,
                    " st32(b, e{i:x}, {}); st32(b, e{i:x}.wrapping_add(4), {});{writeback}",
                    r(*rt),
                    r(*rt2)
                );
                out
            }
            Insn::LoadMultiple {
                base,
                regs,
                writeback,
                db,
                ..
            } => load_multiple(i, base.0, *regs, *writeback, *db),
            Insn::Pop { regs } => load_multiple(i, 13, *regs, true, false),
            Insn::StoreMultiple {
                base,
                regs,
                writeback,
                db,
                ..
            } => store_multiple(i, base.0, *regs, *writeback, *db, at),
            Insn::Push { regs } => store_multiple(i, 13, *regs, true, true, at),
            Insn::LoadExclusive {
                rt,
                rt2,
                rn,
                offset,
                size,
                ..
            } => {
                let mut out = format!(
                    "let x{i:x} = ldrex(c, m, 0x{at:x}, {}.wrapping_add({offset}), {size}); c.r[{}] = x{i:x} as u32;",
                    r(*rn),
                    rt.0
                );
                if *size == 8 {
                    let _ = write!(out, " c.r[{}] = (x{i:x} >> 32) as u32;", rt2.0);
                }
                out
            }
            Insn::StoreExclusive {
                rd,
                rt,
                rt2,
                rn,
                offset,
                size,
                ..
            } => format!(
                "let x{i:x} = u64::from({}) | (u64::from({}) << 32); let e{i:x} = {}.wrapping_add({offset}); c.r[{}] = strex(c, m, 0x{at:x}, e{i:x}, {size}, x{i:x});",
                r(*rt),
                r(*rt2),
                r(*rn),
                rd.0
            ),
            Insn::ClearExclusive { .. } => "ops::clear_exclusive(c);".into(),
            Insn::VLoad { vd, rn, offset, .. } => {
                if *rn == Reg::PC {
                    let lit = at.wrapping_add(*offset as u32);
                    let low = self.module.constant(lit);
                    if !vd.double
                        && let Some(v) = low
                    {
                        return format!("set_s(c, {}, {});", vd.n, imm(v));
                    }
                    if vd.double
                        && let (Some(lo), Some(hi)) = (low, self.module.constant(lit + 4))
                    {
                        return format!(
                            "c.d[{}] = 0x{:x};",
                            vd.n,
                            (u64::from(hi) << 32) | u64::from(lo)
                        );
                    }
                }
                let address = plus(&r(*rn), *offset as u32);
                let sfx = if *rn == Reg::SP || *rn == Reg::PC {
                    "_local"
                } else {
                    ""
                };
                if vd.double {
                    format!("c.d[{}] = ld64{sfx}(b, {address});", vd.n)
                } else {
                    format!(
                        "let z{i:x} = ld32{sfx}(b, {address}); set_s(c, {}, z{i:x});",
                        vd.n
                    )
                }
            }
            Insn::VStore { vd, rn, offset, .. } => {
                let address = plus(&r(*rn), *offset as u32);
                if vd.double {
                    format!("st64(b, {address}, c.d[{}]);", vd.n)
                } else {
                    format!("st32(b, {address}, s(c, {}));", vd.n)
                }
            }
            Insn::VTransferMultiple {
                load,
                rn,
                first,
                count,
                writeback,
                db,
                ..
            } => {
                let step = if first.double { 8 } else { 4 };
                let bytes = u32::from(*count) * step;
                let sfx = if *rn == Reg::SP { "_local" } else { "" };
                let mut out = if *db {
                    format!("let e{i:x} = {}.wrapping_sub({bytes});", r(*rn))
                } else {
                    format!("let e{i:x} = {};", r(*rn))
                };
                for k in 0..u32::from(*count) {
                    let address = plus(&format!("e{i:x}"), k * step);
                    let n = u32::from(first.n) + k;
                    let _ = match (load, first.double) {
                        (true, true) => write!(out, " c.d[{n}] = ld64{sfx}(b, {address});"),
                        (true, false) => {
                            write!(out, " let z = ld32{sfx}(b, {address}); set_s(c, {n}, z);")
                        }
                        (false, true) => write!(out, " st64(b, {address}, c.d[{n}]);"),
                        (false, false) => write!(out, " st32(b, {address}, s(c, {n}));"),
                    };
                }
                if *writeback {
                    let _ = if *db {
                        write!(out, " c.r[{}] = e{i:x};", rn.0)
                    } else {
                        write!(out, " c.r[{}] = e{i:x}.wrapping_add({bytes});", rn.0)
                    };
                }
                out
            }
            Insn::VArith { op, vd, vn, vm, .. } => {
                let (get, set) = if vd.double {
                    ("g", "set_g")
                } else {
                    ("f", "set_f")
                };
                let (d, n, mm) = (
                    format!("{get}(c, {})", vd.n),
                    format!("{get}(c, {})", vn.n),
                    format!("{get}(c, {})", vm.n),
                );
                let value = match op {
                    VOp::Add => format!("{n} + {mm}"),
                    VOp::Sub => format!("{n} - {mm}"),
                    VOp::Mul => format!("{n} * {mm}"),
                    VOp::Div => format!("{n} / {mm}"),
                    VOp::Mla => format!("{d} + {n} * {mm}"),
                    VOp::Mls => format!("{d} - {n} * {mm}"),
                    VOp::Nmla => format!("-{d} - {n} * {mm}"),
                    VOp::Nmls => format!("-{d} + {n} * {mm}"),
                    VOp::Nmul => format!("-({n} * {mm})"),
                };
                format!("let z{i:x} = {value}; {set}(c, {}, z{i:x});", vd.n)
            }
            Insn::VUnary { op, vd, vm, .. } => {
                let (d, n) = (vd.n, vm.n);
                if vd.double {
                    match op {
                        VUnaryOp::Mov => format!("c.d[{d}] = c.d[{n}];"),
                        VUnaryOp::Abs => format!("c.d[{d}] = c.d[{n}] & !(1 << 63);"),
                        VUnaryOp::Neg => format!("c.d[{d}] = c.d[{n}] ^ (1 << 63);"),
                        VUnaryOp::Sqrt => {
                            format!("let z{i:x} = g(c, {n}).sqrt(); set_g(c, {d}, z{i:x});")
                        }
                    }
                } else {
                    let value = match op {
                        VUnaryOp::Mov => format!("s(c, {n})"),
                        VUnaryOp::Abs => format!("s(c, {n}) & 0x7fff_ffff"),
                        VUnaryOp::Neg => format!("s(c, {n}) ^ 0x8000_0000"),
                        VUnaryOp::Sqrt => format!("f(c, {n}).sqrt().to_bits()"),
                    };
                    format!("let z{i:x} = {value}; set_s(c, {d}, z{i:x});")
                }
            }
            Insn::VMovImm { vd, bits, .. } => {
                if vd.double {
                    format!("c.d[{}] = 0x{bits:x};", vd.n)
                } else {
                    format!("set_s(c, {}, 0x{:x});", vd.n, *bits as u32)
                }
            }
            Insn::VCmp { vd, vm, .. } => {
                let get = if vd.double { "g" } else { "f" };
                let right = match vm {
                    Some(vm) => format!("{get}(c, {})", vm.n),
                    None => "0.0".into(),
                };
                let mut out = format!("let p{i:x} = {get}(c, {}); let w{i:x} = {right};", vd.n);
                if ctx.float_flags {
                    let _ = write!(
                        out,
                        " c.fpscr = (c.fpscr & 0x0fff_ffff) | fpscr_flags(p{i:x} < w{i:x}, p{i:x} == w{i:x}, p{i:x}.is_nan() || w{i:x}.is_nan());"
                    );
                }
                out
            }
            Insn::Vmrs { rt, .. } if *rt == Reg::PC => {
                self.flags |= ctx.live;
                let mut out = String::new();
                match ctx.float {
                    Some(j) => {
                        if ctx.live & N != 0 {
                            let _ = write!(out, "fn_ = p{j:x} < w{j:x};");
                        }
                        if ctx.live & Z != 0 {
                            let _ = write!(out, "fz = p{j:x} == w{j:x};");
                        }
                        if ctx.live & C != 0 {
                            let _ = write!(out, "fc = !(p{j:x} < w{j:x});");
                        }
                        if ctx.live & V != 0 {
                            let _ = write!(out, "fv = p{j:x}.is_nan() || w{j:x}.is_nan();");
                        }
                    }
                    None => {
                        for (bit, local, shift) in
                            [(N, "fn_", 31), (Z, "fz", 30), (C, "fc", 29), (V, "fv", 28)]
                        {
                            if ctx.live & bit != 0 {
                                let _ = write!(out, "{local} = (c.fpscr >> {shift}) & 1 != 0;");
                            }
                        }
                    }
                }
                out
            }
            Insn::Vmrs { rt, .. } => format!("c.r[{}] = c.fpscr;", rt.0),
            Insn::Vmsr { rt, .. } => {
                self.report.fpscr_writes += 1;
                format!("c.fpscr = {};", r(*rt))
            }
            Insn::VCvt { op, vd, vm, .. } => {
                let (d, n) = (vd.n, vm.n);
                let from = if vm.double {
                    format!("g(c, {n})")
                } else {
                    format!("f(c, {n})")
                };
                match op {
                    VCvtOp::F32ToF64 => {
                        format!("let z{i:x} = f64::from(f(c, {n})); set_g(c, {d}, z{i:x});")
                    }
                    VCvtOp::F64ToF32 => {
                        format!("let z{i:x} = g(c, {n}) as f32; set_f(c, {d}, z{i:x});")
                    }
                    VCvtOp::ToInt { signed, round_zero } => {
                        let rounded = if *round_zero {
                            from
                        } else {
                            format!("{from}.round_ties_even()")
                        };
                        let ty = if *signed { "i32 as u32" } else { "u32" };
                        format!("let z{i:x} = {rounded} as {ty}; set_s(c, {d}, z{i:x});")
                    }
                    VCvtOp::FromInt { signed } => {
                        let value = if *signed {
                            format!("(s(c, {n}) as i32)")
                        } else {
                            format!("s(c, {n})")
                        };
                        if vd.double {
                            format!("let z{i:x} = {value} as f64; set_g(c, {d}, z{i:x});")
                        } else {
                            format!("let z{i:x} = {value} as f32; set_f(c, {d}, z{i:x});")
                        }
                    }
                    VCvtOp::HalfToF32 { top } => format!(
                        "vfp::convert_op(c, vfp::Cvt::HalfToF32 {{ top: {top} }}, {d}, {}, {n}, {});",
                        vd.double, vm.double
                    ),
                    VCvtOp::F32ToHalf { top } => format!(
                        "vfp::convert_op(c, vfp::Cvt::F32ToHalf {{ top: {top} }}, {d}, {}, {n}, {});",
                        vd.double, vm.double
                    ),
                }
            }
            Insn::VMovCore {
                to_core, rt, sn, ..
            } => {
                if *to_core {
                    format!("c.r[{}] = s(c, {sn});", rt.0)
                } else {
                    format!("let z{i:x} = {}; set_s(c, {sn}, z{i:x});", r(*rt))
                }
            }
            Insn::VMovCorePair {
                to_core,
                rt,
                rt2,
                vm,
                ..
            } => {
                let first = if vm.double {
                    u32::from(vm.n) * 2
                } else {
                    u32::from(vm.n)
                };
                if *to_core {
                    format!(
                        "let z{i:x} = s(c, {first}); let u{i:x} = s(c, {}); c.r[{}] = z{i:x}; c.r[{}] = u{i:x};",
                        first + 1,
                        rt.0,
                        rt2.0
                    )
                } else {
                    format!(
                        "let z{i:x} = {}; let u{i:x} = {}; set_s(c, {first}, z{i:x}); set_s(c, {}, u{i:x});",
                        r(*rt),
                        r(*rt2),
                        first + 1
                    )
                }
            }
            Insn::VMovLane {
                to_core,
                rt,
                dn,
                lane,
                ..
            } => {
                let n = u32::from(*dn) * 2 + u32::from(*lane);
                if *to_core {
                    format!("c.r[{}] = s(c, {n});", rt.0)
                } else {
                    format!("let z{i:x} = {}; set_s(c, {n}, z{i:x});", r(*rt))
                }
            }
            // Host vector code on every target: AArch64 has the intrinsics, other hosts get the
            // same names on lane arrays (`divax_rt::fast::v`). Only forms `simd` does not write
            // go through the runtime's interpreter.
            Insn::Neon { op, .. } => match simd(op, i) {
                Some(text) => text,
                None => {
                    let form = format!("{op:?}");
                    let key: String = form
                        .split([',', '}'])
                        .filter(|p| {
                            p.contains("op:")
                                || p.contains("size:")
                                || p.contains("structure")
                                || p.contains(" q:")
                                || !p.contains(':')
                        })
                        .collect();
                    *self.report.simd_calls.entry(key).or_default() += 1;
                    format!(
                        "{{ use divax_rt::neon::syntax::*; static OP: divax_rt::neon::Neon = {form}; simd(c, m, 0x{at:x}, &OP); }}"
                    )
                }
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn shift(
        &mut self,
        kind: ShiftKind,
        rd: Reg,
        v: &str,
        n: &str,
        constant: Option<u32>,
        s: bool,
        ctx: &Ctx,
    ) -> String {
        let ty = match kind {
            ShiftKind::Lsl => "Lsl",
            ShiftKind::Lsr => "Lsr",
            ShiftKind::Asr => "Asr",
            ShiftKind::Ror => "Ror",
            ShiftKind::Rrx => "Rrx",
        };
        if let Some(n) = constant {
            let shift = match kind {
                ShiftKind::Lsl => Shift::Lsl(n),
                ShiftKind::Lsr => Shift::Lsr(n),
                ShiftKind::Asr => Shift::Asr(n),
                ShiftKind::Ror => Shift::Ror(n),
                ShiftKind::Rrx => Shift::Rrx,
            };
            let (value, carry) = self.shifted(v, &shift);
            return self.alu(AluOp::Mov, Some(rd), "0u32".into(), value, carry, s, ctx);
        }
        if s {
            return self.shift_with_flags(ty, v, n, Some(rd), ctx);
        }
        match kind {
            ShiftKind::Rrx => {
                let (value, _) = self.shifted(v, &Shift::Rrx);
                format!("c.r[{}] = {value};", rd.0)
            }
            _ => format!("c.r[{}] = {}({v}, {n});", rd.0, ty.to_lowercase()),
        }
    }
}

struct Ctx {
    i: u32,
    at: u32,
    /// Flags something reads after this instruction.
    live: u8,
    /// A VCMP that has to write FPSCR.
    float_flags: bool,
    /// The VCMP a VMRS reads.
    float: Option<u32>,
}

fn is_indirect_jump(insn: &Insn) -> bool {
    match insn {
        Insn::Bx { rm } => *rm != Reg::LR,
        Insn::Load { rd, rn, .. } => *rd == Reg::PC && *rn != Reg::SP,
        Insn::Mov {
            rd,
            op2: Operand2::ShiftedReg { rm, shift },
            ..
        } if *rd == Reg::PC && !shift_carries(shift) => *rm != Reg::LR,
        _ => false,
    }
}

fn collect_leaves(end: &End, out: &mut Vec<u32>) {
    match end {
        End::Leave(t) => out.push(*t),
        End::If(_, a, b) => {
            collect_leaves(a, out);
            collect_leaves(b, out);
        }
        End::Switch(_, _, cases) => {
            for c in cases {
                collect_leaves(c, out);
            }
        }
        End::Go(_) | End::Done => {}
    }
}

fn flags_before_with(insn: &Insn, fused: bool, live: u8, indirect_live: u8) -> u8 {
    let mut live = (live & !kills_flags(insn)) | reads_flags(insn);
    if is_indirect_jump(insn) {
        live |= indirect_live;
    }
    if !fused {
        live |= condition_flags(condition_of(insn));
    }
    live
}

fn imm(v: u32) -> String {
    if v < 10 {
        format!("{v}u32")
    } else {
        format!("0x{v:x}u32")
    }
}

fn plus(base: &str, offset: u32) -> String {
    if offset == 0 {
        base.to_string()
    } else {
        format!("{base}.wrapping_add({})", imm(offset))
    }
}

fn reg(r: Reg, at: u32) -> String {
    if r == Reg::PC {
        imm(at)
    } else {
        format!("c.r[{}]", r.0)
    }
}

fn extend(ext: Ext, v: &str, rot: u32) -> String {
    let turned = if rot & 31 == 0 {
        v.to_string()
    } else {
        format!("{v}.rotate_right({})", rot & 31)
    };
    match ext {
        Ext::Clz => format!("{v}.leading_zeros()"),
        Ext::Rev => format!("{v}.swap_bytes()"),
        Ext::Rev16 => format!("ops::extend(ops::Ext::Rev16, {v}, 0)"),
        Ext::RevSh => format!("ops::extend(ops::Ext::RevSh, {v}, 0)"),
        Ext::Rbit => format!("{v}.reverse_bits()"),
        Ext::Sxtb => format!("({turned} as u8 as i8 as i32 as u32)"),
        Ext::Sxth => format!("({turned} as u16 as i16 as i32 as u32)"),
        Ext::Uxtb => format!("({turned} & 0xff)"),
        Ext::Uxth => format!("({turned} & 0xffff)"),
    }
}

fn load_multiple(i: u32, base: u8, regs: RegList, writeback: bool, db: bool) -> String {
    let bytes = regs.count() as u32 * 4;
    let ld = if base == 13 { "ld32_local" } else { "ld32" };
    let mut out = if db {
        format!("let e{i:x} = c.r[{base}].wrapping_sub({bytes});")
    } else {
        format!("let e{i:x} = c.r[{base}];")
    };
    let mut offset = 0;
    for r in regs.iter() {
        if r != Reg::PC {
            let _ = write!(
                out,
                " c.r[{}] = {ld}(b, {});",
                r.0,
                plus(&format!("e{i:x}"), offset)
            );
        }
        offset += 4;
    }
    if writeback && !regs.contains(Reg(base)) {
        let _ = if db {
            write!(out, " c.r[{base}] = e{i:x};")
        } else {
            write!(out, " c.r[{base}] = e{i:x}.wrapping_add({bytes});")
        };
    }
    if regs.contains(Reg::PC) {
        out.push_str(" return;");
    }
    out
}

fn store_multiple(i: u32, base: u8, regs: RegList, writeback: bool, db: bool, at: u32) -> String {
    let bytes = regs.count() as u32 * 4;
    let mut out = if db {
        format!("let e{i:x} = c.r[{base}].wrapping_sub({bytes});")
    } else {
        format!("let e{i:x} = c.r[{base}];")
    };
    for (k, r) in regs.iter().enumerate() {
        let _ = write!(
            out,
            " st32(b, {}, {});",
            plus(&format!("e{i:x}"), k as u32 * 4),
            reg(r, at)
        );
    }
    if writeback {
        let _ = if db {
            write!(out, " c.r[{base}] = e{i:x};")
        } else {
            write!(out, " c.r[{base}] = e{i:x}.wrapping_add({bytes});")
        };
    }
    out
}

/// Advanced SIMD written out on host vectors or words, for the forms that occur often.
fn simd(op: &Neon, i: u32) -> Option<String> {
    use neon::{Bin3, ImmOp, Long3, Misc2, ScOp, ShOp, Size};
    let bits = |s: Size| s.bits();
    // A three-operand expression on vectors of type `ty`, as bytes.
    let wrap = |q: bool, ty: &str, x: &str| {
        let q = if q { "q" } else { "" };
        if ty == "u8" {
            x.to_string()
        } else {
            format!("v::vreinterpret{q}_u8_{ty}({x})")
        }
    };
    let get = |q: bool, ty: &str, n: u8| {
        let read = if q {
            format!("v::q(c, {n})")
        } else {
            format!("v::d(c, {n})")
        };
        if ty == "u8" {
            read
        } else {
            format!(
                "v::vreinterpret{}_{ty}_u8({read})",
                if q { "q" } else { "" }
            )
        }
    };
    let put = |q: bool, ty: &str, d: u8, x: &str| {
        format!(
            "let z{i:x} = {}; v::set_{}(c, {d}, z{i:x});",
            wrap(q, ty, x),
            if q { "q" } else { "d" }
        )
    };
    let qs = |q: bool| if q { "q" } else { "" };
    match *op {
        Neon::Three {
            op,
            size,
            unsigned,
            q,
            d,
            n,
            m,
        } => {
            let sign = if unsigned { "u" } else { "s" };
            let int = format!("{sign}{}", bits(size));
            let plain = format!("u{}", bits(size));
            let s = qs(q);
            // name, operand type, result type
            let two = |name: &str, ty: &str, result: &str| {
                Some(put(
                    q,
                    result,
                    d,
                    &format!("v::{name}{s}_{ty}({}, {})", get(q, ty, n), get(q, ty, m)),
                ))
            };
            let narrow = size != Size::S64;
            match op {
                Bin3::Vadd => two("vadd", &plain, &plain),
                Bin3::Vsub => two("vsub", &plain, &plain),
                Bin3::Vmul if narrow => two("vmul", &plain, &plain),
                Bin3::Vand => two("vand", "u8", "u8"),
                Bin3::Vbic => two("vbic", "u8", "u8"),
                Bin3::Vorr => two("vorr", "u8", "u8"),
                Bin3::Vorn => two("vorn", "u8", "u8"),
                Bin3::Veor => two("veor", "u8", "u8"),
                // The select mask is d for VBSL, m for VBIT and VBIF.
                Bin3::Vbsl => Some(put(
                    q,
                    "u8",
                    d,
                    &format!(
                        "v::vbsl{s}_u8({}, {}, {})",
                        get(q, "u8", d),
                        get(q, "u8", n),
                        get(q, "u8", m)
                    ),
                )),
                Bin3::Vbit => Some(put(
                    q,
                    "u8",
                    d,
                    &format!(
                        "v::vbsl{s}_u8({}, {}, {})",
                        get(q, "u8", m),
                        get(q, "u8", n),
                        get(q, "u8", d)
                    ),
                )),
                Bin3::Vbif => Some(put(
                    q,
                    "u8",
                    d,
                    &format!(
                        "v::vbsl{s}_u8({}, {}, {})",
                        get(q, "u8", m),
                        get(q, "u8", d),
                        get(q, "u8", n)
                    ),
                )),
                Bin3::Vceq if narrow => two("vceq", &plain, &plain),
                Bin3::Vcgt if narrow => two("vcgt", &int, &plain),
                Bin3::Vcge if narrow => two("vcge", &int, &plain),
                Bin3::Vmax if narrow => two("vmax", &int, &int),
                Bin3::Vmin if narrow => two("vmin", &int, &int),
                Bin3::Vabd if narrow => two("vabd", &int, &int),
                Bin3::Vhadd if narrow => two("vhadd", &int, &int),
                Bin3::Vrhadd if narrow => two("vrhadd", &int, &int),
                Bin3::Vtst if narrow => two("vtst", &plain, &plain),
                Bin3::Vpadd if narrow && !q => two("vpadd", &plain, &plain),
                // The count comes from `m`, the value from `n` here (VSHL Dd, Dm, Dn is decoded so).
                Bin3::Vmla | Bin3::Vmls if narrow => {
                    let name = if op == Bin3::Vmla { "vmla" } else { "vmls" };
                    Some(put(
                        q,
                        &plain,
                        d,
                        &format!(
                            "v::{name}{s}_{plain}({}, {}, {})",
                            get(q, &plain, d),
                            get(q, &plain, n),
                            get(q, &plain, m)
                        ),
                    ))
                }
                Bin3::Vaddf => two("vadd", "f32", "f32"),
                Bin3::Vsubf => two("vsub", "f32", "f32"),
                Bin3::Vmulf => two("vmul", "f32", "f32"),
                Bin3::Vabdf => two("vabd", "f32", "f32"),
                Bin3::Vmaxf => two("vmax", "f32", "f32"),
                Bin3::Vminf => two("vmin", "f32", "f32"),
                Bin3::Vceqf => two("vceq", "f32", "u32"),
                Bin3::Vcgef => two("vcge", "f32", "u32"),
                Bin3::Vcgtf => two("vcgt", "f32", "u32"),
                Bin3::Vacgef => two("vcage", "f32", "u32"),
                Bin3::Vacgtf => two("vcagt", "f32", "u32"),
                Bin3::Vpaddf if !q => two("vpadd", "f32", "f32"),
                Bin3::Vpmaxf if !q => two("vpmax", "f32", "f32"),
                Bin3::Vpminf if !q => two("vpmin", "f32", "f32"),
                Bin3::Vmlaf | Bin3::Vmlsf => {
                    let name = if op == Bin3::Vmlaf { "vadd" } else { "vsub" };
                    Some(put(
                        q,
                        "f32",
                        d,
                        &format!(
                            "v::{name}{s}_f32({}, v::vmul{s}_f32({}, {}))",
                            get(q, "f32", d),
                            get(q, "f32", n),
                            get(q, "f32", m)
                        ),
                    ))
                }
                Bin3::Vrecpsf | Bin3::Vrsqrtsf => {
                    let name = if op == Bin3::Vrecpsf {
                        "recps"
                    } else {
                        "rsqrts"
                    };
                    let (a, b) = (get(q, "f32", n), get(q, "f32", m));
                    let x = if q {
                        format!("v::{name}({a}, {b})")
                    } else {
                        format!(
                            "v::vget_low_f32(v::{name}(v::vcombine_f32({a}, {a}), v::vcombine_f32({b}, {b})))"
                        )
                    };
                    Some(put(q, "f32", d, &x))
                }
                _ => None,
            }
        }
        Neon::Imm { op, q, d, value } => {
            let mut out = String::new();
            for k in 0..if q { 2 } else { 1 } {
                let r = d + k;
                let _ = match op {
                    ImmOp::ImmMov => write!(out, "c.d[{r}] = 0x{value:x};"),
                    ImmOp::ImmMvn => write!(out, "c.d[{r}] = 0x{:x};", !value),
                    ImmOp::ImmOrr => write!(out, "c.d[{r}] |= 0x{value:x};"),
                    ImmOp::ImmBic => write!(out, "c.d[{r}] &= 0x{:x};", !value),
                };
            }
            Some(out)
        }
        Neon::Shift {
            op,
            size,
            unsigned,
            q,
            d,
            m,
            shift,
        } => {
            let sign = if unsigned { "u" } else { "s" };
            let b = bits(size);
            let s = qs(q);
            let ty = format!("{sign}{b}");
            let n = u32::from(shift);
            match op {
                ShOp::VshlImm if n < b => Some(put(
                    q,
                    &format!("u{b}"),
                    d,
                    &format!("v::vshl{s}_n_u{b}::<{n}>({})", get(q, &format!("u{b}"), m)),
                )),
                ShOp::Vshr if n >= 1 && n <= b => Some(put(
                    q,
                    &ty,
                    d,
                    &format!("v::vshr{s}_n_{ty}::<{n}>({})", get(q, &ty, m)),
                )),
                ShOp::Vrshr if n >= 1 && n <= b => Some(put(
                    q,
                    &ty,
                    d,
                    &format!("v::vrshr{s}_n_{ty}::<{n}>({})", get(q, &ty, m)),
                )),
                ShOp::Vsra if n >= 1 && n <= b => Some(put(
                    q,
                    &ty,
                    d,
                    &format!(
                        "v::vsra{s}_n_{ty}::<{n}>({}, {})",
                        get(q, &ty, d),
                        get(q, &ty, m)
                    ),
                )),
                ShOp::Vshll if size != Size::S64 && n < b => {
                    let wide = format!("{sign}{}", b * 2);
                    Some(put(
                        true,
                        &wide,
                        d,
                        &format!("v::vshll_n_{ty}::<{n}>({})", get(false, &ty, m)),
                    ))
                }
                ShOp::Vshrn if size != Size::S64 && n >= 1 && n <= b => {
                    let wide = format!("u{}", b * 2);
                    Some(put(
                        false,
                        &format!("u{b}"),
                        d,
                        &format!("v::vshrn_n_{wide}::<{n}>({})", get(true, &wide, m)),
                    ))
                }
                ShOp::Vrshrn if size != Size::S64 && n >= 1 && n <= b => {
                    let wide = format!("u{}", b * 2);
                    Some(put(
                        false,
                        &format!("u{b}"),
                        d,
                        &format!("v::vrshrn_n_{wide}::<{n}>({})", get(true, &wide, m)),
                    ))
                }
                _ => None,
            }
        }
        Neon::Long {
            op,
            size,
            unsigned,
            d,
            n,
            m,
        } if size != Size::S64 => {
            let sign = if unsigned { "u" } else { "s" };
            let b = bits(size);
            let ty = format!("{sign}{b}");
            let wide = format!("{sign}{}", b * 2);
            let two = |name: &str| {
                Some(put(
                    true,
                    &wide,
                    d,
                    &format!(
                        "v::{name}_{ty}({}, {})",
                        get(false, &ty, n),
                        get(false, &ty, m)
                    ),
                ))
            };
            match op {
                Long3::Vaddl => two("vaddl"),
                Long3::Vsubl => two("vsubl"),
                Long3::Vmull => two("vmull"),
                Long3::Vabdl => two("vabdl"),
                Long3::Vaddw | Long3::Vsubw => {
                    let name = if op == Long3::Vaddw { "vaddw" } else { "vsubw" };
                    Some(put(
                        true,
                        &wide,
                        d,
                        &format!(
                            "v::{name}_{ty}({}, {})",
                            get(true, &wide, n),
                            get(false, &ty, m)
                        ),
                    ))
                }
                Long3::Vmlal | Long3::Vmlsl => {
                    let name = if op == Long3::Vmlal { "vmlal" } else { "vmlsl" };
                    Some(put(
                        true,
                        &wide,
                        d,
                        &format!(
                            "v::{name}_{ty}({}, {}, {})",
                            get(true, &wide, d),
                            get(false, &ty, n),
                            get(false, &ty, m)
                        ),
                    ))
                }
                _ => None,
            }
        }
        Neon::Scalar {
            op,
            size: Size::S32,
            q,
            d,
            n,
            m,
            index,
            ..
        } => {
            let s = qs(q);
            let scalar = u32::from(m) * 2 + u32::from(index);
            let dup = format!("v::vdup{s}_n_f32(f(c, {scalar}))");
            let product = format!("v::vmul{s}_f32({}, {dup})", get(q, "f32", n));
            match op {
                ScOp::ScMulf => Some(put(q, "f32", d, &product)),
                ScOp::ScMlaf => Some(put(
                    q,
                    "f32",
                    d,
                    &format!("v::vadd{s}_f32({}, {product})", get(q, "f32", d)),
                )),
                ScOp::ScMlsf => Some(put(
                    q,
                    "f32",
                    d,
                    &format!("v::vsub{s}_f32({}, {product})", get(q, "f32", d)),
                )),
                ScOp::ScMul => Some(put(
                    q,
                    "u32",
                    d,
                    &format!(
                        "v::vmul{s}_u32({}, v::vdup{s}_n_u32(s(c, {scalar})))",
                        get(q, "u32", n)
                    ),
                )),
                _ => None,
            }
        }
        Neon::Misc {
            op,
            size,
            q,
            d,
            m,
            unsigned: _,
        } => {
            let s = qs(q);
            let b = bits(size);
            let one = |name: &str, ty: &str, result: &str| {
                Some(put(
                    q,
                    result,
                    d,
                    &format!("v::{name}{s}_{ty}({})", get(q, ty, m)),
                ))
            };
            let compare = |name: &str| {
                Some(put(
                    q,
                    "u32",
                    d,
                    &format!(
                        "v::{name}{s}_f32({}, v::vdup{s}_n_f32(0.0))",
                        get(q, "f32", m)
                    ),
                ))
            };
            // Single-precision forms exist only with 32-bit elements; any other size is left
            // to the interpreter, which reads it as the integer form it encodes.
            let single = matches!(
                op,
                Misc2::Vabsf
                    | Misc2::Vnegf
                    | Misc2::Vrecpef
                    | Misc2::VcvtFs
                    | Misc2::VcvtFu
                    | Misc2::VcvtSf
                    | Misc2::VcvtUf
                    | Misc2::VcgtZf
                    | Misc2::VcgeZf
                    | Misc2::VceqZf
                    | Misc2::VcleZf
                    | Misc2::VcltZf
            );
            if single && size != Size::S32 {
                return None;
            }
            match op {
                Misc2::Vmvn => one("vmvn", "u8", "u8"),
                Misc2::Vabsf => one("vabs", "f32", "f32"),
                Misc2::Vnegf => one("vneg", "f32", "f32"),
                Misc2::Vabs if size != Size::S64 => one("vabs", &format!("s{b}"), &format!("s{b}")),
                Misc2::Vneg if size != Size::S64 => one("vneg", &format!("s{b}"), &format!("s{b}")),
                Misc2::Vrecpef => one("vrecpe", "f32", "f32"),
                Misc2::VcvtFs => one("vcvt", "s32", "f32")
                    .map(|t| t.replace(&format!("vcvt{s}_s32"), &format!("vcvt{s}_f32_s32"))),
                Misc2::VcvtFu => one("vcvt", "u32", "f32")
                    .map(|t| t.replace(&format!("vcvt{s}_u32"), &format!("vcvt{s}_f32_u32"))),
                Misc2::VcvtSf => one("vcvt", "f32", "s32")
                    .map(|t| t.replace(&format!("vcvt{s}_f32"), &format!("vcvt{s}_s32_f32"))),
                Misc2::VcvtUf => one("vcvt", "f32", "u32")
                    .map(|t| t.replace(&format!("vcvt{s}_f32"), &format!("vcvt{s}_u32_f32"))),
                Misc2::VcgtZf => compare("vcgt"),
                Misc2::VcgeZf => compare("vcge"),
                Misc2::VceqZf => compare("vceq"),
                Misc2::VcleZf => compare("vcle"),
                Misc2::VcltZf => compare("vclt"),
                Misc2::Vrev64 if b <= 32 => one("vrev64", &format!("u{b}"), &format!("u{b}")),
                Misc2::Vrev32 if b <= 16 => one("vrev32", &format!("u{b}"), &format!("u{b}")),
                Misc2::Vrev16 if b == 8 => one("vrev16", "u8", "u8"),
                Misc2::Vswp if d != m => Some(if q {
                    format!(
                        "let z{i:x} = v::q(c, {d}); let u{i:x} = v::q(c, {m}); v::set_q(c, {d}, u{i:x}); v::set_q(c, {m}, z{i:x});"
                    )
                } else {
                    format!("let z{i:x} = c.d[{d}]; c.d[{d}] = c.d[{m}]; c.d[{m}] = z{i:x};")
                }),
                Misc2::Vtrn | Misc2::Vuzp | Misc2::Vzip if d != m && size != Size::S64 => {
                    let name = match op {
                        Misc2::Vtrn => "vtrn",
                        Misc2::Vuzp => "vuzp",
                        _ => "vzip",
                    };
                    let ty = format!("u{b}");
                    // D-register 32-bit VUZP and VZIP are VTRN; the decoder keeps their names.
                    let set = if q { "set_q" } else { "set_d" };
                    Some(format!(
                        "let z{i:x} = v::{name}{s}_{ty}({}, {}); v::{set}(c, {d}, {}); v::{set}(c, {m}, {});",
                        get(q, &ty, d),
                        get(q, &ty, m),
                        wrap(q, &ty, &format!("z{i:x}.0")),
                        wrap(q, &ty, &format!("z{i:x}.1")),
                    ))
                }
                Misc2::Vmovn if size != Size::S64 => {
                    let wide = format!("u{}", b * 2);
                    Some(put(
                        false,
                        &format!("u{b}"),
                        d,
                        &format!("v::vmovn_{wide}({})", get(true, &wide, m)),
                    ))
                }
                _ => None,
            }
        }
        Neon::Ext { q, d, n, m, imm } => (imm < if q { 16 } else { 8 }).then(|| {
            put(
                q,
                "u8",
                d,
                &format!(
                    "v::vext{}_u8::<{imm}>({}, {})",
                    qs(q),
                    get(q, "u8", n),
                    get(q, "u8", m)
                ),
            )
        }),
        Neon::DupScalar {
            size,
            q,
            d,
            m,
            index,
        } if size != Size::S64 => {
            let b = bits(size);
            let shift = u32::from(index) * b;
            let mask = (1u64 << b) - 1;
            let rep = replicator(b);
            Some(format!(
                "let z{i:x} = ((c.d[{m}] >> {shift}) & 0x{mask:x}).wrapping_mul(0x{rep:x}); c.d[{d}] = z{i:x};{}",
                if q {
                    format!(" c.d[{}] = z{i:x};", d + 1)
                } else {
                    String::new()
                }
            ))
        }
        Neon::DupCore { size, q, d, rt } if size != Size::S64 => {
            let b = bits(size);
            let mask = (1u64 << b) - 1;
            let rep = replicator(b);
            Some(format!(
                "let z{i:x} = (u64::from(c.r[{rt}]) & 0x{mask:x}).wrapping_mul(0x{rep:x}); c.d[{d}] = z{i:x};{}",
                if q {
                    format!(" c.d[{}] = z{i:x};", d + 1)
                } else {
                    String::new()
                }
            ))
        }
        Neon::ElemMultiple {
            load,
            structure: 1,
            regs,
            d,
            rn,
            rm,
            ..
        } if u32::from(d) + u32::from(regs) <= 32 => {
            let mut out = format!("let e{i:x} = c.r[{rn}];");
            for k in 0..u32::from(regs) {
                let address = plus(&format!("e{i:x}"), k * 8);
                let n = u32::from(d) + k;
                let _ = if load {
                    write!(out, " c.d[{n}] = ld64(b, {address});")
                } else {
                    write!(out, " st64(b, {address}, c.d[{n}]);")
                };
            }
            out.push_str(&element_writeback(i, rn, rm, u32::from(regs) * 8));
            Some(out)
        }
        Neon::ElemLane {
            load,
            structure: 1,
            size,
            index,
            d,
            rn,
            rm,
            ..
        } if size != Size::S64 => {
            let b = bits(size);
            let shift = u32::from(index) * b;
            let mask = ((1u64 << b) - 1) << shift;
            let mut out = format!("let e{i:x} = c.r[{rn}];");
            let _ = if load {
                write!(
                    out,
                    " c.d[{d}] = (c.d[{d}] & 0x{:x}) | (u64::from(ld{b}(b, e{i:x})) << {shift});",
                    !mask
                )
            } else {
                write!(out, " st{b}(b, e{i:x}, (c.d[{d}] >> {shift}) as u{b});")
            };
            out.push_str(&element_writeback(i, rn, rm, b / 8));
            Some(out)
        }
        Neon::ElemAllLanes {
            structure: 1,
            regs,
            size,
            d,
            rn,
            rm,
            ..
        } if size != Size::S64 && u32::from(d) + u32::from(regs) <= 32 => {
            let b = bits(size);
            let rep = replicator(b);
            let mut out = format!(
                "let e{i:x} = c.r[{rn}]; let z{i:x} = u64::from(ld{b}(b, e{i:x})).wrapping_mul(0x{rep:x});"
            );
            for k in 0..regs {
                let _ = write!(out, " c.d[{}] = z{i:x};", d + k);
            }
            out.push_str(&element_writeback(i, rn, rm, b / 8));
            Some(out)
        }
        _ => None,
    }
}

/// What multiplying an element by repeats it in every lane.
fn replicator(bits: u32) -> u64 {
    match bits {
        8 => 0x0101_0101_0101_0101,
        16 => 0x0001_0001_0001_0001,
        _ => 0x0000_0001_0000_0001,
    }
}

/// The base update of an element load or store: none for rm = 15, the transfer size for 13,
/// else the register.
fn element_writeback(i: u32, rn: u8, rm: u8, total: u32) -> String {
    match rm {
        15 => String::new(),
        13 => format!(" c.r[{rn}] = e{i:x}.wrapping_add({total});"),
        _ => format!(" c.r[{rn}] = e{i:x}.wrapping_add(c.r[{rm}]);"),
    }
}

/// The control-flow graph's order, dominators and structure.
struct Shape {
    /// Reverse postorder number of each reachable block.
    order: Vec<Option<usize>>,
    /// Children in the dominator tree.
    children: Vec<Vec<usize>>,
    /// Blocks with more than one forward edge into them.
    merge: Vec<bool>,
    /// Blocks with an edge back to them.
    header: Vec<bool>,
    reducible: bool,
}

fn targets(end: &End, out: &mut Vec<usize>) {
    match end {
        End::Go(b) => out.push(*b),
        End::If(_, a, b) => {
            targets(a, out);
            targets(b, out);
        }
        End::Switch(_, _, cases) => {
            let mut all = Vec::new();
            for c in cases {
                targets(c, &mut all);
            }
            // Two cases with one target are two edges: the target has to be a merge node.
            out.extend(all);
        }
        End::Leave(_) | End::Done => {}
    }
}

impl Shape {
    fn new(code: &[(String, End)], entry: usize) -> Self {
        let count = code.len();
        let edges: Vec<Vec<usize>> = code
            .iter()
            .map(|(_, end)| {
                let mut out = Vec::new();
                targets(end, &mut out);
                out
            })
            .collect();
        // Postorder by an explicit stack.
        let mut postorder = Vec::new();
        let mut seen = vec![false; count];
        let mut stack = vec![(entry, 0usize)];
        seen[entry] = true;
        while let Some((node, next)) = stack.pop() {
            if let Some(&to) = edges[node].get(next) {
                stack.push((node, next + 1));
                if !seen[to] {
                    seen[to] = true;
                    stack.push((to, 0));
                }
            } else {
                postorder.push(node);
            }
        }
        let mut order = vec![None; count];
        let rpo: Vec<usize> = postorder.into_iter().rev().collect();
        for (i, &node) in rpo.iter().enumerate() {
            order[node] = Some(i);
        }
        let mut predecessors = vec![Vec::new(); count];
        for &node in &rpo {
            for &to in &edges[node] {
                predecessors[to].push(node);
            }
        }
        // Immediate dominators (Cooper, Harvey, Kennedy).
        let number = |n: usize| order[n].expect("reachable");
        let mut idom: Vec<Option<usize>> = vec![None; count];
        idom[entry] = Some(entry);
        loop {
            let mut changed = false;
            for &node in rpo.iter().skip(1) {
                let mut new: Option<usize> = None;
                for &p in &predecessors[node] {
                    if idom[p].is_none() {
                        continue;
                    }
                    new = Some(match new {
                        None => p,
                        Some(mut a) => {
                            let mut b = p;
                            while a != b {
                                while number(a) > number(b) {
                                    a = idom[a].expect("processed");
                                }
                                while number(b) > number(a) {
                                    b = idom[b].expect("processed");
                                }
                            }
                            a
                        }
                    });
                }
                if idom[node] != new {
                    idom[node] = new;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let dominates = |a: usize, mut b: usize| loop {
            if a == b {
                return true;
            }
            if b == entry {
                return false;
            }
            b = idom[b].expect("reachable");
        };
        let mut children = vec![Vec::new(); count];
        for &node in rpo.iter().skip(1) {
            children[idom[node].expect("reachable")].push(node);
        }
        let mut merge = vec![false; count];
        let mut header = vec![false; count];
        let mut reducible = true;
        for &node in &rpo {
            let mut forward = 0;
            for &p in &predecessors[node] {
                if number(p) >= number(node) {
                    header[node] = true;
                    reducible &= dominates(node, p);
                } else {
                    forward += 1;
                }
            }
            merge[node] = forward > 1;
        }
        Self {
            order,
            children,
            merge,
            header,
            reducible,
        }
    }

    /// The code of `node` and everything it dominates.
    fn tree(&self, node: usize, code: &[(String, End)], e: &mut Emitter, out: &mut String) {
        if self.header[node] {
            let _ = writeln!(out, "'l{node}: loop {{");
        }
        // Merge points below this node follow it, each reached by breaking out of a block that
        // ends where it starts; the last in order has the outermost block.
        let mut merges: Vec<usize> = self.children[node]
            .iter()
            .copied()
            .filter(|&n| self.merge[n])
            .collect();
        merges.sort_by_key(|&n| std::cmp::Reverse(self.order[n]));
        for m in &merges {
            let _ = writeln!(out, "'b{m}: {{");
        }
        out.push_str(&code[node].0);
        self.end(node, &code[node].1, code, e, out);
        for &m in merges.iter().rev() {
            out.push_str("}\n");
            self.tree(m, code, e, out);
        }
        if self.header[node] {
            out.push_str("}\n");
        }
    }

    fn end(
        &self,
        from: usize,
        end: &End,
        code: &[(String, End)],
        e: &mut Emitter,
        out: &mut String,
    ) {
        match end {
            End::Go(to) => {
                let to = *to;
                if self.order[to] <= self.order[from] {
                    let _ = writeln!(out, "continue 'l{to};");
                } else if self.merge[to] {
                    let _ = writeln!(out, "break 'b{to};");
                } else {
                    self.tree(to, code, e, out);
                }
            }
            End::Leave(target) => {
                let text = e.leave(*target);
                out.push_str(&text);
            }
            End::If(cond, yes, no) => {
                let _ = writeln!(out, "if {cond} {{");
                self.end(from, yes, code, e, out);
                out.push_str("}\n");
                self.end(from, no, code, e, out);
            }
            End::Switch(reg, at, cases) => {
                let _ = writeln!(out, "match c.r[{reg}] {{");
                for (i, case) in cases.iter().enumerate() {
                    let _ = writeln!(out, "{i} => {{");
                    self.end(from, case, code, e, out);
                    out.push_str("}\n");
                }
                let _ = writeln!(out, "_ => trap(c, 0x{at:x}, 0),\n}}");
            }
            End::Done => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regenerates `crates/divax-rt/tests/neon_forms.rs`: every Advanced SIMD form `simd` writes
    /// as host vector code, checked against the runtime's NEON interpreter on random registers.
    /// `cargo test -p divax-codegen -- --ignored write_neon_form_tests`.
    #[test]
    #[ignore]
    fn write_neon_form_tests() {
        use neon::{Bin3::*, Long3::*, Misc2::*, ScOp::*, ShOp::*, Size::*};
        let sizes = [S8, S16, S32, S64];
        let mut ops: Vec<Neon> = Vec::new();
        let bin3 = [
            Vhadd, Vqadd, Vrhadd, Vhsub, Vqsub, Vcgt, Vcge, Vshl, Vrshl, Vmax, Vmin, Vabd, Vaba,
            Vadd, Vsub, Vtst, Vceq, Vmla, Vmls, Vmul, Vmulp, Vpmax, Vpmin, Vqdmulh, Vqrdmulh,
            Vpadd, Vand, Vbic, Vorr, Vorn, Veor, Vbsl, Vbit, Vbif, Vaddf, Vsubf, Vpaddf, Vabdf,
            Vmlaf, Vmlsf, Vmulf, Vceqf, Vcgef, Vcgtf, Vacgef, Vacgtf, Vmaxf, Vminf, Vpmaxf,
            Vpminf, Vrecpsf, Vrsqrtsf,
        ];
        for op in bin3 {
            for size in sizes {
                if format!("{op:?}").ends_with('f') && size != S32 {
                    continue;
                }
                for unsigned in [false, true] {
                    for q in [false, true] {
                        for (d, n, m) in [(0, 4, 8), (4, 4, 8), (8, 4, 8)] {
                            ops.push(Neon::Three { op, size, unsigned, q, d, n, m });
                        }
                    }
                }
            }
        }
        for op in [Vshr, Vsra, Vrshr, Vrsra, Vsri, VshlImm, Vsli, Vshrn, Vrshrn, Vshll] {
            for size in sizes {
                let b = size.bits() as u8;
                for unsigned in [false, true] {
                    for q in [false, true] {
                        for shift in [0, 1, b / 2, b - 1, b] {
                            ops.push(Neon::Shift { op, size, unsigned, q, d: 0, m: 4, shift });
                        }
                    }
                }
            }
        }
        for op in [Vaddl, Vaddw, Vsubl, Vsubw, Vabdl, Vmlal, Vmlsl, Vmull] {
            for size in [S8, S16, S32] {
                for unsigned in [false, true] {
                    ops.push(Neon::Long { op, size, unsigned, d: 0, n: 4, m: 6 });
                }
            }
        }
        for op in [ScMulf, ScMlaf, ScMlsf, ScMul] {
            for q in [false, true] {
                for index in [0, 1] {
                    ops.push(Neon::Scalar { op, size: S32, unsigned: false, q, d: 0, n: 4, m: 7, index });
                }
            }
        }
        let misc = [
            Vrev64, Vrev32, Vrev16, Vmvn, VcgtZf, VcgeZf, VceqZf, VcleZf, VcltZf, Vabs, Vneg,
            Vabsf, Vnegf, Vswp, Vtrn, Vuzp, Vzip, Vmovn, Vrecpef, VcvtFs, VcvtFu, VcvtSf, VcvtUf,
        ];
        for op in misc {
            for size in sizes {
                for q in [false, true] {
                    ops.push(Neon::Misc { op, size, unsigned: false, q, d: 0, m: 4 });
                }
            }
        }
        for q in [false, true] {
            for imm in [0u8, 1, 3, 7, 8, 15] {
                ops.push(Neon::Ext { q, d: 0, n: 4, m: 8, imm });
            }
        }
        let mut cases = String::new();
        for (i, op) in ops.iter().enumerate() {
            if let Some(text) = simd(op, i as u32) {
                cases.push_str(&format!(
                    "        ({op:?}, |c: &mut Cpu, b: *mut u8| unsafe {{ let _ = b; {text} }}),\n"
                ));
            }
        }
        let file = format!(
            "// @generated by divax-codegen's `write_neon_form_tests` — do not edit by hand.\n\
             //! Every NEON form the recompiler writes as host vector code, against the interpreter.\n\
             #![allow(unused_unsafe, clippy::all)]\n\
             use divax_rt::fast::*;\n\
             use divax_rt::neon::syntax::*;\n\
             use divax_rt::neon::Neon;\n\
             use divax_rt::Cpu;\n\n\
             mod common;\n\n\
             #[test]\n\
             fn host_vector_forms_match_the_interpreter() {{\n    \
             let cases: Vec<(Neon, fn(&mut Cpu, *mut u8))> = vec![\n{cases}    ];\n    \
             common::check_all(&cases);\n}}\n"
        );
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../divax-rt/tests/neon_forms.rs");
        std::fs::write(path, file).unwrap();
    }

    fn translate_words(
        words: &[(u32, u16)],
        entries: Vec<u32>,
        weak_entries: Vec<u32>,
    ) -> (Vec<Function>, Report) {
        let map: BTreeMap<u32, u16> = words.iter().copied().collect();
        let lo = words.first().map_or(0, |(a, _)| *a);
        let hi = words.last().map_or(0, |(a, _)| a + 2);
        let read = |a: u32| map.get(&a).copied();
        translate(&Module {
            read: &read,
            code: (lo, hi),
            constant_end: hi,
            patched: HashSet::new(),
            entries,
            weak_entries,
        })
    }

    #[test]
    fn weak_entry_inside_strong_function_does_not_split() {
        // 0x1000: subs r2, #16 (0x3a10); push {r0, lr} (0xb501); blo 0x1008 (0xd301); bx lr (0x4770); pop {r0, pc} (0xbd01)
        let words = [
            (0x1000, 0x3a10),
            (0x1002, 0xb501),
            (0x1004, 0xd301),
            (0x1006, 0x4770),
            (0x1008, 0xbd01),
        ];
        let (fns, report) = translate_words(&words, vec![0x1000], vec![0x1002]);
        assert_eq!(fns.len(), 1, "mid-function push must not split function");
        assert!(report.foreign_flags.is_empty());
        // Must compare c.r[2] >= 16 / < 16 directly or compute fc from subs, never reset fc = false.
        assert!(
            !fns[0].source.contains("let mut fc = false;"),
            "unexpected flag reset in {}",
            fns[0].source
        );
    }

    #[test]
    fn ldm_writeback_skips_base_when_in_reglist() {
        // ldmia r0!, {r0, r1} -> 0xc803; bx lr -> 0x4770
        let words = [(0x1000, 0xc803), (0x1002, 0x4770)];
        let (fns, _) = translate_words(&words, vec![0x1000], vec![]);
        assert_eq!(fns.len(), 1);
        assert!(
            !fns[0].source.contains("c.r[0] = e0.wrapping_add"),
            "LDM writeback overwrote base register in {}",
            fns[0].source
        );
    }

    #[test]
    fn overlapping_branch_ends_its_block() {
        // 0x1000: 4-byte nop.w (0xf3af 0x8000) overlapping a jump target at 0x1002: b 0x1006 (0xe000)
        // 0x1004: movs r0, #1 (0x2001) -> falls into 0x1006: bx lr (0x4770)
        // Plus 0x1008: b 0x1002 (0xe7fb) jumping to the overlapping branch at 0x1002.
        let words = [
            (0x1000, 0xf3af),
            (0x1002, 0x8000), // Wait: make 0x1002 a 2-byte `b 0x1006` = 0xe000!
            (0x1004, 0x2001),
            (0x1006, 0x4770),
        ];
        // Branch at 0x0ffe: b.n 0x1002 -> offset = (0x1002 - 0x1002)/2 = 0 -> 0xe000
        let mut all = vec![
            (0x0ff8, 0xd001),
            (0x0ffa, 0x4770),
            (0x0ffc, 0xf3af),
            (0x0ffe, 0xe000),
        ];
        // Wait: 0x0ffc..0x1000 is 4-byte insn whose second halfword 0x0ffe is `b 0x1002` (0xe000),
        // and 0x0ff8 `beq 0x0ffe` ((0x0ffe - 0x0ffc)/2 = 1 -> 0xd001).
        all.extend_from_slice(&words);
        let (fns, _) = translate_words(&all, vec![0x0ff8], vec![]);
        assert_eq!(fns.len(), 1);
    }

    #[test]
    fn tail_call_flushes_flags_to_cpsr_for_flag_reading_entry() {
        // 0x1000: cmp r0, #0 (0x2800); b.n 0x1004 (0xe7ff -> target 0x1004, tail call)
        // 0x1004: beq 0x100a (0xd001); movs r0, #1 (0x2001); bx lr (0x4770); movs r0, #2 (0x2002); bx lr (0x4770)
        // b.n 0x1004 at 0x1002: pc=0x1006, imm=(0x1004-0x1006)/2 = -1 -> 0xe7ff
        let words = [
            (0x1000, 0x2800),
            (0x1002, 0xe7ff),
            (0x1004, 0xd001),
            (0x1006, 0x2001),
            (0x1008, 0x4770),
            (0x100a, 0x2002),
            (0x100c, 0x4770),
        ];
        let (fns, _) = translate_words(&words, vec![0x1000, 0x1004], vec![]);
        assert_eq!(fns.len(), 2);
        let caller = fns.iter().find(|f| f.address == 0x1000).unwrap();
        assert!(
            caller
                .source
                .contains("c.cpsr = (c.cpsr & 0x0fff_ffff) | nzcv(fn_, fz, fc, fv);"),
            "tail call did not flush CPSR flags: {}",
            caller.source
        );
        assert!(
            caller.source.contains("fz = x0 == 0;"),
            "cmp before tail call did not set fz: {}",
            caller.source
        );
    }
}
