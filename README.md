<p align="center">
  <strong>DivaX Native</strong><br>
  <em>Clean-room PS Vita ARMv7/Thumb-2 static recompiler, HLE runtime, and Metal renderer in 100% Rust.</em>
</p>

<p align="center">
  <img alt="language" src="https://img.shields.io/badge/rust-100%25-orange">
  <img alt="graphics" src="https://img.shields.io/badge/graphics-Metal%20%C2%B7%20VideoToolbox-teal">
  <img alt="platforms" src="https://img.shields.io/badge/platforms-macOS%20Apple%20Silicon%20%C2%B7%20Windows%20%C2%B7%20Linux-lightgrey">
  <img alt="licence" src="https://img.shields.io/badge/licence-GPL--2.0--or--later-green">
</p>

---

> **Notice — Bring Your Own Game (No Game Assets Included)**
>
> This repository contains **zero** copyrighted game files, ROMs, encrypted packages, system firmware, or proprietary Sony decryption keys. You must provide your own legally dumped/owned PS Vita game files (`eboot.elf` + decrypted `app0/` + modules, or your own `.pkg` / `work.bin` alongside user-supplied keys via `DIVAX_KEYS_FILE`) to statically recompile and run a title.

> **Not Affiliated / Legal Disclaimer**
>
> DivaX Native is an independent, clean-room static recompilation and research project. It is **not affiliated with, endorsed by, sponsored by, or associated with** Sony Interactive Entertainment Inc., SEGA Corporation, Crypton Future Media, Inc., or any other game publisher or rights holder. "PlayStation", "PS Vita", "DualSense", "Xbox", and "Nintendo Switch" are trademarks of their respective owners.

---

## Overview

DivaX Native translates PS Vita ARMv7 / Thumb-2 / VFPv3 / NEON executables into native Rust source code (`unsafe fn` per discovered guest function), links them against a clean-room Rust HLE runtime and Metal GPU backend, and runs them natively on macOS Apple Silicon at higher internal resolutions (`1×–6×`) and 60 / 120 fps.

### Key Features

- **Static Recompilation Pipeline (`divax-analyze`, `divax-codegen`, `divax-rt`)**
  - Discovers functions from ELF exports, direct/indirect calls, prologues, and jump tables (`tbb`/`tbh`).
  - Decodes Thumb-2, ARMv7, scalar VFPv3, Advanced SIMD (NEON), and atomic exclusives (`LDREX`/`STREX`/`CLREX`) into IR and emits compilable Rust crates.
  - Cross-checked against a reference interpreter and differential round-trip execution tests.
- **Clean-Room HLE Runtime (`divax-boot`)**
  - Host implementations of kernel threads, mutexes/lw-mutexes, condvars, semaphores, memory blocks, `SceIo` / `SceFios2`, `SceCtrl`, `SceDisplay`, `SceGxm`, `SceAudio`, `SceNgs`, `SceJpeg`, and `SceAppUtil`/`SceSaveDataDialog`.
  - Hardware-accelerated H.264 video decoding on macOS via `VideoToolbox.framework` + `CoreMedia` + `CoreVideo` (`sceAvcdec*` + `sceGxmTransferCopy`).
- **Metal GPU Renderer (`divax-gfx`, `divax-metal`)**
  - Translates Vita USSE shaders into Metal Shading Language (`MSL`) with safe NaN/Inf math mode.
  - Hardware `BC1` / `BC2` / `BC3` unswizzling, `YUV420P2` / `YUV420P3` video texture decoding (BT.601 & BT.709), LRU texture & static buffer caches, and `--low-end` memory budgets.
- **Ultra-Low Latency Input & PlayStation-Remapped Gamepad Support (`divax-cli`)**
  - Lock-free atomic rising-edge input latching (`0 ms` release latency) and `5 ms` AudioQueue slices (`15 ms` ring).
  - Native macOS `GameController.framework` 1000 Hz polling with automatic PlayStation positional button remapping across **DualSense / DualShock**, **Xbox**, and **Nintendo Switch** controllers (`--gamepad-layout <auto|ps|xbox|switch>`).

---

## Workspace Structure

| Crate | Purpose |
| :--- | :--- |
| [`crates/divax-core`](crates/divax-core) | Shared configuration (`Settings`, `GamepadLayout`, `ResolutionMode`) and display/path helpers |
| [`crates/divax-container`](crates/divax-container) | Clean-room PKG, PFS, SELF, SFO, and RIF readers (external keys via `DIVAX_KEYS_FILE`) |
| [`crates/divax-loader`](crates/divax-loader) | ELF32 ARM loader, relocation patcher, and VitaSDK NID resolver |
| [`crates/divax-analyze`](crates/divax-analyze) | Function discovery and ARMv7/Thumb-2 decoding |
| [`crates/divax-codegen`](crates/divax-codegen) | IR lowering, liveness analysis, and Rust source emitter |
| [`crates/divax-rt`](crates/divax-rt) | 4 GiB flat guest memory, `Cpu` state, ALU, VFPv3, and NEON semantics |
| [`crates/divax-boot`](crates/divax-boot) | HLE OS/hardware services, GXM capture, VideoToolbox H.264, and audio/input pacing |
| [`crates/divax-gfx`](crates/divax-gfx) | GXP parser, USSE-to-MSL translator, texture decoders, and software reference renderer |
| [`crates/divax-metal`](crates/divax-metal) | Metal GPU renderer and `CAMetalLayer` presentation backend |
| [`crates/divax-audio`](crates/divax-audio) | Low-latency macOS `AudioQueue` output |
| [`crates/divax-ui`](crates/divax-ui) | Slint desktop launcher UI |
| [`crates/divax-cli`](crates/divax-cli) | `divaxctl` CLI, live window loop, and `GameController` gamepad daemon |

---

## Getting Started (Add Your Own Game)

### 1. Prerequisites

- **macOS (Apple Silicon)** with Xcode Command Line Tools (for Metal, VideoToolbox, CoreMedia, CoreVideo, and GameController frameworks)
- **Rust 1.88+** (`rustup` stable toolchain)

### 2. Build the Toolchain

```sh
cargo build --release
```

Verify the workspace tests:

```sh
cargo test --workspace
```

### 3. Prepare Your Own Game Files

Provide your own legally dumped/decrypted PS Vita game files in a working directory (outside this repository):
- Decrypted executable ELF (`eboot.elf`)
- Decrypted application tree (`app0/` directory)
- Game/system modules (`modules/` directory, if applicable)

*(If you are starting from your own `.pkg` and `work.bin`, you can supply container keys externally via `DIVAX_KEYS_FILE=/path/to/keys.toml` and use `divaxctl decrypt`, `divaxctl pfs`, and `divaxctl self`.)*

### 4. Statically Recompile Your Game

Generate a standalone Rust workspace from your game's `eboot.elf`:

```sh
./target/release/divaxctl recompile \
  --file /path/to/your/eboot.elf \
  --modules /path/to/your/modules \
  --out /tmp/divax-recomp
```

Build the generated native binary (`-j 3` is recommended on 8 GB Macs):

```sh
cargo build --release -j 3 --manifest-path /tmp/divax-recomp/Cargo.toml
```

### 5. Run Natively

Launch the statically recompiled binary in windowed mode with Metal rendering, 60 fps pacing, automatic scaling, and PlayStation-remapped gamepad support:

```sh
/tmp/divax-recomp/target/release/divax run \
  --file /path/to/your/eboot.elf \
  --app /path/to/your/app0 \
  --modules /path/to/your/modules \
  --window --fps 60 --scale auto --gamepad-layout auto
```

#### Useful Runtime Flags & Environment Variables

| Option / Env | Description |
| :--- | :--- |
| `--window` | Open native macOS Metal window |
| `--fps <N>` | Target display cadence (`60`, `120`, or `0` for unlimited) |
| `--scale <auto\|1..6>` | Internal render resolution multiplier (`1×` = 960×544, `2×` = 1920×1088) |
| `--low-end` | Lower GPU texture (`128 MiB`) and static buffer (`32 MiB`) cache budgets at `1×` |
| `--no-vsync` | Disable display sync for minimum possible frame latency |
| `--gamepad-layout <auto\|ps\|xbox\|switch>` | Force or auto-detect PlayStation positional button mapping (`DIVAX_GAMEPAD_LAYOUT`) |
| `--software` | Force CPU reference renderer instead of Metal |
| `DIVAX_UX0=/path/to/ux0` | Override virtual `ux0:` save/user data directory |

---

## License

Licensed under **GPL-2.0-or-later**. See [`Cargo.toml`](Cargo.toml).
