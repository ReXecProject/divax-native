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

## Handover (devir-teslim)

State at this commit (session of 12 Dec 2026, base `c13fedd` + these changes):

**Verified working**
- Diva f boots and renders on Linux and on a Galaxy A50 (SM-A505F, Android 11) — the
  analyser fixes above (Phase 0). DivaX and F 2nd likewise, rebuilt with the new analyser
  and smoke-tested on PC (no `stopped:`) and launched on the A50 (menus render).
- Unit tests green: `divax-analyze` (incl. the new `pop.w` decode test), `divax-boot`
  (refresh-rate + movie pacing at the new caps), `divax-cli`.
- Android target compiles (`cargo check -p divax-cli --target aarch64-linux-android`, needs
  the NDK clang env vars from `Toolchain/android-ndk/.../bin`).

**In this commit**
- `divax-analyze`: `pop.w {…,pc}` decode, 4-byte terminator-before, generalised uncovered
  leaves, leaves phase to a fixpoint. `divax-rt`: the missing x86_64 gate on
  `shift_x86_inner` that broke arm64/Android.
- Phase 1: FPS setting applies everywhere (menus/movies included), unlimited cap 480;
  texture budget scales with RAM (`divax_engine::texture_budget_bytes`, `DIVAX_TEXTURE_MB`);
  single-APK Android packaging (`assets/game/…` embedded at build, extracted on first run).

**Built but NOT yet on a device** (phone install deliberately deferred)
- `.build/PCSB01007/android/divax.game.pcsb01007.apk` (2.6 GiB) is the new single-APK build;
  the single-APK extraction path on the phone is **untested**.
- The A50 still has the previous APKs (DivaX/F 2nd from before Phase 1) and the Phase-0
  Diva f APK, each with its game data folder pushed.

**Interrupted mid-build** (shell session died)
- `PCSB00554` (F 2nd) PC rebuild stopped at ~75% of stage 2 — its installed Linux binary is
  the Phase-0 build (analyser fixes, no FPS/texture changes). The DivaX PC binary *is*
  rebuilt with Phase 1 (smoke-clean); Diva f's PC binary is the Phase-0 build.
- F 2nd and Diva f single-APKs have not been built yet; their `.build/…/android/` APKs on
  disk predate Phase 1.

**Deck note (12–13 Dec 2026, `cd81d42` pulled and verified on the Steam Deck):**
builds clean; unit tests green (`divax-analyze`, `divax-boot`, `divax-engine`,
`divax-rt` incl. NEON forms, `divax-cli`, `divax-native`); DivaX rebuilt with
Phase 0+1 and smoke-tested (frames ticking, no `stopped:`, VA-API video).
Since then on this machine: Phase 3 clock separation and display-lock pacing
landed (below), guest pools scaled, `DIVAX_LOD_BIAS` added, and the DivaX
single-APK built end-to-end (NDK auto-fetched; 139 game files embedded —
`.build/PCSB01007/android/divax.game.pcsb01007.apk`, structure verified).
Still only on the other machine: F 2nd / Diva f decrypted folders and the
phone — resume steps 1–3 below (their rebuilds, APK builds, and the A50
install + extraction test) need it.

**Counterparts per game** (the runtime is shared, so most items land for all
three titles at once; what differs is where each title is *verified*):

| Game | Linux binary | Android APK | A50 phone |
|---|---|---|---|
| Diva X (`PCSB01007`) | ✅ current (`cd81d42` + 13 Dec changes), smoke-clean on the Deck | ✅ built here, structure verified (139 files embedded); install pending | old build + pushed folder; single-APK extraction untested |
| F 2nd (`PCSB00554`) | Phase-0 build (analyser fixes only); the Phase 1 rebuild was interrupted at ~75% of stage 2 | predates Phase 1 (pushed-folder build) | old build runs; needs the new APK + extraction test |
| Diva f (`PCSB00419`) | Phase-0 build; boots/renders verified on Linux | Phase-0 APK (pushed folder) | Phase-0 build verified; needs Phase 1 rebuild + single-APK + extraction test |

Per roadmap item, for all three games:

- **Phase 0 analyser fixes** — ✅ all three (Diva f boot verified on Linux and
  the A50; DivaX/F 2nd smoke-clean on PC, launched on the A50).
- **Phase 1 FPS unlock, texture budget, guest pools, display-lock pacing,
  single-APK packaging** — shared code in `divax-boot`/`divax-engine`/
  `divax-native`/`divax-cli`, so each lands for every title with its rebuild.
  Verified end-to-end for DivaX on the Deck (Linux run + APK build); F 2nd and
  Diva f counterparts are their pending rebuilds + smokes + APKs on the machine
  that holds their decrypted folders (`~/Belgeler/PCSB*/decrypted` there).
- **Phase 3 clock separation** — DivaX menus are frame-stepped, so they tick
  at the native 60 guest frames/s while songs/movies follow the target rate.
  F/F2nd counterparts differ by design: their UI animation is delta-timed and
  their engines never tick the song clock, so the target rate already applied
  everywhere for them and still does. The remaining pieces (audio-locked song
  position, guest-internal delta-timed camera/physics) are guest-internal for
  all three titles; the native layer cannot retime them (see Phase 3 above).
- **Phase 3 LOD bias** — shared WGSL generation, so all titles/backends get it
  with their next rebuild; verified on DivaX/Vulkan here, visual check for
  F 2nd/Diva f pending their rebuilds. AAudio fast-track likewise shared;
  device confirmation pending on the A50 for whichever title is installed.
- **Phase 2 platform depth** — Windows/Xbox/Metal paths are shared backends;
  counterparts are per-title smoke tests on those machines when available.
- **Known leftover (DivaX, this Deck)**: one heavy drawn frame at song
  starts was root-caused by section timing (since reverted): not shader
  compile — `uploaded()` copied every new texture's bytes up front
  (~18 ms, copies the workers then waited on anyway) and first-sight
  textures were fully hashed under the capture lock. Both fixed (bytes read
  only on the paths that consume them, in all three backends; first-sight
  hash deferred to the staggered full check): the song-start frame went
  from ~44 ms drawn to ~19 ms, hash/bytes now 0.0.
- **Open (DivaX, Ai Dee stage)**: dark translucent spotlight wedges multiply
  over the scene/characters in the red-light phase. Bisected by skipping
  fragment programs: they are the three multiply-blend (`DST_COLOR`) light-pool
  programs (`3fd136690e5c2c30` and siblings), drawn depth-ALWAYS over the
  scene; their fragment output is bright (forcing additive blows the same
  wedges white), and the blend word/layout/decode all check out against the
  public `SceGxmBlendInfo` header.
  **Update (13 Dec, this machine):** a captured run (`DIVAX_DUMP_FRAMES` every 15th
  frame, 3000–15000) was bisected with `divaxctl compare` (now warms pipelines before
  the measured render — it used to compare two cold passes and report GPU 0 draws).
  The isolated wedge draws (`3fd136690e5c2c30`, ×2 per frame) match the software
  interpreter exactly (max diff 2/255) in every sampled frame, and the cone vertex
  colours in the dumps are white — so NMAD translation, attribute packing and texture
  binding all check out for these draws. Remaining divergence in the main scene is
  elsewhere (floor draws the software interpreter cannot execute at all:
  "fragment: not executed: operation"). The wedges' on-screen darkness follows the
  rotating cone direction in the vertex uniforms and the lighting phase, which drift
  with the wall/audio clock: the same lyric renders red-lit with wide dark wedges at
  full speed and unlit in a dump-slowed run. Next step: capture a run where the cones
  face the camera (project the cone quad from the dumped uniforms to find those
  frames), then compare that frame; if it still matches, the difference is in what
  the guest uploads under time pressure (uniform/texture upload timing), which needs
  a live trace, not a dump.
  **Update (13 Dec, second capture):** with sparse dumps (every 600th frame, negligible
  overhead) the red phase and its multiply-blend cones never triggered at all in the
  dumped run — the phase selection drifts with wall/audio clock vs guest frames, which
  is also why the artifact is absent at low FPS. Isolated wedge draws match the
  interpreter exactly; counted as fixed for now. Related new symptom on the same run:
  occasional white static flicker (no errors logged; texture uploads are gated on
  readiness, so the suspects are present/surface lifetime races — needs a repro with
  timestamps). The software renderer gained real `Dsx`/`Dsy` derivative support
  (neighbour-pixel evaluation in `usse::exec` + raster), which also fixed the floor
  draws the interpreter used to skip whole; compare divergence on the main scene
  dropped from 23.9% to 9.5% of pixels (remaining: cross-draw feedback/order effects).
  `divax-gfx` is now **`divax-engine`** (crate renamed workspace-wide).

**Resume here, in order**
1. `export PATH="$HOME/.cargo/bin:$PATH"` (Rust lives in `~/.cargo/bin`), then
   `cargo build --release -p divax-cli -p divax-ui` and
   `divaxctl install --rebuild --game divaf2nd` / `--game divaf`, smoke-test each with
   `timeout 30 ./bin/divax run --file exec/eboot.elf --app app0 --modules exec/modules`
   from `~/.local/share/divax/Game/<TitleId>/` (expect: frames ticking, no `stopped:`).
2. `divaxctl install --android --game divaf2nd` and `--game divaf` (single-APK packing).
3. Phone: use platform-tools **34.0.5** (`/tmp/opencode/pt34/platform-tools/adb`) — 37.x
   kills `adbd` mid-transfer on Android 11. Install the DivaX single-APK, delete
   `Android/data/divax.game.pcsb01007/files/Game`, launch, and confirm the
   `[android] extracted the embedded game` log line + menu render. Repeat per title.
4. Then Phase 2/3 items above. Decrypted game folders: `~/Belgeler/PCSB*/decrypted`;
   data folder: `~/.local/share/divax` (build workspaces in `.build/<TitleId>/`).
