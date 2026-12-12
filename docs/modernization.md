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
  Known artefact until Phase 3: frame-stepped DivaX menu animation runs at the target rate.
- ☐ Display-locked pacing for rates the display cannot divide exactly (today: exact
  subdivision only, otherwise the game's own clock).

### Memory and budgets

- ✅ Texture cache budget (was a 256 MiB constant in every backend) scales with the device:
  one sixth of RAM clamped to [256 MiB, 1.5 GiB], shared by Vulkan/Metal/D3D12/D3D11 through
  `divax_gfx::texture_budget_bytes()`; `DIVAX_TEXTURE_MB` overrides it.
- ☐ Guest pools: the Vita's fixed memory pools become host-sized budgets where the guest
  only *asks* for a size (no guest-visible behaviour change), so high-resolution texture
  packs and song packs fit without external patches.

### Android packaging

- ✅ Runtime already targets API 28 (Android 9) through 37 (Android 17) on a current NDK;
  Vulkan 1.1 with GLES 3.0 fallback.
- ✅ Dynamic resolution is always on in Android (and Xbox One) builds; menus never drop.
- ✅ **One APK, whole game**: `app0/`, `exec/` and modules are embedded in the APK under
  `assets/game/` at build time and extracted on first run into `files/Game/<TitleId>/`
  (staging folder + rename, so an interrupted extract leaves nothing half-done). No more
  separate `adb push` of ~8 GB per title; a pushed folder is still honoured when present.
- ☐ Android low-latency paths: AAudio fast track where the device offers it, Vulkan
  `VK_EXT_frame_boundary` / present-mode selection per device, hardware video decode kept
  (`AMediaCodec`, already in use).

## Phase 2 — platform-native depth

Already native everywhere; the remaining work is depth, not existence:

| Layer | Windows | Xbox One (UWP) | Linux | macOS | Android |
| :--- | :--- | :--- | :--- | :--- | :--- |
| GPU | D3D12 (D3D11 fallback) | **pure D3D12, no D3D11** | Vulkan 1.3 | Metal | Vulkan 1.1 / GLES 3.0 |
| Sound | WASAPI | WASAPI (UWP) | ALSA/PipeWire | Core Audio | AAudio |
| Video | Media Foundation | Media Foundation | FFmpeg hwaccel (VA-API/NVDEC) | VideoToolbox | AMediaCodec |

- ☐ Windows: WASAPI exclusive/low-latency session option; D3D12 barcode-free path stays.
- ☐ Xbox One: Jaguar-friendly job sizing (physical-core detection already exists), D3D12
  work submission tuned for the 8-core/2-thread Jaguar, no non-Xbox APIs in the binary.
- ☐ Metal (Apple Silicon): unified-memory zero-copy uploads (already the path where
  supported) + ProMotion 120 Hz via preferred frame-rate range; no Intel-era fallbacks.
- ☐ Android: see Phase 1 (fast-track audio, frame-boundary signalling).
- ☐ Linux: VA-API zero-copy video (DMA-BUF export) already in place; keep the software
  pair only as fallback.

## Phase 3 — engine renewal (shared by f / F 2nd / X)

- ☐ **Clocks separated**: rhythm judgement and the song clock run off the audio clock
  (sample-accurate), independent of the vblank tick; camera, skeleton/animation and
  hair/skirt physics advance on their own delta time and are interpolated to the display
  rate. Frame-stepped menu animation becomes delta-timed (the Phase 1 artefact goes away).
- ☐ **Visual upgrades, full-GPU, no CPU passes**: texture LOD bias / highest-LOD forcing
  through the native layer where the guest would pick low (data permitting), scene buffers
  at native resolution (already the default), shadow-map resolution raised in the backend,
  bloom softened in the fragment pass, MSAA/FXAA-class anti-aliasing in the backend present
  path instead of Vita-era edge smoothing — all inside the existing GPU passes.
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
  texture budget scales with RAM (`divax_gfx::texture_budget_bytes`, `DIVAX_TEXTURE_MB`);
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
