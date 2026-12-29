# Runtime (`divax-rt`)

`divax-rt` provides the execution environment linked into every compiled game binary:

- **Guest memory**: Reserves a contiguous 4 GiB guest address space (`mmap` on Linux/macOS, `VirtualAlloc` on Windows) so 32-bit guest pointers translate with simple base offsets.
- **CPU state**: Holds integer registers (`r0`–`r15`), condition flags, `FPSCR`, and VFP/NEON register banks per guest thread.
- **Semantics**: Exact integer, saturating, VFPv3, and NEON operations (using `core::arch::aarch64` on AArch64 and `vport.rs` on x86-64).
- **Atomics**: Guest `LDREX`/`STREX` implemented over host atomic operations.
- **Write watches**: Tracks dirty guest memory regions so uploaded textures and surfaces only refresh when guest RAM changes.
