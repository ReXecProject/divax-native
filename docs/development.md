# Development

## Build and test

Requires Rust **1.88 or newer**.

```sh
cargo build --release -p divax-ui -p divax-cli -p divax-debug
cargo test --workspace
cargo clippy --workspace -- -D warnings
```

Check cross-target builds without cross-linkers using `./scripts/cross-check.sh`.

## Packaging

```sh
./scripts/bundle-linux.sh                    # Linux AppImage
./scripts/bundle-macos.sh                    # macOS .app bundle
powershell -File scripts\bundle-windows.ps1  # Windows portable .exe
```

## Rebuilding an installed game after runtime edits

```sh
DIVAX_RUNTIME=/path/to/divax-native divaxctl install --rebuild --game <divax|divaf2nd|divaf>
```

Note: avoid setting `CARGO_TARGET_DIR` globally when running `divaxctl install --rebuild`, because the generated game binary is also named `divax`.

## Running directly & debugging

```sh
divax-debug debug --game divax
```

Or run a game binary directly with diagnostics:

```sh
DIVAX_LOG_FPS=1 DIVAX_LOG_PASSES=1 DIVAX_LOG_DRAWS=1 DIVAX_GPU_TIME=1 \
DIVAX_DUMP_DIR=/path/to/dumps \
Game/PCSB01007/bin/divax run \
  --file Game/PCSB01007/exec/eboot.elf \
  --app Game/PCSB01007/app0 \
  --modules Game/PCSB01007/exec/modules \
  --window
```

## Environment variables

| Variable | Effect |
|---|---|
| `DIVAX_DATA_DIR` | Override DivaX data directory |
| `DIVAX_RUNTIME` | Override runtime source path during `install --rebuild` |
| `DIVAX_SHOW_FPS=0\|1` | Override initial FPS overlay visibility (`F10` toggles in-game) |
| `DIVAX_LOG_FPS=1` | Print periodic `[perf]` frame summaries |
| `DIVAX_LOG_PASSES=1` | Print per-pass GPU timings (`all` prints every pass in order) |
| `DIVAX_LOG_DRAWS=1` | Print the slowest indexed draws |
| `DIVAX_GPU_TIME=1` | Enable GPU frame timing |
| `DIVAX_FEEDBACK_LOOP=1` | Use `VK_EXT_attachment_feedback_loop_layout` to avoid self-sampling pass splits/copies |
| `DIVAX_DUMP_DIR=<dir>` | Enable `F12` frame dump output directory |
| `DIVAX_SHADER_INVARIANT=0\|1` | Override vertex SPIR-V `Invariant`/`NoContraction` |
| `DIVAX_SHADER_FAST=0\|1` | Override half-precision sanitization shortcut |
| `DIVAX_MAILBOX=1` | Prefer Vulkan MAILBOX present mode |
| `DIVAX_FXAA=0` | Disable FXAA in the present pass |
| `DIVAX_ALSA_DEVICE=<dev>` | Override Linux ALSA output device |
| `DIVAX_VIDEO_ZERO_COPY=0` | Force CPU copies instead of DMA-BUF video import on Linux |
| `DIVAX_TEXTURE_MB=<n>` | Override texture cache budget (MiB) |
| `DIVAX_PREFETCH=0` | Disable background storage read-ahead |
| `DIVAX_TRACE_SOUND=1` | Trace Vorbis stream open/close and audio diagnostics |
| `DIVAX_TRACE_AUDIO=1` / `DIVAX_TRACE_VIDEO=1` / `DIVAX_TRACE_IO=1` | Subsystem tracing |
| `DIVAX_RUN_SECONDS=<n>` / `DIVAX_PRESS=...` | Scripted run duration and timed button injections |

## CLI developer tools

| Command | Purpose |
|---|---|
| `divaxctl doctor` | Inspect data directories and display capabilities |
| `divaxctl analyze --file eboot.elf [--json out.json]` | Inspect ELF segments, imports, and discovered functions |
| `divaxctl decode --file eboot.elf --at <addr> --count <n>` | Print decoded IR for guest instructions |
| `divaxctl dump --file eboot.elf --out words.tsv` | Export decoded instructions for cross-checks |
| `divaxctl census --file eboot.elf` | Count unimplemented instruction encodings |
| `divaxctl imports --file eboot.elf` | Show statically bound vs trapped imports |
| `divaxctl gpu-check`, `gxp`, `compare`, `render` | Inspect GXP shaders and validate translation |

## Contribution rules

- **Never commit game assets, firmware, Sony SDK files, or dumps.**
- **Never patch guest binaries.** Fix timing, display fit, input, and rendering strictly in the native runtime.
