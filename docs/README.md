# DivaX Native Documentation

- [architecture.md](architecture.md) — workspace layout, crate responsibilities, and data flow
- [installing.md](installing.md) — installing decrypted game files and data directory layout
- [graphics-and-timing.md](graphics-and-timing.md) — unified Vulkan renderer, WGSL/SPIR-V translation, 60 FPS `FrameClock`, and DRS
- [recompiler.md](recompiler.md) — ARMv7 → Rust static translation and sharded builds
- [runtime.md](runtime.md) — guest CPU, memory layout, and threading (`divax-rt`)
- [native-layer.md](native-layer.md) — clean-room Vita system services, `divax-sound`, and pure-Rust Vorbis
- [linux.md](linux.md) — Linux and Steam Deck build, Vulkan, ALSA/PipeWire, and `evdev` input
- [windows.md](windows.md) — Windows 10/11 build, Vulkan, WASAPI, and XInput / WinRT input
- [development.md](development.md) — building, testing, `divax-debug`, and environment variables
