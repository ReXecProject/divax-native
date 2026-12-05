# Linux

DivaX Native runs on x86-64 Linux as one AppImage. It has the same launcher and the same steps
as on macOS: choose your `.pkg` and `work.bin`, press **Install**, then **Play**. The game is
translated to Rust and compiled on your computer, and everything needed for that is inside the
AppImage, so there is nothing to install and nothing to download.

## Requirements

- An x86-64 processor with SSE4.2 (2008 or newer). Processors with AVX2 get a faster build.
- A GPU and driver with **Vulkan 1.3** (Mesa 22 or newer for AMD and Intel, NVIDIA 515 or newer).
- glibc 2.34 or newer (Ubuntu 22.04, Debian 12, Fedora 35 and newer).
- About 13 GB of free space while installing (under 4 GB afterwards).
- About 8 GB of memory for the build; with 16 GB or more the game is also linked with LTO.

## Getting started

```sh
chmod +x DivaX_Native-*-x86_64.AppImage
./DivaX_Native-*-x86_64.AppImage
```

On first launch the launcher copies its build tools into the data folder (one time, about a
minute). The installer is also in the AppImage:

```sh
./DivaX_Native-*-x86_64.AppImage divaxctl install --pkg game.pkg --license work.bin
```

The data folder is `$XDG_DATA_HOME/divax` (usually `~/.local/share/divax`):

```
divax/
├── Saves/  Backups/  Logs/  settings.toml
├── Game/        the installed game (Game/…/bin/divax and its lib/ folder)
└── Toolchain/   rust/ (compiler), runtime/ (DivaX source and crates), link/, lib/
```

## Platform code

Each platform has its own files, chosen when compiling:

| Part | macOS | Linux | Windows |
| :--- | :--- | :--- | :--- |
| Graphics | `crates/platform/macos/divax-metal` (Metal, MSL) | `crates/platform/linux/divax-vulkan` (Vulkan 1.3, WGSL → SPIR-V with naga) | `crates/platform/windows/divax-d3d12` (Direct3D 12, WGSL → HLSL with naga; draw path in progress, software until then) |
| Choosing the renderer | `crates/divax-gpu` | same | same |
| Sound | `divax-audio/src/macos.rs` (Core Audio) | `divax-audio/src/linux.rs` (ALSA) | `windows.rs` (silent for now) |
| Controllers | `divax-input/src/macos.rs` (GameController) | `divax-input/src/linux.rs` (evdev) | `windows.rs` (none) |
| Movies | `divax-boot/src/video/macos.rs` (VideoToolbox) | `video/linux.rs` (libavcodec) | `windows.rs` (none) |
| Frame clock, priority, background reads | `divax-boot/src/platform/macos.rs` | `platform/linux.rs` | `platform/windows.rs` |
| Guest memory | `divax-rt/src/memory.rs` (`mmap`) | same | same (`VirtualAlloc`) |
| Folders, file dialog | `divax-ui/src/desktop/macos.rs` | `desktop/linux.rs` (xdg-open, zenity or kdialog) | `desktop/windows.rs` |

Shared code calls these through one small interface per part, so adding a platform means adding
files, not changing the shared code.

### Graphics

The Vulkan renderer draws the same passes as the Metal one. The console's USSE shader programs
are translated to WGSL (`divax-gfx/src/wgsl.rs`, a port of the MSL translator), then to SPIR-V in
process by naga: no shader compiler to install. Compiled pipelines are kept in
`vulkan-pipelines.bin` in the game's shader cache.

All vertex streams and uniforms are read from storage buffers, so pipelines do not depend on
vertex formats. Cull mode, winding and depth state are dynamic (Vulkan 1.3).

Switches: `DIVAX_GPU=<part of the name>` picks a GPU, `DIVAX_VULKAN_VALIDATION=1` turns on the
validation layer, `DIVAX_DUMP_WGSL=<dir>` writes every translated shader, and
`DIVAX_FRONT_FACE=cw` flips the front-face winding.

### Frame pacing

Frames are shown with FIFO (VSync) and four swapchain images. With `VK_KHR_present_id` and
`VK_KHR_present_wait` a watcher thread learns when each frame really reached the screen, and the
frame pacer estimates the display's refresh period over the last 128 frames (their span divided
by the whole number of refreshes in it). Pacing then stays locked to the display, so the
renderer never waits long for a swapchain image. Measured on an Intel UHD 630 over 115 s: every
gap on screen was one refresh (16.7 ms), with no repeated refreshes.

`DIVAX_MAILBOX=1` uses MAILBOX instead (lower latency, frames may be replaced before they are
shown). Each frame is submitted in two parts: the draws first (a timeline semaphore tells a
thread the moment they are done), then the copy to the swapchain image after it is acquired.

### Zero copy

`DIVAX_ZERO_COPY=1` lets the GPU read the game's memory in place, as on Apple Silicon: guest
memory is imported with `VK_EXT_external_memory_host` in 64 MiB windows (every 32 MiB, so any
range up to 32 MiB fits in one), and nothing is copied per frame. It is off by default because on
the measured integrated GPU (UHD 630) it saved CPU time (45 s against 49 s over 115 s) but showed
more repeated refreshes (17–160 against 12–17): the GPU reads cacheable host memory more slowly.
Try it on your GPU with `DIVAX_LOG_FPS=1`.

### Slow storage (SD cards, USB sticks, hard disks)

The game reads almost everything from one 2 GB archive at scattered offsets. DivaX records which
256 KiB pieces of the read-only files the game reads, in the order it first needs them
(`Game/<id>/read-profile.txt`, kept up to date every 15 s), and from the next start a background
thread reads them ahead at the lowest CPU and I/O priority, pausing while the game reads and
stopping at a third of free memory (1.5 GB at most). File reads use positioned reads, so threads
reading the same file do not wait on each other; shader-cache and pipeline-cache writes happen on
a background thread. The same code runs on all three systems (idle I/O class on Linux, throttled
I/O on macOS, background mode on Windows). `DIVAX_PREFETCH=0` turns it off, `DIVAX_TRACE_IO=1`
prints reads slower than 8 ms and a summary every 2 s.

### Sound, controllers and movies

- **Sound:** ALSA (`libasound.so.2`, opened at run time), 48 kHz stereo, about 30 ms of buffer,
  written by a real-time thread. On PipeWire and PulseAudio systems ALSA's default device goes
  through them.
- **Controllers:** read from `/dev/input/event*`. Your user needs read access to those devices;
  most distributions give it to the logged-in user. Xbox, PlayStation and Nintendo controllers
  are recognised by vendor.
- **Movies:** FFmpeg's H.264 decoder. The AppImage carries a libavcodec built with that decoder
  only (LGPL); `DIVAX_FFMPEG_DIR` points to another one.

## How the game is compiled

`divaxctl setup` (run by the launcher) prepares `Toolchain/`:

1. **Linker:** the system's `cc` if there is one. Otherwise `rust-lld`, which comes with Rust, and
   `Toolchain/link/`: glibc's start-up objects (from the AppImage) and links to the system's own
   `libc.so.6`, `libm.so.6`, `libgcc_s.so.1` and so on. The game then runs against the glibc it
   was linked with. `DIVAX_LINKER=rust-lld` uses this path even when `cc` exists.
2. **Rust:** the AppImage's toolchain, copied to `Toolchain/rust`.
3. **Runtime:** DivaX's source, copied to `Toolchain/runtime`, with every crate it uses in
   `vendor/`, so the build runs offline.

`divaxctl install` then compiles for this processor:

- `-C target-cpu=x86-64-v3` when it has AVX2, FMA, BMI1/2, F16C, LZCNT and MOVBE;
  `x86-64-v2` (SSE4.2, POPCNT) otherwise. `DIVAX_TARGET_CPU` overrides it (`native`, for one).
- thin LTO with 16 GB of memory or more, none below. `DIVAX_LTO=off|thin|fat` overrides it.
- a RUNPATH of `$ORIGIN/lib`, where the game's copy of the AppImage's libraries is.

## Building the AppImage

```sh
./scripts/bundle-linux.sh        # → target/appimage/DivaX_Native-<version>-x86_64.AppImage
```

The script builds the launcher and `divaxctl` twice (x86-64-v3 and x86-64-v2, fat LTO); the
AppImage's `AppRun` picks one by the processor's flags (`DIVAX_CPU_LEVEL` overrides it). It then
stages the runtime source with `cargo vendor`, copies the Rust toolchain it was run with, builds
FFmpeg's H.264 decoder, and packs it all with appimagetool (zstd).

It needs a C compiler and make (for FFmpeg), curl, and network access the first time. With
`nasm` installed FFmpeg's decoder uses its assembly. Build on the oldest distribution you want
to support: the programs need the glibc of the system they were built on.

Nothing from the game is ever included.
