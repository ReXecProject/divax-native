<p align="center">
  <img src="assets/logo.png" width="140" alt="DivaX Native logo">
</p>

<h1 align="center">DivaX Native</h1>

<p align="center">
  <strong>Hatsune Miku: Project DIVA X, Project DIVA F 2nd, and Project DIVA f as native programs for macOS, Windows, Linux (including Steam Deck), Android, and Xbox One (UWP).</strong><br>
  Static ARMv7 Thumb-2 recompiler and clean-room native runtime in Rust. No emulator.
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

## Overview

DivaX Native turns your own PS Vita copies of the *Hatsune Miku: Project DIVA* trilogy
(*Project DIVA X*, *Project DIVA F 2nd*, and *Project DIVA f*) into native executables using one
modular Rust core.

Instead of emulating ARM instructions at runtime, DivaX statically translates each game's ARMv7
Thumb-2, VFPv3, and NEON code into Rust once during installation, compiles it for your target CPU,
and links it directly against native platform backends for graphics, audio, video, files, threading,
and controllers.

- **Native & clean-room:** zero Sony SDK headers, zero proprietary game code or assets, and zero
  embedded decryption keys.
- **Modular trilogy core:** one shared Vita OS layer and graphics/audio/input core with isolated
  saves, backups, and shader caches per game (`game-divax` optional native fast paths are strictly
  isolated to *Project DIVA X*).
- **High resolution & high refresh rate:** integer scaling up to 6× (or 1080p on Xbox One), 60 FPS
  menus, and 60 / 120 / unlimited FPS gameplay.
- **Cross-platform launcher:** one Slint desktop app sets up toolchains, installs games, manages
  per-game save backups, and packages Android APKs and Xbox One UWP `.msix` builds.

> **Bring your own game files & keys.** DivaX contains no copyrighted game data, firmware, or
> cryptographic keys. Decrypting a `.pkg` + `work.bin` requires your own external `keys.txt`
> ([Installing & Keys](docs/installing.md#keys)).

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
| **Xbox One (UWP)** · Dev Mode | **Pure Direct3D 12 only** | WASAPI (UWP) | Media Foundation | Signed `.msix` built from **Windows PC** |

> [!NOTE]
> Native **Windows builds** are provided (`DivaX-Native-…-Windows.exe`), and building the
> **Xbox One UWP (`xbone`) `.msix` package requires a Windows PC** with Microsoft C++ Build Tools
> and the Windows 10/11 SDK (`makeappx.exe` and `signtool.exe`), alongside Rust nightly and
> `rust-src`. See [Xbox One](docs/xbox-one.md).

---

## Controllers

DivaX reads controllers natively without external wrappers:

| Platform | Controller Backends | Supported Hardware |
| :--- | :--- | :--- |
| **macOS** | Apple `GameController` | DualSense, DualShock 4, Xbox, Switch Pro / Joy-Con, Steam Deck, 8BitDo, MFi, generic HID |
| **Windows** | XInput + WinRT HID (`RawGameController`) | Xbox, DualSense, DualShock 4, Switch Pro, Steam Deck (Steam Input or HID), 8BitDo, GameSir, generic USB/BT |
| **Linux / Steam Deck** | Kernel `evdev` + `FF_RUMBLE` | Steam Deck (Game Mode `xpad` & Desktop Mode `hid-steam`), DualSense, DualShock 4, Xbox, Switch Pro, 8BitDo, generic HID |
| **Android** | Activity input events + on-screen touch pad | Xbox, DualSense, DualShock 4, Switch Pro, Steam Deck (BT), Backbone, Razer Kishi, GameSir, 8BitDo, generic HID |
| **Xbox One (UWP)** | Dedicated Xbox-only WinRT `Gamepad` | Xbox One / Series controllers only (`LT` = Star, `RT` = Double Star, Xbox Impulse Triggers, `B` Dev Home guard) |

On **Windows, macOS, Linux/Steam Deck, and Android**, buttons are matched by physical position
and rebindable under **Controls**, with per-model rumble tuning (DualSense, DualShock 4, Xbox
Series/One, Steam Deck, Switch Pro, 8BitDo, generic, phone). On **Xbox One**, input stays strictly
on the dedicated Xbox One controller profile.

| Vita Input | Default Keyboard |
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
2. **Set up build tools (`divaxctl setup`):** on first launch, the launcher configures Rust (`>= 1.88`)
   and native C/C++ build tools automatically.
3. **Prepare your files:** the default is a **decrypted game folder** (`sce_sys` and `eboot.elf`,
   or `eboot.bin` together with `work.bin` and your `keys.txt`). For a package, select
   **Package (.pkg)** and give the `.pkg` and its `work.bin`; DivaX then runs your own
   `pkg2zip` and `psvpfsparser` (found in `PATH` or chosen in the UI) and passes your F00D
   argument to `-f`. No Sony keys or services are part of DivaX.
4. **Install:** pick the game on the **Install** page and press **Install**. Static recompilation
   and shader pre-caching run once per game.
5. **Target mobile or console (optional):**
   - **Android:** in **Install → Android**, press **Build APK** and copy the signed APK to the
     phone ([Android](docs/android.md)).
   - **Xbox One (Windows PC only):** in **Install → Xbox One (UWP)**, choose **Build MSIX** and
     deploy to Xbox Dev Mode ([Xbox One](docs/xbox-one.md)).

---

## Data folder layout

| Platform | Location |
| :--- | :--- |
| macOS | `~/Library/Application Support/DivaX` |
| Windows | `%LOCALAPPDATA%\DivaX` |
| Linux | `$XDG_DATA_HOME/divax` (`~/.local/share/divax`) |

```text
DivaX/
├── Saves/              per-game save data (DivaX, DivaF2nd, DivaF)
├── Backups/            automatic rolling save snapshots per Title ID
├── Game/<TitleId>/     app0/, exec/, bin/ (native executable), shaders/, install.toml
├── Toolchain/          Rust, Windows/Android/UWP SDK cache, runtime source
├── Logs/               runtime & install logs
├── keys.txt            user-supplied decryption keys (never bundled)
└── settings.toml       shared graphics, controls, and audio settings
```

---

## Building from source

Requires Rust **1.88 or newer** (plus Rust nightly + `rust-src` when building Xbox One UWP packages
on Windows).

```sh
git clone https://github.com/ReXecProject/divax-native.git
cd divax-native

./scripts/bundle-macos.sh                   # macOS: target/DivaX Native.app
./scripts/bundle-linux.sh                   # Linux: target/appimage/*.AppImage
powershell -File scripts\bundle-windows.ps1 # Windows: target\windows\*-Windows.exe
```

Or build and run `divaxctl` directly:

```sh
cargo build --release -p divax-cli -p divax-ui
cargo test --workspace --release
```

Install games from the command line:

```sh
./target/release/divaxctl install --game divax    --pkg <divax.pkg>    --license <work.bin>
./target/release/divaxctl install --game divaf2nd --pkg <divaf2nd.pkg> --license <work.bin>
./target/release/divaxctl install --game divaf    --pkg <divaf.pkg>    --license <work.bin>
./target/release/divaxctl install --android --game divax
```

On Windows, package an installed game for Xbox One UWP:

```powershell
.\target\release\divaxctl.exe install --xbone --game divax
```

---

## Documentation

Full technical documentation lives in [docs/README.md](docs/README.md), covering the pipeline,
recompiler verification, native runtime, graphics & timing, installation & keys, and every platform
backend ([Windows](docs/windows.md), [Linux / Steam Deck](docs/linux.md),
[Android](docs/android.md), [Xbox One](docs/xbox-one.md)).

---

## Clean-room policy & acknowledgements

DivaX Native is developed under strict clean-room principles: zero Sony SDK code or headers, zero
copyrighted game code or assets, and zero decryption keys are contained in this repository. Where
system behaviour or public table layouts are documented, open-source references are cited by design
only:

- **[Vita3K](https://github.com/Vita3K/Vita3K)** (GPL-2.0): PS Vita OS behaviour, error codes, GXP
  and PowerVR USSE ISA semantics.
- **[vitasdk](https://github.com/vitasdk)**: public system-library NID table and ELF/PRX formats.
- **[TeamMolecule sceutils](https://github.com/TeamMolecule/sceutils)**: public PKG/PFS/SELF
  container structure documentation.
- **[vgmstream](https://github.com/vgmstream/vgmstream)**: HEVAG ADPCM filter coefficients.
- **[Capstone](https://www.capstone-engine.org/)**: independent disassembler used to cross-check
  Thumb-2 / VFP / NEON decoding.
- **[Slint](https://slint.dev/)**, **[winit](https://github.com/rust-windowing/winit)**,
  **[objc2](https://github.com/madsmtm/objc2)**, **[ash](https://github.com/ash-rs/ash)**,
  **[windows-rs](https://github.com/microsoft/windows-rs)**, and
  **[naga](https://github.com/gfx-rs/wgpu/tree/trunk/naga)**.

---

## Legal & Licence

DivaX Native is an independent project and is not affiliated with or endorsed by Sony Interactive
Entertainment, SEGA, or Crypton Future Media. Use only with game copies and licences you legally
own. All trademarks belong to their respective owners.

Licensed under [GPL-2.0-or-later](LICENSE).
