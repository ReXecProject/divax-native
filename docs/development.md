# Development

## Build and test

Requires Rust **1.88 or newer**.

```sh
cargo build --release -p divax-cli -p divax-ui
cargo test --workspace
cargo clippy --workspace -- -D warnings
```

On Windows, build the launcher (`divax-ui`) with `CARGO_PROFILE_RELEASE_LTO=off`, as `bundle-windows.ps1`
does: with LTO an accessibility object is released twice and the window hangs blank.

From macOS/Linux, check cross-target builds cleanly without needing cross-linkers using `./scripts/cross-check.sh`.

### NEON on x86-64

Recompiled NEON is host vector code on every target: AArch64 uses `core::arch::aarch64`, and
other hosts use the same intrinsic names on lane arrays in `crates/divax-rt/src/vport.rs`
(generated; edit `tools/gen_vport.py`, then `python3 tools/gen_vport.py > crates/divax-rt/src/vport.rs`).
Every form the recompiler writes this way is checked bit for bit against the NEON interpreter:

```sh
cargo test --release -p divax-codegen -- --ignored write_neon_form_tests   # regenerate the cases
cargo test --release -p divax-rt --test neon_forms
```

## Packaging

```sh
./scripts/bundle-macos.sh                   # macOS: target/DivaX Native.app
./scripts/bundle-linux.sh                   # Linux: target/appimage/DivaX_Native-*.AppImage
powershell -File scripts\bundle-windows.ps1 # Windows: target\windows\DivaX-Native-*-Windows.exe
```

Platform target builds (after a game is installed on the host):

```sh
divaxctl install --android --game <divax|divaf2nd|divaf>
divaxctl install --xbone   --game <divax|divaf2nd|divaf>   # Windows PC required
```

## Updating runtime crates on an installed game

When developing `divax-native`, `divax-boot`, `divax-rt`, `divax-gpu`, `divax-engine`, `divax-audio`,
`divax-input`, `divax-d3d12`, `divax-vulkan`, `divax-metal`, or `divax-xbone`, rebuild an existing
installation cleanly from the decrypted folder it was installed from:

```sh
cargo run --release -p divax-cli -- install --rebuild --game divax
```

Point the installer explicitly at your local workspace with `DIVAX_RUNTIME=<repo-path>` so cached toolchain copies inside `%LOCALAPPDATA%\DivaX\Toolchain\runtime` are bypassed.

## Running directly & scripted verification

```sh
divaxctl run --game divax --window
```

Common run flags: `--fps <60|120|0>`, `--scale <auto|1..6>`, `--no-vsync`, `--low-end`, `--fullscreen`, `--gamepad-layout <auto|ps|xbox|switch>`.

For repeatable headless/windowed verification:

```sh
DIVAX_RUN_SECONDS=120 DIVAX_PRESS="40:start,52.5:cross" DIVAX_LOG_FPS=1 divaxctl run --game divax --window
```

## Environment switches

| Variable | Effect |
| :--- | :--- |
| `DIVAX_DATA_DIR` | Override DivaX data directory |
| `DIVAX_RUNTIME` | Override staged runtime workspace path during `install` / `--xbone` / `--android` |
| `DIVAX_SAVES`, `DIVAX_MODULES` | Override save or bundled module folder for `run` |
| `DIVAX_FPS`, `DIVAX_VSYNC`, `DIVAX_LOW_END`, `DIVAX_GAMEPAD_LAYOUT` | Runtime video/input overrides |
| `DIVAX_RUN_SECONDS`, `DIVAX_PRESS` | Scripted run duration and timed button injections |
| `DIVAX_INTERP=1`, `DIVAX_TRACE_INTERP=1` | Run a compiled game with the interpreter fallback, and log each function it interprets (compiled games are native-only by default) |
| `DIVAX_LOG_FPS`, `DIVAX_GPU_TIME`, `DIVAX_TRACE_FRAMES`, `DIVAX_LOG_DRAWS` | FPS, GPU timing, frame pipeline diagnostics, and per-draw GPU timing (`[draws]`, slowest eight, with the fragment program hash) |
| `DIVAX_D3D=11\|12`, `DIVAX_GPU=<name>` | Windows adapter & Direct3D backend selection (`11` unavailable on Xbox One UWP) |
| `DIVAX_D3D12_DEBUG=1`, `DIVAX_D3D11_DEBUG=1` | Enable Direct3D validation layers |
| `DIVAX_VULKAN=1`, `DIVAX_GLES=1`, `DIVAX_MAILBOX=1`, `DIVAX_ZERO_COPY=1` | Vulkan/GLES renderer & swapchain selection |
| `DIVAX_VULKAN_VALIDATION=1`, `DIVAX_LOG_PASSES=1`, `DIVAX_WARM_THREADS=<n>` | Vulkan diagnostics and shader-cache warming threads |
| `DIVAX_LOD_BIAS=<n>` | Texture LOD bias in generated shaders (negative = higher-detail mips; default 0) |
| `DIVAX_FXAA=0` | Turn off the default FXAA edge anti-aliasing in the present pass |
| `DIVAX_STRIP_DOF=1` | Diagnostic: drop the guest depth-of-field chain (kept by default) |
| `DIVAX_ALSA_DEVICE`, `DIVAX_AUDIO_DEVICE`, `DIVAX_AUDIO_LATENCY_US` | Linux audio device and hardware buffer latency override |
| `DIVAX_TRACE_CLOCK=1`, `DIVAX_TRACE_WORDS=0xADDR,...` | Timing-engine trace and guest-memory word samples |
| `DIVAX_GENERAL_LAYOUT=1`, `DIVAX_SKIP_DEPTH=0`, `DIVAX_BLIT_COPIES=0`, `DIVAX_FULL_BARRIERS=1` | Vulkan A/B switches: general image layouts, depth in every pass, `vkCmdCopyImage` copies, full pipeline barriers |
| `DIVAX_FEEDBACK_LOOP=1`, `DIVAX_BC_SWIZZLED=0`, `DIVAX_TEXTURE_STATS=1` | Sample the surface a pass draws to in the pass itself, expand swizzled BC textures to RGBA8, texture upload histogram |
| `DIVAX_HW_VIDEO=0` | Keep H.264 decoding on the CPU even when the system FFmpeg and driver offer a GPU decoder |
| `DIVAX_DUMP_MSL`, `DIVAX_DUMP_WGSL`, `DIVAX_DUMP_HLSL` | Dump translated shaders per backend |
| `DIVAX_SHADER_CACHE=0`, `DIVAX_PREFETCH=0` | Disable shader cache or background read-ahead |
| `DIVAX_TOUCH_CONTROLS=0`, `DIVAX_FAST_CORES=0` | Android touch overlay & CPU affinity toggles |
| `DIVAX_TRACE_AUDIO=1`, `DIVAX_TRACE_SOUND=1`, `DIVAX_TRACE_VIDEO=1`, `DIVAX_TRACE_IO=1` | Audio/video/I/O tracing |

## CLI developer & verification tools

| Command | Purpose |
| :--- | :--- |
| `divaxctl doctor` | Inspect data directories and display capabilities |
| `divaxctl analyze --file eboot.elf [--json out.json]` | Inspect ELF segments, imports, and discovered functions |
| `divaxctl decode --file eboot.elf --at <addr> --count <n>` | Print decoded IR for guest instructions |
| `divaxctl dump --file eboot.elf --out words.tsv` | Export decoded instructions for Capstone cross-checks |
| `divaxctl census --file eboot.elf` | Count unimplemented instruction encodings |
| `divaxctl imports --file eboot.elf` | Show statically bound vs trapped imports |
| `divaxctl gpu-check`, `gxp`, `compare`, `render` | Inspect GXP shaders and validate HLSL/WGSL compilation |

## Contribution rules

- **Never commit game assets, firmware, Sony SDK files, APKs, MSIXs, certificates, or dumps.**
- **Never patch guest binaries.** Adjust timing, display fit, input, and rendering behaviour strictly in the native runtime.
