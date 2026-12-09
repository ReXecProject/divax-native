# Architecture

## The pipeline

```text
your decrypted game folder (app0/ + exec/eboot.elf)
            │
            ▼
 ┌──────────────────────┐   param.sfo, eboot.elf, guest modules; no decryption here
 │ divax-container      │   (PKG/PFS/RIF/SELF readers remain for `divaxctl` diagnostics)
 └──────────┬───────────┘
            ▼
 ┌──────────────────────┐   ELF/PRX segments, SCE module info, NID imports & exports
 │ divax-loader         │
 └──────────┬───────────┘
            ▼
 ┌──────────────────────┐   Discovers functions & exact body ranges (exports, calls,
 │ divax-analyze        │   jump tables, code pointers)
 └──────────┬───────────┘
            ▼
 ┌──────────────────────┐   ARMv7 Thumb-2 / VFPv3 / NEON → IR → Rust workspace
 │ divax-codegen        │   (sharded guest crates g00 … g47)
 └──────────┬───────────┘
            ▼
 ┌──────────────────────┐   Links guest crates with shared native runtime crates
 │ cargo build / target │   -> Native binary (macOS .app, Windows .exe, Linux ELF,
 └──────────────────────┘      Android .apk, or Xbox One UWP .msix)
```

`divaxctl install` drives this pipeline on desktop targets, with `--android` and `--xbone` packaging installed builds for Android and Xbox One.

## Workspace crates

| Crate | Role |
| :--- | :--- |
| `divax-core` | Shared game catalog (`DivaX`, `DivaF2nd`, `DivaF`), TOML settings, cross-OS data paths, install stages, toolchain detection |
| `divax-container` | SFO reader for the installer; PKG/PFS/RIF and SELF→ELF readers for the advanced `divaxctl` utilities |
| `divax-loader` | ELF/PRX segment loader, `sceModuleInfo` parser, VitaSDK system NID map (`nidmap.tsv`) |
| `divax-analyze` | Static ARM/Thumb-2 control-flow discovery and exact function body range solver |
| `divax-codegen` | Thumb-2 / VFPv3 / NEON decoder, IR builder, reference IR executor, sharded Rust code generator |
| `divax-rt` | Execution runtime: 4 GiB guest memory (`mmap`/`VirtualAlloc`/`VirtualAllocFromApp`), thread CPU state, exact ALU/VFP/NEON semantics, atomic `LDREX`/`STREX`, write watches |
| `divax-native` | Shared PS Vita OS/library HLE plus optional isolated per-game native fast paths (`game-divax`) |
| `divax-boot` | Process bootstrap, module loader, host thread/file/display/input/video platform table, frame pacer, slow-storage prefetcher |
| `divax-gfx` | GXP shader parser, PowerVR USSE → MSL/WGSL translators, software rasterizer, Vita texture decoders, wide-screen compositor, shader cache |
| `divax-gpu` | Common renderer frontend selecting Metal, Vulkan, OpenGL ES 3.0, Direct3D 12, Direct3D 11, or software |
| `crates/platform/macos/divax-metal` | Apple Metal renderer (`naga`-free direct MSL translation) |
| `crates/platform/linux/divax-vulkan` | Vulkan 1.3/1.1 + OpenGL ES 3.0 renderer (WGSL → SPIR-V / GLSL via `naga`) for Linux, Steam Deck, and Android |
| `crates/platform/windows/divax-d3d12` | Direct3D 12 renderer (with desktop Direct3D 11 fallback; **pure D3D12 only** on Xbox One UWP) |
| `crates/platform/xbox/divax-xbone` | Xbox One UWP (`xbone`) host shell (`CoreApplication`, `BackRequested` B-button guard, dedicated Xbox bindings, `AppxManifest.xml` + MSIX icon generator) |
| `divax-audio` | Core Audio (macOS), ALSA/PipeWire (Linux), WASAPI (Windows desktop & UWP), AAudio (Android) |
| `divax-input` | Native controllers & haptics (`GameController`, `evdev` + Steam Deck, XInput + HID `RawGameController`, WinRT Xbox `Gamepad`, Android input + JNI vibrators) |
| `divax-cli` | `divaxctl` CLI, game host `main_with_game`, Android APK & Xbox One MSIX builders |
| `divax-ui` | Cross-platform Slint launcher (`DivaX Native`) |

## How translated and native code meet

Every discovered guest function compiles as `g_<address>(cpu, mem)`.

1. **Direct calls (`bl`)** emit direct Rust calls to `g_<target>`.
2. **Indirect calls** dispatch through a static sorted address table (`divax_rt::exec`).
3. **Engine fast paths (`divax-native`):** Games with `has_native_overrides` (currently *Project DIVA X* via feature `game-divax`) substitute selected hot engine functions directly at link time cleanly separated from other titles.
4. **System imports:** Every import stub resolves statically to either a translated bundled module (`libc`, `libfios2`, `libult`, etc.), a clean-room `divax-native` implementation (`sceGxm*`, `sceNgs*`, `sceAudioOut*`, `sceKernel*`, `sceIo*`, `sceFios2*`, `sceCtrl*`, `sceTouch*`, `sceAvcdec*`, `sceSaveDataDialog*`), or an explicit `unreachable`/`unsupported` trap.

## Platform isolation

Platform-specific graphics, audio, video, memory reservation, and input live inside dedicated OS backends (`divax-metal`, `divax-vulkan`, `divax-d3d12`, `divax-xbone`, `divax-audio`, `divax-input`, `divax-boot/src/{platform,video}`), leaving `divax-core`, `divax-codegen`, `divax-analyze`, `divax-rt`, and `divax-native` independent of OS APIs. On Xbox One (`target_vendor = "uwp"`), `divax-d3d12` compiles strictly without D3D11 and `divax-input` compiles strictly with the dedicated Xbox One controller backend.
