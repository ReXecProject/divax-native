# DivaX Native documentation

DivaX Native translates your own PS Vita copies of the *Hatsune Miku: Project DIVA* trilogy
(*Project DIVA X* `PCSB01007`, *Project DIVA F 2nd* `PCSB00554`, and *Project DIVA f* `PCSB00419`)
into native Rust programs for **macOS**, **Windows**, **Linux / Steam Deck**, **Android**, and
**Xbox One (UWP)**.

| Document | Topic |
| :--- | :--- |
| [Architecture](architecture.md) | Pipeline, workspace crates, and how translated code links with the native runtime |
| [Recompiler](recompiler.md) | ARMv7 Thumb-2 / VFPv3 / NEON discovery, IR, Rust emission, and verification |
| [Native runtime](runtime.md) | Shared PS Vita OS/library layer and optional per-game native fast paths |
| [Graphics, sound and timing](graphics-and-timing.md) | Metal, Vulkan, OpenGL ES, Direct3D 12/11, shader cache, audio, movies, and frame pacing |
| [Installing and the data folder](installing.md) | Toolchain setup, installing from a decrypted folder, and per-OS data folders |
| [Windows](windows.md) | Desktop Windows builds (D3D12/D3D11, XInput + HID controllers) and Xbox One host setup |
| [Linux and Steam Deck](linux.md) | Vulkan 1.3, ALSA/PipeWire, FFmpeg, evdev & Steam Deck support, AppImage |
| [Android](android.md) | On-device APK packaging, Vulkan/GLES3 rendering, AAudio, touch controls, controllers |
| [Xbox One (UWP)](xbox-one.md) | Pure D3D12 `xbone` port, 1080p/60 FPS, dedicated Xbox input, MSIX build on Windows |
| [Development](development.md) | Building, testing, cross-checking, packaging, scripted runs, and environment flags |
| [History](history.md) | Engineering milestones and benchmark measurements |

## Ground rules

- **Strict clean-room implementation:** no Sony SDK files, no game assets or copyrighted code, and no
  decryption keys exist anywhere in the repository. Keys are supplied externally by the user via
  a decrypted game folder.
- **No binary patching of guest code:** runtime behaviour rules (frame pacing, display fit, input
  bindings, haptics) live cleanly in the native runtime.
- **No dynamic syscall VM:** imports are statically resolved either to translated bundled modules,
  clean-room native Rust replacements, or explicit `unreachable`/`unsupported` traps.
