# Windows

DivaX Native runs natively on **Windows 10 and 11 (x86-64)** as a single portable executable,
`DivaX-Native-<version>-Windows.exe` (packaged by `scripts/bundle-windows.ps1` — one shot from a
plain PowerShell: it finds Visual Studio itself, imports the vcvars environment, checks the Rust
version, and sizes parallelism from the physical cores and RAM).

A Windows **game** build can also be produced anywhere else: the launcher's **Install → Windows**
(**Build Windows .exe bundle**) or `divaxctl install --windows` cross-compiles the installed game
with [`cargo-xwin`](https://github.com/rust-cross/cargo-xwin) (the MSVC CRT and Windows SDK are
downloaded into the DivaX toolchain cache on first use; clang/lld are required) and stages one
folder — `divax.exe` beside `Game/<TitleId>/` — that runs as it is on Windows or under Proton/Wine:
start `divax.exe`, and settings, saves and the shader cache stay in that folder (`DIVAX_DATA_DIR`
moves them).

## Desktop Windows subsystems

| Subsystem | Implementation | Details |
| :--- | :--- | :--- |
| Graphics | `crates/platform/linux/divax-vulkan` | **Vulkan 1.3** renderer (WGSL → SPIR-V via `naga`), shared with Linux/macOS/Android. |
| Swapchain & pacing | `divax-vulkan/src/layer.rs`, `crates/platform/windows/divax-platform-windows` | Vulkan swapchain with `VK_KHR_present_wait` pacing where offered, QPC frame clock, MMCSS `"Games"` thread priority, and high-resolution waitable timers. |
| Memory & write tracking | `divax-rt/src/memory.rs`, `divax-rt/src/watch.rs` | 64 KiB-aligned 4 GiB `VirtualAlloc` reservation and vectored exception handler (`PAGE_READWRITE` guards) for texture dirty tracking. |
| Sound | `crates/platform/windows/divax-audio-windows` | Event-driven WASAPI shared mode (`AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`), MMCSS `"Pro Audio"` mixer/output threads. |
| Video | `crates/platform/windows/divax-video-windows` | Vulkan H.264 decode (`VK_KHR_video_decode_h264`) on the renderer's device; pictures are copied back to the game's memory. Needs a driver with that extension: without it movies stay black. |
| Controllers | `crates/platform/windows/divax-input-windows` | **XInput** (`xinput1_4.dll`) for Xbox / XInput-mode controllers with rumble, paired with WinRT **`Windows.Gaming.Input.RawGameController`** for DualSense, DualShock 4, Nintendo Switch Pro / Joy-Con, Steam Deck HID, and generic USB/Bluetooth HID gamepads. |
| Launcher & setup | `divax-ui`, `divax-cli/src/setup.rs` | Installs Rust (`x86_64-pc-windows-msvc`, SHA-256 verified `rustup-init.exe`) and locates/installs Visual Studio Build Tools via `vswhere`. |

## Diagnostics

Useful Windows environment switches (see [Development](development.md) for the full list):

- `DIVAX_GPU=<name>` — select a Vulkan device by partial name
- `DIVAX_VULKAN_VALIDATION=1` — enable Vulkan validation layers
