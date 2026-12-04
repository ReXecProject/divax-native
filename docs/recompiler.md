# Recompiler

The recompiler turns the game's ARM machine code into Rust source once, at install time.
`divaxctl recompile` does it, and `divaxctl install` calls it as the "Recompiling" stage.

## Input

- `eboot.elf`: the game's program, decrypted from `eboot.bin` (a SELF file) by `divax-container`.
  The program's code starts at `0x81000000`.
- The bundled system modules shipped inside the package (`libc`, `libfios2`, `libsmart`, `libult`).
  They are decrypted and translated the same way, so the game's calls into them are ordinary
  translated code.

All the code is ARMv7 **Thumb-2**, with VFPv3 and NEON. There is no ARM-mode code apart from the
import stubs, which are not translated.

## 1. Loading (`divax-loader`)

The loader reads the ELF segments, the SCE module info, and the import and export tables. Imports are named
by NID through a bundled NID map. In the game program, all 535 imported functions are named.

## 2. Finding functions (`divax-analyze`)

1. A first linear scan records every prologue and every direct `bl` target as a function entry,
   so one function's walk cannot swallow its neighbour.
2. Each entry walks its own body:
   - branches are followed (Thumb targets are 2-byte aligned);
   - `tbb`/`tbh` jump tables are bounded by the `cmp` before them;
   - indirect calls return to the caller.
3. Code pointers found in the image are tried last, as weak evidence.
4. Code ends where the import stubs begin. What follows the stubs is read-only data.

The result is exact **body ranges**, not "from this entry to the next". Literal pools, table bytes
and padding are therefore never translated as code. In total, about **20,968** functions are found across the
program and its modules. Every call resolves to a function or an import stub.

## 3. Decoding and the IR (`divax-codegen`)

- `decode` turns 16-bit Thumb, 32-bit Thumb-2, VFP and NEON encodings into one `Insn` IR type.
  Encodings the ARM Architecture Reference Manual calls UNDEFINED or UNPREDICTABLE become `trap`.
  They are never skipped silently.
- `IT` blocks are carried through the walk, so conditional instructions inside them stay
  conditional.
- **One semantic core:** the meaning of each operation lives once, in `divax-rt`:
  - `alu`: add with carry, shifts, flags;
  - `ops`: loads, stores, `LDM`/`STM`, `LDREX`/`STREX`, extends, bit fields, multiply, divide;
  - `vfp`: scalar floating point with the FPSCR's FZ and DN modes;
  - `neon`: every Advanced SIMD instruction the game uses.

  Both the IR executor and the generated Rust call these same functions, so the two cannot
  disagree.

## 4. Emitting Rust

- Each guest function becomes one `unsafe fn g_<address>(cpu, mem)`, written as a block-based
  `loop` + `match` over its basic blocks.
- Functions in `divax_native::replaced()` are left out, and the native versions are linked in
  their place (see [Architecture](architecture.md)).
- The output is a cargo workspace in `DivaX/.build/PCSB01007` with **48 crates**
  (`g00` … `g47`). That way rustc builds them in parallel, and no single crate needs much memory. A
  small `divax` binary crate calls `divax_cli::main_with(FUNCTIONS)`.
- About **20,893** functions are emitted. The remaining 75 are native replacements.

## How the translation is checked

The decoder was written by measuring it against the real binary, not by guessing. These checks
stay in the repository:

| Check | What it does |
| :--- | :--- |
| `divaxctl dump` + `tools/compare_decode.py` | Compares every instruction's length with Capstone across the real code (0 mismatches) |
| `divaxctl dump` + `tools/census_mnemonics.py --check` | Compares every instruction's **kind and operands** (IR form against Capstone's mnemonic, registers, offsets, data types) |
| `divaxctl census` | Counts instructions that are not translated, by encoding group, so you know what to do next |
| Golden test | Random 16-bit Thumb instructions run on the IR and on an independent reference interpreter, compared bit for bit |
| Round-trip test | 10,000 random Thumb-2, VFP and NEON instructions are emitted as Rust, compiled and **run**; registers, flags, `d0–d31`, FPSCR and memory must match the executor |
| `tools/compare_analysis.py` | Compares function discovery with a reference analysis |

A check is only trusted after it has been shown to catch a planted mistake. Many real decoding bugs were
silent: they produced the wrong result, not a trap. The Capstone class check is what found them.

## What is not translated

- Instructions the game does not use (for example saturating shifts, f16 and fixed-point
  conversions) become `trap()`. Reaching one stops the run loudly at that address.
- Barriers (`DMB`/`DSB`/`ISB`) do not appear in the game.
