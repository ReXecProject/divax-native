# Windows

DivaX Native runs natively on **Windows 10 and 11 (x86-64)** as a single portable executable,
`DivaX-Native-<version>-Windows.exe` (packaged by `scripts/bundle-windows.ps1`). Windows is also
the **required build host** for packaging the [Xbox One UWP (`xbone`)](xbox-one.md) `.msix` bundle.

## Desktop Windows subsystems

| Subsystem | Implementation | Details |
| :--- | :--- | :--- |
| Graphics | `crates/platform/windows/divax-d3d12` | Native **Direct3D 12** renderer (HLSL SM 5.1 via `naga` + `d3dcompiler_47.dll`, precompiled DXBC cache under `shaders/d3d12/`) with automatic **Direct3D 11** fallback (`DIVAX_D3D=11\|12`). |
| Swapchain & pacing | `divax-d3d12/src/layer.rs`, `divax-boot/src/platform/windows.rs` | Flip-discard swapchain, frame-latency waitable object, optional tearing with VSync off, QPC frame clock, MMCSS `"Games"` thread priority, and high-resolution waitable timers. |
| Memory & write tracking | `divax-rt/src/memory.rs`, `divax-rt/src/watch.rs` | 64 KiB-aligned 4 GiB `VirtualAlloc` reservation and vectored exception handler (`PAGE_READWRITE` guards) for texture dirty tracking. |
| Sound | `divax-audio/src/windows.rs` | Event-driven WASAPI shared mode (`AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`), MMCSS `"Pro Audio"` mixer/output threads. |
| Video | `divax-boot/src/video/windows.rs` | Hardware-capable Media Foundation H.264 decoder (`CLSID_MSH264DecoderMFT`) returning display-ordered NV12 frames. *(Windows N editions require Microsoft's Media Feature Pack.)* |
| Controllers | `divax-input/src/windows.rs` | **XInput** (`xinput1_4.dll`) for Xbox / XInput-mode controllers with rumble, paired with WinRT **`Windows.Gaming.Input.RawGameController`** for DualSense, DualShock 4, Nintendo Switch Pro / Joy-Con, Steam Deck HID, and generic USB/Bluetooth HID gamepads. |
| Launcher & setup | `divax-ui`, `divax-cli/src/setup.rs` | Installs Rust (`x86_64-pc-windows-msvc`, SHA-256 verified `rustup-init.exe`) and locates/installs Visual Studio Build Tools via `vswhere`. |

## Xbox One UWP builds on Windows

A **Windows PC** is required to compile and package the Xbox One UWP (`.msix`) target because
Microsoft's MSVC toolchain, WinRT UWP libraries, and Windows 10/11 SDK packaging tools
(`makeappx.exe` and `signtool.exe`) only run on Windows. See [Xbox One](xbox-one.md) for setup and
deployment instructions.

## Diagnostics

Useful Windows environment switches (see [Development](development.md) for the full list):

- `DIVAX_GPU=<name>` — select a specific DXGI adapter by partial name
- `DIVAX_D3D=11` / `12` — force Direct3D 11 or Direct3D 12
- `DIVAX_D3D12_DEBUG=1` / `DIVAX_D3D11_DEBUG=1` — enable Direct3D validation layers
- `DIVAX_DUMP_HLSL=<dir>` — dump translated HLSL shaders during `divaxctl gpu-check`
