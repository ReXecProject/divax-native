# Recompiler

DivaX statically translates PS Vita ARMv7 machine code into standard Rust crates once per game during installation (`divaxctl recompile` / `divaxctl install`).

## Inputs

- `exec/eboot.elf`: decrypted main game executable (`PCSB01007`, `PCSB00554`, or `PCSB00419`).
- `exec/modules/*.suprx`: decrypted bundled PS Vita user modules (`libc`, `libfios2`, `libsmart`, `libult`, etc.), translated identically so calls into bundled libraries become ordinary compiled Rust.

The executable code is ARMv7 **Thumb-2** with **VFPv3** and **NEON**; ARM-mode import stubs resolve statically at link/load time.

## Pipeline stages

1. **Loading (`divax-loader`):** Parses ELF segments, `sceModuleInfo`, exports, and import stubs, mapping public library NIDs using `crates/divax-loader/data/nidmap.tsv` (flattened VitaSDK public symbol names).
2. **Function discovery (`divax-analyze`):**
   - Scans exported entries, direct `bl` targets, and standard Thumb/ARM function prologues.
   - Walks control flow per function (`tbb`/`tbh` jump tables bounded by preceding `cmp`, conditional branches, and indirect calls returning cleanly).
   - Recovers code-pointer targets and stops strictly before import stubs and read-only data sections, producing exact byte body ranges without disassembling literal pools or padding.
3. **Decoding & IR (`divax-codegen`):**
   - Decodes 16-bit Thumb, 32-bit Thumb-2, VFPv3, and NEON instructions into a uniform IR (`Insn`), preserving `IT` conditional state per block.
   - Undecodable / UNDEFINED encodings emit explicit `trap()` calls rather than being silently ignored.
   - Both the reference IR executor and the generated Rust code share the exact semantics in `divax-rt` (`alu`, `ops`, `vfp`, `neon`).
4. **Rust emission (`divax-codegen`):**
   - Emits sharded crates (`g00` … `g47`) under `.build/<TitleId>/` for low-memory parallel compilation, linking into `divax` (desktop/console) or `divax-android` (`cdylib` APK).
   - Functions overridden by native replacements (e.g. `game-divax` when enabled) are omitted cleanly so the linker binds them without symbol conflicts.

## Verification

| Check | Purpose |
| :--- | :--- |
| `divaxctl dump` + `tools/compare_decode.py` | Verifies decoded instruction byte lengths across real executables against Capstone |
| `divaxctl dump` + `tools/census_mnemonics.py --check` | Cross-checks IR instruction kinds, registers, offsets, and data types against Capstone |
| `divaxctl census` | Reports any remaining unimplemented instruction groups cleanly |
| `tools/compare_analysis.py` | Compares recovered function entries and body byte coverage against an external reference JSON |
| Semantic round-trip & golden tests (`cargo test`) | Executes thousands of generated Thumb-2, VFP, and NEON snippets as compiled Rust and compares every register, flag, vector lane, FPSCR, and memory byte against the IR executor |
