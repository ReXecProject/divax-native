//! Golden tests: the IR path (`decode` → `exec`) must agree bit-for-bit with the independent
//! reference interpreter in [`divax_codegen::interp`].
//!
//! Each random Thumb halfword is executed from an identical fresh machine state on both paths, so
//! the comparison measures single-instruction semantics and nothing accumulates between cases.

use divax_codegen::decode::decode_thumb;
use divax_codegen::exec::{Exec, ExecResult};
use divax_codegen::interp;
use divax_codegen::ir::ItState;
use divax_rt::{Cpu, GuestMemory};

/// A small deterministic PRNG so failures are reproducible.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn u16(&mut self) -> u16 {
        (self.next() >> 32) as u16
    }
}

const PC: u32 = 0x100;
const SP: u32 = 0x8000;

/// One deterministic machine state: registers, flags and a filled memory block.
fn state(seed: u64) -> (Cpu, GuestMemory) {
    let mut rng = Rng(seed);
    let mut cpu = Cpu::new();
    let mut mem = GuestMemory::new(0x1_0000).unwrap();
    for r in cpu.r.iter_mut().take(15) {
        *r = (rng.next() >> 20) as u32;
    }
    cpu.r[13] = SP;
    cpu.r[15] = PC;
    cpu.cpsr = (rng.next() >> 32) as u32;
    for addr in (0..0x1000u32).step_by(4) {
        let v = (rng.next() >> 20) as u32;
        mem.write_u32(addr, v).unwrap();
    }
    (cpu, mem)
}

fn flags(cpu: &Cpu) -> u32 {
    cpu.cpsr & ((1 << 31) | (1 << 30) | (1 << 29) | (1 << 28))
}

#[test]
fn random_thumb16_matches_reference() {
    let mut rng = Rng(0xDEAD_BEEF_CAFE_1234);
    let mut compared = 0u32;
    let mut divergences = Vec::new();

    for case in 0..260_000u64 {
        let half = rng.u16();
        let seed = 0x9E37_79B9_7F4A_7C15u64 ^ (case.wrapping_mul(0x0100_0000_01B3));

        // Reference path first: it decides whether this case is in the covered domain. The
        // reference reads the instruction from guest memory, so both machines get the same bytes.
        let (mut cpu_ref, mut mem_ref) = state(seed);
        mem_ref.write_u16(PC, half).unwrap();
        let ref_result = interp::step16(&mut cpu_ref, &mut mem_ref, PC);
        if ref_result.is_err() {
            continue;
        }

        // IR path from the identical state.
        let (mut cpu_ir, mut mem_ir) = state(seed);
        mem_ir.write_u16(PC, half).unwrap();
        // The reference accepted this instruction, so the IR path must as well: a decoder that
        // rejects (or an executor that refuses) what the reference runs is a divergence, not a
        // case to skip.
        let Ok(decoded) = decode_thumb(half, 0, PC, ItState::default()) else {
            divergences.push(format!(
                "0x{half:04x}: reference ran it, decoder rejected it"
            ));
            continue;
        };
        let ir_outcome = {
            let mut ex = Exec::new(&mut cpu_ir, &mut mem_ir, PC);
            ex.exec(&decoded.insn)
        };
        let ir_outcome = match ir_outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                divergences.push(format!(
                    "0x{half:04x}: reference ran it, IR refused: {error:?} ({:?})",
                    decoded.insn
                ));
                continue;
            }
        };
        // The IR executor does not advance PC; the caller does. Normalise both sides to the PC the
        // guest would see after the instruction.
        match ir_outcome {
            // The executor does not advance PC on a fall-through; the caller does.
            ExecResult::Next => cpu_ir.r[15] = PC.wrapping_add(2),
            // For transfers the executor already wrote the architectural r15.
            ExecResult::Branched { .. } | ExecResult::Returned => {}
        }

        compared += 1;
        for i in 0..16 {
            if cpu_ir.r[i] != cpu_ref.r[i] {
                divergences.push(format!(
                    "0x{half:04x}: r{i} ir=0x{:08x} ref=0x{:08x} ({decoded:?})",
                    cpu_ir.r[i], cpu_ref.r[i]
                ));
            }
        }
        if flags(&cpu_ir) != flags(&cpu_ref) {
            divergences.push(format!(
                "0x{half:04x}: flags ir=0x{:08x} ref=0x{:08x} ({decoded:?})",
                flags(&cpu_ir),
                flags(&cpu_ref)
            ));
        }
        // Memory must agree byte for byte in the region the instruction could touch.
        let ir_bytes = mem_ir.read_bytes(0, 0x1_0000).unwrap();
        let ref_bytes = mem_ref.read_bytes(0, 0x1_0000).unwrap();
        if ir_bytes != ref_bytes {
            let first = ir_bytes
                .iter()
                .zip(ref_bytes.iter())
                .position(|(a, b)| a != b)
                .unwrap();
            divergences.push(format!("0x{half:04x}: memory differs first at 0x{first:x}"));
        }
        if divergences.len() > 12 {
            break;
        }
    }

    assert!(
        divergences.is_empty(),
        "{} divergence(s) over {compared} compared instructions:\n{}",
        divergences.len(),
        divergences.join("\n")
    );
    println!("compared {compared} instructions bit-for-bit");
    assert!(
        compared > 100_000,
        "too few instructions compared: {compared}"
    );
}
