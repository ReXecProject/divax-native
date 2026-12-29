# Architecture

DivaX Native splits cleanly into a **platform-independent core** (recompiler, runtime, Vita HLE, shader translation) and **per-OS backends** under `crates/platform/<os>/` for the three supported desktop platforms: **Linux**, **macOS**, and **Windows**.

## Data flow

```text
Decrypted game folder (app0/, exec/eboot.elf, sce_sys/param.sfo)
        │
        ▼
  divax-loader / divax-analyze   (ELF segments, imports, function discovery)
        │
        ▼
  divax-codegen / divax-translate (ARMv7 Thumb-2 / VFP / NEON -> sharded Rust g00..g47)
        │
        ▼
  cargo build --release          (links g00..g47 + divax-rt + divax-native + divax-vulkan)
        │
        ▼
  Native game binary             (Linux ELF, macOS .app, or Windows .exe)
```

`divaxctl install` runs this pipeline natively for the host operating system.

## Workspace crates

| Crate | Role |
|---|---|
| `divax-core` | Game catalog (`DivaX`, `DivaF2nd`, `DivaF`), `param.sfo` reader, TOML settings, data paths, install stages, toolchain detection |
| `divax-loader` | ELF/PRX segment loader, `sceModuleInfo` parser, NID map (`nidmap.tsv`) |
| `divax-analyze` | Static ARM/Thumb-2 control-flow discovery and function range solver |
| `divax-codegen` | Thumb-2 / VFPv3 / NEON decoder, IR builder, reference IR executor, sharded Rust code generator |
| `divax-translate` | Emits the generated Cargo workspace (`g00` … `g47` + `divax`) for a game |
| `divax-rt` | 4 GiB guest memory, CPU register state, ALU/VFP/NEON semantics, atomics, write watches |
| `divax-native` | Clean-room PS Vita OS/library HLE, `SceLibc` routines, `gfx` overrides, `vorbis_hook`, and optional DIVA X fast paths (`game-divax`) |
| `divax-sound` | Shared `sceNgs`/`sceAudioOut` HLE, HEVAG/PCM DSP, pure-Rust Symphonia Vorbis streaming |
| `divax-boot` | Process bootstrap, module loader, frame pacer, movie pacing, storage prefetcher |
| `divax-engine` | GXP shader parser, USSE → WGSL/MSL translators, texture decoders, shader cache, `FrameClock` |
| `divax-gpu` | Common renderer facade selecting `divax-vulkan` (Linux, macOS via KosmicKrisp, Windows) or software fallback |
| `divax-audio` | Audio output facade selecting `divax-audio-{linux,macos,windows}` |
| `divax-video` | Shared H.264 picture types and Vulkan video decode helpers |
| `divax-input` / `divax-input-core` | Controller facade, remapping, layouts, and haptics |
| `divax-platform` | OS services facade (high-res clock, thread priority, storage probing, file dialogs) |
| `divax-cli` | `divaxctl` CLI, game host `main_with_game`, installer, and shared game window |
| `divax-debug` | Diagnostic runner (`trace`, `debug`, `profile`, `save`, `analyze`) |
| `divax-ui` | Slint desktop launcher (`DivaX Native`) |

## Per-OS backends (`crates/platform/`)

| OS | Crates |
|---|---|
| `linux/` | `divax-vulkan`, `divax-platform-linux`, `divax-audio-linux`, `divax-video-linux`, `divax-input-linux` |
| `macos/` | `divax-platform-macos`, `divax-audio-macos`, `divax-video-macos`, `divax-input-macos` (uses `divax-vulkan` via KosmicKrisp) |
| `windows/` | `divax-platform-windows`, `divax-audio-windows`, `divax-video-windows`, `divax-input-windows` (uses `divax-vulkan`) |
