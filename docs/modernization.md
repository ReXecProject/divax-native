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
- ✅ Dynamic resolution is always on in Android (and Xbox One) builds; menus never drop.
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

- 🔨 **Clocks separated** (`divax_boot::devices::effective_fps`): the guest's
  system clock is already real time (`process_micros`, independent of the vblank
  tick), and the song/PV clock only ticks while a song plays, so songs and movies
  follow the target rate on the music's time. Everything else (menus, previews,
  results) ticks at the guest's native 60 guest frames a second — DivaX steps that
  animation per guest frame, so this removes the Phase 1 artefact (menu animation
  at the target's speed) while the host shows each guest frame for as many
  refreshes as the display gives it. F/F2nd keep the target rate everywhere:
  their song gate never ticks, and their UI animation is delta-timed already.
  Remaining: sample-accurate rhythm judgement off the audio position, and
  guest-internal camera/animation/physics delta-timing — those live in the
  guest's own per-frame update, which the native layer cannot retime without
  patching guest code; host-side frame interpolation of captured frames is
  repeat-only (no guest poses exist host-side to interpolate between).
  **Clock map (audited 13 Dec):** three guests-visible clocks run independently —
  (1) `sceKernelGetProcessTime/Wide` → host monotonic `process_micros` (drives
  fios2's scheduler at ~250 Hz reads, the movie gate, and any guest script that
  keys off wall time, stage lighting included); (2) the audio stream's sample
  position (the song's real position, device-paced); (3) the guest frame/vblank
  tick (paced by `wait_vblank`, display-locked where the rate fits). The PV clock
  sits between (2) and (3): it reads the *reported* refresh rate
  (`sceDisplayGetRefreshRate` → `refresh_rate_hz`) to step dance/stage by song time.
  Under load (frame dumps, shader compiles) (1) and (2) keep running while (3)
  stalls, so guest scripts that mix them drift apart — the Ai Dee wedge phase is
  the visible symptom (it never triggers in dump-slowed runs). The renewal step
  is one master clock: during songs, derive (1) from (2) with the offset captured
  at song start, leaving fios2 timeouts (which only need monotonicity) untouched
  in menus. Needs a live trace to confirm which clock the lighting script reads
  before landing.
- 🔨 **Visual upgrades, full-GPU, no CPU passes**: texture LOD bias done in the shared
  WGSL generation (`DIVAX_LOD_BIAS` → `textureSampleBias`, default 0 = the guest's own
  choice; negative picks higher-detail levels; verified on Vulkan, compile-checked on
  D3D12, Metal follows the same naga path), scene buffers at native
  resolution (already the default), and present-pass FXAA (`DIVAX_FXAA=1`: a compact
  FXAA 3.11 in the shared show shader, full-GPU inside the present draw; verified on
  Vulkan at no measurable frame cost — Metal's separate hand-written present shader
  does not have it yet). Still planned: shadow-map resolution raised in the backend
  and bloom softened in the fragment pass — both need the pass that draws them
  identified from the captured stream, which needs more evidence than exists today;
  MSAA remains the alternative to FXAA if a title wants real multisampling.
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
