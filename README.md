<p align="center">
  <img src="assets/logo.png" width="140" alt="DivaX Native logo">
</p>

<h1 align="center">DivaX Native</h1>

<p align="center">
  <strong>Play Hatsune Miku: Project DIVA X on your Mac, as a native app.</strong><br>
  The PS Vita game is translated into Rust and compiled for Apple Silicon. No emulator.
</p>

<p align="center">
  <a href="https://github.com/ReXecProject/divax-native/releases/latest"><img alt="release" src="https://img.shields.io/github/v/release/ReXecProject/divax-native"></a>
  <img alt="platform" src="https://img.shields.io/badge/platform-macOS%20%C2%B7%20Apple%20Silicon-lightgrey">
  <img alt="language" src="https://img.shields.io/badge/made%20with-Rust-orange">
  <a href="LICENSE"><img alt="licence" src="https://img.shields.io/badge/licence-GPL--2.0-green"></a>
</p>

<p align="center">
  <img src="docs/images/satisfaction.jpg" width="760"
       alt="Project DIVA X running natively on a Mac: the song Satisfaction, mid-play">
  <br>
  <sub><em>Satisfaction</em>, running natively at 120 FPS on an Apple Silicon Mac.</sub>
</p>

---

## What is this?

DivaX Native turns your own copy of *Project DIVA X* (PS Vita, European release) into a Mac app.

Emulators run a console's code one instruction at a time. DivaX does the translation once, when
you install. The game's code becomes Rust and is compiled for your Mac. The parts that came from
the Vita (graphics, sound, files, input, video) are rewritten for macOS. The result is an
ordinary Mac program.

- **Native:** no emulator, no virtual machine.
- **Sharp:** renders up to 6× the Vita's resolution with Metal.
- **Smooth:** 60 FPS, or 120 / unlimited FPS during songs.
- **Simple:** a launcher installs the game, keeps your saves backed up and starts it.

> **You need your own game.** DivaX contains no game files, firmware or keys. You install from
> your own package, licence and key file, and everything made from them stays on your Mac.

## Requirements

- A Mac with Apple Silicon (M1 or newer), macOS 13 or newer, **or** an x86-64 Linux PC with a
  Vulkan 1.3 GPU and glibc 2.34 or newer ([Linux](docs/linux.md))
- About 11 GB of free space while installing (under 3 GB afterwards)
- An internet connection the first time (to download the build tools)
- Your own files:

| File | What it is |
| :--- | :--- |
| `.pkg` | *Project DIVA X*, European release, version 1.00 (`PCSB01007`) |
| `work.bin` | The licence for that package |
| `keys.txt` | Your decryption keys, in DivaX's key file layout. Put it next to the `.pkg` ([Keys](docs/installing.md#keys)). |

## Getting started

1. **Download** `DivaX-Native-v0.2.0-macOS.zip` from
   [Releases](https://github.com/ReXecProject/divax-native/releases/latest), unzip it and move
   **DivaX Native** to Applications.
2. **Open it.** The app is not notarised by Apple yet, so macOS stops it the first time. Go to
   **System Settings → Privacy & Security**, press **Open Anyway** next to DivaX Native and
   confirm. (Or run `xattr -dr com.apple.quarantine "/Applications/DivaX Native.app"` once in
   Terminal.)
3. **Let it set up.** On first launch the app downloads what it needs to build the game: Apple's
   developer tools and Rust. macOS may ask for your password.
4. **Install.** Choose your `.pkg` and `work.bin`, then press **Install**. Translating and
   compiling the game takes several minutes.
5. **Play.** Press **Play** in the Library.

Your settings (resolution, frame rate, controller layout) are under **Graphics** and
**Controls**.

## Controls

| Vita | Keyboard |
| :--- | :--- |
| Cross · Circle · Square · Triangle | Z · X · A · S |
| D-pad | Arrow keys |
| L · R | Q · W |
| Start · Select | Return · Delete |
| Left stick | I · J · K · L |
| Star (scratch) | Space or Shift |
| Touch screen | Mouse |
| Full screen | F11 or ⌃⌘F |

PlayStation, Xbox and Switch controllers work too. Buttons are matched by position, and the
sticks, L3 / R3 or the touchpad play the Star notes.

Every button can be changed under **Controls**: click a binding and press the key or the
controller button you want. The launcher shows when a controller is connected and names its
buttons the way that controller does.

## Your files

Everything is in one folder: `~/Library/Application Support/DivaX/`

```
DivaX/
├── Saves/       your save data
├── Backups/     automatic save backups
├── Game/        the installed game
├── Toolchain/   build tools downloaded by the app
├── Logs/        logs, if something goes wrong
└── settings.toml
```

Saves are backed up after every session, and you can restore one from the Library page.

## Platforms

| Platform | Status |
| :--- | :--- |
| macOS (Apple Silicon) | ✅ Available |
| Windows | 🛠 In progress: Direct3D 12 ([Windows](docs/windows.md)) |
| Linux (x86-64, Vulkan) | 🧪 Preview: one AppImage ([Linux](docs/linux.md)) |
| Android | 🛠 Planned |
| iOS | 🛠 Planned |

## How it works

```
your .pkg ──► decrypt ──► translate to Rust ──► compile ──► native Mac app
                          (every game function)  (on your Mac)
```

1. **Decrypt:** the package is decrypted with your licence and keys.
2. **Translate:** a static recompiler turns the game's ARM code, about 21,000 functions, into
   Rust.
3. **Link:** the translated code is joined with DivaX's native runtime. The runtime covers
   graphics (Metal), sound (Core Audio), video (VideoToolbox), files, threads and input.
4. **Compile:** Rust builds one native program, and the game's shaders are prepared ahead of
   time so play does not stutter.

Want the details? The [documentation](docs/README.md) covers the architecture, the recompiler,
the native runtime, graphics and timing, installing, and development.

## Building from source

```sh
git clone https://github.com/ReXecProject/divax-native.git
cd divax-native
./scripts/bundle-macos.sh          # builds "target/DivaX Native.app"
open "target/DivaX Native.app"
./scripts/bundle-linux.sh          # on Linux: builds target/appimage/DivaX_Native-…-x86_64.AppImage
```

You need Rust 1.88 or newer. Run the tests with `cargo test --workspace --release`.

## Acknowledgements

DivaX Native stands on the work of these projects. Their code is not copied in; DivaX was written
against what they document and how they behave:

- **[Vita3K](https://github.com/Vita3K/Vita3K)**, the PS Vita emulator: the reference for the
  system's behaviour throughout. That includes module semantics and error codes (kernel, I/O, GXM,
  AppUtil, common dialogs, video decoding, JPEG), relocation and module loading, the GXP shader
  format and USSE instruction encodings, the hardware constant bank and SELF structures.
- **[vitasdk](https://github.com/vitasdk)** and **vita-toolchain**: `sce-elf.h` (relocation and
  import formats) and `self.h`.
- **[TeamMolecule's sceutils](https://github.com/TeamMolecule/sceutils)**: SELF and package
  structures.
- **[vgmstream](https://github.com/vgmstream/vgmstream)**: the HEVAG ADPCM predictors.
- **[Capstone](https://www.capstone-engine.org/)**: the independent disassembler the decoder is
  checked against.
- **[Slint](https://slint.dev/)**, **[winit](https://github.com/rust-windowing/winit)** and
  **[objc2](https://github.com/madsmtm/objc2)**: the launcher, the game window and the macOS
  frameworks (Metal, Core Audio, GameController, VideoToolbox) from Rust.

## Legal

DivaX Native is an independent project. It is not affiliated with or endorsed by Sony
Interactive Entertainment, SEGA or Crypton Future Media, and it ships no copyrighted game data.
Use it only with a game you own. *Hatsune Miku: Project DIVA X*, "PlayStation" and "PS Vita" are
trademarks of their owners.

## Licence

[GPL-2.0-or-later](LICENSE)
