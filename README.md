# DivaX Native

DivaX Native recompiles *Hatsune Miku: Project DIVA f*, *Project DIVA F 2nd*, and *Project DIVA X* from PlayStation Vita ELF executables into ordinary native Rust binaries.

There is no emulator and no JIT at runtime: each game's ARMv7 code is statically translated to Rust and compiled ahead of time, linked against a clean-room implementation of the Vita system services, a unified **Vulkan** renderer, a deterministic **60 FPS** clock, low-latency audio, and **native OS controller input**.

> **Legal notice:** DivaX ships no game files, firmware, or keys. It only installs from decrypted files you legally own. DivaX is an independent project not affiliated with Sony Interactive Entertainment, SEGA, or Crypton Future Media.

---

## Supported Games

| Title | Title ID | Status |
|---|---|---|
| *Hatsune Miku: Project DIVA f* | `PCSB00419` | Playable — fixed 60 FPS |
| *Hatsune Miku: Project DIVA F 2nd* | `PCSB00554` | Playable — fixed 60 FPS |
| *Hatsune Miku: Project DIVA X* | `PCSB01007` | Playable — fixed 60 FPS |

---

## Features

- **Static ARMv7 → Rust recompilation** (`divax-translate`) with deterministic AET 2D loop-boundary fixes for all three titles.
- **Unified Vulkan renderer** (`divax-vulkan`) on every platform (KosmicKrisp on macOS), with USSE → WGSL → SPIR-V translation, NaN/Inf guards, pipeline caching, and zero-copy DMA-BUF video import on Linux.
- **Fixed 60 FPS timing engine** (`divax-engine::clock::FrameClock`) locked to real wall-clock time across menus, loading, movies, and gameplay.
- **Balanced dynamic resolution** targeting 1080p @ 60 FPS; scales gently under sustained GPU load without dropping on CPU-only stalls.
- **Translucent in-game FPS overlay** in the top-right corner (`F10` to toggle, `DIVAX_SHOW_FPS=0` to start hidden). Clean window title with no resolution-scale clutter.
- **Low-latency native audio** (`divax-sound`): shared desktop audio on Linux (`default` / PipeWire / PulseAudio / dmix so browsers and other apps keep working), Core Audio on macOS, WASAPI on Windows, and AAudio on Android.
- **Native OS controller input**: binds directly to each operating system's native input API for deterministic, low-latency response across generic and standard controllers.

---

## Platforms & Native Input

| Platform | Graphics | Audio | Input |
|---|---|---|---|
| **Linux / Steam Deck** | Vulkan | ALSA `default` (shared PipeWire/PulseAudio/dmix; `hw:` fallback) | Native kernel `evdev` + force feedback |
| **macOS** | Vulkan (bundled KosmicKrisp) | Core Audio | Native Apple `GameController` |
| **Windows** | Vulkan | WASAPI | Native XInput + WinRT HID |
| **Android** | Vulkan | AAudio | Native Activity input + touch pad |

Every platform supports standard and generic controllers exposed through its native OS APIs, plus full keyboard remapping and per-game save backups.

---

## Quick Start

### Build from source

```bash
cargo build --release --bins
```

This produces:
- `target/release/divax` — desktop launcher UI
- `target/release/divaxctl` — CLI installer, recompiler, and shader tools
- `target/release/divax-debug` — verbose diagnostic runner (auto-enables full tracing and `F12` frame dumps)

### In-game hotkeys

| Key | Action |
|---|---|
| `F10` | Toggle top-right FPS overlay |
| `F11` | Toggle fullscreen |
| `F12` | Capture current frame dump (when `DIVAX_DUMP_DIR` is set, automatic in `divax-debug`) |

### Useful environment variables

| Variable | Purpose |
|---|---|
| `DIVAX_MAILBOX=1` | Prefer mailbox present mode (lowers `wait_image` hitches on Linux/Intel) |
| `DIVAX_SHOW_FPS=0` | Start with the in-game FPS overlay hidden |
| `DIVAX_ALSA_DEVICE=hw:0,0` | Override Linux ALSA output device |
| `DIVAX_VIDEO_ZERO_COPY=0` | Force CPU copies instead of DMA-BUF video import |
| `DIVAX_TEXTURE_MB=<n>` | Override texture cache budget (MiB) |

---

## Documentation

See [docs/README.md](docs/README.md) for architecture, installing, graphics & timing, recompiler, runtime, native layer, platform notes, and development guides.

## License

AGPL-3.0-only.
