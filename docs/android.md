# Android

DivaX Native runs on **arm64 Android** devices (Android 9 / API 28 through Android 17 / API 37).
Your PC compiles the game using the Android NDK, builds and signs the APK directly in Rust
(`crates/divax-cli/src/apk.rs` — zero Java, Gradle, or Android SDK required), and pushes the game
data over `adb`.

## Installing for Android

From the launcher (**Install → Android**), choose **Install over USB (adb)** (with USB debugging
enabled) or **Build APK only**. If the Android NDK or `adb` is missing, DivaX downloads and caches
them automatically inside `Toolchain/`.

From the CLI:

```sh
divaxctl install --game divax --pkg <game.pkg> --license <work.bin>
divaxctl install --android --game divax
```

Useful flags: `--serial <id>`, `--jobs <n>`, `--no-build`, `--no-data`, `--no-phone`.
The APK lands at `<build folder>/<TitleId>/android/divax.game.<titleid>.apk`.

Inspect logs via `adb logcat -s DivaX`. Runtime overrides go into `env.txt` inside the app folder:

```sh
adb shell 'echo DIVAX_LOG_FPS=1 > /sdcard/Android/data/divax.game.pcsb01007/files/env.txt'
```

## Platform features

| Component | Details |
| :--- | :--- |
| Window & NativeActivity | Pure native `android.app.NativeActivity` (`hasCode="false"`), 16 KiB-aligned `.so` loading (Android 15+ ready), notch-aware cutout theme, adaptive icon from `assets/icon.png`, ECDSA P-256 APK v2 signature. |
| Graphics | **Vulkan 1.1+** renderer (`divax-vulkan`, baked pipelines for devices without dynamic rendering) with automatic **OpenGL ES 3.0** fallback (`DIVAX_GLES=1` / `DIVAX_VULKAN=1`). Builds a GPU-specific shader cache behind a startup loading bar. |
| Sound & Video | **AAudio** (`libaaudio.so`, hot-reopened when routing changes) and **`AMediaCodec`** (`libmediandk.so`) H.264 decoding. |
| Touch controls | Rendered over the game (`DIVAX_TOUCH_CONTROLS=0` disables), automatically hidden while a hardware gamepad is active and restored on touch. |
| Controllers & Haptics | Bluetooth and USB controllers (Xbox, DualSense, DualShock 4, Switch Pro, Steam Deck, Backbone, Razer Kishi, GameSir, 8BitDo, generic HID), including both `AXIS_Z`/`AXIS_RZ` and `AXIS_RX`/`AXIS_RY` right-stick layouts. Drives controller motors (`VibratorManager` on Android 12+, `Vibrator` on older releases) and falls back to phone vibration when needed. |
| Wide screens | Ambient blurred side-fill by default (`DIVAX_SCREEN=original\|ambient\|zoom\|stretch`). |

## Diagnostics & profiling Switches

See [Development](development.md) for all `DIVAX_*` environment variables, including
`DIVAX_VULKAN_ROBUST`, `DIVAX_WARM_THREADS`, `DIVAX_FAST_CORES`, `DIVAX_TRACE_FRAMES`, and
`DIVAX_SHADER_EXACT`.
