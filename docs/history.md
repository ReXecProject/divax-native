# History

How DivaX Native reached its current form, with the measurements that guided it. The full
day-by-day development log (`docs/NATIVE.md`, `docs/PLAN.md`) is kept in git history; this page is
the short version.

## 1. Reading the package (late November 2026)

- `divax-container` decrypts PKG, PFS, RIF and SELF in pure Rust. Every PFS sector's integrity
  check passes, which proves the key chain is right (a wrong key fails at the first sector).
- `eboot.bin` (3.1 MB, compressed) becomes a 6.2 MB ARM ELF. The bundled modules `libc`,
  `libfios2`, `libsmart` and `libult` decrypt the same way.

## 2. Finding the code (1 December 2026)

- The first function discovery found 19,477 functions and agreed with a Capstone-based reference
  analysis on 99.3 % of the reference's entries, while running 0.2 s instead of 57 s.
- Fixing four real analyser bugs (Thumb branch alignment, `BLX Rm` ending a walk, the `B<c>.W`
  offset, and treating data after the import stubs as code) raised walked code from 52 % to 97 %
  and brought unresolved calls to 0. The 28 "ARM functions" turned out to be Thumb `bx lr` +
  `push.w` pairs; the game has no ARM-mode code.

## 3. Translating it (1–2 December 2026)

- The decoder was written against the real binary. The process was: measure against Capstone, fix the largest group,
  measure again. Size mismatches went from 3,124 to 0.
- The Capstone **class** check (instruction kind, not just length) found about 23,000 silent wrong
  translations on its first run. Examples: signed loads read as unsigned, wrong immediates, and
  a shifted 16-bit opcode table that the golden test could not see because its reference shared
  the table. That led to the **single semantic core** in `divax-rt`.
- VFPv3, NEON and `LDREX`/`STREX` (as real atomic compare-and-swap) followed. The round-trip test
  compiles and runs 10,000 random instructions and compares them against the executor.

## 4. Running it (2–3 December 2026)

- The translated game booted, reached its menus and played songs. At first the system calls went
  through an HLE table of about 250 handlers in `divax-boot`.
- The renderer moved to Metal with the GPU reading guest memory directly. The game thread's
  busy time fell from 74 % to 42 %, and partial surface copies cut GPU time from 7.0 to 4.7 ms per
  frame.

## 5. Going native (3–4 December 2026)

The decision was that no emulation would remain. The engine's subsystems were rewritten natively, one at a time,
until nothing called the system layer:

| Step | Import calls in a scripted run |
| :--- | ---: |
| Start (HLE for everything) | 13.4 M (about 95,000 a second) |
| Kernel TLS and time native | most of 9.3 M gone (`__tls_get_addr` alone was 8.3 M) |
| GXM device native, stages 1–5 | `sceGxm*` 3.52 M → about 5,000 |
| Sync, sound mixer, files, input | 1.15 M → 0.61 M → 0.16 M |
| Threads, AVC, save data, ULT, memory blocks, sysmodule, the rest | **0** |

Along the way:

- **Native sync** fixed a freeze (two threads stuck in one global lock). Gameplay rose from 88 to
  137 FPS.
- **Native sound output** fixed the crackle (AudioQueue refills were late 187 times in 400), and the
  native mixer replaced NGS altogether.
- With every call bound, the HLE table (`hle.rs`, about 1,570 lines) and the run-time NID dispatch
  were deleted. A missing import now stops the run instead of being emulated.

## 6. Making it a Mac app (4 December 2026)

- Movies run at 60 FPS: the movie player's 16.667 ms gate had made them stutter at 120 FPS
  (23.8 pictures a second) and stall at unlimited.
- Menus run at 60 FPS and songs at the chosen rate, detected from the engine's PV clock.
- The shader cache and install stage 7 removed first-use compile stutter.
- The launcher sets up its own components (developer tools, Rust, runtime, crates), and all data
  lives in one `DivaX` folder.
- **v0.1.0** was released on 4 December 2026.
- After it: rebindable controls, an About page, guest memory mapped on demand (footprint
  4.7 GB → under 1 GB), a Game Mode app bundle, display-locked VSync pacing, a real-time sound
  thread with no underruns in songs, and key files read in the layouts found online.
- **v0.2.0** was released on 4 December 2026.

## Where it stands

- About 21,000 functions are translated; 75 are native replacements.
- A full session (title, menus, opening movie, a song, saving) makes **0** import calls.
- Median about 180 FPS at 2× with unlimited FPS on an A18 Pro, and a steady 60 in menus.
- 245 tests pass, and clippy is clean.
