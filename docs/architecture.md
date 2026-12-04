# Architecture

## The pipeline

```
 your .pkg + work.bin + keys.txt
            │
            ▼
 ┌──────────────────────┐   PKG → PFS → files; eboot.bin (SELF) → eboot.elf
 │ divax-container      │   keys come only from the user's keys.txt
 └──────────┬───────────┘
            ▼
 ┌──────────────────────┐   ELF/PRX segments, SCE module info, imports and exports by NID
 │ divax-loader         │
 └──────────┬───────────┘
            ▼
 ┌──────────────────────┐   finds every function: prologues, calls, code pointers,
 │ divax-analyze        │   jump tables; draws exact body ranges
 └──────────┬───────────┘
            ▼
 ┌──────────────────────┐   Thumb-2 / VFP / NEON → IR → Rust, one fn per guest function,
 │ divax-codegen        │   written as a generated workspace of 48 crates (g00 … g47)
 └──────────┬───────────┘
            ▼
 ┌──────────────────────┐   rustc links the generated crates with the runtime crates
 │ cargo build          │   into one program: Game/PCSB01007/bin/DivaX.app
 └──────────────────────┘
```

`divaxctl install` runs all of this. The launcher calls it and shows its progress. See
[Installing](installing.md).

## Crates

| Crate | Role |
| :--- | :--- |
| `divax-core` | Shared types, settings (TOML), paths of the data folder, install stages, toolchain checks |
| `divax-container` | PKG, PFS, SFO, RIF and SELF→ELF decryption (pure Rust) |
| `divax-loader` | ELF/PRX loading, module info, NID tables |
| `divax-analyze` | Function discovery and body ranges |
| `divax-codegen` | Decoder, IR, IR executor, Rust emitter |
| `divax-rt` | What translated code runs on: guest memory, CPU state, ALU/VFP/NEON semantics, call dispatch, shared system state (clock, thread id, song clock) |
| `divax-native` | Native replacements for engine and library functions, and every system call the game makes (see [Runtime](runtime.md)) |
| `divax-boot` | Starts the program: maps modules, runs `module_start`, and supplies the platform (threads, files, display pacing, input, movie decoder) |
| `divax-gfx` | GXP shader parser and USSE → Metal Shading Language translator |
| `divax-metal` | The Metal renderer and the shader cache |
| `divax-audio` | Core Audio output |
| `divax-input` | Gamepads (GameController framework), shared by the game and the launcher |
| `divax-cli` | `divaxctl`: install, setup, run, and developer commands; also the game program's `main` |
| `divax-ui` | The Slint launcher (`DivaX Native.app`) |

## How translated code and native code meet

Every guest function becomes a Rust function named after its address, `g_<address>`.

- **Direct calls** (`bl`) become plain Rust calls to the target's `g_` function.
- **Indirect calls** (function pointers, virtual methods) go through one table that maps
  each address to its function (`divax_rt::exec`).
- **Native replacements:** `divax-native` defines some `g_<address>` functions itself
  (`#[unsafe(no_mangle)]`) and lists them in `FUNCTIONS`. The recompiler leaves every address in
  `divax_native::replaced()` out of the generated crates. Callers only declare those functions, so
  the linker binds them to the native code. The native list is also added to the indirect-call
  table.
- **Imports:** each import stub of the game and its bundled modules is resolved when the program
  is built and loaded, in this order:
  1. **Linked:** the stub calls the export of a bundled module (libc, libfios2, libult and others,
     which are translated too).
  2. **Bound:** a native function in `divax-native` sits at the stub's address.
  3. **Neither:** calling it stops the run with `Stop::MissingImport`. Stubs the game never
     calls are bound to `unreachable`, and libraries this platform does not have (NGS,
     AudioOut, NpTus) are bound to `unsupported`. Both stop the run if reached.

There is no table of system-call handlers and no NID dispatch at run time. In a full session
(title, menus, movie, a song, saving) the game makes **0 import calls**: everything it uses is either
translated code or native code it calls directly.

## Platform layer

`divax-native` does not touch macOS itself. It calls `kernel::Platform`, a table of plain
functions that `divax-boot` fills in at start. The table covers thread create, start, join and delete,
file and directory calls, the movie decoder, controller and touch input, and the display. To port DivaX to
another operating system, you provide this table, a renderer and an audio output. The translated game
and the native engine layer stay the same.

## Where things live at run time

- **Guest memory:** one 4 GiB reservation. A guest address is an offset into it. The GPU sees the same
  memory as one Metal buffer, so vertex data and textures are read where the game wrote them.
- **Guest threads:** each runs on a host thread of its own, with its own TLS and stack. `LDREX`/`STREX`
  are real atomic compare-and-swap operations, so the game's locks work across cores.
- **Files:** `app0:` is the installed game folder, and `savedata0:` is `DivaX/Saves`. Other Vita
  mount points live under the hidden `DivaX/.vita/ux0`.
