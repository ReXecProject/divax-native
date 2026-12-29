# Native Layer (`divax-native` & `divax-sound`)

`divax-native` implements PS Vita system services and shared engine fast paths directly in Rust, linked in place of recompiled guest stubs and functions.

## Shared across all three titles

- **`vorbis_hook` (`crates/divax-native/src/vorbis_hook.rs`)**: Pure-Rust `libvorbisfile` replacement backed by `divax_sound::vorbis::VorbisStream` (**Symphonia**).
  - Supports `PCSB00419` (Project DIVA f), `PCSB00554` (Project DIVA F 2nd), and `PCSB01007` (Project DIVA X).
  - Lazy stream opening inside `ov_read_float`, `ov_time_total`, and `ov_time_seek` ensures streams opened via guest `ov_fopen` (e.g. Project DIVA f) work cleanly without returning `OV_EINVAL` (`-130.0`).
  - `ov_time_tell` reads the actual sample rate from `vorbis_info` instead of assuming 48 kHz.
  - Pooled guest planar/metadata buffers prevent heap leaks across song switches.
- **`libc` (`crates/divax-native/src/libc.rs`)**: Bounds-checked native replacements for `memcpy`, `memmove`, `memset`, `memchr`, `strlen`, `memcmp`, `strcmp`, `strcpy`, and `strncpy`.
- **`gfx` (`crates/divax-native/src/gfx.rs`)**: Parameterized graphics state setters and `DrawCommand::draw` overrides on top of unified `sceGxm*` HLE.
- **`timing` (`crates/divax-native/src/timing.rs`)**: Per-title delta/time-scale hooks for deterministic 60 FPS pacing.

## Project DIVA X (`game-divax` feature)

Enables the full clean-room native subsystem replacement set (`sync`, `gfx`, `shader`, `transfer`, `setup`, `device`, `files`, `memory`, `rtc`, `savedata`, `kernel`, `system`, `syslib`, `ult`, and `vorbis_hook`).

## Audio (`divax-sound`)

- `sceNgs*` / `sceAudioOut*` HLE feeding each OS's lock-free ring buffer backend (`divax-audio-{linux,macos,windows}`).
- `i64`-accumulated HEVAG decoding with saturation clamping, attack-safe peak limiting with smooth exponential release, and finite-sample guards.
- Clean 4ch → stereo downmixing (`L = ch0 + ch2`, `R = ch1 + ch3`) for multi-channel song streams.
