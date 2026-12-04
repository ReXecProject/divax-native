<p align="center">
  <strong>DivaX Native</strong><br>
  <em>Project DIVA X (PS Vita) statically recompiled to native Rust, running on Apple Silicon with Metal.</em>
</p>

<p align="center">
  <img alt="language" src="https://img.shields.io/badge/rust-100%25-orange">
  <img alt="graphics" src="https://img.shields.io/badge/graphics-Metal%20%C2%B7%20VideoToolbox-teal">
  <img alt="platform" src="https://img.shields.io/badge/platform-macOS%20Apple%20Silicon-lightgrey">
  <img alt="licence" src="https://img.shields.io/badge/licence-GPL--2.0--or--later-green">
</p>

<p align="center">
  <img src="docs/images/satisfaction.jpg" width="760"
       alt="Project DIVA X running natively on an Apple Silicon Mac: the song Satisfaction, mid-play">
  <br>
  <sub>The native build on an Apple Silicon Mac: <em>Satisfaction</em>, mid-song, at 120 FPS.</sub>
</p>

---

> **Bring your own game.** This repository contains no game files, packages, firmware or
> decryption keys. You install the game from your own European `.pkg`, its licence (`work.bin`)
> and your own key file. Everything that is derived from the game stays on your Mac.

> **Not affiliated.** DivaX Native is an independent research project. It is not affiliated with,
> endorsed by or associated with Sony Interactive Entertainment, SEGA or Crypton Future Media.
> "PlayStation" and "PS Vita" are trademarks of their owners.

---

## What it is

DivaX Native turns the PS Vita game *Hatsune Miku: Project DIVA X* (European release, `PCSB01007`)
into a native macOS program:

- **No emulation.** All 20,968 guest functions (the game, `libc` and `libfios2`) are translated
  ahead of time into Rust and compiled for Apple Silicon. Nothing is interpreted at run time.
- **No HLE.** The PS Vita system layer is gone. The engine's own subsystems are rewritten in Rust
  and linked in place of their recompiled code:
  - graphics device, shaders and textures;
  - sound mixer;
  - threads and locks;
  - files and save data;
  - input and timers.

  Every import stub is either linked to a bundled module or bound to native code. A stub that is
  neither stops the run instead of being emulated. A full play session makes zero system calls.
- **Metal renderer.** The game's USSE shaders are translated to Metal Shading Language. It renders
  at 1×–6× the Vita's 960 × 544, at 60 FPS, or 120 / unlimited FPS during songs.
- **Shader cache.** Shaders are prepared at install time and compiled before the first frame, so
  gameplay does not stutter on new effects.
- **Hardware movies.** H.264 movies are decoded with VideoToolbox.

## Requirements

- A Mac with Apple Silicon (M1 or later), macOS 13 or later, and an internet connection for the
  first setup.
- Nothing else to install by hand. The game is compiled on your Mac, and the launcher sets up
  what that needs the first time it opens (see [Components](#components)).
- Free disk space of twice the package size plus 6 GB during installation (about 2.6 GB
  afterwards).
- Your own files:

  | File | What it is |
  | :--- | :--- |
  | `*.pkg` | The European base game, version 1.00 (content ID `EP…`, title `PCSB01007`) |
  | `work.bin` (or `.rif`) | The licence for that package |
  | `keys.txt` | Your PKG and SELF decryption keys, as `key = value` lines |

  The launcher looks for `keys.txt` next to the package or the licence and keeps a copy in the data
  folder, so the install form asks only for the package and the licence.

## Quick start

```sh
./scripts/bundle-macos.sh
open "target/DivaX Native.app"
```

1. **Setup:** on first start the launcher downloads what compiling the game needs (see
   [Components](#components)); macOS may ask for your password to install Apple's tools.
2. **Install:** choose the package and the licence, then press **Install**. The steps are listed
   under "How installation works"; most of the time goes to the native build.
3. **Library:** press **Play**. Saves are backed up after every session and can be restored from
   this page.
4. **Graphics and Controls:** set resolution, frame rate, VSync, gamepad layout and dead zone. The
   game reads them when it starts.

The same installation can run without the launcher:

```sh
./target/release/divaxctl setup                 # components, as the launcher does
./target/release/divaxctl install --pkg game.pkg --license work.bin
./target/release/divaxctl install --rebuild    # rebuild only, e.g. after updating DivaX
```

## Components

The game is translated to Rust and compiled on your Mac, so the launcher checks four things when
it opens and runs `divaxctl setup` for whatever is missing:

| Step | What | From |
| :--- | :--- | :--- |
| Apple developer tools | The linker and the macOS SDK (Command Line Tools) | Apple, through `softwareupdate`. macOS asks for your administrator password in its own window; DivaX never sees it. If no package is offered, Apple's installer opens instead. |
| Rust toolchain | Rust 1.88 or later | A Rust already on the Mac is used. Otherwise `rustup-init` is downloaded from `static.rust-lang.org`, checked against its published SHA-256 and installed into `DivaX/Toolchain` (no administrator rights, nothing outside that folder). |
| DivaX runtime | The source the generated code links against | Inside the app (`Contents/Resources/runtime`), copied to `DivaX/Toolchain/runtime`. |
| Rust packages | The runtime's crates | crates.io, once (`cargo fetch`). Installs then build offline. |

The Install page shows each step with its progress, and **Install** is enabled once all four are
ready.

## How installation works

| # | Stage | What happens |
| :-: | :--- | :--- |
| 0 | Check | The package's plaintext header is read; only the European v1.00 base game is accepted. The licence must match it. |
| 1 | Extract | The package's files are unpacked (still PFS-encrypted). |
| 2 | Decrypt files | The application tree is decrypted with the licence's key. |
| 3 | Decrypt program | `eboot.bin` and the bundled modules become plain ELF files. |
| 4 | Recompile | The analyser finds every function; the code generator writes a Rust workspace. |
| 5 | Build | `cargo` compiles that workspace with the DivaX runtime into one native program. |
| 6 | Finish | The program is put in place and the build tree is removed. |
| 7 | Shader cache | The game boots once without a window to collect its shader programs, and every known shader variant is compiled. |

Everything lives in one folder, `~/Library/Application Support/DivaX/`:

```
DivaX/
├── Saves/          your save data (the game's savedata0:)
├── Backups/        save backups, one folder per backup
├── Game/           the decrypted game, the native program, the shader cache
├── Toolchain/      the Rust toolchain and runtime setup put there
├── Logs/           one log per setup, install and game session
├── settings.toml   launcher and game settings
└── keys.txt        your decryption keys
```

Two hidden folders hold the build workspace kept for rebuilds (`.build/`) and the rest of the
Vita's memory card (`.vita/ux0/`). A data folder from an earlier version (`DivaXNative/`) is moved
into this layout the first time DivaX starts, saves and backups included.

## Architecture

```
 .pkg + work.bin ──► divax-container ──► divax-loader ──► divax-analyze ──► divax-codegen
                     (PKG/PFS/SELF)      (ELF, NIDs,      (functions,       (IR → Rust,
                                          relocations)     jump tables)      one fn each)
                                                                                │
                                                                                ▼
 ┌──────────────────────────── the native program (cargo build) ─────────────────────────────┐
 │ generated game code ──calls──► divax-native  (engine subsystems, system layer)            │
 │        │                           │                                                      │
 │        ▼                           ▼                                                      │
 │ divax-rt  (guest memory,     divax-boot  (loader, platform: files, threads, display,      │
 │  CPU state, ALU/VFP/NEON,     input, movies, GXM frontend)                                │
 │  dispatch)                         │                                                      │
 │                                    ▼                                                      │
 │                      divax-gfx ──► divax-metal (USSE → MSL, Metal, shader cache)          │
 │                      divax-audio (Core Audio output)                                      │
 └───────────────────────────────────────────────────────────────────────────────────────────┘
          ▲
 divax-ui (Slint launcher) ──► divaxctl install / the program's `run` and `precache`
```

### Crates

| Crate | Role |
| :--- | :--- |
| [`divax-container`](crates/divax-container) | PKG, PFS, SELF, SFO and RIF readers. Keys come only from the user's key file. |
| [`divax-loader`](crates/divax-loader) | ELF32 loading, SCE module info, NID imports and exports, relocations. |
| [`divax-analyze`](crates/divax-analyze) | Function discovery over ARM and Thumb-2: calls, prologues, jump tables. |
| [`divax-codegen`](crates/divax-codegen) | Decoder, IR, reference interpreter and Rust emitter for Thumb-2, ARMv7, VFPv3 and NEON. |
| [`divax-rt`](crates/divax-rt) | Guest address space, CPU state, the shared ALU/VFP/NEON semantics, call dispatch. |
| [`divax-native`](crates/divax-native) | The native layer: the engine's graphics device, shaders, sound, sync, files, memory, save data, ULT, kernel and the remaining system calls. |
| [`divax-boot`](crates/divax-boot) | Boots the program: loads modules, binds every import, runs `module_start`; implements the platform the native layer calls (files, threads, display pacing, input, movies, GXM frontend). |
| [`divax-gfx`](crates/divax-gfx) | GXP parser, USSE → MSL translator, texture decoders, a software reference renderer. |
| [`divax-metal`](crates/divax-metal) | Metal renderer, window layer and the persistent shader cache. |
| [`divax-audio`](crates/divax-audio) | Low-latency Core Audio output. |
| [`divax-core`](crates/divax-core) | Settings, paths, install layout, save backups. |
| [`divax-cli`](crates/divax-cli) | `divaxctl` (install, inspect, recompile) and the game program's entry point (`run`, `precache`, window, gamepad). |
| [`divax-ui`](crates/divax-ui) | The Slint launcher. |

### Design notes

- **One function per guest function.** Calls inside a module are direct Rust calls; indirect
  calls and calls between modules go through a table lookup. Guest returns are Rust returns.
- **Native replacements keep the guest's symbols.** A replaced engine function (`g_<address>`) is
  left out of the generated code, so every caller lands in `divax-native`. Import stubs are bound
  by address the same way.
- **Timing without patches.** During a song the dance, stage and notes follow the music's
  clock, so 120 and unlimited FPS keep songs at the right speed without changing game code.
  The menus step much of their animation once a frame, and the movie player only takes a
  picture when frames are at least 16.7 ms apart, so outside songs the game always runs at
  60 FPS. A song counts as playing while the engine's PV clock advances (it asks for the
  refresh rate from one known call site).
- **Shader cache.** Every pipeline the renderer builds is recorded with its inputs (programs,
  vertex layout, blend state, surface format) in `library/PCSB01007/shaders/`. At start-up all
  recorded variants are compiled before the first frame. A seed list of known variants ships with
  DivaX; it holds only hashes and pipeline state, no game data.

More detail: [`docs/NATIVE.md`](docs/NATIVE.md) (the native layer, step by step, with
measurements) and [`docs/PLAN.md`](docs/PLAN.md) (the recompiler).

## Platforms

| Platform | Status |
| :--- | :--- |
| macOS (Apple Silicon) | **Available.** Metal, VideoToolbox, Core Audio. |
| Windows | Planned. |
| Linux | Planned. |
| Android | Planned. |
| iOS | Planned. |

Most of DivaX is not tied to macOS: the recompiler, the runtime, the native engine layer and the
installer are plain Rust. A new platform needs its own graphics back end (the USSE → shader
translator already sits behind `divax-gfx`), movie decoding, sound output, window and input. On
iOS and Android the game cannot be compiled on the device, so their builds will be produced on a
computer and installed from there.

## Running from the command line

```sh
P="$HOME/Library/Application Support/DivaX/Game/PCSB01007"
cd "$P" && ./bin/divax run --file exec/eboot.elf --app app0 --modules exec/modules --window
```

| Option | Meaning |
| :--- | :--- |
| `--window` | Open the Metal window (otherwise the game runs headless) |
| `--fps <60\|120\|0>` | Frame rate; `0` is unlimited (up to 240) |
| `--scale <auto\|1..6>` | Render scale (1× = 960 × 544) |
| `--fullscreen` | Start in full screen (F11 or ⌃⌘F toggles) |
| `--no-vsync` | Turn VSync off |
| `--low-end` | 1× and smaller GPU caches |
| `--gamepad-layout <auto\|ps\|xbox\|switch>` | Button layout |

Diagnostics:

| Variable | Effect |
| :--- | :--- |
| `DIVAX_LOG_FPS=1` | Log the frame rate once a second |
| `DIVAX_SHADER_CACHE=0` | Do not use the shader cache |
| `DIVAX_DATA_DIR=<folder>` | Use another data folder |
| `DIVAX_TRACE_VIDEO=1` | Log movie decoding and pacing |
| `DIVAX_TRACE_SOUND=1` | Log the sound system's voices |

## Development

```sh
cargo build --release
cargo test --workspace --release
```

After changing `divax-native`, `divax-boot`, `divax-rt` or `divax-metal`, rebuild the installed
game with `divaxctl install --rebuild`. The game program links those crates.

## Licence

GPL-2.0-or-later. See [`Cargo.toml`](Cargo.toml).
