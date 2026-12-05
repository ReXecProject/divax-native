# Windows

The Windows version is in progress. Everything compiles for `x86_64-pc-windows-msvc`. The parts
that need a Windows machine to write and measure are listed below.

## Done

| Part | Where | State |
| :--- | :--- | :--- |
| Guest memory | `divax-rt/src/memory.rs` | `VirtualAlloc` (reserve + commit, zero pages on first touch); freed ranges with `MEM_RESET`. 64 KiB aligned, so Direct3D 12 can use it in place |
| Frame clock, thread priority | `divax-boot/src/platform/windows.rs` | Performance counter (the clock DXGI's present times use), MMCSS "Games" for the frame thread, high-resolution waitable timers for frame pacing |
| Slow storage | `divax-boot/src/prefetch.rs`, `platform/windows.rs` | The same read profile and background read-ahead as on macOS and Linux, in background mode (low CPU, I/O and memory priority); positioned reads with `seek_read` |
| Direct3D 12 device | `crates/platform/windows/divax-d3d12/src/context.rs` | DXGI factory, adapter choice (`DIVAX_GPU=<part of the name>`, otherwise high performance), device, direct queue, fence; checks for `OpenExistingHeapFromAddress` (zero copy) and the resource binding tier. `DIVAX_D3D12_DEBUG=1` turns on the debug layer |
| Swapchain | `divax-d3d12/src/layer.rs` | Flip discard, 3 buffers, frame-latency waitable object (at most one frame queued), tearing when VSync is off, present times from `GetFrameStatistics`; keeps the screen on |
| Shaders | `divax-d3d12/src/hlsl.rs`, `compile.rs` | The same WGSL the Vulkan renderer uses, translated to HLSL (Shader Model 5.1) by naga and compiled with `d3dcompiler_47.dll` (part of Windows 10 and 11) |
| Rust download | `divax-cli/src/setup.rs` | `rustup-init.exe` for `x86_64-pc-windows-msvc` |

`divaxctl gpu-check` translates every shader in the installed game's shader cache to HLSL, and on
Windows also compiles them. On Linux: 172 shaders, 0 failures, 0.9 s.

## Next, on a Windows PC

1. **Build:** `cargo build --release` with the MSVC toolchain. Check `divax-ui` too: its
   Windows-only crates were not in the offline cache on Linux, so it was not type-checked.
2. **`divaxctl gpu-check`:** every shader must compile with D3DCompile.
3. **The draw path** (`divax-d3d12/src/renderer.rs`; until then `Renderer::new` fails and the
   window uses the software renderer):
   - a root signature laid out as `hlsl.rs` describes: SRVs `t0`–`t39`, the sampler heap
     (`s0`, space 1) and the sampler-index buffer (`t0`, space 2);
   - pipeline state objects per variant, kept in an `ID3D12PipelineLibrary`;
   - frame data: a per-frame upload arena, or the game's memory itself as placed buffers through
     `OpenExistingHeapFromAddress` (zero copy). Measure both, as on Vulkan, before choosing the
     default;
   - a fence value per frame for the frame pacer.
4. **Sound:** WASAPI shared mode, event-driven (`divax-audio/src/windows.rs`, silent now).
5. **Controllers:** XInput, plus raw input for PlayStation controllers (`divax-input/src/windows.rs`).
6. **Movies:** Media Foundation's H.264 decoder (`divax-boot/src/video/windows.rs`).
7. **Compiling the game:** the linker. Rust's MSVC target needs `link.exe` or `rust-lld` with the
   Windows SDK libraries.

Points to watch on the first run:

- Guest memory commits 4 GiB up front, which counts against the commit limit (memory plus page
  file). With a small fixed page file this can fail. The fix is to reserve the block and commit
  pages on first touch.
- Measure from an SD card or USB stick too. The read-ahead is the same code as on Linux, where a
  game on an SD card had no stalls caused by file reads.
