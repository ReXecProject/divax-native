# Modernization programme

The three games share one engine and one native layer. The Vita originals were built for a
512 MiB handheld at 960×544, 60 Hz, with per-title frame-stepped animation, fixed texture and
LOD budgets, and console-era post work (hard bloom, low-resolution shadow and scene buffers,
no MSAA). This programme removes the console limits piece by piece, on every platform, using
each platform's own native APIs — no shared-code fallbacks where a platform path exists.

Status key: ✅ already native / done · 🔨 in progress · ☐ planned.

## Phase 0 — correctness on current main

- ✅ **Diva f boot crash fixed in the analyser** (`divax-analyze`), verified booting and
  rendering on Linux and on a Galaxy A50: 32-bit `pop.w {…,pc}` was decoded as fall-through,
  so function walks claimed the `bx lr` stub pool behind an epilogue and vtable pointers to
  those stubs never became entries ("branch to an address with no code: 0x8101aa80"). Also:
  terminator-before checks now accept 4-byte terminators, uncovered leaves accept a short
  contiguous body ending in a return after a covered return (qsort comparators have no
  prologue, no direct caller and no word pointer in the image), and the leaves phase runs to
  a fixpoint (a leaf claimed in one round is the terminator the next leaf is found after).
- 🔨 **Android (aarch64) build restored**: `shift_x86_inner` in `divax-rt` lacked its
  `#[cfg(target_arch = "x86_64")]` gate.
- ✅ Android APKs for all three titles install and run on a Galaxy A50 (Android 11);
  platform-tools 34.0.5 is required there — 37.x drops `adbd` mid-transfer on Android 11.

## Phase 1 — unlock the console limits

### Frame rate

- ✅ The setting (60 / 120 / unlimited) applies everywhere, not only in songs: the 60 FPS
  menu cap and the 60 FPS movie cap in `divax-boot::devices::effective_fps` are gone. Movies
  already have spacing support above 60 (`align_movie_frame` / `movie_frames`), so a PV keeps
  its speed at any target rate. The unlimited pacing cap rises from 240 to 480 (the refresh
  rate reported to the game follows the measured rate, so it stays truthful).
  DivaX's frame-stepped menu animation is no longer ticked at the target rate
  since the Phase 3 clock separation below (menus tick at the guest's native
  60 frames a second again; songs and movies keep the target rate).
- ✅ Display-locked pacing for rates the display cannot divide exactly
  (`divax_boot::devices`): when the frame is slower than the refresh and no
  whole number of refreshes fits (60 on 90/144 Hz), frame starts snap to the
  refresh nearest their ideal time (2- then 3-refresh frames averaging the
  exact rate); exact-fit and subdivision paths are unchanged, and frames
  faster than the refresh without an exact subdivision still pace on the
  game's own clock.

### Memory and budgets

- ✅ Texture cache budget (was a 256 MiB constant in every backend) scales with the device:
  one sixth of RAM clamped to [256 MiB, 1.5 GiB], shared by Vulkan/Metal/D3D12/D3D11 through
  `divax_engine::texture_budget_bytes()`; `DIVAX_TEXTURE_MB` overrides it.
- ✅ Guest pools: the memblock range the engine's pools come from is a
  host-scaled budget now (`divax_native::memory::range_size`: RAM/8 clamped to
  [752 MiB, ~1.28 GiB], `DIVAX_POOL_MB` overrides) — the address space is sparse,
  so on big machines the range grows to just below the main stack, which moved
  up under the bundled modules' base. The floor is the original size, so small
  machines see no change; no guest-visible behaviour changes anywhere (the guest
  still asks for the same sizes, the range just stops refusing the big ones).

### Android packaging

- ✅ Runtime already targets API 28 (Android 9) through 37 (Android 17) on a current NDK;
  Vulkan 1.1 with GLES 3.0 fallback.
- ✅ Dynamic resolution is always on for Android, iOS and Xbox One; on desktop it is opt-in
  (off by default). It follows the configured FPS target and menus never drop.
- ✅ **One APK, whole game**: `app0/`, `exec/` and modules are embedded in the APK under
  `assets/game/` at build time and extracted on first run into `files/Game/<TitleId>/`
  (staging folder + rename, so an interrupted extract leaves nothing half-done). No more
  separate `adb push` of ~8 GB per title; a pushed folder is still honoured when present.
- 🔨 Android low-latency paths: the AAudio fast track is attempted first now
  (exclusive/MMAP stream where the device offers it, shared low-latency as the
  fallback — compiled and APK-verified, device test pending on the A50); Vulkan
  `VK_EXT_frame_boundary` / present-mode selection per device still planned;
  hardware video decode kept (`AMediaCodec`, already in use).

## Phase 2 — platform-native depth

Already native everywhere; the remaining work is depth, not existence:

| Layer | Windows | Xbox One (UWP) | Linux | macOS | Android |
| :--- | :--- | :--- | :--- | :--- | :--- |
| GPU | D3D12 (D3D11 fallback) | **pure D3D12, no D3D11** | Vulkan 1.3 | Metal | Vulkan 1.1 / GLES 3.0 |
| Sound | WASAPI | WASAPI (UWP) | ALSA/PipeWire | Core Audio | AAudio |
| Video | Media Foundation | Media Foundation | FFmpeg hwaccel (VA-API/NVDEC) | VideoToolbox | AMediaCodec |

- ✅ Windows builds anywhere: `divaxctl install --windows` (launcher **Install → Windows**)
  cross-builds the game with cargo-xwin off Windows and stages a Proton-runnable bundle
  folder; `bundle-windows.ps1` is modular (toolchain discovery, vcvars import, dynamic jobs).
  ☐ WASAPI exclusive/low-latency session option remains.
- 🔨 Xbox One builds anywhere: `install --xbone` cross-builds via cargo-xwin on
  Linux/macOS and packs/signs with makemsix + osslsigncode (openssl-minted dev cert);
  on-console verification pending. Jaguar job sizing already uses physical cores.
- ☐ Metal (Apple Silicon): unified-memory zero-copy uploads (already the path where
  supported) + ProMotion 120 Hz via preferred frame-rate range; no Intel-era fallbacks.
- ☐ Android: see Phase 1 (fast-track audio, frame-boundary signalling).
- ✅ Linux: VA-API zero-copy video (DMA-BUF export `divax_boot::video::linux` →
  `divax_engine::video_frames` → Vulkan `VK_EXT_image_drm_format_modifier` import) is
  in place and verified on the Steam Deck (RADV: "[video] pictures stay on the GPU");
  the copies into guest memory remain only as the fallback when a surface cannot
  be imported or no renderer samples the pictures.

## Phase 3 — engine renewal (shared by f / F 2nd / X)

- ✅ **Timing renewal and all-title FPS support**: all three titles read
  `sceDisplayGetRefreshRate() × 0.5` once at startup and kept that frozen fps/time scale,
  which drifted at unlimited cadence. `divax-native::timing` now replaces the engine's
  frame-rate and `60 / fps` accessors on DivaX, F 2nd and f, answering from the native
  timing engine every call; Diva f's 120/unlimited cap and F 2nd's unlimited→120 remap are
  gone. Fixed 60/120 targets report exact rates, unlimited reports the measured present
  cadence, and per-frame accumulators stay in real time. The clock map remains documented
  above; audio-position-locked rhythm timing and host-side frame interpolation are not needed
  now that the guest's own timing steps are live and accurate.
- ✅ **Visual parity, full-GPU, no CPU passes**: texture LOD bias in the shared WGSL
  generation (`DIVAX_LOD_BIAS`), scene buffers at native resolution, FXAA edge
  anti-aliasing enabled by default on every backend (`DIVAX_FXAA=0` opts out), depth of
  field kept by default in all three titles (`DIVAX_STRIP_DOF=1` is a diagnostic), and
  dynamic resolution always on for Android, iOS and Xbox One (opt-in on desktop) so the
  handheld/console builds hold their frame-rate target.
- ✅ **Linux audio depth**: direct ALSA hardware playback (`hw:CARD,DEV`) with a 4 ms
  buffer, 2.67 ms mixer quantum and real-time threads; ALSA `default` (PipeWire/PulseAudio)
  is only the fallback. Measured end-to-end latency fell from ~52 ms to ~17-22 ms at the
  producer boundary with zero underruns/short frames.
- ☐ **Budgets opened**: draw-distance / LOD selection and texture budgets follow device
  memory (Phase 1), so high-resolution texture packs, extra modules and song packs run
  in-engine with no external patching.

## Order of work

1. Phase 0 fixes (landed locally; rebuild all three titles on PC + Android to verify).
2. Phase 1 frame-rate unlock + texture budget scaling.
3. Phase 1 Android single-APK packaging.
4. Phase 2 per-platform depth, one platform at a time, verified on hardware
   (A50 for Android; Windows/Xbox/Metal when those machines are available).
5. Phase 3 engine renewal behind settings, title by title.
