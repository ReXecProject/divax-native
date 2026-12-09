# Graphics, sound and timing

## Graphics backends

All GPU backends share one common `divax_gfx` GXP parser, USSE decoder, texture decoder, wide-screen
aspect fitter, and `divax_gpu` frontend trait:

| Platform | Primary GPU Backend | Fallback | Shader Pipeline |
| :--- | :--- | :--- | :--- |
| macOS | Metal (`divax-metal`) | Software | USSE → MSL |
| Linux / Steam Deck | Vulkan 1.3 (`divax-vulkan`) | Software | USSE → WGSL → SPIR-V (`naga`) |
| Android | Vulkan 1.1+ (`divax-vulkan`) | OpenGL ES 3.0 (`gles`) | USSE → WGSL → SPIR-V / GLSL (`naga`) |
| Windows Desktop | Direct3D 12 (`divax-d3d12`) | Direct3D 11 (`d3d11`) | USSE → WGSL → HLSL SM 5.1 / 5.0 (`naga` + `d3dcompiler_47`) |
| Xbox One (UWP) | **Pure Direct3D 12** (`divax-d3d12`) | None (`d3d11` excluded) | USSE → WGSL → HLSL SM 5.1 (precompiled DXBC cache) |

- **Direct guest memory access:** On Metal, Vulkan (`DIVAX_ZERO_COPY=1`), and desktop Direct3D 12 where supported, the GPU reads vertex, index, and uniform data straight from guest memory; upload arenas handle hardware/targets where coherent host-import isn't available (including UWP D3D12).
- **Partial surface updates:** Self-referencing render targets track dirty scissor rectangles so only modified regions copy per draw.
- **Compressed textures:** BC1–3 textures stay compressed on every GPU that can sample them, swizzled ones included (only block order is rewritten at upload), so memory and texture bandwidth stay at the console's quarter/half of an RGBA8 expansion.
- **Feedback loops (opt-in):** `DIVAX_FEEDBACK_LOOP=1` uses `VK_EXT_attachment_feedback_loop_layout` to sample the surface a pass draws to inside that pass, merging the split passes and the per-scene surface copies. Off by default: the copy semantics ("the surface as the scene began") are what console engines expect, and the feedback layout costs Intel the lossless colour compression.

## Resolution & scaling

The PS Vita renders at `960 × 544`, but DivaX does not expose integer `1×`/`2×` presets:

- **Menus, character select, transitions and movies** render at the native resolution of the
  window, or at the monitor's native resolution in full screen. The picture always fills the
  surface (stretch); there is no wide-screen mode selector.
- **Song gameplay only** may lower the internal render resolution when the GPU cannot hold
  60 FPS, and raises it back once there is headroom. Menus never drop resolution.
- **Desktop, macOS and Linux** choose their fixed window size from the monitor so the windowed
  picture is pixel-matched. F11 switches between that window and borderless full screen.
- **Xbox One (UWP)** renders at the TV's output resolution with the same song-only dynamic
  resolution.
- **Android** uses the screen's own buffer resolution, so menus are native and only songs adapt
  under GPU load.


## Shader cache

First-run pipeline compilation stalls are eliminated cleanly via:

1. **Runtime variant recording:** Each new `(vertex program, fragment program, blend state, color/depth format)` tuple is appended to `Game/<TitleId>/shaders/variants.jsonl`, storing raw GXP blobs under `shaders/programs/<hash>.gxp`.
2. **Pre-warming (`divaxctl precache` / startup):** Known variants and seed tuples (`crates/divax-cli/shaders/<TitleId>.jsonl` — hashes/pipeline metadata only, zero game shaders) are compiled before gameplay starts. On Direct3D 12/11 (including Xbox One MSIX builds), compiled DXBC blobs are cached in `shaders/d3d12/`.

## Frame-rate rules & VSync

Players choose **60 FPS**, **120 FPS**, or **Unlimited** (fixed at **60 Hz** on Xbox One TV output):

- **During songs:** Runs at the chosen rate (for titles whose PV clock steps proportionally to audio time).
- **Menus, loading, results & H.264 movies:** Capped at **60 FPS** so frame-stepped animations and 29.97 FPS videos play at normal speed without double-stepping or stalling.
- **Display-locked VSync:** Uses platform presentation timestamps (`addPresentedHandler` on Metal, `VK_KHR_present_wait` on Vulkan, `IDXGISwapChain::GetFrameStatistics` on D3D12/D3D11) to align frame pacing to real refresh boundaries.

## Sound & movies

- **Audio:** `divax_native::sound` (plus native `sceNgs`/`sceAudioOut` HLE across the trilogy) decodes PCM and HEVAG ADPCM, mixes at 48 kHz stereo `f32`, and feeds lock-free rings driven by real-time device callbacks (Core Audio, ALSA/PipeWire, WASAPI, AAudio).
- **Video:** `sceAvcdec` routes H.264 Annex B streams to VideoToolbox (macOS), bundled H.264-only LGPL `libavcodec` (Linux), Media Foundation `CLSID_MSH264DecoderMFT` (Windows / Xbox One), or `AMediaCodec` (Android), reordering B-frames into display order (`avc_order`). On Vulkan, NV12/I420 frames go up as their planes and are converted to RGB8 by a full-screen pass on the GPU (BT.601/BT.709 studio swing), so no frame takes a CPU pass over its pixels.

  Hardware H.264 decode is used when the FFmpeg in use has the hwaccel: the H.264 decoder's hardware configurations are asked for VA-API first, then Quick Sync, the matching device is created and `get_format` asks for its frames; a decoder that refuses the stream falls back to the CPU automatically (`DIVAX_HW_VIDEO=0` forces the CPU). DivaX's bundled libavcodec is software-only, so a build with `--enable-vaapi` placed in `DIVAX_FFMPEG_DIR` or the game's `lib/ffmpeg-hw` folder is preferred over the system one (the Linux AppImage builds that pair into `usr/lib/ffmpeg-hw` whenever libva's headers are present, and falls back to its software pair where the driver cannot load it).
