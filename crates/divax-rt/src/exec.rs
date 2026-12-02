//! Running recompiled code: the function table, calls between guest functions, imports, and the
//! ways a run stops.
//!
//! Generated code is one Rust function per guest function. Calls to a function in the same module
//! are direct Rust calls; everything else — calls through registers, tail calls, calls into another
//! generated module — goes through [`call`], which looks the address up in the installed
//! [`Program`]. A call to an import stub runs the high-level (HLE) handler registered for the
//! import's NID instead.
//!
//! Guest returns are Rust returns: a function leaves with r15 holding where it returned to, and the
//! caller checks that this is the instruction after its call. Anything that cannot continue —
//! an untranslated instruction, a guest memory fault, a jump to an address with no code, an import
//! with no handler — stops the guest thread with a [`Stop`] value carried by an unwind, which
//! [`run`] catches. Nothing else in the process is affected.

use crate::{Cpu, GuestMemory};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::OnceLock;

/// A recompiled guest function.
pub type GuestFn = unsafe fn(&mut Cpu, &mut GuestMemory);

/// An HLE implementation of an imported function. It reads its arguments from the registers and
/// stack like the real one, writes results to r0/r1, and returns; the return to the guest caller
/// is done for it.
pub type Hle = fn(&mut Cpu, &mut GuestMemory);

/// Why a guest thread stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// Generated code reached an instruction with no translation.
    Untranslated { at: u32, word: u32 },
    /// A load or store outside guest memory, or misaligned where that faults.
    Fault { at: u32, addr: u32 },
    /// Control went to an address with no code; `from` is the return address the caller set.
    UnknownTarget { target: u32, from: u32 },
    /// A callee came back somewhere other than the instruction after the call (longjmp, a
    /// corrupted return address).
    UnexpectedReturn { expected: u32, got: u32 },
    /// An import stub was called whose NID has no HLE handler yet.
    MissingImport { stub: u32, nid: u32, name: String },
    /// The guest asked to exit (sceKernelExitProcess and friends).
    Exit { code: u32 },
    /// The current guest thread ended itself (sceKernelExitDeleteThread).
    ThreadExit { status: u32 },
    /// The interpreter's instruction limit was reached; `stack` is the chain of function entries
    /// being interpreted, outermost first.
    Limit { at: u32, stack: Vec<u32> },
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stop::Untranslated { at, word } => {
                write!(f, "çevrilmemiş komut 0x{word:08x}, adres 0x{at:08x}")
            }
            Stop::Fault { at, addr } => {
                write!(f, "bellek hatası: adres 0x{addr:08x} (pc 0x{at:08x})")
            }
            Stop::UnknownTarget { target, from } => write!(
                f,
                "kodu olmayan adrese dallanma: 0x{target:08x} (dönüş adresi 0x{from:08x})"
            ),
            Stop::UnexpectedReturn { expected, got } => write!(
                f,
                "beklenmeyen dönüş: 0x{expected:08x} bekleniyordu, 0x{got:08x} geldi"
            ),
            Stop::MissingImport { stub, nid, name } => {
                write!(
                    f,
                    "eksik import: {name} (NID 0x{nid:08x}, saplama 0x{stub:08x})"
                )
            }
            Stop::Exit { code } => write!(f, "çıkış, kod {code}"),
            Stop::ThreadExit { status } => write!(f, "thread çıktı, durum 0x{status:08x}"),
            Stop::Limit { at, stack } => {
                write!(f, "komut sınırına ulaşıldı, pc 0x{at:08x}; çağrı yığını:")?;
                for entry in stack {
                    write!(f, " 0x{entry:08x}")?;
                }
                Ok(())
            }
        }
    }
}

/// An import stub: which function the loader would have bound there.
#[derive(Debug, Clone)]
pub struct Import {
    pub nid: u32,
    pub name: String,
}

/// Looked up on every call between guest functions, so hashed by one multiplication.
type ByAddress<T> = HashMap<u32, T, BuildHasherDefault<AddressHasher>>;

#[derive(Default)]
struct AddressHasher(u64);

impl Hasher for AddressHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u32(u32::from(*b));
        }
    }
    fn write_u32(&mut self, value: u32) {
        // The table takes its index from the low bits and its tag from the high ones.
        self.0 = (self.0 ^ u64::from(value))
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(26);
    }
}

/// Everything the dispatcher needs: the translated functions, the import stubs, and the HLE
/// handlers.
#[derive(Default)]
pub struct Program {
    functions: Vec<(u32, GuestFn)>,
    imports: ByAddress<Import>,
    hle: ByAddress<Hle>,
    /// Import stubs bound to a function another loaded module exports: stub → its entry.
    links: ByAddress<u32>,
    /// The interpreter, and the code ranges (one per module) it may run.
    fallback: Option<Fallback>,
    code: Vec<(u32, u32)>,
    /// The functions of each code range by half-word, built by [`install`].
    tables: Vec<(u32, Vec<Option<GuestFn>>)>,
}

/// Runs a function that has no compiled translation (an interpreter): called like a function,
/// with r15 = the target, and returns like one.
pub type Fallback = fn(&mut Cpu, &mut GuestMemory, u32);

impl Program {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add translated functions (from one or more generated modules).
    pub fn functions(mut self, table: &[(u32, GuestFn)]) -> Self {
        self.functions.extend_from_slice(table);
        self.functions.sort_unstable_by_key(|(address, _)| *address);
        self.functions.dedup_by_key(|(address, _)| *address);
        self
    }

    /// Bind an import stub address to its NID and name.
    pub fn import(mut self, stub: u32, nid: u32, name: impl Into<String>) -> Self {
        self.imports.insert(
            stub,
            Import {
                nid,
                name: name.into(),
            },
        );
        self
    }

    /// Register an HLE handler for a NID.
    pub fn hle(mut self, nid: u32, handler: Hle) -> Self {
        self.hle.insert(nid, handler);
        self
    }

    /// Bind an import stub to the function another loaded module exports for it.
    pub fn link(mut self, stub: u32, entry: u32) -> Self {
        self.links.insert(stub, entry);
        self
    }

    /// What runs a call to an address in a module's code that has no compiled function.
    pub fn fallback(mut self, fallback: Fallback) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// A module's code, `[lo, hi)`: what the fallback may run. Anything outside every code range
    /// is not code, whatever is there.
    pub fn code(mut self, lo: u32, hi: u32) -> Self {
        self.code.push((lo, hi));
        self
    }

    pub fn function_count(&self) -> usize {
        self.functions.len()
    }
}

static PROGRAM: OnceLock<Program> = OnceLock::new();

/// Install the program for this process. Only the first call has an effect.
pub fn install(mut program: Program) -> bool {
    if !program.functions.is_empty() {
        for &(lo, hi) in &program.code {
            let mut table = vec![None; (hi.saturating_sub(lo) as usize).div_ceil(2)];
            for &(address, f) in &program.functions {
                if (lo..hi).contains(&address) {
                    table[((address - lo) / 2) as usize] = Some(f);
                }
            }
            program.tables.push((lo, table));
        }
    }
    PROGRAM.set(program).is_ok()
}

/// Stop the current guest thread.
pub fn stop(stop: Stop) -> ! {
    std::panic::panic_any(stop)
}

/// Transfer control to `target` as a call: run the function there (or the import's handler)
/// and come back. The caller has set LR.
pub fn call(cpu: &mut Cpu, mem: &mut GuestMemory, target: u32) {
    let target = target & !1;
    if let Some(program) = PROGRAM.get() {
        for (lo, table) in &program.tables {
            if let Some(&slot) = table.get((target.wrapping_sub(*lo) / 2) as usize) {
                if let Some(f) = slot {
                    // Generated code does not keep r15; its return is to the address in LR.
                    let back = cpu.r[14] & !1;
                    // Safety: generated functions only touch the CPU and guest memory they are
                    // given.
                    unsafe { f(cpu, mem) };
                    cpu.r[15] = back;
                    return;
                }
                break;
            }
        }
        if let Some(&entry) = program.links.get(&target) {
            call(cpu, mem, entry);
            return;
        }
        if let Some(import) = program.imports.get(&target) {
            match program.hle.get(&import.nid) {
                Some(handler) => {
                    let args = [cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]];
                    if trace_enter() {
                        eprintln!(
                            "[import →] {}(0x{:x}, 0x{:x}, 0x{:x}, 0x{:x})  [{}]",
                            import.name,
                            args[0],
                            args[1],
                            args[2],
                            args[3],
                            std::thread::current().name().unwrap_or("?")
                        );
                    }
                    handler(cpu, mem);
                    if trace_imports(&import.name) {
                        eprintln!(
                            "[import] {}(0x{:x}, 0x{:x}, 0x{:x}, 0x{:x}) = 0x{:x}  ← 0x{:08x}",
                            import.name,
                            args[0],
                            args[1],
                            args[2],
                            args[3],
                            cpu.r[0],
                            cpu.r[14] & !1
                        );
                    }
                    cpu.r[15] = cpu.r[14] & !1;
                }
                None => stop(Stop::MissingImport {
                    stub: target,
                    nid: import.nid,
                    name: import.name.clone(),
                }),
            }
            return;
        }
        if let Some(fallback) = program.fallback
            && program
                .code
                .iter()
                .any(|(lo, hi)| (*lo..*hi).contains(&target))
        {
            fallback(cpu, mem, target);
            return;
        }
    }
    let from = cpu.r[14] & !1;
    cpu.r[15] = target;
    stop(Stop::UnknownTarget { target, from });
}

/// `DIVAX_TRACE_IMPORTS`: print every HLE call with its arguments and result.
fn trace_imports(name: &str) -> bool {
    static TRACED: OnceLock<Option<Vec<String>>> = OnceLock::new();
    let traced = TRACED.get_or_init(|| {
        let value = std::env::var("DIVAX_TRACE_IMPORTS").ok()?;
        Some(match value.as_str() {
            "1" | "enter" => Vec::new(),
            names => names.split(',').map(str::to_string).collect(),
        })
    });
    match traced {
        None => false,
        Some(names) => names.is_empty() || names.iter().any(|n| name.contains(n.as_str())),
    }
}

/// `DIVAX_TRACE_IMPORTS=enter`: also print each HLE call as it starts, with the host thread, to
/// see where a thread blocks.
fn trace_enter() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DIVAX_TRACE_IMPORTS").is_ok_and(|v| v == "enter"))
}

/// Where a guest call made by [`run`] returns to: an address no code lives at.
pub const RETURN_SENTINEL: u32 = 0xFFFF_FFF0;

/// Call the guest function at `entry` with the registers as they are, until it returns.
pub fn run(cpu: &mut Cpu, mem: &mut GuestMemory, entry: u32) -> Result<(), Stop> {
    cpu.r[14] = RETURN_SENTINEL | 1;
    let _float = crate::fast::FloatMode::guest();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call(cpu, mem, entry)));
    match result {
        Ok(()) if cpu.r[15] == RETURN_SENTINEL => Ok(()),
        Ok(()) => Err(Stop::UnexpectedReturn {
            expected: RETURN_SENTINEL,
            got: cpu.r[15],
        }),
        Err(payload) => match payload.downcast::<Stop>() {
            Ok(stop) => Err(*stop),
            Err(other) => std::panic::resume_unwind(other),
        },
    }
}
