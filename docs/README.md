# DivaX Native Documentation

- [architecture.md](architecture.md) — workspace layout, crate responsibilities, and data flow
- [installing.md](installing.md) — installing games from decrypted Vita files
- [graphics-and-timing.md](graphics-and-timing.md) — unified Vulkan renderer, USSE → WGSL translation, fixed 60 FPS `FrameClock`, balanced DRS, and FPS overlay
- [recompiler.md](recompiler.md) — ARMv7 → Rust static translation (`divax-translate`) and per-title AET loop fixes
- [runtime.md](runtime.md) — guest CPU, memory layout, and threading (`divax-rt`)
- [native-layer.md](native-layer.md) — clean-room Vita system services and `divax-sound`
- [linux.md](linux.md) — Linux / Steam Deck build, Vulkan, shared ALSA `default` audio, and native `evdev` input
- [windows.md](windows.md) — Windows build, Vulkan, WASAPI audio, and native XInput / WinRT input
- [android.md](android.md) — Android APK packaging, Vulkan, AAudio, and native input
- [development.md](development.md) — debugging with `divax-debug`, `F12` frame dumps, tests, and environment variables
- [modernization.md](modernization.md) — modernization milestones and completed cleanup
- [history.md](history.md) — project history
