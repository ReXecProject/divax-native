# History

Key engineering milestones that shaped DivaX Native:

1. **Loader (`divax-loader`):** Pure-Rust ELF/PRX segment and module-info reader for the game and its bundled modules.
2. **Static analysis & decoder (`divax-analyze`, `divax-codegen`, `divax-rt`):** Static Thumb-2, VFPv3, and NEON decoder and control-flow recovery cross-checked against Capstone across ~21,000 functions, backed by a single semantic core (`divax-rt`) and compiled Rust round-trip verification tests.
3. **Native runtime & zero-import execution (`divax-native`):** Replaced hot PS Vita subsystems (`sceGxm`, sound mixing, synchronization, threading, FIOS2 file I/O, H.264 video, save data) with native Rust implementations cleanly eliminating runtime syscall tables.
4. **macOS desktop app (`divax-metal`, `divax-ui`):** Native Metal renderer with direct guest memory access, pre-cached shaders, display-locked VSync frame pacing, real-time Core Audio output, and Slint launcher (`v0.1.0` – `v0.2.0`).
5. **Cross-platform expansion: Windows, Linux, Android (`v0.3.0`):** Added Direct3D 12 / 11 + WASAPI + Media Foundation on Windows, Vulkan 1.3 + ALSA/PipeWire + bundled H.264-only FFmpeg + AppImage on Linux, and direct Rust APK generation + Vulkan/GLES3 + AAudio + touch controls on Android.
6. **Multi-game trilogy modularization:** Shared Vita OS HLE across *Project DIVA X* (`PCSB01007`), *Project DIVA F 2nd* (`PCSB00554`), and *Project DIVA f* (`PCSB00419`), keeping *Project DIVA X* native overrides cleanly gated behind `game-divax`.
7. **Xbox One UWP (`xbone`) pure Direct3D 12 port:** Added `crates/platform/xbox/divax-xbone`, strict D3D12-only UWP rendering (excluding D3D11), AMD Jaguar (`btver2`) target tuning at 1080p / 60 FPS, UWP lazy-committed `GuestMemory` with explicit writable page touch, `BackRequested` Dev Home guard, dedicated Xbox One controller bindings & Impulse Trigger haptics, and automated `.msix` packaging/signing built on Windows.
8. **Universal / Steam Deck controllers and documentation refresh:** Added desktop Windows HID `RawGameController` alongside XInput, Valve Steam Deck `evdev`/`hid-steam` analog trigger & rumble support on Linux, Android `AXIS_RX`/`AXIS_RY` and per-device layout handling, and rewrote all repository documentation.
