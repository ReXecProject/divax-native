# Graphics, sound and timing

## Graphics backends

All GPU backends share one common `divax_engine` GXP parser, USSE decoder, texture decoder, wide-screen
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
- **Few GPU allocations (Vulkan):** textures and surfaces share 64 MiB device-memory blocks instead of one allocation each. Intel's driver passes every allocation to the kernel with each queue submission, so several hundred of them cost ~0.25 ms per submit; with the blocks a submit takes ~0.05 ms.
- **Compressed textures:** BC1–3 textures stay compressed on every GPU that can sample them, swizzled ones included (only block order is rewritten at upload), so memory and texture bandwidth stay at the console's quarter/half of an RGBA8 expansion.
- **Feedback loops (opt-in):** `DIVAX_FEEDBACK_LOOP=1` uses `VK_EXT_attachment_feedback_loop_layout` to sample the surface a pass draws to inside that pass, merging the split passes and the per-scene surface copies. Off by default: the copy semantics ("the surface as the scene began") are what console engines expect, and the feedback layout costs Intel the lossless colour compression.

## Resolution & scaling

The PS Vita renders at `960 × 544`; DivaX renders at the output's resolution instead, as a PC
game would, with no integer `1×`/`2×` presets:

- **Render resolution** (launcher → Graphics → Resolution; `--resolution WxH`,
  `DIVAX_RESOLUTION`, `[graphics] resolution`): the window's (the monitor's own in full screen),
  or one of the common 16:9 sizes the monitor can show (`divax_core::resolution::choices`). The
  picture fills the window. The scale is rounded up, never stretched up to the window.
- **Native scene buffers:** a surface the game draws its scene into below the screen's size
  (720 × 408 for 960 × 544, as many Vita games do) is drawn at the output's size rather than
  enlarged afterwards (Vulkan; `DIVAX_GAME_RESOLUTION=1` keeps the game's sizes).
- **Anti-aliasing:** the present pass runs FXAA-style edge anti-aliasing by default on every
  backend (`DIVAX_FXAA=0` turns it off), so edges stay clean in all three games at any render
  resolution without changing the game's own multisample requests.
- **Depth of field:** all three titles keep the guest depth-of-field chain (downsample/blur and
  composite passes) by default; `DIVAX_STRIP_DOF=1` remains as a diagnostic switch that drops
  it for comparison.
- **Dynamic resolution** (launcher switch; `--dynamic-resolution on|off`,
  `DIVAX_DYNAMIC_RESOLUTION`, `[graphics] dynamic-resolution`): **off by default on every
  platform**; the internal resolution stays at the chosen resolution during play unless the
  player explicitly enables it. When enabled it follows the configured FPS target (60, 120 or
  unlimited), stepping down when the measured render work or frame interval cannot hold the
  target and climbing back with headroom, without oscillating between scales.
- **Scale changes keep surfaces:** each surface is redrawn into its new size (Vulkan), so a
  layer the game draws only when it changes survives.

## Shader cache

First-run pipeline compilation stalls are eliminated cleanly via:

1. **Runtime variant recording:** Each new `(vertex program, fragment program, blend state, color/depth format)` tuple is appended to `Game/<TitleId>/shaders/variants.jsonl`, storing raw GXP blobs under `shaders/programs/<hash>.gxp`.
2. **Pre-warming (`divaxctl precache` / startup):** Known variants and seed tuples (`crates/divax-cli/shaders/<TitleId>.jsonl` — hashes/pipeline metadata only, zero game shaders) are compiled before gameplay starts. On Direct3D 12/11 (including Xbox One MSIX builds), compiled DXBC blobs are cached in `shaders/d3d12/`.

## Frame-rate rules & VSync

Players choose **60 FPS**, **120 FPS**, or **Unlimited** (pacing capped at 480; the refresh rate
reported to the game follows the measured rate):

- **The setting is the game's frame rate everywhere** — menus and movies included — whatever
  rate it was made for. The vblanks the game waits between two shown frames are measured
  (1 for a 60 FPS game, 2 for a 30 FPS one; `devices::vblanks_per_frame`). A vblank then lasts
  `1 / (fps × that)` and the refresh rate the game is told is `fps × that`, so a 60 FPS game is
  not run at 120 by a setting of 60. A setting of **30** always means the native Vita clock.
- **Native timing hooks:** each title has a pair of engine accessors for its frame rate (`fps`)
  and frame-time scale (`60 / fps`). The guest cached those once at startup from
  `sceDisplayGetRefreshRate() × 0.5`, which is exact only at a fixed console refresh; at unlimited
  the actual cadence varies with the host. The native layer now answers both accessors from the
  timing engine on every call (`crates/divax-native/src/timing.rs`), so per-frame accumulators —
  animations, physics and the character tick counters — advance in real time at 60, 120 and
  unlimited. All three titles support 120 FPS and unlimited without a speed-up.
- **Unlimited** paces at up to 480 guest frames/s as the host can render and reports the measured
  cadence; fixed 60/120 targets report their exact rate. Movies are frame-spaced by
  `align_movie_frame` so a 29.97 FPS picture keeps its speed at any target.
- **Songs** follow the music's clock regardless of menu state.
- **Known artefact:** a 30 FPS game run at 60 steps its animations by half frames. DIVA X's
  difficulty plate over a song blinks out for one frame every 16 frames this way; at 30 FPS it
  does not.
- **Display-locked VSync:** Uses platform presentation timestamps (`addPresentedHandler` on Metal, `VK_KHR_present_wait` on Vulkan, `IDXGISwapChain::GetFrameStatistics` on D3D12/D3D11) to align frame pacing to real refresh boundaries.

## Sound & movies

- **Audio:** `divax_native::sound` (plus native `sceNgs`/`sceAudioOut` HLE across the trilogy) decodes PCM and HEVAG ADPCM, mixes at 48 kHz stereo `f32`, and feeds lock-free rings driven by real-time device callbacks (Core Audio, ALSA hardware, WASAPI, AAudio). On Linux the backend opens the analog hardware PCM (`hw:CARD,DEV`) directly with no userspace server or resampler and a ~4 ms hardware buffer, falling back to `default` (PipeWire/PulseAudio) only when hardware cannot be opened; the mixer runs a 128-frame (2.67 ms) quantum so end-to-end audio latency stays in the low tens of milliseconds without underruns. `DIVAX_ALSA_DEVICE`, `DIVAX_AUDIO_DEVICE` and `DIVAX_AUDIO_LATENCY_US` override device selection and buffer latency.
- **Video:** `sceAvcdec` routes H.264 Annex B streams to VideoToolbox (macOS), bundled H.264-only LGPL `libavcodec` (Linux), Media Foundation `CLSID_MSH264DecoderMFT` (Windows / Xbox One), or `AMediaCodec` (Android), reordering B-frames into display order (`avc_order`). On Vulkan, NV12/I420 frames go up as their planes and are converted to RGB8 by a full-screen pass on the GPU (BT.601/BT.709 studio swing), so no frame takes a CPU pass over its pixels.

  Hardware H.264 decode is used when the FFmpeg in use has the hwaccel: the H.264 decoder's hardware configurations are tried in order (VA-API, which covers Intel and AMD through their Mesa/Intel drivers and NVIDIA through nvidia-vaapi-driver; then NVDEC for NVIDIA's own driver; then Quick Sync), the first whose device comes up is used and `get_format` asks for its frames; a decoder that refuses the stream falls back to the CPU automatically (`DIVAX_HW_VIDEO=0` forces the CPU). DivaX's bundled libavcodec is software-only, so a build with `--enable-vaapi` placed in `DIVAX_FFMPEG_DIR` or the game's `lib/ffmpeg-hw` folder is preferred over the system one. The system's FFmpeg is opened by full path from the system library folders: by name, `dlopen` would search the program's `RUNPATH` (`$ORIGIN/lib`) first and find the bundled software-only pair instead (the Linux AppImage builds that pair into `usr/lib/ffmpeg-hw` whenever libva's headers are present, and falls back to its software pair where the driver cannot load it).
  With VA-API and the Vulkan renderer, decoded pictures never leave the GPU: each decoder surface is exported once as DMA-BUFs (`vaExportSurfaceHandle`, luma and chroma layers apart), published under the game's NV12 buffer address (`divax_engine::video_frames`), and imported by Vulkan with its DRM format modifier (`VK_EXT_image_drm_format_modifier`); the usual GPU YUV→RGB pass samples it in place. The game's `sceGxmTransferCopy` of a whole picture into its own texture only renames the picture. Nothing is copied back to the CPU or written to the game's memory. A picture the renderer cannot import, or pictures no renderer finds within 30 (a game copying them some other way), turn this off for the session and the pictures are copied out as before; `DIVAX_VIDEO_ZERO_COPY=0` turns it off from the start.
