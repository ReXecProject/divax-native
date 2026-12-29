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

**DivaX Native** statically recompiles PlayStation Vita ELF executables ahead of time into ordinary native Rust binaries and links them against a **clean-room** Rust implementation of the Vita system services, a unified **Vulkan** renderer, a pure-Rust audio pipeline, a deterministic **60 FPS** clock, and **native OS controller input**.

> **Clean-room & Legal Notice:** DivaX Native contains no game assets, firmware, keys, or proprietary game code. It builds exclusively from legally owned decrypted game files provided by the user. DivaX is an independent open-source project not affiliated with Sony Interactive Entertainment, SEGA, or Crypton Future Media.

---

## Supported Games

All three titles run at a locked **60 FPS** with native graphics, pure-Rust Ogg Vorbis streaming, and native OS input:

| Title | Title ID | Status |
|---|---|---|
| *Hatsune Miku: Project DIVA f* | `PCSB00419` | **Stable** — Playable, fixed 60 FPS, pure-Rust Vorbis |
| *Hatsune Miku: Project DIVA F 2nd* | `PCSB00554` | **Stable** — Playable, fixed 60 FPS, pure-Rust Vorbis |
| *Hatsune Miku: Project DIVA X* | `PCSB01007` | **Stable** — Playable, fixed 60 FPS, pure-Rust Vorbis |

---

## Supported Platforms

Each operating system builds and installs games **natively for itself** — no cross-build targets or extra packaging options in the launcher:

| Platform | Graphics | Audio | Video | Input |
|---|---|---|---|---|
| **Linux / Steam Deck** | Vulkan 1.3 | ALSA `default` (PipeWire / PulseAudio; `hw:` fallback) | Vulkan / libavcodec (DMA-BUF or CPU) | Kernel `evdev` + force feedback |
| **macOS (Apple Silicon)** | Vulkan (KosmicKrisp) | Core Audio | VideoToolbox | Apple `GameController` |
| **Windows 10/11 (x86-64)** | Vulkan 1.3 | WASAPI | Vulkan / Media Foundation | XInput + WinRT HID |

---

## Highlights

- **Pure-Rust Ogg Vorbis streaming (`divax-sound` + `divax-native::vorbis_hook`)**: Powered by **Symphonia** across all three titles, with lazy stream opening for `ov_fopen`, clean 4ch → stereo downmixing, pooled guest buffers, and full metadata/comment support.
- **Hardened audio DSP**: `i64`-accumulated HEVAG decoding with saturation clamping, attack-safe peak limiting, and finite-sample guards.
- **Clean-room native subsystem layer (`divax-native`)**:
  - `SceLibc` bulk memory/string routines (`memcpy`, `memmove`, `memset`, `memchr`, `strlen`, `memcmp`, `strcmp`, `strcpy`, `strncpy`) on all three titles.
  - Shared `gfx` state setters & `DrawCommand::draw` across all three titles on top of unified `sceGxm*` HLE.
  - Native `sceNgs*`, `sceAudioOut*`, `sceAudiodec*`, `sceAvPlayer*`, `sceCtrl*`, `sceTouch*`, `sceDisplay*`, file I/O, threading, and memory management.
- **Unified Vulkan renderer (`divax-vulkan`)**: USSE → WGSL → SPIR-V shader translation via `naga`, pipeline pre-caching, per-rect surface copy tracking, optional `VK_EXT_attachment_feedback_loop_layout`, and zero-copy DMA-BUF video import on Linux.
- **Deterministic 60 FPS timing (`divax-engine::clock::FrameClock`)**: Smooth wall-clock pacing across menus, songs, pauses, and movies.
- **Optional balanced dynamic resolution** (`dynamic-resolution` setting) targeting 60 FPS.
- **Translucent FPS overlay** (`F10`), fullscreen toggle (`F11`), and `F12` frame dump capture.

---

## Quick Start

Requires Rust **1.88 or newer**.

```bash
cargo build --release -p divax-ui -p divax-cli -p divax-debug
```

Produces (under `target/release/`):
- `divax` — desktop launcher UI (Slint)
- `divaxctl` — CLI installer, recompiler, and shader tools
- `divax-debug` — verbose diagnostic runner

Platform bundle scripts:

```bash
./scripts/bundle-linux.sh                    # Linux AppImage
./scripts/bundle-macos.sh                    # macOS .app bundle
powershell -File scripts\bundle-windows.ps1  # Windows portable .exe
```

### In-game hotkeys

| Key | Action |
|---|---|
| `F10` | Toggle top-right FPS overlay |
| `F11` | Toggle fullscreen |
| `F12` | Capture current frame dump (when `DIVAX_DUMP_DIR` is set) |

### Common environment variables

| Variable | Purpose |
|---|---|
| `DIVAX_DATA_DIR` | Override DivaX data directory (installs, saves, cache, logs) |
| `DIVAX_RUNTIME` | Override runtime source path during `install --rebuild` |
| `DIVAX_FEEDBACK_LOOP=1` | Keep self-sampling passes in one render pass (zero surface copies) |
| `DIVAX_LOG_FPS=1` | Log periodic frame timing summaries |
| `DIVAX_LOG_PASSES=1` | Log per-pass GPU timings |
| `DIVAX_LOG_DRAWS=1` | Log the slowest indexed draws |
| `DIVAX_SHOW_FPS=0\|1` | Override initial FPS overlay visibility |
| `DIVAX_TRACE_SOUND=1` | Trace Vorbis stream open/close and audio diagnostics |

---

## Documentation

See [docs/README.md](docs/README.md) for architecture, installing, graphics & timing, recompiler, runtime, native layer, platform guides, and development reference.

## License

AGPL-3.0-only.
