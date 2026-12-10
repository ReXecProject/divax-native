//! The interpreter: runs guest functions that have no compiled translation.
//!
//! It decodes with the same decoder and executes with the same executor ([`divax_codegen::exec`])
//! the compiled code is checked against, so a function behaves the same whichever way it runs.
//! A call made from interpreted code goes back through the dispatcher, so it reaches a compiled
//! callee, a native function, or the interpreter again; a return returns. Every other branch
//! just continues interpreting at its target — a tail call or a jump inside the function alike.

use divax_codegen::decode::decode_thumb;
use divax_codegen::exec::{Exec, ExecError, ExecResult};
use divax_codegen::ir::{Insn, ItState, Reg, ThumbDecoded};
use divax_rt::exec::{self, Stop};
use divax_rt::{Cpu, GuestMemory};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Decoded instructions of 4 KiB of code, by half-word.
type Page = [OnceLock<(ItState, ThumbDecoded)>; 2048];

/// Decoded instructions by address, shared by all guest threads. Guest code is not modified while
/// it runs. An address is reached in one IT state, all but never in another ([`OTHERS`]).
static DECODED: [OnceLock<Box<Page>>; 1 << 20] = [const { OnceLock::new() }; 1 << 20];

/// Instructions reached in a second IT state.
static OTHERS: Mutex<Option<HashMap<(u32, ItState), &'static ThumbDecoded>>> = Mutex::new(None);

thread_local! {
    /// Entries of the functions being interpreted on this thread, outermost first.
    static STACK: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    /// Instructions interpreted on this thread.
    static STEPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Distinct entries ever interpreted, and a coarse mirrored step total, for
/// `DIVAX_TRACE_INTERP=1` reports. Compiled programs never install the fallback, so in a
/// release game both stay at zero.
static ENTRIES: Mutex<Option<std::collections::HashSet<u32>>> = Mutex::new(None);
static TOTAL_STEPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn trace_interp() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_INTERP").is_some_and(|v| v != "0"))
}

fn note_entry(entry: u32) {
    let mut seen = ENTRIES.lock().unwrap_or_else(|e| e.into_inner());
    let set = seen.get_or_insert_default();
    if set.insert(entry) && trace_interp() {
        eprintln!(
            "[interp] entry 0x{entry:08x} ({} distinct, {} steps so far)",
            set.len(),
            TOTAL_STEPS.load(std::sync::atomic::Ordering::Relaxed),
        );
    }
}

/// `DIVAX_STEP_LIMIT`: stop a guest thread after this many interpreted instructions and report
/// where it is, for runs that do not end on their own.
fn step_limit() -> u64 {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("DIVAX_STEP_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(u64::MAX)
    })
}

/// Run the function at `entry` until it returns. Installed as the dispatcher's fallback for the
/// plain (developer) binary; compiled programs do not install it (see `boot_with`).
pub(crate) fn interpret(cpu: &mut Cpu, mem: &mut GuestMemory, entry: u32) {
    note_entry(entry & !1);
    STACK.with(|s| s.borrow_mut().push(entry & !1));
    // Popped on return and on a stop's unwind alike.
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            STACK.with(|s| s.borrow_mut().pop());
        }
    }
    let _pop = Pop;
    let limit = step_limit();
    let mut pc = entry & !1;
    let mut it = ItState::default();
    loop {
        let steps = STEPS.get() + 1;
        STEPS.set(steps);
        if steps & 0xFFF == 0 {
            TOTAL_STEPS.fetch_add(0x1000, std::sync::atomic::Ordering::Relaxed);
        }
        if steps > limit {
            let stack = STACK.with(|s| s.borrow().clone());
            exec::stop(Stop::Limit { at: pc, stack });
        }
        let decoded = decode(mem, pc, it);
        if let Insn::Unsupported { word, .. } = decoded.insn {
            cpu.r[15] = pc;
            exec::stop(Stop::Untranslated { at: pc, word });
        }
        let size = u32::from(decoded.size);
        let outcome = Exec::new(cpu, mem, pc).exec(&decoded.insn);
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(ExecError::OutOfBounds { addr, .. }) => {
                cpu.r[15] = pc;
                exec::stop(Stop::Fault { at: pc, addr })
            }
            Err(_) => {
                cpu.r[15] = pc;
                exec::stop(Stop::Untranslated { at: pc, word: 0 })
            }
        };
        match outcome {
            ExecResult::Next => {
                pc = pc.wrapping_add(size);
                it = decoded.next_it;
            }
            ExecResult::Returned => return,
            ExecResult::Branched { target } => {
                it = ItState::default();
                if is_call(&decoded.insn) {
                    // The executor set LR and r15; run the callee through the dispatcher.
                    let ret = pc.wrapping_add(size);
                    exec::call(cpu, mem, target);
                    if cpu.r[15] != ret {
                        exec::stop(Stop::UnexpectedReturn {
                            expected: ret,
                            got: cpu.r[15],
                        });
                    }
                    pc = ret;
                } else if is_return(&decoded.insn) {
                    return;
                } else {
                    pc = target;
                }
            }
        }
    }
}

#[inline]
fn decode(mem: &GuestMemory, pc: u32, it: ItState) -> &'static ThumbDecoded {
    let page =
        DECODED[(pc >> 12) as usize].get_or_init(|| Box::new([const { OnceLock::new() }; 2048]));
    let (reached, decoded) =
        page[(pc as usize & 0xFFF) >> 1].get_or_init(|| (it, decode_now(mem, pc, it)));
    if *reached == it {
        return decoded;
    }
    let mut others = OTHERS.lock().unwrap_or_else(|e| e.into_inner());
    others
        .get_or_insert_default()
        .entry((pc, it))
        .or_insert_with(|| Box::leak(Box::new(decode_now(mem, pc, it))))
}

fn decode_now(mem: &GuestMemory, pc: u32, it: ItState) -> ThumbDecoded {
    let low = mem.read_u16(pc).unwrap_or(0);
    let high = mem.read_u16(pc.wrapping_add(2)).unwrap_or(0);
    decode_thumb(low, high, pc, it).unwrap_or(ThumbDecoded {
        insn: Insn::Unsupported {
            word: (u32::from(low) << 16) | u32::from(high),
            kind: divax_codegen::ir::UnsupportedKind::Other,
        },
        size: if low >> 11 >= 0b11101 { 4 } else { 2 },
        next_it: ItState::default(),
    })
}

/// Branches that call and expect to come back.
fn is_call(insn: &Insn) -> bool {
    matches!(
        insn,
        Insn::Bl { .. } | Insn::Blx { .. } | Insn::BlxReg { .. }
    )
}

/// Branches that return to the caller: `bx lr`, and loads of the return address into PC.
fn is_return(insn: &Insn) -> bool {
    match insn {
        Insn::Return { .. } => true,
        Insn::Bx { rm } => *rm == Reg::LR,
        Insn::Pop { .. } | Insn::LoadMultiple { .. } => true,
        Insn::Load { rd, .. } => *rd == Reg::PC,
        _ => false,
    }
}
