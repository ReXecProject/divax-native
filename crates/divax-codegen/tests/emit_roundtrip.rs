//! Round-trip test: emitted Rust, compiled and run, must match the IR executor exactly.
//!
//! The executor defines the IR's semantics; the emitter is a second implementation of the same IR
//! that produces source text. This test checks that the two agree on real behaviour, not just
//! that rustc accepts the output: it decodes a few thousand random 16- and 32-bit Thumb words,
//! emits one guest function per instruction, builds those into a small binary, runs every function
//! from a seeded machine state and compares all registers, the CPSR and a digest of guest memory
//! against the executor started from the identical state.
//!
//! The state generator and the digest are written once, in `shared!`, and the very same tokens
//! are pasted into the generated program with `stringify!`, so both sides cannot set up
//! different machines.

use divax_codegen::decode::decode_thumb;
use divax_codegen::emit::{Function, emit_module};
use divax_codegen::exec::{Exec, ExecResult};
use divax_codegen::ir::{Insn, ItState};
use divax_rt::{Cpu, GuestMemory};

macro_rules! shared {
    ($($item:tt)*) => {
        $($item)*
        const SHARED_SOURCE: &str = stringify!($($item)*);
    };
}

shared! {
    const PC: u32 = 0x100;
    const MEM_SIZE: u32 = 0x1_0000;

    fn next(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    /// Registers are half small in-range addresses (so loads and stores run) and half arbitrary.
    fn state(mut seed: u64) -> (Cpu, GuestMemory) {
        let mut cpu = Cpu::new();
        let mut mem = GuestMemory::new(MEM_SIZE as usize).unwrap();
        for r in cpu.r.iter_mut().take(15) {
            let raw = next(&mut seed);
            *r = if raw & 1 == 0 {
                0x1000 + ((raw >> 8) as u32 & 0x3FFC)
            } else {
                (raw >> 24) as u32
            };
        }
        cpu.r[13] = 0x8000;
        cpu.r[15] = PC;
        cpu.cpsr = (next(&mut seed) >> 32) as u32 & 0xF000_0000;
        // VFP registers: half arbitrary bit patterns (NaNs, denormals, infinities included),
        // half ordinary small floats so arithmetic results are not all NaN.
        for d in cpu.d.iter_mut() {
            let raw = next(&mut seed);
            *d = if raw & 1 == 0 {
                raw
            } else {
                let a = f32::from_bits(0x3F80_0000 | ((raw >> 8) as u32 & 0x007F_FFFF)) * ((raw >> 40) as u8 as f32 - 128.0);
                let b = (raw >> 48) as i16 as f64 / 7.0;
                if raw & 2 == 0 {
                    (u64::from((b as f32).to_bits()) << 32) | u64::from(a.to_bits())
                } else {
                    b.to_bits()
                }
            };
        }
        // FPSCR: random flags, and FZ / DN each on or off (the Vita runs with both on).
        cpu.fpscr = (next(&mut seed) >> 32) as u32 & 0xF300_0000;
        let mut addr = 0u32;
        while addr < 0x6000 {
            let value = (next(&mut seed) >> 16) as u32;
            mem.write_u32(addr, value).unwrap();
            addr += 4;
        }
        (cpu, mem)
    }

    /// FNV-1a over the whole guest memory.
    fn digest(mem: &GuestMemory) -> u64 {
        let bytes = mem.read_bytes(0, MEM_SIZE).unwrap();
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
        hash
    }

    fn line(case: usize, cpu: &Cpu, mem: &GuestMemory) -> String {
        let mut text = format!("{case}");
        for value in cpu.r.iter() {
            text.push_str(&format!(" {value:08x}"));
        }
        text.push_str(&format!(" {:08x} {:016x}", cpu.cpsr, digest(mem)));
        text.push_str(&format!(" fpscr={:08x}", cpu.fpscr));
        for value in cpu.d.iter() {
            text.push_str(&format!(" {value:016x}"));
        }
        text
    }
}

const CASES: usize = 10000;

/// Instructions the emitter cannot be compared on in isolation.
fn comparable(insn: &Insn) -> bool {
    // A branch to the case's own address is a local jump to the function's first block, which in
    // a one-instruction function loops for ever; the executor only records the target.
    let to_self = matches!(
        insn,
        Insn::B { target, .. } | Insn::BCond { target, .. } | Insn::CompareZeroBranch { target, .. }
            if *target == PC
    );
    !to_self
        && !matches!(
            insn,
            Insn::Unsupported { .. } | Insn::Msr { .. } | Insn::Mrs { .. } | Insn::Table { .. }
        )
}

/// The executor's view, with r15 normalised the way the generated dispatcher leaves it.
fn run_executor(insn: &Insn, size: u8, seed: u64) -> Option<(Cpu, GuestMemory)> {
    let (mut cpu, mut mem) = state(seed);
    let outcome = Exec::new(&mut cpu, &mut mem, PC).exec(insn).ok()?;
    match outcome {
        // A generated function that falls off its last instruction leaves with r15 at the next.
        ExecResult::Next => cpu.r[15] = PC + u32::from(size),
        ExecResult::Branched { .. } | ExecResult::Returned => {}
    }
    Some((cpu, mem))
}

#[test]
fn emitted_rust_runs_identically_to_the_executor() {
    // Pick random encodings the decoder translates and the executor runs from their state.
    let mut rng = 0x005E_ED0F_C0DE_6E4E_u64;
    let mut cases: Vec<(Insn, u8, u64, String)> = Vec::new();
    while cases.len() < CASES {
        let word = next(&mut rng);
        let mut low = word as u16;
        let high = (word >> 16) as u16;
        let mut high = high;
        match (word >> 40) & 7 {
            // An eighth in Advanced SIMD data processing (111U 1111), an eighth in element
            // and structure load/store (1111 1001 xxx0).
            4 => low = 0xEF00 | (low & 0x10FF),
            5 => low = 0xF900 | (low & 0x00EF),
            // A quarter in the VFP space: 1110 11xx with coprocessor 101x.
            0 => {
                low = 0xEC00 | (low & 0x03FF);
                high = (high & 0xF1FF) | 0x0A00;
            }
            // A quarter in VFP data-processing (1110 1110, bit 4 clear), where most of the
            // arithmetic lives.
            2 => {
                low = 0xEE00 | (low & 0x00FF);
                high = (high & 0xF1EF) | 0x0A00;
            }
            // A quarter in the rest of the 32-bit space (bits 15..11 = 11101/11110/11111).
            1 => low = (low & 0x07FF) | [0xE800u16, 0xF000, 0xF800][((word >> 42) % 3) as usize],
            _ => {}
        }
        let Ok(decoded) = decode_thumb(low, high, PC, ItState::default()) else {
            continue;
        };
        if !comparable(&decoded.insn) {
            continue;
        }
        let seed = next(&mut rng);
        let Some((cpu, mem)) = run_executor(&decoded.insn, decoded.size, seed) else {
            continue;
        };
        let expected = line(cases.len(), &cpu, &mem);
        cases.push((decoded.insn, decoded.size, seed, expected));
    }

    // The VFP quarter must really reach the emitter, not be filtered away as faults or traps.
    let vfp = cases
        .iter()
        .filter(|(insn, _, _, _)| format!("{insn:?}").starts_with('V'))
        .count();
    let neon = cases
        .iter()
        .filter(|(insn, _, _, _)| matches!(insn, Insn::Neon { .. }))
        .count();
    println!("{vfp} VFP and {neon} NEON cases of {}", cases.len());
    assert!(vfp >= CASES / 8, "only {vfp} VFP cases");
    assert!(neon >= CASES / 10, "only {neon} NEON cases");

    // Emit one function per case, exactly as `divaxctl codegen` writes a guest crate, and a
    // driver that runs them all.
    let functions: Vec<Function> = cases
        .iter()
        .enumerate()
        .map(|(index, (insn, size, _, _))| Function {
            name: format!("case_{index}"),
            address: PC,
            insns: vec![(PC, insn.clone())],
            end: PC + u32::from(*size),
            labels: Vec::new(),
        })
        .collect();
    let mut driver =
        String::from("const CASES: &[(unsafe fn(&mut Cpu, &mut GuestMemory), u64)] = &[\n");
    for (index, (_, _, seed, _)) in cases.iter().enumerate() {
        driver.push_str(&format!("    (case_{index}, 0x{seed:016x}),\n"));
    }
    driver.push_str(
        "];\n\nfn main() {\n\
         \x20   std::panic::set_hook(Box::new(|_| {}));\n\
         \x20   for (index, (function, seed)) in CASES.iter().enumerate() {\n\
         \x20       let (mut cpu, mut mem) = state(*seed);\n\
         \x20       // A branch leaves the function by unwinding after it has set r15.\n\
         \x20       let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {\n\
         \x20           function(&mut cpu, &mut mem)\n\
         \x20       }));\n\
         \x20       println!(\"{}\", line(index, &cpu, &mem));\n\
         \x20   }\n\
         }\n",
    );
    let source = format!("{}\n\n{SHARED_SOURCE}\n\n{driver}", emit_module(&functions));

    let dir = std::env::temp_dir().join(format!("divax-emit-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).expect("create test crate dir");
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"divax-emit-test\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\ndivax-rt = {{ path = {:?} }}\n\n\
             [profile.dev]\nopt-level = 1\noverflow-checks = true\n",
            // `{:?}` escapes backslashes, so a Windows path is a valid TOML string.
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../divax-rt")
                .display()
                .to_string()
        ),
    )
    .expect("write Cargo.toml");
    std::fs::write(dir.join("src/main.rs"), &source).expect("write main.rs");

    let output = std::process::Command::new(env!("CARGO"))
        .args(["run", "--quiet"])
        .current_dir(&dir)
        .output()
        .expect("run cargo");
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let kept = dir.join("src/main.rs");
        panic!(
            "emitted program failed to build or run (source kept at {}):\n{}",
            kept.display(),
            stderr.lines().take(40).collect::<Vec<_>>().join("\n")
        );
    }
    let _ = std::fs::remove_dir_all(&dir);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let got: Vec<&str> = stdout.lines().collect();
    assert_eq!(got.len(), cases.len(), "driver must report every case");
    let mut divergences = Vec::new();
    for ((insn, _, _, expected), actual) in cases.iter().zip(got.iter()) {
        if expected != actual {
            divergences.push(format!("{insn:?}\n  exec: {expected}\n  emit: {actual}"));
        }
    }
    assert!(
        divergences.is_empty(),
        "{} of {} cases diverge; first ones:\n{}",
        divergences.len(),
        cases.len(),
        divergences
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
