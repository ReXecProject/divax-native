# Linux and Steam Deck

DivaX Native runs natively on **x86-64 Linux** and **Steam Deck** (SteamOS Game Mode and Desktop
Mode) as a self-contained AppImage with zero external runtime dependencies beyond the system graphics
driver and glibc.

## Requirements

- x86-64 CPU with SSE4.2 (AVX2 gives faster compilation; build automatically picks `-C target-cpu=x86-64-v3` or `x86-64-v2`).
- GPU driver supporting **Vulkan 1.3** (Mesa 22+ for AMD/Intel, NVIDIA 515+).
- glibc 2.34 or newer.
- ~13 GB free disk space during installation (under 4 GB per installed game afterwards).
- 8 GB RAM minimum to compile games (16 GB+ enables thin LTO).

## Getting started

```sh
chmod +x DivaX_Native-*-x86_64.AppImage
./DivaX_Native-*-x86_64.AppImage
```

On first launch the AppImage unpacks its bundled compiler, linker (`rust-lld`), and runtime into
`$XDG_DATA_HOME/divax/Toolchain` (typically `~/.local/share/divax/Toolchain`), then builds games
offline.

CLI installation works directly from the AppImage as well:

```sh
./DivaX_Native-*-x86_64.AppImage divaxctl install --assets <decrypted-folder>
```

## Steam Deck support

DivaX Native supports Steam Deck directly in both **SteamOS Game Mode** and **Desktop Mode**:

- **Input & rumble:** `crates/divax-input/src/linux.rs` reads `/dev/input/event*` natively via
  `evdev` for both Valve's `hid-steam` driver (`0x28de`, Desktop Mode, including `ABS_HAT2Y`/`ABS_HAT2X`
  analog triggers) and Steam Input's virtual Xbox controller (`xpad`, Game Mode), with per-model LRA
  vibration tuning (`Model::SteamDeck`) over `FF_RUMBLE`.
- **Controls:** Face buttons follow physical Xbox/PlayStation positions automatically; clicking L3/R3
  or flicking sticks plays Star notes, and any input can be rebound under **Controls**.
- **Display:** native window resolution, stretched to the window, with FXAA edge anti-aliasing
  and depth of field on by default in all three games; dynamic resolution is opt-in only. The
  default window fits the 16:10 `1280×800` panel cleanly.

## Graphics, sound, video, and I/O

- **Vulkan 1.3 (`crates/platform/linux/divax-vulkan`):** Translates USSE shaders to WGSL (`divax-engine`)
  and compiles them to SPIR-V in-process with `naga`, caching pipelines in `shaders/vulkan-pipelines.bin`.
  Uses `VK_KHR_present_id`/`VK_KHR_present_wait` for display-locked FIFO pacing (`DIVAX_MAILBOX=1`
  switches to MAILBOX).
- **Sound (`crates/platform/linux/divax-audio-linux`):** direct ALSA hardware playback
  (`hw:CARD,DEV` for the analog output, bypassing PipeWire/PulseAudio and any resampler) at
  48 kHz stereo with a ~4 ms device buffer, 2.67 ms mixer quantum and real-time audio threads;
  falls back to ALSA `default` when the hardware PCM is unavailable. `DIVAX_ALSA_DEVICE`,
  `DIVAX_AUDIO_DEVICE` and `DIVAX_AUDIO_LATENCY_US` override the device or latency.
- **Movies (`divax-boot/src/video/linux.rs`):** Bundles a minimal H.264-only LGPL `libavcodec` inside
  the AppImage (`DIVAX_FFMPEG_DIR` overrides it).
- **Slow storage prefetch (`divax-boot/src/prefetch.rs`):** Records accessed 256 KiB archive slices
  in `read-profile.txt` and pre-warms them asynchronously at idle I/O priority (`DIVAX_PREFETCH=0`
  disables it).

## Building the AppImage

```sh
./scripts/bundle-linux.sh    # -> target/appimage/DivaX_Native-<version>-x86_64.AppImage
```

The script compiles dual x86-64-v3 / x86-64-v2 binaries, vendors Cargo crates, builds the H.264-only
FFmpeg decoder, and packages everything with `appimagetool`.
