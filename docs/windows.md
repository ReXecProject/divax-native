# Windows

DivaX Native runs natively on **Windows 10 and 11 (x86-64)** and is built natively on Windows.

## Requirements

- Windows 10/11 (x86-64) with a Vulkan 1.3 GPU driver.
- Rust **1.88+** and Visual Studio C++ Build Tools (MSVC).

## Subsystems

| Subsystem | Crate | Details |
|---|---|---|
| Graphics | `crates/platform/linux/divax-vulkan` | Shared Vulkan 1.3 renderer (WGSL → SPIR-V via `naga`) |
| Audio | `crates/platform/windows/divax-audio-windows` | Event-driven WASAPI shared mode with MMCSS `"Pro Audio"` threads |
| Video | `crates/platform/windows/divax-video-windows` | Vulkan H.264 decode (`VK_KHR_video_decode_h264`) / Media Foundation fallback |
| Input | `crates/platform/windows/divax-input-windows` | XInput (`xinput1_4.dll`) + WinRT `RawGameController` for DualSense, DS4, Switch Pro, and generic HID pads |
| Platform | `crates/platform/windows/divax-platform-windows` | QPC frame clock, MMCSS `"Games"` priority, waitable timers, file dialogs |

## Packaging

```powershell
powershell -File scripts\bundle-windows.ps1
```

Produces `target\windows\DivaX-Native-<version>-Windows.exe`.
