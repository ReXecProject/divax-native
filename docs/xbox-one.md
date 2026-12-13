# Xbox One (UWP / `xbone`)

DivaX Native runs natively on **Xbox One (Dev Mode)** as a 64-bit UWP `CoreApplication` targeting AMD Jaguar (`btver2`) at **1080p / 60 FPS**, rendering through **pure Direct3D 12** (zero Direct3D 11 fallback).

> [!IMPORTANT]
> **Builds anywhere:** on Windows the package is built natively (MSVC + Windows SDK
> `makeappx.exe`/`signtool.exe`). On Linux/macOS it **cross-builds** instead: `cargo-xwin`
> compiles the UWP binary against a downloaded MSVC/Windows SDK (clang/lld required),
> `makemsix` ([microsoft/msix-packaging](https://github.com/microsoft/msix-packaging)) packs
> the `.msix`, `osslsigncode` signs it, and `openssl` mints the same self-signed dev
> certificate — all set up automatically into `Toolchain/` on first use. Either way the
> result is a signed `.msix` plus its `.cer`.

## Architecture (`crates/platform/xbox/divax-xbone`)

| Component | Implementation |
| :--- | :--- |
| App host (`core_app.rs`) | Native WinRT `CoreApplication` (`IFrameworkViewSource` / `IFrameworkView`), keeps display active, handles focus/window resize |
| B-button Dev Home guard | `SystemNavigationManager::BackRequested` (`SetHandled(true)`) + `CoreWindow::KeyDown` interception so pressing B in-game never exits to Dev Home |
| Graphics (`divax-d3d12`) | **Pure Direct3D 12 only** (`CreateSwapChainForCoreWindow`, `DXGI_SCALING_NONE` fallback, HLSL SM 5.1 / DXBC shader cache). `d3d11` is excluded on `target_vendor = "uwp"` |
| Memory (`divax-rt/src/memory.rs`) | Lazy-committed 4 GiB virtual address space via `VirtualAllocFromApp` + vectored exception handler (`PAGE_READWRITE`), with region-clamped commit and explicit writable page touch before Win32 file reads |
| Write tracking (`divax-rt/src/watch.rs`) | `VirtualProtectFromApp` + `VirtualQuery` guards for unchanged texture pages |
| Audio (`divax-audio/src/windows.rs`) | UWP `ActivateAudioInterfaceAsync` + WASAPI event-driven output |
| Controllers (`divax-xbone/src/bindings.rs`, `divax-input/src/windows.rs`) | Dedicated **Xbox-only** WinRT `Windows.Gaming.Input.Gamepad` (`RoInitialize(RO_INIT_MULTITHREADED)` + `GamepadAdded`), dedicated Xbox One button mapping (`B` = Circle, `LT` = Star, `RT` = Double Star) and Xbox One Impulse Trigger haptics |
| Packaging (`divax-cli/src/xbone_install.rs`) | Generates `AppxManifest.xml` (`manifest.rs`), scales `assets/icon.png` into UWP store/tile assets (`icons.rs`), packs `.msix` (`makeappx.exe` on Windows, `makemsix` elsewhere) and self-signs it (`signtool.exe` / `osslsigncode`, cert via PowerShell / `openssl`), bundling VC++ UWP runtime DLLs and decrypted `app0/` + `exec/` + `shaders/` inside `AppX` |

## Dedicated Xbox One controls

Unlike desktop/mobile platforms (which support PlayStation, Switch, Steam Deck, and generic HID controllers), the Xbox One port strictly uses a **dedicated Xbox-only** input backend and controller profile:

- **Face buttons:** `A` = Cross, `B` = Circle, `X` = Square, `Y` = Triangle
- **Triggers & Star notes:** `LT` = Star (scratch), `RT` = Double Star, plus Left/Right Stick flicks and `LS`/`RS` clicks
- **Haptics:** Weighted grip motors paired with Xbox One Impulse Triggers

## Building the `.msix` package

First install the game on this computer, then build the Xbox One UWP package from the launcher or CLI (on Linux/macOS it cross-builds; see the note at the top):

### From the launcher

1. Open **DivaX Native** and install the game under **Install**.
2. In the **Xbox One (UWP)** section of the **Install** page, choose **Build signed MSIX (Xbox One UWP)**.
3. The launcher produces `<build folder>/<TitleId>/xbone/DivaX-<TitleId>-XboxOne-UWP.msix` along with its signing certificate (`.cer`).

### From the CLI

```sh
divaxctl install --game divax --assets <decrypted-folder>
divaxctl install --xbone --game divax
```

Common options for `divaxctl install --xbone`:

- `--jobs <n>`: Parallel compiler jobs
- `--no-build`: Re-pack `.msix` without recompiling Rust crates
- `--no-data`: Pack without bundling `app0/`/`exec/` data

## Deploying to Xbox One (Dev Mode)

1. Switch your Xbox One to **Dev Mode** and enable the Xbox Device Portal (`https://<console-ip-or-host>:11443`).
2. Open the Device Portal in a browser → **My games & apps → Add**.
3. Upload `DivaX-<TitleId>-XboxOne-UWP.msix` and click **Start**.
4. Logs and crash traces write inside the app's UWP `LocalState` folder.
