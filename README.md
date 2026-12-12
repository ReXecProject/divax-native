<p align="center">
  <img src="assets/logo.png" width="140" alt="DivaX Native logo">
</p>

<h1 align="center">DivaX Native</h1>

<p align="center">
  <strong>Hatsune Miku: Project DIVA X, Project DIVA F 2nd, and Project DIVA f as native programs for macOS, Windows, Linux (including Steam Deck), Android, and Xbox One (UWP).</strong><br>
  Static ARMv7 Thumb-2 recompiler and native Rust runtime. No emulator.
</p>

<p align="center">
  <a href="https://github.com/ReXecProject/divax-native/releases/latest"><img alt="release" src="https://img.shields.io/github/v/release/ReXecProject/divax-native"></a>
  <img alt="platforms" src="https://img.shields.io/badge/platforms-macOS%20%C2%B7%20Windows%20%C2%B7%20Linux%20%C2%B7%20Steam%20Deck%20%C2%B7%20Android%20%C2%B7%20Xbox%20One-lightgrey">
  <img alt="language" src="https://img.shields.io/badge/made%20with-Rust-orange">
  <a href="LICENSE"><img alt="licence" src="https://img.shields.io/badge/licence-GPL--2.0-green"></a>
</p>

<p align="center">
  <img src="docs/images/satisfaction.jpg" width="760"
       alt="Project DIVA X running natively: the song Satisfaction, mid-play">
  <br>
  <sub><em>Satisfaction</em>, running natively at 120 FPS.</sub>
</p>

---

## What is DivaX Native?

DivaX Native runs the *Hatsune Miku: Project DIVA* trilogy on modern systems without an emulator.
During installation it translates the game's ARMv7 Thumb-2, VFPv3, and NEON code into Rust,
compiles that code for your computer, and links it against native graphics, audio, video, input,
file, and threading backends.

The result is an ordinary native program: fast startup, high frame rates, high resolutions, and
native controllers and audio devices.

> [!IMPORTANT]
> **You must provide your own game files, already decrypted.** DivaX Native does not include game
> data or decryption code, and it cannot open encrypted packages or an encrypted
> `eboot.bin`. Prepare a decrypted game folder with the tools you normally use, then install it
> with DivaX. See [Installing](docs/installing.md).

---

## Supported games

| Game | Region | Version | Title ID | Status |
| :--- | :--- | :--- | :--- | :--- |
| *Hatsune Miku: Project DIVA X* | Europe | 1.00 | `PCSB01007` | Playable |
| *Hatsune Miku: Project DIVA F 2nd* | Europe | 1.00 | `PCSB00554` | Playable |
| *Hatsune Miku: Project DIVA f* | Europe | 1.00 | `PCSB00419` | Playable |

---

## Platforms

| Platform | Graphics | Sound | Video | Distribution / Packaging |
| :--- | :--- | :--- | :--- | :--- |
| **macOS** 13+ · Apple Silicon | Metal | Core Audio | VideoToolbox | `DivaX Native.app` (`.zip`) |
| **Windows** 10 / 11 · x86-64 | Direct3D 12 (D3D11 fallback) | WASAPI | Media Foundation | Native `.exe` build |
| **Linux / Steam Deck** · x86-64 | Vulkan 1.3 | ALSA / PipeWire | FFmpeg (`libavcodec`, LGPL) | `.AppImage` |
| **Android** 9+ · arm64 | Vulkan 1.1 (OpenGL ES 3.0 fallback) | AAudio | MediaCodec | Signed `.apk` built by the PC launcher |
| **Xbox One (UWP)** · Dev Mode | Direct3D 12 | WASAPI (UWP) | Media Foundation | Signed `.msix` built from a **Windows PC** |

> [!NOTE]
> Native **Windows builds** are provided. Building the **Xbox One UWP** `.msix` requires a Windows
> PC with Microsoft C++ Build Tools and the Windows 10/11 SDK (`makeappx.exe`, `signtool.exe`),
> plus Rust nightly and `rust-src`. See [Xbox One](docs/xbox-one.md).

---

## Features

- **Native recompilation:** the game's code becomes Rust once, then runs as compiled native code.
- **Three games, one runtime:** *Project DIVA X*, *F 2nd*, and *f* share the same native platform
  layer, with separate saves, backups, and shader caches per title.
- **Native resolution and frame rate:** menus render at the window's resolution (the monitor's in
  full screen); only song gameplay adapts its internal resolution to hold 60 FPS. The frame rate
  — 60 / 120 / unlimited — applies everywhere, menus and movies included.
- **Native controllers:** macOS `GameController`, Windows XInput + `RawGameController`, Linux
  `evdev`, Android input, and Xbox One WinRT `Gamepad`.
- **Desktop launcher:** sets up build tools, installs games, manages per-game saves and backups,
  and builds Android APKs and Xbox One MSIX packages.
- **Optional hardware video decoding:** VA-API or NVDEC on Linux (Intel, AMD, NVIDIA), VideoToolbox on macOS, Media Foundation
  on Windows, and MediaCodec on Android, with a software fallback.

---

## Controllers

| Platform | Controller backends | Supported hardware |
| :--- | :--- | :--- |
| **macOS** | Apple `GameController` | DualSense, DualShock 4, Xbox, Switch Pro / Joy-Con, Steam Deck, 8BitDo, MFi, generic HID |
| **Windows** | XInput + WinRT HID (`RawGameController`) | Xbox, DualSense, DualShock 4, Switch Pro, Steam Deck, 8BitDo, GameSir, generic USB/Bluetooth |
| **Linux / Steam Deck** | Kernel `evdev` + `FF_RUMBLE` | Steam Deck, DualSense, DualShock 4, Xbox, Switch Pro, 8BitDo, generic HID |
| **Android** | Activity input events + touch pad | Xbox, DualSense, DualShock 4, Switch Pro, Steam Deck (Bluetooth), Backbone, Razer Kishi, GameSir, 8BitDo, generic HID |
| **Xbox One (UWP)** | WinRT `Gamepad` | Xbox One / Series controllers |

On desktop, Android, and Steam Deck, buttons are matched by physical position and can be rebound
under **Controls**. Rumble is tuned per controller model. Xbox One uses its dedicated Xbox profile.

| Vita input | Default keyboard |
| :--- | :--- |
| Cross · Circle · Square · Triangle | Z · X · A · S |
| D-pad | Arrow keys |
| L · R | Q · W |
| Start · Select | Return · Delete |
| Left stick | I · J · K · L |
| Star (scratch) | Space or Shift |
| Touch screen | Mouse |
| Full screen | F11 (rebindable) |

---

## Getting started

1. **Download or build** the launcher for your OS (**macOS**, **Windows**, or **Linux**).
2. **Set up the build tools:** on first launch the launcher configures Rust (`>= 1.88`) and the
   native C/C++ build tools. You can also run `divaxctl setup`.
3. **Prepare your game folder:** it must already be decrypted and contain `sce_sys`,
   `eboot.elf` (or `exec/eboot.elf`), and the game assets. Encrypted packages and `eboot.bin`
   files are not accepted.
4. **Install:** open the **Install** page, choose the folder, and press **Install**. Recompilation
   and shader pre-caching run once per game.
5. **Optional targets:**
   - **Android:** open **Install → Android**, press **Build APK**, and copy the signed APK to the
     phone ([Android](docs/android.md)).
   - **Xbox One (Windows PC only):** open **Install → Xbox One (UWP)**, press **Build MSIX**, and
     deploy to Xbox Dev Mode ([Xbox One](docs/xbox-one.md)).

---

## Data folder

| Platform | Location |
| :--- | :--- |
| macOS | `~/Library/Application Support/DivaX` |
| Windows | `%LOCALAPPDATA%\DivaX` |
| Linux | `$XDG_DATA_HOME/divax` (`~/.local/share/divax`) |

```text
DivaX/
├── Saves/              per-game save data (DivaX, DivaF2nd, DivaF)
├── Backups/            automatic save snapshots per title
├── Game/<TitleId>/     app0/, exec/, bin/ (native executable), shaders/, install.toml
├── Toolchain/          Rust and platform SDK caches, runtime source
├── Logs/               runtime and install logs
└── settings.toml       graphics, controls, and audio settings
```

---

## Building from source

Requires Rust **1.88 or newer** (plus Rust nightly and `rust-src` for Xbox One UWP packages on
Windows).

```sh
git clone https://github.com/ReXecProject/divax-native.git
cd divax-native

./scripts/bundle-macos.sh                   # macOS: target/DivaX Native.app
./scripts/bundle-linux.sh                   # Linux: target/appimage/*.AppImage
powershell -File scripts\bundle-windows.ps1 # Windows: target\windows\*-Windows.exe
```

Or build the command line tool and launcher directly:

```sh
cargo build --release -p divax-cli -p divax-ui
cargo test --workspace --release
```

Install a game from the command line:

```sh
./target/release/divaxctl install --game divax --assets <decrypted-folder>
./target/release/divaxctl install --android --game divax
```

On Windows, package an installed game for Xbox One UWP:

```powershell
.\target\release\divaxctl.exe install --xbone --game divax
```

---

## Documentation

Full documentation is in [docs/README.md](docs/README.md): the recompilation pipeline, runtime,
graphics and timing, installation, development, and every platform backend
([Windows](docs/windows.md), [Linux / Steam Deck](docs/linux.md),
[Android](docs/android.md), [Xbox One](docs/xbox-one.md)).

---

## Acknowledgements

DivaX Native is an independent project. Public documentation and open-source projects that helped
shape the runtime and tooling include:

- **[Vita3K](https://github.com/Vita3K/Vita3K)** (GPL-2.0): PS Vita OS behaviour, error codes, and
  PowerVR USSE shader semantics.
- **[vitasdk](https://github.com/vitasdk)**: public system-library NID table and ELF/PRX formats.
- **[vgmstream](https://github.com/vgmstream/vgmstream)**: HEVAG ADPCM filter coefficients.
- **[Capstone](https://www.capstone-engine.org/)**: independent disassembler used to cross-check
  Thumb-2 / VFP / NEON decoding.
- **[Slint](https://slint.dev/)**, **[winit](https://github.com/rust-windowing/winit)**,
  **[objc2](https://github.com/madsmtm/objc2)**, **[ash](https://github.com/ash-rs/ash)**,
  **[windows-rs](https://github.com/microsoft/windows-rs)**, and
  **[naga](https://github.com/gfx-rs/wgpu/tree/trunk/naga)**.

---

## Legal and licence

DivaX Native is not affiliated with or endorsed by Sony Interactive Entertainment, SEGA, or Crypton
Future Media. Use it only with game copies and licences you legally own. All trademarks belong to
their respective owners.

Licensed under [GPL-2.0-or-later](LICENSE).
