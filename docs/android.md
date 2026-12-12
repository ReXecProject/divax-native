# Android

DivaX Native runs on **arm64 Android** devices (Android 9 / API 28 through Android 17 / API 37).
Your PC compiles the game using the Android NDK, builds and signs the APK directly in Rust
(`crates/divax-cli/src/apk.rs` — zero Java, Gradle, or Android SDK required).

## Installing for Android

In the launcher (**Install → Android**) press **Build APK**. The first build downloads Google's
Android NDK for your operating system (Linux, macOS or Windows) and Rust's Android standard
library into `Toolchain/` by itself; no SDK manager or Java is involved (an `adb` binary only
if you want to install over USB yourself).

From the CLI:

```sh
divaxctl install --game divax --assets <decrypted-folder>
divaxctl install --android --game divax
```

Useful flags: `--jobs <n>`, `--no-build`.
The APK lands at `<build folder>/<TitleId>/android/divax.game.<titleid>.apk` and is the **whole
game in one file**: `app0/` and `exec/` ride inside it under `assets/game/`. Copy or install
that one APK (`adb install divax.game.pcsb01007.apk`, or open it on the phone) and launch the
app — on first run it extracts the game into `Android/data/divax.game.pcsb01007/files/Game/`
behind the loading screen (a few seconds per GiB from internal storage), then plays. A game
folder pushed over adb the old way is still used as-is when present. Runtime overrides go into
`env.txt` inside the app folder (`Android/data/divax.game.pcsb01007/files/env.txt`), which any
file manager can create:

```sh
DIVAX_LOG_FPS=1
```

## Platform features

| Component | Details |
| :--- | :--- |
| Window & NativeActivity | Pure native `android.app.NativeActivity` (`hasCode="false"`), 16 KiB-aligned `.so` loading (Android 15+ ready), notch-aware cutout theme, adaptive icon from `assets/icon.png`, ECDSA P-256 APK v2 signature. |
| Graphics | **Vulkan 1.1+** renderer (`divax-vulkan`, baked pipelines for devices without dynamic rendering) with automatic **OpenGL ES 3.0** fallback (`DIVAX_GLES=1` / `DIVAX_VULKAN=1`). Builds a GPU-specific shader cache behind a startup loading bar. |
| Sound & Video | **AAudio** (`libaaudio.so`, hot-reopened when routing changes) and **`AMediaCodec`** (`libmediandk.so`) H.264 decoding. |
| Touch controls | Rendered over the game (`DIVAX_TOUCH_CONTROLS=0` disables), automatically hidden while a hardware gamepad is active and restored on touch. |
| Controllers & Haptics | Bluetooth and USB controllers (Xbox, DualSense, DualShock 4, Switch Pro, Steam Deck, Backbone, Razer Kishi, GameSir, 8BitDo, generic HID), including both `AXIS_Z`/`AXIS_RZ` and `AXIS_RX`/`AXIS_RY` right-stick layouts. Drives controller motors (`VibratorManager` on Android 12+, `Vibrator` on older releases) and falls back to phone vibration when needed. |

## Diagnostics & profiling Switches

See [Development](development.md) for all `DIVAX_*` environment variables, including
`DIVAX_VULKAN_ROBUST`, `DIVAX_WARM_THREADS`, `DIVAX_FAST_CORES`, `DIVAX_TRACE_FRAMES`, and
`DIVAX_SHADER_EXACT`.
