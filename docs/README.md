# DivaX Native documentation

DivaX Native translates your own PS Vita copies of the *Hatsune Miku: Project DIVA* trilogy
(*Project DIVA X* `PCSB01007`, *Project DIVA F 2nd* `PCSB00554`, and *Project DIVA f* `PCSB00419`)
into native Rust programs for **macOS**, **Windows**, **Linux / Steam Deck**, **Android**, and
**Xbox One (UWP)**.

> [!IMPORTANT]
> You must supply your own game files. DivaX Native does not include game data or decryption
> code, and it does not accept encrypted packages or an encrypted `eboot.bin`. The game
> folder must already be decrypted before you install it.

| Document | Topic |
| :--- | :--- |
| [Installing](installing.md) | Requirements, toolchain setup, installing a decrypted folder, and the data folder |
| [Architecture](architecture.md) | Pipeline, workspace crates, and how translated code links with the native runtime |
| [Recompiler](recompiler.md) | ARMv7 Thumb-2 / VFPv3 / NEON discovery, IR, Rust emission, and verification |
| [Native runtime](runtime.md) | Shared PS Vita system-library layer and optional per-game fast paths |
| [Graphics, sound and timing](graphics-and-timing.md) | Metal, Vulkan, OpenGL ES, Direct3D 12/11, shader cache, audio, movies, and frame pacing |
| [Windows](windows.md) | Desktop Windows builds and Xbox One host setup |
| [Linux and Steam Deck](linux.md) | Vulkan, ALSA/PipeWire, FFmpeg, evdev, and AppImage packaging |
| [Android](android.md) | APK packaging, Vulkan/GLES3 rendering, AAudio, touch controls, and controllers |
| [Xbox One (UWP)](xbox-one.md) | Direct3D 12 port, 1080p/60 FPS, Xbox input, and MSIX packaging |
| [Development](development.md) | Building, testing, packaging, scripted runs, and environment flags |
| [History](history.md) | Engineering milestones and benchmark measurements |

## Project principles

- DivaX contains no Sony SDK files, game assets, or copyrighted game code.
- Installation starts from a game folder the user has already decrypted. DivaX performs no
  decryption, unpacking, or licence handling.
- Guest code is never patched. Frame pacing, display fit, input bindings, and haptics live in the
  native runtime.
- Imports resolve statically to translated bundled modules, native Rust implementations, or
  explicit unsupported traps. There is no runtime syscall VM.
