# Windows

DivaX Native runs natively on **Windows 10 and 11 (x86-64)** as a single portable executable,
`DivaX-Native-<version>-Windows.exe` (packaged by `scripts/bundle-windows.ps1` — one shot from a
plain PowerShell: it finds Visual Studio itself, imports the vcvars environment, checks the Rust
version, and sizes parallelism from the physical cores and RAM).

## Desktop Windows subsystems

| Subsystem | Implementation | Details |
| :--- | :--- | :--- |
| Graphics | `crates/platform/linux/divax-vulkan` | **Vulkan 1.3** renderer (WGSL → SPIR-V via `naga`), shared with Linux and macOS. |
| Swapchain & pacing | `divax-vulkan/src/layer.rs`, `divax-boot/src/platform/windows.rs` | Vulkan swapchain with `VK_KHR_present_wait` pacing where offered, QPC frame clock, MMCSS `"Games"` thread priority, and high-resolution waitable timers. |
| Memory & write tracking | `divax-rt/src/memory.rs`, `divax-rt/src/watch.rs` | 64 KiB-aligned 4 GiB `VirtualAlloc` reservation and vectored exception handler (`PAGE_READWRITE` guards) for texture dirty tracking. |
| Sound | `divax-audio/src/windows.rs` | Event-driven WASAPI shared mode (`AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`), MMCSS `"Pro Audio"` mixer/output threads. |
| Video | `crates/platform/windows/divax-video-windows` | Vulkan H.264 decode (`VK_KHR_video_decode_h264`) in the renderer device: NV12 `VkImage`s sampled in place. |
| Controllers | `divax-input/src/windows.rs` | **XInput** (`xinput1_4.dll`) for Xbox / XInput-mode controllers with rumble, paired with WinRT **`Windows.Gaming.Input.RawGameController`** for DualSense, DualShock 4, Nintendo Switch Pro / Joy-Con, Steam Deck HID, and generic USB/Bluetooth HID gamepads. |
| Launcher & setup | `divax-ui`, `divax-cli/src/setup.rs` | Installs Rust (`x86_64-pc-windows-msvc`, SHA-256 verified `rustup-init.exe`) and locates/installs Visual Studio Build Tools via `vswhere`. |

## Diagnostics

Useful Windows environment switches (see [Development](development.md) for the full list):

- `DIVAX_GPU=<name>` — select a specific DXGI adapter by partial name
- `DIVAX_VULKAN_VALIDATION=1` — enable Vulkan validation layers
