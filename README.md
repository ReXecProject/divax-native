<div align="center">
  <img src="assets/logo.png" alt="DivaX Native Logo" width="160" />
  <h1>DivaX Native</h1>
  <p><strong>Three PS Vita rhythm classics running natively in Rust — no emulator, no JIT.</strong></p>
  <p>
    <em>Hatsune Miku: Project DIVA f</em> ·
    <em>Project DIVA F 2nd</em> ·
    <em>Project DIVA X</em>
  </p>
</div>

---

**DivaX Native** statically recompiles PlayStation Vita ELF executables into ordinary native Rust binaries ahead of time and links them against a **clean-room** Rust implementation of the Vita system services, a unified **Vulkan** renderer, a pure-Rust audio pipeline, a deterministic **60 FPS** clock, and **native OS controller input**.

> **Clean-room & Legal Notice:** DivaX Native contains no game assets, firmware, keys, or proprietary game code. It builds exclusively from legally owned decrypted game files provided by the user. All runtime, graphics, audio, video, input, and compatibility layers are independently implemented in Rust. DivaX is an independent open-source project not affiliated with Sony Interactive Entertainment, SEGA, or Crypton Future Media.

---

## Supported Games

All three titles now run **stably at a locked 60 FPS** with native audio, graphics, input, and pure-Rust Ogg Vorbis streaming:

| Title | Title ID | Status |
|---|---|---|
| *Hatsune Miku: Project DIVA f* | `PCSB00419` | **Stable** — Playable, fixed 60 FPS, pure-Rust Vorbis |
| *Hatsune Miku: Project DIVA F 2nd* | `PCSB00554` | **Stable** — Playable, fixed 60 FPS, pure-Rust Vorbis |
| *Hatsune Miku: Project DIVA X* | `PCSB01007` | **Stable** — Playable, fixed 60 FPS, pure-Rust Vorbis |

---

## Standout Features

- **Pure-Rust Ogg Vorbis streaming (`divax-sound` + `divax-native::vorbis_hook`)**: Powered by **Symphonia** across all three titles, with clean multi-channel downmixing (`4ch → stereo`), pooled guest buffers (zero heap leak across song switches), and full metadata/comment support.
- **Hardened audio DSP**: `i64`-accumulated HEVAG decoding with saturation clamping, attack-safe peak limiting with smooth exponential release, and finite-sample guards preventing harsh spikes or clipping.
- **Clean-room native subsystem layer (`divax-native`)**:
  - `SceLibc` bulk memory/string routines (`memcpy`, `memmove`, `memset`, `memchr`, `strlen`, `memcmp`, `strcmp`, `strcpy`, `strncpy`) running natively on **all three titles**.
  - Parameterized `gfx` state setters & `DrawCommand::draw` shared natively across all three titles, on top of unified `sceGxm*` HLE.
  - Native `sceNgs*`, `sceAudioOut*`, `sceAudiodec*`, `sceAvPlayer*`, `sceCtrl*`, `sceTouch*`, `sceDisplay*`, file I/O, threading, and memory management.
- **Unified Vulkan renderer (`divax-vulkan`)**: USSE → WGSL → SPIR-V shader translation with NaN/Inf guards, pipeline pre-caching, and zero-copy DMA-BUF video import on Linux.
- **macOS / KosmicKrisp accuracy defaults (`divax-platform-macos`)**:
  - Automatic SPIR-V `Invariant` + `NoContraction` on vertex shaders and safe half-precision sanitization on macOS (eliminating Metal FMA z-fighting and lighting shimmer) **without altering Windows or Linux Vulkan defaults**.
  - Automatic `RLIMIT_NOFILE` raise on launch + single-fd-per-worker prefetching to prevent `EMFILE` on large asset profiles.
  - Direct `ash::ext::metal_surface` creation — zero `ash-window` / `block v0.1.6` future-incompatibility warnings.
- **Deterministic 60 FPS timing (`divax-engine::clock::FrameClock`)**: Smooth wall-clock locking across menus, songs, pauses, and movies.
- **Balanced dynamic resolution**: Targets 1080p @ 60 FPS, scaling gently under sustained GPU load without reacting to CPU-only stalls.
- **Translucent in-game FPS overlay**: Toggle anytime with `F10` (`DIVAX_SHOW_FPS=0` to start hidden).
- **Native OS controller input**: Direct low-latency bindings to each OS's native API with full keyboard remapping, rumble, and automatic per-game save backups.

---

## Platforms & Native Backends

| Platform | Graphics | Audio | Video | Input |
|---|---|---|---|---|
| **Linux / Steam Deck** | Vulkan | ALSA `default` (PipeWire / PulseAudio / dmix; `hw:` fallback) | DMA-BUF zero-copy / software fallback | Kernel `evdev` + force feedback |
| **macOS (Apple Silicon)** | Vulkan (KosmicKrisp) | Core Audio | VideoToolbox | Apple `GameController` |
| **Windows** | Vulkan | WASAPI | Media Foundation | XInput + WinRT HID |
| **Android** | Vulkan | AAudio | MediaCodec | Native Activity input + touch |

---

## Quick Start

### Build from source

```bash
cargo build --release --bins
```

Produces:
- `target/release/divax` — desktop launcher UI (Slint)
- `target/release/divaxctl` — CLI installer, recompiler, and shader tools
- `target/release/divax-debug` — verbose diagnostic runner (auto-enables tracing and `F12` frame dumps)

On macOS, build the self-contained app bundle with:

```bash
./scripts/bundle-macos.sh
```

### In-game hotkeys

| Key | Action |
|---|---|
| `F10` | Toggle top-right FPS overlay |
| `F11` | Toggle fullscreen |
| `F12` | Capture current frame dump (when `DIVAX_DUMP_DIR` is set, automatic in `divax-debug`) |

### Useful environment variables

| Variable | Purpose |
|---|---|
| `DIVAX_SHADER_INVARIANT=0\|1` | Override vertex SPIR-V `Invariant`/`NoContraction` (defaults `1` on macOS, `0` elsewhere) |
| `DIVAX_SHADER_FAST=0\|1` | Override half-precision sanitization shortcut (defaults `0` on macOS) |
| `DIVAX_MAILBOX=1` | Prefer mailbox present mode (reduces `wait_image` hitches on Linux/Intel) |
| `DIVAX_SHOW_FPS=0` | Start with the in-game FPS overlay hidden |
| `DIVAX_ALSA_DEVICE=hw:0,0` | Override Linux ALSA output device |
| `DIVAX_VIDEO_ZERO_COPY=0` | Force CPU copies instead of DMA-BUF video import |
| `DIVAX_TEXTURE_MB=<n>` | Override texture cache budget (MiB) |
| `DIVAX_TRACE_SOUND=1` | Trace Vorbis stream open/close and audio diagnostics |

---

## Documentation

See [docs/README.md](docs/README.md) for architecture, installing, graphics & timing, recompiler, runtime, native layer, platform notes, and development guides.

## License

AGPL-3.0-only.
