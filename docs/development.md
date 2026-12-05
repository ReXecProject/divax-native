# Development

## Build and test

```sh
cargo build --release                 # launcher (divax) and installer (divaxctl)
cargo test --workspace --release      # all unit tests
cargo clippy --workspace -- -D warnings
```

Rust 1.88 or newer is needed. `scripts/cross-check.sh` type-checks the workspace for Linux and
Windows from a Mac, without a cross linker.

## Package the app

```sh
./scripts/bundle-macos.sh             # builds "target/DivaX Native.app"
```

The script:

1. builds `divax` (the launcher) and `divaxctl`;
2. stages the **runtime source** (every crate except `divax-ui`, a workspace manifest without it,
   and a lock file pruned with `cargo update --workspace --offline`) into
   `Contents/Resources/runtime`, with a `STAMP` that holds a content hash;
3. adds `AppIcon.icns` and `Info.plist`, then signs the app ad hoc.

For a release zip without macOS metadata:

```sh
ditto -c -k --norsrc --keepParent "target/DivaX Native.app" DivaX-Native-vX.Y.Z-macOS.zip
```

On Linux, `./scripts/bundle-linux.sh` builds the AppImage; see [Linux](linux.md#building-the-appimage).

## Working on the runtime

After you change `divax-native`, `divax-boot`, `divax-rt` or the renderer, rebuild the installed game:

```sh
cargo run --release -p divax-cli -- install --rebuild
```

When you run from the workspace, the installer builds against the workspace itself. Set
`DIVAX_RUNTIME=<dir>` to point it somewhere else.

## Running the game from the command line

```sh
cd ~/Library/Application\ Support/DivaX/Game/PCSB01007
./bin/DivaX.app/Contents/MacOS/divax run --file exec/eboot.elf --app app0 --modules exec/modules --window
```

Options: `--fps <60|120|0>` (0 = unlimited), `--scale <auto|1..6>`, `--no-vsync`, `--low-end`,
`--fullscreen`, `--gamepad-layout <auto|ps|xbox|switch>`.

### Scripted runs

Without a window or a person, a run can still press buttons and stop by itself. Use this to check that
a change still reaches a song:

```sh
DIVAX_RUN_SECONDS=320 \
DIVAX_PRESS="40:start,52.5:cross,60:cross+up" \
DIVAX_LOG_FPS=1 \
./bin/DivaX.app/Contents/MacOS/divax run --file exec/eboot.elf --app app0 --modules exec/modules --window
```

`DIVAX_PRESS` holds each listed button for a quarter second at the given number of seconds after
boot. The scripted path depends on the save's state, so adjust the times after menus change.

When the window is covered or the display is off, macOS throttles presentation to about 120 FPS. Keep the
window visible when you measure.

## Switches

| Variable | Effect |
| :--- | :--- |
| `DIVAX_DATA_DIR` | Use another data folder |
| `DIVAX_KEYS_FILE` | Key file to use |
| `DIVAX_RUNTIME` | Runtime source for `install` / `recompile` |
| `DIVAX_SAVES`, `DIVAX_MODULES` | Override the save folder or the modules folder for `run` |
| `DIVAX_FPS`, `DIVAX_SCALE`, `DIVAX_VSYNC`, `DIVAX_LOW_END`, `DIVAX_GAMEPAD_LAYOUT` | Same as the `run` options |
| `DIVAX_RUN_SECONDS` | Stop after this many seconds |
| `DIVAX_PRESS` | Scripted button presses (see above) |
| `DIVAX_LOG_FPS=1` | Print FPS each second, and every frame that had to compile a shader |
| `DIVAX_GPU_TIME=1` | Print the GPU time per frame |
| `DIVAX_FRAMES_AHEAD=1` | Let the GPU run only one frame behind (default two) |
| `DIVAX_COPY_FRAMES=1` | Use the old copy path instead of zero-copy guest memory |
| `DIVAX_ZERO_COPY=1` | Vulkan: let the GPU read guest memory in place (host-pointer import) instead of copying each frame's data; off by default, see [Linux](linux.md) |
| `DIVAX_MAILBOX=1` | Vulkan with VSync: present with MAILBOX (lowest latency) instead of FIFO |
| `DIVAX_PRESENT_WAIT=0` | Vulkan: do not use `VK_KHR_present_wait` for present times |
| `DIVAX_TRACE_PRESENT=1` | Vulkan: print the gap between every two frames on screen (with `DIVAX_LOG_FPS`, a summary every 2 s) |
| `DIVAX_PREFETCH=0` | Do not read ahead what earlier runs read (`read-profile.txt`) |
| `DIVAX_D3D12_DEBUG=1` | Windows: turn on the Direct3D 12 debug layer |
| `DIVAX_SHADER_CACHE=0` | Turn the shader cache off |
| `DIVAX_WINDOW_DIR`, `DIVAX_WINDOW_EVERY` | Save the window's frames to a folder, every Nth frame |
| `DIVAX_DUMP_FRAMES`, `DIVAX_DUMP_DIR` | Dump frames as JSON with their GXP programs |
| `DIVAX_DUMP_MSL` | Write the translated Metal shaders to a folder |
| `DIVAX_DUMP_HLSL=<dir>` | With `divaxctl gpu-check`, write the translated HLSL shaders to a folder |
| `DIVAX_TRACE_SOUND`, `DIVAX_TRACE_AUDIO`, `DIVAX_AUDIO_RAW` | Sound: voice events, device pulls, raw recording of the output |
| `DIVAX_TRACE_VIDEO`, `DIVAX_TRACE_IO` | Log movie decoding and file access |
| `DIVAX_PEEK=addr:len,…` | Print guest memory after the run |

## Inspecting code

| Command | Use |
| :--- | :--- |
| `divaxctl analyze --file eboot.elf [--json out]` | Segments, imports, discovered functions |
| `divaxctl decode --file eboot.elf --at <addr> --count <n>` | The IR of some instructions |
| `divaxctl dump --file eboot.elf --out words.tsv` | Every instruction with its IR form, for the Capstone checks |
| `divaxctl census --file eboot.elf` | Untranslated instructions by encoding group |
| `divaxctl imports --file eboot.elf` | Which import stubs are linked, bound or missing |
| `divaxctl gxp`, `msl`, `compare`, `render` | Shader parsing, translation and offline rendering |
| `divaxctl doctor` | Data folder, display and resolution |
| `divaxctl gpu-check` | Translate every cached shader to HLSL (and on Windows compile it), to check the Direct3D 12 path |
| `divaxctl keys <keys.txt> [--save]` | Which keys your key file holds (never their values); `--save` adds them to the data folder |

The Capstone checks need Python 3 with `capstone` (`pip install capstone`):

```sh
divaxctl dump --file eboot.elf --out words.tsv
python3 tools/census_mnemonics.py words.tsv --check    # instruction kind and operands
python3 tools/compare_decode.py words.tsv              # instruction length
```

## Rules for changes

- Measure before and after over a whole run, not one sample, and report the numbers.
- A replacement is done only when a scripted run reaches a song and plays it, the save is written, and the FPS
  did not drop.
- Never patch translated game code. Change behaviour in the native layer.
- Never add game files, firmware or keys to the repository.
