# Graphics and Timing

## Unified Vulkan renderer (`divax-vulkan`)

All three desktop platforms render through `crates/platform/linux/divax-vulkan`:

- **Shader pipeline**: PowerVR USSE GXP shaders are parsed in `divax-engine`, translated to WGSL (`divax-engine::wgsl`), and compiled to SPIR-V in-process with `naga`.
- **Pipeline cache**: Compiled pipelines persist under `Game/<TitleId>/shaders/vulkan-pipelines.bin`.
- **macOS / KosmicKrisp**: `divax-platform-macos` defaults vertex SPIR-V `Invariant`/`NoContraction` on and disables the fast half-precision shortcut to avoid Metal FMA artifacts without altering Linux or Windows defaults.
- **Intel integrated GPUs**: Automatic FP16 arithmetic selection when supported, low-bandwidth FXAA default, and optional balanced dynamic resolution.
- **Render targets & copies**: Offscreen surfaces are pooled and dirty rectangles are tracked per surface (`self.stale`). Setting `DIVAX_FEEDBACK_LOOP=1` uses `VK_EXT_attachment_feedback_loop_layout` to keep self-sampling atlas passes (such as DIVA X's `1152×768` post-process pass) in a single render pass with zero copies.

## Fixed 60 FPS pacing

- `divax-engine::clock::FrameClock` locks all three titles to a deterministic **60 FPS** (`16.667 ms` frame period, `8.333 ms` Vita vblank period).
- Present pacing uses display vertical blanks (`VK_KHR_present_id` / `VK_KHR_present_wait` when available).
- Movie pacing (`align_movie_frame`) runs whenever a video is decoding (both standalone cutscenes and stage background videos) to satisfy the guest player's `> 16.667 ms` gate.

## Dynamic resolution and overlays

- **Dynamic resolution (DRS)** is configurable in `settings.toml` (`[graphics] dynamic-resolution = true|false`) or via `--dynamic-resolution <on|off>`. When enabled, it scales smoothly to maintain 60 FPS under GPU load.
- **FPS overlay**: Toggle anytime in-game with `F10` (`DIVAX_SHOW_FPS=0|1` overrides initial state).
- **Fullscreen**: Toggle with `F11`.
- **Frame dump**: Press `F12` when `DIVAX_DUMP_DIR` is set to write JSON + GXP captures for inspection.
