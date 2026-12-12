//! Finding every function in an executable.
//!
//! Recompiling means producing Rust for code the compiler has to be told about, so the first question
//! is always "what is a function?" — there is no symbol table to ask. This pass answers it by
//! starting from what the module itself declares (its exports, so `module_start` and friends),
//! walking every reachable instruction, following direct branches and calls, inspecting code
//! pointers in its image, walk every reachable instruction, follow direct branches, and then sweep
//! what nothing reached for the two patterns a compiler always leaves at a function's entry — a
//! `push {..., lr}` in Thumb and an `stmdb sp!, {..., lr}` in ARM.
//!
//! What cannot be recovered this way is reported rather than hidden: a call whose target is inside
//! the text but was never established as a function is exactly the gap the next pass has to explain,
//! and its count is the acceptance criterion for this stage.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use divax_loader::{Elf32, ModuleInfo, NidMap};

use crate::decode::{self, Flow};

/// How an entry was found, weakest last: a report distinguishes what the module declared from what a
/// guess produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// An exported function (or `module_start`).
    Export,
    /// The target of a `bl` or of a branch out of another function.
    Call,
    /// A code pointer found in the image.
    Pointer,
    /// A `push {..., lr}` nothing had reached.
    Prologue,
    /// A few instructions ending in `bx lr` right after another function: a leaf no prologue marks.
    Leaf,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Export => "export",
            Source::Call => "call",
            Source::Pointer => "pointer",
            Source::Prologue => "prologue",
            Source::Leaf => "leaf",
        }
    }
}

/// A discovered function.
#[derive(Debug, Clone)]
pub struct Function {
    pub entry: u32,
    pub thumb: bool,
    pub name: String,
    pub instructions: usize,
    pub bytes: usize,
    /// Contiguous byte ranges the body occupies, inclusive. Code the walk ran past — a jump table's
    /// entries, data between blocks — is not in them.
    pub ranges: Vec<(u32, u32)>,
    pub source: Source,
    /// Every instruction decoded and the walk ended at a return or a known stop.
    pub clean: bool,
}

/// A `bl`/`blx`, or a branch that leaves the function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Call {
    pub from: u32,
    pub target: u32,
    pub thumb: bool,
}

/// A call target inside the text that is neither a function nor an import stub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unresolved {
    pub target: u32,
    pub thumb: bool,
    pub callers: Vec<u32>,
}

/// An imported function with the name the NID database gives it.
#[derive(Debug, Clone)]
pub struct ImportedFunction {
    pub library: String,
    pub nid: u32,
    pub stub: u32,
    pub name: Option<String>,
    /// How many `bl`s in the code land on this stub.
    pub calls: usize,
}

/// The result of a discovery pass.
#[derive(Debug)]
pub struct Analysis {
    pub module: String,
    pub functions: Vec<Function>,
    pub calls: usize,
    pub calls_to_functions: usize,
    pub calls_to_imports: usize,
    pub calls_outside: usize,
    pub unresolved: Vec<Unresolved>,
    /// How many of those land inside a function someone else already claimed: a boundary is wrong
    /// there, not a function missing.
    pub unresolved_inside_bodies: usize,
    pub imports: Vec<ImportedFunction>,
    pub text_covered_bytes: usize,
    pub text_bytes: usize,
}

impl Analysis {
    pub fn thumb_functions(&self) -> usize {
        self.functions
            .iter()
            .filter(|function| function.thumb)
            .count()
    }

    pub fn arm_functions(&self) -> usize {
        self.functions
            .iter()
            .filter(|function| !function.thumb)
            .count()
    }

    pub fn functions_by_source(&self, source: Source) -> usize {
        self.functions
            .iter()
            .filter(|function| function.source == source)
            .count()
    }

    pub fn named_imports(&self) -> usize {
        self.imports
            .iter()
            .filter(|import| import.name.is_some())
            .count()
    }

    /// The function at an address, if one was discovered there.
    pub fn function_at(&self, address: u32) -> Option<&Function> {
        self.functions
            .binary_search_by_key(&(address & !1), |function| function.entry)
            .ok()
            .map(|index| &self.functions[index])
    }

    /// What a call target is, for a readable report.
    pub fn resolve(&self, target: u32) -> Option<&str> {
        let target = target & !1;
        if let Some(function) = self.function_at(target) {
            return Some(&function.name);
        }
        self.imports
            .iter()
            .find(|import| import.stub & !1 == target)
            .map(|import| import.name.as_deref().unwrap_or(&import.library))
    }
}

/// An entry address and whether it is Thumb code.
type Seed = (u32, bool);

/// The 16-bit immediate of a Thumb-2 `movw`/`movt` (`imm4:i:imm3:imm8`).
fn thumb_imm16(low: u16, high: u16) -> u32 {
    (u32::from(low & 0x000F) << 12)
        | (u32::from((low >> 10) & 1) << 11)
        | (u32::from((high >> 12) & 0x07) << 8)
        | u32::from(high & 0x00FF)
}

const MAX_FUNCTION_INSTRUCTIONS: usize = 65_536;

/// Run discovery over a loaded module.
pub fn analyze(elf: &Elf32, module: &ModuleInfo, nids: &NidMap) -> Analysis {
    let imports = |calls: &HashMap<u32, usize>| -> Vec<ImportedFunction> {
        module
            .import_stubs()
            .map(|(library, nid, stub)| ImportedFunction {
                library: library.to_owned(),
                nid,
                stub,
                name: nids.name(library, nid).map(str::to_owned),
                calls: calls.get(&(stub & !1)).copied().unwrap_or(0),
            })
            .collect()
    };

    let Some(text) = elf.text() else {
        return Analysis {
            module: module.name.clone(),
            functions: Vec::new(),
            calls: 0,
            calls_to_functions: 0,
            calls_to_imports: 0,
            calls_outside: 0,
            unresolved: Vec::new(),
            unresolved_inside_bodies: 0,
            imports: imports(&HashMap::new()),
            text_covered_bytes: 0,
            text_bytes: 0,
        };
    };

    let stubs: HashSet<u32> = module
        .import_stubs()
        .map(|(_, _, stub)| stub & !1)
        .collect();
    // The import stubs sit together, 16 bytes each, in ARM code the loader rewrites; nothing in
    // that block is a function of this module.
    let stub_area = match (stubs.iter().min(), stubs.iter().max()) {
        (Some(&lo), Some(&hi)) => (lo, hi.wrapping_add(16)),
        _ => (0, 0),
    };
    let mut discovery = Discovery {
        walker: Walker {
            elf,
            text,
            stub_area,
            covered: HashMap::new(),
            stubs: stubs.clone(),
            entries: HashSet::new(),
            calls: Vec::new(),
            pending: VecDeque::new(),
        },
        functions: BTreeMap::new(),
    };

    // 1. What the module declares, by name, plus every prologue in the text. Both are registered
    // before anything is walked: a walk stops at every registered entry, so a function cannot run
    // on into its neighbour. That is the whole difference between 15 000 merged bodies and one
    // entry per function.
    let mut seeds: Vec<(u32, bool, Source, Option<String>)> = Vec::new();
    for export in module.exported_functions() {
        let name = export.special_name().map(str::to_owned).or_else(|| {
            export
                .library
                .as_deref()
                .and_then(|library| nids.name(library, export.nid))
                .map(str::to_owned)
        });
        seeds.push((export.entry(), export.is_thumb(), Source::Export, name));
    }
    // A linear sweep of the text yields both kinds of seed before any body is claimed: every
    // prologue, and every direct call target. Registering call targets up front is what keeps a
    // function from swallowing the prologue-less leaves its neighbours call.
    let (prologues, callees, pointers) = discovery.walker.scan_seeds();
    for (entry, thumb) in prologues {
        seeds.push((entry, thumb, Source::Prologue, None));
    }
    for (entry, thumb) in callees {
        seeds.push((entry, thumb, Source::Call, None));
    }
    for (entry, thumb) in pointers {
        seeds.push((entry, thumb, Source::Pointer, None));
    }
    for (entry, _, _, _) in &seeds {
        discovery.walker.entries.insert(*entry);
    }
    seeds.sort_by_key(|(entry, _, _, _)| *entry);
    for (entry, thumb, source, name) in seeds {
        discovery.add(entry, thumb, source, name);
    }
    discovery.drain();

    // 2. Code pointers: the only way to reach callbacks and virtual methods. Weak evidence, so a
    // candidate must walk cleanly to a return or start with a real prologue.
    for (entry, thumb) in discovery.walker.pointer_candidates() {
        if discovery.walker.entries.contains(&entry)
            || discovery.walker.covered.contains_key(&entry)
        {
            continue;
        }
        if !discovery.walker.looks_like_function(entry, thumb) {
            continue;
        }
        discovery.add(entry, thumb, Source::Pointer, None);
        discovery.drain();
    }

    // Leaves: a short body ending in `bx lr` right where a function ends. Empty virtual methods and
    // `return 0` stubs are exactly this, and nothing but their position proves they exist. To a
    // fixpoint, not a fixed count: a leaf added in one round is the terminator the next leaf in a
    // stub pool is found after, and the drain can claim a neighbouring function (with its epilogue)
    // only after the leaf that calls it exists — two rounds miss the second-order neighbours.
    loop {
        let before = discovery.functions.len();
        let found = discovery.walker.uncovered_leaves();
        if found.is_empty() {
            break;
        }
        for (entry, thumb) in found {
            discovery.add(entry, thumb, Source::Leaf, None);
        }
        discovery.drain();
        if discovery.functions.len() == before {
            break;
        }
    }

    // 3. ARM prologues, but only where nothing is claimed: this game's text is Thumb throughout, and
    // an `stmdb sp!, {..., lr}` pattern inside a Thumb function is a coincidence, not an entry. System
    // modules written in ARM still get their entries this way.
    for _ in 0..2 {
        let found = discovery.walker.uncovered_arm_prologues();
        if found.is_empty() {
            break;
        }
        for (entry, thumb) in found {
            discovery.add(entry, thumb, Source::Prologue, None);
        }
        discovery.drain();
    }

    let Discovery { walker, functions } = discovery;
    let functions: Vec<Function> = functions.into_values().collect();
    let entries: HashSet<u32> = functions.iter().map(|function| function.entry).collect();

    let mut calls_to_functions = 0usize;
    let mut calls_to_imports = 0usize;
    let mut calls_outside = 0usize;
    let mut import_calls: HashMap<u32, usize> = HashMap::new();
    let mut unresolved: BTreeMap<u32, (bool, Vec<u32>)> = BTreeMap::new();
    for call in &walker.calls {
        let target = call.target & !1;
        if stubs.contains(&target) {
            calls_to_imports += 1;
            *import_calls.entry(target).or_default() += 1;
        } else if entries.contains(&target) {
            calls_to_functions += 1;
        } else if walker.in_text(target) {
            let entry = unresolved.entry(target).or_insert((call.thumb, Vec::new()));
            entry.1.push(call.from);
        } else {
            calls_outside += 1;
        }
    }

    let mut imports = imports(&import_calls);
    imports.sort_by(|a, b| b.calls.cmp(&a.calls).then(a.stub.cmp(&b.stub)));

    let mut bodies: Vec<(u32, u32)> = functions
        .iter()
        .flat_map(|function| function.ranges.iter().copied())
        .collect();
    bodies.sort_unstable();
    let inside_a_body = |target: u32| -> bool {
        bodies
            .iter()
            .any(|(start, end)| *start <= target && target <= *end)
    };
    let unresolved_inside_bodies = unresolved
        .keys()
        .filter(|target| inside_a_body(**target))
        .count();

    let unresolved: Vec<Unresolved> = unresolved
        .into_iter()
        .map(|(target, (thumb, mut callers))| {
            callers.sort_unstable();
            callers.dedup();
            Unresolved {
                target,
                thumb,
                callers,
            }
        })
        .collect();

    Analysis {
        module: module.name.clone(),
        functions,
        calls: walker.calls.len(),
        calls_to_functions,
        calls_to_imports,
        calls_outside,
        unresolved,
        unresolved_inside_bodies,
        imports,
        text_covered_bytes: walker.covered.values().map(|size| usize::from(*size)).sum(),
        // Coverage is measured against the code, not the read-only data after the stub block.
        text_bytes: (if walker.stub_area.1 > walker.stub_area.0 {
            text.1.min(walker.stub_area.0)
        } else {
            text.1
        } - text.0) as usize,
    }
}

/// A body's instructions as sorted, inclusive byte ranges.
fn contiguous_ranges(body: &HashMap<u32, u8>) -> Vec<(u32, u32)> {
    let mut instructions: Vec<(u32, u8)> = body.iter().map(|(a, s)| (*a, *s)).collect();
    instructions.sort_unstable();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for (address, size) in instructions {
        let end = address.wrapping_add(u32::from(size) - 1);
        match ranges.last_mut() {
            Some((_, last)) if *last + 1 == address => *last = end,
            _ => ranges.push((address, end)),
        }
    }
    ranges
}

/// The walker plus the functions found so far, so a newly walked function can enqueue its callees.
struct Discovery<'a> {
    walker: Walker<'a>,
    functions: BTreeMap<u32, Function>,
}

impl Discovery<'_> {
    fn add(&mut self, entry: u32, thumb: bool, source: Source, name: Option<String>) {
        if self.functions.contains_key(&entry) || !self.walker.in_text(entry) {
            return;
        }
        // ARM code is word aligned; an ARM entry anywhere else is data.
        if !thumb && entry & 3 != 0 {
            return;
        }
        // A call target can sit inside the body of a function that was walked before it became a
        // seed: the earlier walk simply did not know to stop there. Walking it again, past code
        // another body claims, recovers it — the boundary that was wrong is the other one's.
        let Some(walked) = self.walker.walk(entry, thumb) else {
            return;
        };
        // A call target or a code pointer is weak evidence: data that decodes as code walks off the
        // end of the text without ever returning. Only a clean walk, or a real prologue, is a function.
        let accepted = match source {
            Source::Export | Source::Leaf => true,
            // An ARM prologue is a byte pattern inside a Thumb game's code as often as a real entry:
            // it has to decode cleanly to count.
            Source::Prologue => thumb || walked.clean,
            // A `bl` is the strongest evidence there is short of an export, so a handful of
            // decodable instructions is enough; a lone code pointer has to play by stricter rules.
            Source::Call => {
                walked.clean
                    || walked.body.len() >= 4
                    || self.walker.starts_with_prologue(entry, thumb)
            }
            Source::Pointer => walked.clean || self.walker.starts_with_prologue(entry, thumb),
        };
        if !accepted {
            return;
        }
        let bytes = walked.body.values().map(|size| usize::from(*size)).sum();
        let instructions = walked.body.len();
        let ranges = contiguous_ranges(&walked.body);
        for (address, size) in walked.body {
            self.walker.covered.insert(address, size);
        }
        self.walker.entries.insert(entry);
        self.walker.calls.extend(walked.calls.iter().copied());
        for call in walked.calls {
            let target = call.target & !1;
            if self.walker.in_text(target)
                && !self.walker.stubs.contains(&target)
                && !self.walker.entries.contains(&target)
            {
                self.walker.pending.push_back((target, call.thumb));
            }
        }
        self.functions.insert(
            entry,
            Function {
                entry,
                thumb,
                name: name.unwrap_or_else(|| format!("FUN_{entry:08x}")),
                instructions,
                bytes,
                ranges,
                source,
                clean: walked.clean,
            },
        );
    }

    /// Walk every callee discovered so far, and whatever those reach in turn.
    fn drain(&mut self) {
        while let Some((target, thumb)) = self.walker.pending.pop_front() {
            if self.functions.contains_key(&target) || self.walker.covered.contains_key(&target) {
                continue;
            }
            self.add(target, thumb, Source::Call, None);
        }
    }
}

struct Walked {
    body: HashMap<u32, u8>,
    calls: Vec<Call>,
    clean: bool,
}

struct Walker<'a> {
    elf: &'a Elf32,
    text: (u32, u32),
    /// `[first stub, last stub + 16)`: treated as outside the text.
    stub_area: (u32, u32),
    covered: HashMap<u32, u8>,
    stubs: HashSet<u32>,
    entries: HashSet<u32>,
    calls: Vec<Call>,
    /// Callees waiting to be walked. First in, first out, so a function reached earlier claims its
    /// own code before a later candidate can walk through it.
    pending: VecDeque<(u32, bool)>,
}

impl Walker<'_> {
    /// Inside the code: the text segment up to the import stub block. A Vita executable's first
    /// segment is `.text`, then `.sceStub.text`, then the read-only data sections, so the stubs
    /// mark where code ends; what follows them is data (in this game 700 KB that decodes as Thumb
    /// and that real code never calls into). Calls to a stub are recognised by address before this
    /// is asked.
    fn in_text(&self, address: u32) -> bool {
        let end = if self.stub_area.1 > self.stub_area.0 {
            self.text.1.min(self.stub_area.0)
        } else {
            self.text.1
        };
        self.text.0 <= address && address < end
    }

    fn decode_at(&self, address: u32, thumb: bool) -> Option<decode::Decoded> {
        if thumb {
            let low = self.elf.u16(address)?;
            let high = if low >= 0xE800 {
                self.elf.u16(address.wrapping_add(2))?
            } else {
                0
            };
            Some(decode::thumb(low, high, address))
        } else {
            Some(decode::arm(self.elf.u32(address)?, address))
        }
    }

    fn is_undefined(&self, address: u32, thumb: bool) -> bool {
        if thumb {
            matches!(self.elf.u16(address), Some(0xDE00..=0xDEFF))
        } else {
            self.elf
                .u32(address)
                .is_some_and(|word| word & 0x0FF0_00F0 == 0x07F0_00F0)
        }
    }

    fn walk(&self, entry: u32, thumb: bool) -> Option<Walked> {
        if !self.in_text(entry) {
            return None;
        }
        let mut body: HashMap<u32, u8> = HashMap::new();
        let mut calls = Vec::new();
        let mut queue = vec![entry];
        let mut clean = true;
        let mut terminated = false;

        while let Some(start) = queue.pop() {
            let mut address = start;
            let mut steps = 0usize;
            loop {
                if steps >= MAX_FUNCTION_INSTRUCTIONS {
                    clean = false;
                    break;
                }
                if !self.in_text(address) || body.contains_key(&address) {
                    break;
                }
                // Running into another function — one already walked, or a registered entry — is a
                // boundary, not a failed decode: that is where this function ends.
                if address != entry && self.entries.contains(&address) {
                    terminated = true;
                    break;
                }
                let Some(decoded) = self.decode_at(address, thumb) else {
                    clean = false;
                    break;
                };
                if self.is_undefined(address, thumb) {
                    clean = false;
                }
                body.insert(address, decoded.size);
                steps += 1;
                let next = address.wrapping_add(u32::from(decoded.size));
                match decoded.flow {
                    Flow::Next => address = next,
                    Flow::Call { target, arm } => {
                        calls.push(Call {
                            from: address,
                            target,
                            thumb: !arm,
                        });
                        address = next;
                    }
                    Flow::Branch {
                        target,
                        conditional,
                    } => {
                        let known = self.entries.contains(&(target & !1))
                            || self.stubs.contains(&(target & !1));
                        if known {
                            calls.push(Call {
                                from: address,
                                target,
                                thumb: target & 1 == 1,
                            });
                        } else if self.in_text(target) && (thumb || target & 3 == 0) {
                            // Thumb targets are halfword aligned; only ARM needs word alignment.
                            // (This used to demand word alignment for both, which dropped every
                            // Thumb branch target at an odd halfword: half the code went unwalked.)
                            queue.push(target);
                        }
                        if !conditional {
                            break;
                        }
                        address = next;
                    }
                    Flow::Return => {
                        terminated = true;
                        break;
                    }
                    Flow::Table { base, entry_size } => {
                        // Without a bound the entries run into whatever follows the table, so an
                        // unbounded table is left as an ending, like any other indirect branch.
                        if let Some(bound) = self.table_bound(&body, address) {
                            for target in self.table_targets(base, entry_size, bound) {
                                queue.push(target);
                            }
                        }
                        terminated = true;
                        break;
                    }
                    Flow::Stop => {
                        if !self.is_undefined(address, thumb) {
                            terminated = true; // a jump table or an indirect branch: a real ending
                        }
                        break;
                    }
                }
            }
        }

        if body.is_empty() {
            return None;
        }
        Some(Walked {
            body,
            calls,
            clean: clean && terminated,
        })
    }

    /// A candidate from a pointer must still look like code: it has to walk cleanly, all the way to
    /// a return. A lone `bx lr` is a real function — an empty virtual method is exactly that — so one
    /// instruction is enough.
    fn looks_like_function(&self, entry: u32, thumb: bool) -> bool {
        let probe = Walker {
            elf: self.elf,
            text: self.text,
            stub_area: self.stub_area,
            covered: HashMap::new(),
            stubs: HashSet::new(),
            entries: HashSet::new(),
            calls: Vec::new(),
            pending: VecDeque::new(),
        };
        match probe.walk(entry, thumb) {
            Some(walked) => walked.clean,
            None => false,
        }
    }

    fn starts_with_prologue(&self, address: u32, thumb: bool) -> bool {
        if thumb {
            match self.elf.u16(address) {
                Some(low) if low & 0xFF00 == 0xB500 => true,
                Some(0xE92D) => self
                    .elf
                    .u16(address.wrapping_add(2))
                    .is_some_and(|high| high & 0x4000 != 0),
                _ => false,
            }
        } else {
            self.elf
                .u32(address)
                .is_some_and(|word| word & 0xFFFF_4000 == 0xE92D_4000)
        }
    }

    /// A linear sweep for both kinds of seed: prologues, and direct call targets.
    ///
    /// This is the one place that decodes the whole text instead of following control flow, and it
    /// has to: a leaf function often starts with no prologue at all, so the only evidence it exists
    /// is that something calls it. Decoding data as code here costs a few spurious candidates, and
    /// each of those still has to survive its own walk before it becomes a function.
    fn scan_seeds(&self) -> (Vec<Seed>, Vec<Seed>, Vec<Seed>) {
        let mut prologues: Vec<Seed> = Vec::new();
        let mut callees: HashSet<Seed> = HashSet::new();
        let mut pointers: HashSet<Seed> = HashSet::new();
        let (start, end) = self.text;
        let mut address = start;
        while address + 4 <= end {
            if self.starts_with_prologue(address, true) {
                prologues.push((address, true));
            }
            if let Some(decode::Decoded {
                flow: Flow::Call { target, arm },
                ..
            }) = self.decode_at(address, true)
            {
                let target = target & !1;
                // Only Thumb `bl` targets: this sweep decodes at every halfword offset, so a
                // misaligned pair can spell a `blx` that no real instruction boundary has.
                if !arm && self.in_text(target) && !self.stubs.contains(&target) {
                    callees.insert((target, true));
                }
            }
            // A `movw`/`movt` pair building an address: how compilers materialise a function pointer
            // that never appears as a word in the image.
            if let (Some(first), Some(second), Some(third), Some(fourth)) = (
                self.elf.u16(address),
                self.elf.u16(address.wrapping_add(2)),
                self.elf.u16(address.wrapping_add(4)),
                self.elf.u16(address.wrapping_add(6)),
            ) && first & 0xFBF0 == 0xF240
                && third & 0xFBF0 == 0xF2C0
                && (second >> 8) & 0x0F == (fourth >> 8) & 0x0F
            {
                let value = thumb_imm16(first, second) | (thumb_imm16(third, fourth) << 16);
                let target = value & !1;
                if value & 1 == 1 && self.in_text(target) && !self.stubs.contains(&target) {
                    pointers.insert((target, true));
                }
            }
            address += 2;
        }
        prologues.sort_unstable();
        prologues.dedup();
        let mut callees: Vec<Seed> = callees.into_iter().collect();
        callees.sort_unstable();
        let mut pointers: Vec<Seed> = pointers.into_iter().collect();
        pointers.sort_unstable();
        (prologues, callees, pointers)
    }

    /// A leaf right after a covered instruction that ends a function: a `bx lr` / `pop {pc}`, or a
    /// short body that walks cleanly to a return (a comparator has no prologue and no caller in the
    /// image). Only its position is evidence, so the instruction before it has to be a terminator
    /// that a body already claims.
    fn uncovered_leaves(&self) -> Vec<Seed> {
        let mut found = Vec::new();
        let (start, end) = self.text;
        let mut address = start + (start & 1);
        while address + 2 <= end {
            if !self.covered.contains_key(&address)
                && !self.entries.contains(&address)
                && let Some(low) = self.elf.u16(address)
            {
                let high = if low >= 0xE800 {
                    self.elf.u16(address.wrapping_add(2)).unwrap_or(0)
                } else {
                    0
                };
                let returns = matches!(decode::thumb(low, high, address).flow, Flow::Return);
                if returns && self.ends_before(address) {
                    found.push((address, true));
                } else if self.terminator_before(address) == Some(Flow::Return)
                    && let Some(walked) = self.walk(address, true)
                    && walked.clean
                    && (2..=32).contains(&walked.body.len())
                    && self.leaf_body(&walked)
                {
                    // A leaf with a body, not just `bx lr`: a qsort comparator is the type specimen
                    // (`ldr r0,[r0]` ×2, `subs`, `bx lr` right after the previous function's pop).
                    // Nothing calls it directly and no word in the image holds its address, so this
                    // position — a short, contiguous, uncovered body ending in a return, starting
                    // where a covered return ends — is the only evidence it exists. The constraints
                    // keep switch case blocks (which branch into a covered continuation) and literal
                    // pools (which walk into the next entry and stop there) from qualifying.
                    found.push((address, true));
                }
            }
            address += 2;
        }
        found
    }

    /// The targets a `tbb`/`tbh` table can reach: forward offsets from the table's own base, until
    /// one leaves the text or points back behind the table.
    fn table_targets(&self, base: u32, entry_size: u8, bound: usize) -> Vec<u32> {
        let mut targets = Vec::new();
        let table_end = base.wrapping_add(bound as u32 * u32::from(entry_size));
        for index in 0..bound as u32 {
            let at = base.wrapping_add(index * u32::from(entry_size));
            let offset = match entry_size {
                1 => self.elf.u8(at).map(u32::from),
                _ => self.elf.u16(at).map(u32::from),
            };
            let Some(offset) = offset else { break };
            let target = base.wrapping_add(2 * offset);
            // Case code follows the table; anything pointing back into it is a misread entry.
            if target < table_end || !self.in_text(target) {
                break;
            }
            targets.push(target);
        }
        targets
    }

    /// How many entries the table holds: the `cmp rN, #imm` right before the dispatch, or a small
    /// default when the bound is not in this block.
    fn table_bound(&self, body: &HashMap<u32, u8>, dispatch: u32) -> Option<usize> {
        let mut address = dispatch;
        for _ in 0..16 {
            // The instruction that ends here, if the body holds it: Thumb has only two sizes.
            let previous = [2u8, 4].into_iter().find_map(|size| {
                let at = address.checked_sub(u32::from(size))?;
                (body.get(&at) == Some(&size)).then_some(at)
            })?;
            address = previous;
            let low = self.elf.u16(address)?;
            // Thumb `cmp rN, #imm8`.
            if low & 0xF800 == 0x2800 {
                return Some(usize::from(u8::try_from(low & 0x00FF).ok()?) + 1);
            }
        }
        None
    }

    /// Whether a covered instruction that ends a function ends exactly at `address`.
    fn ends_before(&self, address: u32) -> bool {
        matches!(
            self.terminator_before(address),
            Some(
                Flow::Return
                    | Flow::Stop
                    | Flow::Branch {
                        conditional: false,
                        ..
                    }
            )
        )
    }

    /// The flow of the covered instruction ending exactly at `address`, if there is one. The
    /// terminator may be a 16-bit instruction ending at `address` or a 32-bit one (`pop.w {…, pc}`)
    /// starting four bytes before it.
    fn terminator_before(&self, address: u32) -> Option<Flow> {
        let previous = [2u32, 4].into_iter().find_map(|size| {
            let at = address.wrapping_sub(size);
            self.covered.contains_key(&at).then_some(at)
        })?;
        let low = self.elf.u16(previous).unwrap_or(0);
        let high = if low >= 0xE800 {
            self.elf.u16(previous.wrapping_add(2)).unwrap_or(0)
        } else {
            0
        };
        let prev = decode::thumb(low, high, previous);
        (previous + u32::from(prev.size) == address).then_some(prev.flow)
    }

    /// Whether a walked body looks like a whole leaf function standing in an uncovered gap: one
    /// contiguous range, nothing in it already claimed, every call/branch target inside it or a
    /// known entry, and its last instruction a return.
    fn leaf_body(&self, walked: &Walked) -> bool {
        let mut addresses: Vec<u32> = walked.body.keys().copied().collect();
        addresses.sort_unstable();
        let Some(&last) = addresses.last() else {
            return false;
        };
        let contiguous = addresses.windows(2).all(|pair| {
            pair[0] + u32::from(walked.body[&pair[0]]) == pair[1]
        });
        let low = self.elf.u16(last).unwrap_or(0);
        let high = if low >= 0xE800 {
            self.elf.u16(last.wrapping_add(2)).unwrap_or(0)
        } else {
            0
        };
        contiguous
            && !walked.body.keys().any(|at| self.covered.contains_key(at))
            && matches!(decode::thumb(low, high, last).flow, Flow::Return)
            && walked.calls.iter().all(|call| {
                let target = call.target & !1;
                self.entries.contains(&target)
                    || self.stubs.contains(&target)
                    || walked.body.contains_key(&target)
            })
    }

    /// `stmdb sp!, {..., lr }` at 4-aligned addresses no function covers: ARM entries.
    fn uncovered_arm_prologues(&self) -> Vec<Seed> {
        let mut found = Vec::new();
        let (start, end) = self.text;
        let mut address = start + (4 - start % 4) % 4;
        while address + 4 <= end {
            // `0x4770 0xE92D` reads as the ARM word `push {..., lr}` but is a Thumb `bx lr` ending
            // one function and the `push.w` starting the next: an ARM candidate with a Thumb
            // prologue two bytes in is that straddle, not an ARM function.
            if self.in_text(address)
                && !self.covered.contains_key(&address)
                && !self.entries.contains(&address)
                && self.starts_with_prologue(address, false)
                && !self.starts_with_prologue(address.wrapping_add(2), true)
            {
                found.push((address, false));
            }
            address += 4;
        }
        found
    }

    /// Aligned words anywhere in the image that point into the text with the Thumb bit set.
    fn pointer_candidates(&self) -> Vec<(u32, bool)> {
        let mut found = HashSet::new();
        for segment in self.elf.loads() {
            let mut offset = 0usize;
            while offset + 4 <= segment.filesz {
                let address = segment.vaddr.wrapping_add(offset as u32);
                if let Some(word) = self.elf.u32(address)
                    && word & 1 == 1
                {
                    let target = word & !1;
                    if self.in_text(target) && !self.stubs.contains(&target) {
                        found.insert(target);
                    }
                }
                offset += 4;
            }
        }
        let mut found: Vec<(u32, bool)> = found.into_iter().map(|entry| (entry, true)).collect();
        found.sort_unstable();
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT_OFFSET: usize = 0x100;
    const DATA_OFFSET: usize = 0x300;
    const TEXT_BASE: u32 = 0x8100_0000;
    const DATA_BASE: u32 = 0x8140_0000;

    /// A two-segment ELF carrying one code sequence, one export and one import.
    fn synthetic() -> Vec<u8> {
        let mut bytes = vec![0u8; 0x500];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 1;
        bytes[5] = 1;
        bytes[18..20].copy_from_slice(&40u16.to_le_bytes());
        // e_entry: the module info lives in segment 1 (the data segment) at offset 0.
        bytes[24..28].copy_from_slice(&0x4000_0000u32.to_le_bytes());
        bytes[28..32].copy_from_slice(&0x34u32.to_le_bytes());
        bytes[40..42].copy_from_slice(&0x34u16.to_le_bytes());
        bytes[42..44].copy_from_slice(&0x20u16.to_le_bytes());
        bytes[44..46].copy_from_slice(&2u16.to_le_bytes());
        for (index, (offset, base, size)) in [
            (TEXT_OFFSET, TEXT_BASE, 0x200usize),
            (DATA_OFFSET, DATA_BASE, 0x200),
        ]
        .into_iter()
        .enumerate()
        {
            let at = 0x34 + index * 0x20;
            bytes[at..at + 4].copy_from_slice(&1u32.to_le_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&(offset as u32).to_le_bytes());
            bytes[at + 8..at + 12].copy_from_slice(&base.to_le_bytes());
            bytes[at + 16..at + 20].copy_from_slice(&(size as u32).to_le_bytes());
            bytes[at + 20..at + 24].copy_from_slice(&(size as u32).to_le_bytes());
            bytes[at + 24..at + 28].copy_from_slice(&5u32.to_le_bytes());
        }

        // module_start at 0x8100_0100: push {lr}; bl f; bl stub; pop {pc}
        let code: &[(usize, u16)] = &[
            (0x100, 0xB500),
            (0x102, 0xF000),
            (0x104, 0xF80D), // bl +0x1a -> 0x8100_0120
            (0x106, 0xF000),
            (0x108, 0xF873), // bl +0xe6 -> 0x8100_01F2 (the stub)
            (0x10A, 0xBD00), // pop {pc}
        ];
        for (offset, halfword) in code {
            bytes[TEXT_OFFSET + offset..TEXT_OFFSET + offset + 2]
                .copy_from_slice(&halfword.to_le_bytes());
        }
        // f at 0x8100_0120: bx lr
        bytes[TEXT_OFFSET + 0x120..TEXT_OFFSET + 0x122].copy_from_slice(&0x4770u16.to_le_bytes());

        let put = |bytes: &mut Vec<u8>, at: usize, value: u32| {
            bytes[DATA_OFFSET + at..DATA_OFFSET + at + 4].copy_from_slice(&value.to_le_bytes());
        };
        // module info
        bytes[DATA_OFFSET + 4..DATA_OFFSET + 14].copy_from_slice(b"divax_test");
        put(&mut bytes, 0x24, 0x40); // export table
        put(&mut bytes, 0x28, 0x60);
        put(&mut bytes, 0x2C, 0x60); // import table
        put(&mut bytes, 0x30, 0x94);
        // export entry (0x20 bytes) at 0x40
        bytes[DATA_OFFSET + 0x40..DATA_OFFSET + 0x42].copy_from_slice(&0x20u16.to_le_bytes());
        bytes[DATA_OFFSET + 0x46..DATA_OFFSET + 0x48].copy_from_slice(&1u16.to_le_bytes());
        put(&mut bytes, 0x54, DATA_BASE | 0xE0); // library name
        put(&mut bytes, 0x58, DATA_BASE | 0xC0); // NID table
        put(&mut bytes, 0x5C, DATA_BASE | 0xC8); // entry table
        // import entry (0x34 bytes) at 0x60
        bytes[DATA_OFFSET + 0x60..DATA_OFFSET + 0x62].copy_from_slice(&0x34u16.to_le_bytes());
        bytes[DATA_OFFSET + 0x66..DATA_OFFSET + 0x68].copy_from_slice(&1u16.to_le_bytes());
        put(&mut bytes, 0x70, 0xCAE9_ACE6); // library NID
        put(&mut bytes, 0x74, DATA_BASE | 0xE8); // library name
        put(&mut bytes, 0x7C, DATA_BASE | 0xD0); // function NIDs
        put(&mut bytes, 0x80, DATA_BASE | 0xD8); // stubs
        // tables and strings
        put(&mut bytes, 0xC0, 0x935C_D196);
        put(&mut bytes, 0xC8, TEXT_BASE | 0x101);
        put(&mut bytes, 0xD0, 0x6E1E_4D72);
        put(&mut bytes, 0xD8, TEXT_BASE | 0x1F0);
        bytes[DATA_OFFSET + 0xE0..DATA_OFFSET + 0xE8].copy_from_slice(b"testlib\0");
        bytes[DATA_OFFSET + 0xE8..DATA_OFFSET + 0xFB].copy_from_slice(b"SceKernelThreadMgr\0");
        bytes
    }

    fn setup() -> (Elf32, ModuleInfo, NidMap) {
        let elf = Elf32::parse(synthetic()).expect("ELF");
        let module = ModuleInfo::read(&elf).expect("module info");
        let nids = NidMap::parse("SceKernelThreadMgr\t6E1E4D72\tsceKernelCreateThread\n");
        (elf, module, nids)
    }

    #[test]
    fn reads_the_module_and_its_tables() {
        let (_, module, _) = setup();
        assert_eq!(module.name, "divax_test");
        assert_eq!(module.exports.len(), 1);
        assert_eq!(module.exports[0].nid, 0x935C_D196);
        assert!(module.exports[0].is_thumb());
        assert_eq!(module.imports.len(), 1);
        assert_eq!(module.imports[0].library, "SceKernelThreadMgr");
        assert_eq!(module.imports[0].functions[0].nid, 0x6E1E_4D72);
        assert_eq!(module.imports[0].functions[0].stub, TEXT_BASE | 0x1F0);
    }

    #[test]
    fn discovers_module_start_its_callee_and_the_import_call() {
        let (elf, module, nids) = setup();
        let analysis = analyze(&elf, &module, &nids);
        let names: Vec<&str> = analysis.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["module_start", "FUN_81000120"]);
        assert!(analysis.functions.iter().all(|function| function.thumb));
        assert_eq!(
            analysis.calls, 2,
            "two bl: one to a function, one to a stub"
        );
        assert_eq!(analysis.calls_to_functions, 1);
        assert_eq!(analysis.calls_to_imports, 1);
        assert!(analysis.unresolved.is_empty());
        assert_eq!(analysis.imports[0].calls, 1);
        assert_eq!(
            analysis.imports[0].name.as_deref(),
            Some("sceKernelCreateThread")
        );
        assert_eq!(analysis.functions_by_source(Source::Export), 1);
        assert_eq!(analysis.functions_by_source(Source::Call), 1);
        assert!(analysis.text_covered_bytes > 0);
        assert_eq!(analysis.resolve(TEXT_BASE | 0x120), Some("FUN_81000120"));
    }

    #[test]
    fn reports_a_call_the_walk_cannot_confirm() {
        let mut bytes = synthetic();
        // Redirect the second `bl` at 0x8100_0106 to 0x8100_01EE: one instruction, then the code
        // ends at the stub block (0x8100_01F0). Nothing there is a function.
        bytes[TEXT_OFFSET + 0x106..TEXT_OFFSET + 0x108].copy_from_slice(&0xF000u16.to_le_bytes());
        bytes[TEXT_OFFSET + 0x108..TEXT_OFFSET + 0x10A].copy_from_slice(&0xF872u16.to_le_bytes());
        let elf = Elf32::parse(bytes).expect("ELF");
        let module = ModuleInfo::read(&elf).expect("module info");
        let analysis = analyze(&elf, &module, &NidMap::parse(""));
        let targets: Vec<u32> = analysis
            .unresolved
            .iter()
            .map(|entry| entry.target)
            .collect();
        assert_eq!(targets, vec![TEXT_BASE | 0x1EE]);
        assert_eq!(analysis.unresolved[0].callers, vec![TEXT_BASE | 0x106]);
        assert_eq!(analysis.calls_outside, 0);
    }

    #[test]
    fn follows_a_jump_table_bounded_by_its_cmp() {
        let mut bytes = synthetic();
        // f at 0x8100_0120: push {r4, lr}; cmp r0, #1; tbb [pc, r0] at 0x124, so the table sits at
        // 0x128 with two byte offsets: case 0 at 0x12C, case 1 at 0x130, both `bx lr`.
        let code: &[(usize, u16)] = &[
            (0x120, 0xB510),
            (0x122, 0x2801),
            (0x124, 0xE8DF),
            (0x126, 0xF000),
            (0x128, 0x0402), // byte offsets 2 and 4: cases at 0x12C and 0x130
            (0x12C, 0x4770),
            (0x130, 0x4770),
        ];
        for (offset, halfword) in code {
            bytes[TEXT_OFFSET + offset..TEXT_OFFSET + offset + 2]
                .copy_from_slice(&halfword.to_le_bytes());
        }
        let elf = Elf32::parse(bytes).expect("ELF");
        let module = ModuleInfo::read(&elf).expect("module info");
        let analysis = analyze(&elf, &module, &NidMap::parse(""));
        let function = analysis
            .functions
            .iter()
            .find(|function| function.entry == TEXT_BASE | 0x120)
            .expect("f");
        assert_eq!(
            function.ranges,
            vec![
                (TEXT_BASE | 0x120, TEXT_BASE | 0x127),
                (TEXT_BASE | 0x12C, TEXT_BASE | 0x12D),
                (TEXT_BASE | 0x130, TEXT_BASE | 0x131),
            ],
            "both arms of the switch table must be in the body"
        );
    }
}
