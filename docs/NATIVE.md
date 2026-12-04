# Native layer (engine-level, HLE-free)

Decision of 3 December 2026: the game engine's subsystems are rewritten natively, one at a time,
until the PS Vita system layer (`divax-boot/src/hle.rs`, `kernel.rs`, `gxm.rs`, `ngs.rs`,
`video.rs` …) is no longer in the game's path. The game code is still statically recompiled ARM;
the subsystems it calls are native Rust.

## How a replacement works

- `crates/divax-native` defines the replaced engine function under its own symbol
  (`#[unsafe(no_mangle)] pub unsafe fn g_8134bfc4`) and lists it in `FUNCTIONS`.
- `divaxctl recompile` leaves every address in `divax_native::replaced()` out of the generated
  crates. Callers only declare them (`extern "Rust"`), so the linker binds them to the native code.
- `divax_cli::main_with` appends `divax_native::FUNCTIONS` to the indirect-call table.
- `divaxctl install --rebuild` re-translates and rebuilds the game (about 3 minutes), so a change in
  the native layer reaches the installed game.

## Subsystems

| Subsystem | State | Engine entry points |
|---|---|---|
| Sync (mutex, condition) | **native** | `0x8134bfc4` lock, `0x8134bfd4` unlock, `0x8134d37c` signal, `0x8134d384` wait, `0x81356fbc`/`0x81356fd0` lock/unlock. libfios2's mutex and condition classes too (`0xe0121ffe` lock, `0xe0122024` try-lock, `0xe0122066` unlock, `0xe0121868` wait, `0xe012197e`/`0xe01219aa` signal/signal all). Constructors, libfios2's timed wait and libc's own locks are still recompiled; their system calls land in `divax_native::sync` through the import table (about 5 000 in a 140 s run). |
| Renderer | **native** from the engine's GXM wrapper down: zero-copy, per-draw path and render state | The GPU reads the game's memory itself (one Metal buffer over the 4 GiB guest space). `divax_native::gfx` stands in for the engine's graphics device (`0x81362xxx–0x81377xxx`): shader binds, uniform uploads, draws, textures, scenes, render targets, culling, depth, viewport, `glEnable`/`glDisable`. They call the renderer's frontend directly, not `sceGxm*`. Also the full-screen pass, texture parameters, frame presentation, and the shader objects' setup (`divax_native::shader`). Per frame no `sceGxm*` call is left. |
| Sound (`0x8138c1aa–0x8138e1fd`) | **native**: mixer and output; the NGS and audio-out layers are removed | `divax_native::sound` stands in for the engine's voice, rack, output and system methods and its sound thread. They decode, resample and mix the engine's voices themselves and hand the mix to a CoreAudio output unit. No `sceNgs*` or `sceAudioOut*` call is made (measured: 0 in a 143 s run). |
| Kernel hot path: TLS, time, thread id | **native** | `divax_native::kernel`: libc's `__tls_get_addr` (`0xe0008e9c`), the engine's timer class (`0x8135c406/41e/42c/4e6`), its sleep (`0x8133ec88`) and refresh-rate query (`0x81336dec`), libfios2's thread id (`0xe01225a4`) and its link to the kernel clock (`0xe0123d28`). The clock and the current thread id live in `divax_rt::system`, shared with the system layer. |
| Movie player (`0x81289400` class) | planned | Driven by the movie's own clock, not the 16.667 ms frame gate. |
| Threads, semaphores, files (fios) | planned | — |

## Measurements: native sync (A18 Pro, 2×, unlimited FPS)

| | Before | Native |
|---|---|---|
| Menu FPS | 79–89, drops to 1× | median 159 (97–194), stays at 2× |
| Gameplay | 88 fps | 137 fps |
| 150 s scripted run | froze at ~frame 1600 (two threads stuck in `lock_lw_mutex`) | no freeze |

The old kernel kept every object under one global lock and one condition variable. About 30 000
unlocks a second each woke all ~25 sleeping guest threads.

Known: the engine unlocks three mutexes it never locked (`0x9142d060/110/1c0`). On the console
this returns `0x80028186` and the engine ignores it; it is logged once.

## Renderer step 1: the GPU reads guest memory (A18 Pro, unlimited FPS)

- **Sync:** the engine double-buffers what it writes per frame (vertex ring `0xa27…/0xa28…`). Before
  it starts frame k+1, the GPU must be done with frame k-1. The display-queue entry of frame k waits
  for that (`capture::end_frame` → `wait_done`). The renderer reports a frame in its command buffer's
  completion handler, and a dropped frame at once.
- **Textures:** still decoded and uploaded (Vita formats), but checked without `mprotect`.
  Protecting pages the GPU has mapped stalled the GPU for about 500 ms (measured: four stalls per
  run with write-watch, none without). `capture::texture_version` instead does:
  - a sparse sample (one word per KiB) every frame;
  - a full hash every frame for textures seen changing (movies, glyph atlases), and every 60
    frames for the rest.
- **Fallback:** `DIVAX_COPY_FRAMES=1` uses the old copy path. `DIVAX_GPU_TIME=1` prints the GPU
  time per frame.
- **Dynamic resolution:** not judged while a movie plays.

| | Copy path | Zero-copy |
|---|---|---|
| Game thread busy (profile) | 74 %, of which ~60 % capture + write faults | 42 %, capture 2 % |
| Menu FPS, auto scale (median) | 133 | 139–153 |
| Gameplay FPS, auto scale | 170 @ 2x | 175 @ 2x |
| GPU time per frame (gameplay, 2x) | ~7 ms | ~7 ms |

Gameplay is now limited by the GPU and the render thread (CPU interpretation of the secondary
USSE program, `secondary_attributes`, and encoding), not by the game thread.

## Renderer step 2: GPU cost and frame pipelining (A18 Pro, 2x)

- **Where the GPU time went:** with no pixels drawn (scissor 1×1) a frame still took 3.8 ms of
  the 7 ms. Gameplay frames have 4 scenes but ~10 render passes and 6 surface copies, all of one
  1152×768 surface (`0xa3f20000`, 2304×1536 at 2x). The engine packs its reduced post-effect
  buffers there, reading one part while drawing another. Each split copied the whole surface.
- **Partial copies:** a copy of a surface is kept across frames. The renderer tracks, per copy,
  the rectangle drawn since it was taken (union of the draws' scissors), and refreshes only that.
  GPU time went from 7.0 to 4.7 ms per frame. Image and glow effects were checked.
- **Frames in flight:** the engine's per-frame vertex ring has three parts (measured), so the GPU
  may be two frames behind (`frames_ahead`, `DIVAX_FRAMES_AHEAD=1` for one). Gameplay: 172 →
  177 fps.
- **Dynamic resolution** is judged on the GPU time each frame adds (end minus the later of its
  start and the previous frame's end), not the render thread's time. Texture loads at a scene
  change no longer drop the scale.
- **Display sleep:** the game holds `IdleDisplaySleepDisabled`; a gamepad is not user activity to
  macOS.
- **Tried, no gain, reverted:**
  - A cache of the secondary program's results by uniform contents: uniforms change every frame.
  - User-interactive QoS for all game threads: 177 → 177.
  - GPU-made mip levels: every translated shader samples with `level(0.0f)`, so mips need
    implicit LOD in `divax_gfx::msl` first. With mips, compressed textures took another decode
    path and 3D went black.
- **Now the limit:** the engine's own frame. The main thread waits about 45 % of the time on its
  workers (engine mutex `0x8134bfc4`, condition `0x8134d384`). No thread is saturated; the frame
  is a chain of hand-offs.
- **Testing note:** when the game window is covered by another app, macOS throttles its
  presentation (about 120 fps), and an earlier display sleep showed as black screenshots. Measure
  with the window visible.

## GXM layer: the engine's graphics device, native (3 December 2026)

The engine wraps GXM in a GL-like device (`DEVICE = 0x8153a538`; state block at `+0x30478`).
Every draw went through about 20 of its methods, each making several `sceGxm*` import calls.

- **Frontend:** `divax_native::gfx::Frontend` is the renderer's entry, a table of plain functions
  (set program, reserve and write uniforms, vertex stream, texture, polygon mode, cull mode, depth
  function, depth write, viewport, region clip, draw, begin and end scene). `divax-boot` installs
  it at start (`gxm::FRONTEND`); the old `sceGxm*` handlers are now thin wrappers over the same
  functions.
- **Stage 1, per-draw path (11 functions):** fragment and vertex shader bind (with the engine's
  variant and skinning selection), uniform upload (float conversion or copy, by the upload's
  flag), mesh draw, draw command, `drawElements`, texture bind (16 slots), polygon mode, begin
  and end scene, render target begin and end.
- **Stage 2, render state (10 functions):** `setEnabled` (`0x813623be`, the engine's
  glEnable/glDisable switch over ~25 capabilities), cull face (two), depth function (two), depth
  mask (two), viewport, depth range, flip. They keep every field and dirty bit the engine reads
  back (`+4` flags, culling `+0x58c/+0x590`, depth `+0x68/+0x78`, viewport `+0x5d4…+0x60c`).
- **Measured (140 s scripted run, every import call counted):**

  | | `sceGxm*` calls | all import calls |
  |---|---|---|
  | before | 3.52 M | 13.4 M |
  | stage 1 | 0.72 M | 11.5 M |
  | stage 2 | 0.18 M | 12.2 M (more frames in the same time) |

  What is left is load-time program setup (`sceGxmProgram*`, `sceGxmShaderPatcher*`: ~0.12 M),
  one draw path (`0x81366800`: ~10 k draws), and the once-a-frame display queue, visibility buffer
  and heartbeat (~5 k each).
- **Checked:** title, menus and a song look the same (screenshots at 60 s and 122 s: 3D, culling,
  depth, UI, notes). FPS at 2x, window visible: menu median 148, gameplay 173.

## GXM layer, stage 3: full-screen pass, textures, presentation (3 December 2026)

- **Replaced (4 functions):**
  - `0x81366800`, the full-screen quad (post effects, about 375 a second): blending and depth
    test off, fill, the quad's program, one draw, both back on.
  - `0x81367704`, the texture's `setParameter`. Filters, wrap modes and LOD bias are converted
    as the engine does (GL's values to GXM's; unknown values are ignored), kept in the engine's
    fields, and given to the renderer (`Frontend::set_texture_sampler`).
  - `0x81367144`, present: the display callback's data (960×544, pitch 1024) goes to
    `Frontend::present`. It then moves to the next of three display buffers and releases the
    frame's resources (engine helpers, called as guest code).
  - `0x8136c3d4`, visibility collection: the engine's sums and clears are kept. The renderer
    counts no visible samples (as before), so the sums are 0.
- **Not replaced:** `sceGxmPadHeartbeat` has no work here.
- **Measured (140 s scripted run):**
  - `sceGxm*` calls 0.38 M → 0.13 M;
  - all import calls 0.61 M → 0.31 M.

  What remains of GXM is shader program and patcher setup: parameter queries, fragment program
  creation and reference counts. That is about 130 000 calls, almost all while loading.
- **Checked:**
  - frames written to disk (`DIVAX_WINDOW_DIR`) while the display was off: loading screen,
    home menu, customize menu with 3D model, song select, and a song with stage lights and glow
    all look right;
  - FPS at 2x, window visible: menu median 152, gameplay 172.
- **Testing note:** with the display off, macOS holds the game at 120 fps. The scripted
  presses then land on different menus, so a run needs a longer script to reach a song.

## Movies at 60 FPS, the shader cache, keys and the launcher (4 December 2026)

- **Movies at any frame rate:**
  - **Problem:** the game's movie player takes the next picture only when a frame starts at
    least 16.667 ms after the one before (see "Film takılması" in PLAN.md).
  - **Measured on the opening movie:**

    | Setting | Pictures a second | Result |
    |---|---|---|
    | 120 FPS | 23.8 (should be 29.97) | stutters |
    | Unlimited | 0 after 60 pictures | stalls, the game skips the movie after about 12 s |

  - **Fix (`devices::effective_fps`):** while a picture has been decoded in the last 250 ms, both
    the pacing and the refresh rate reported to the game use 60 FPS, whatever the setting.
    Afterwards the setting applies again.
  - **After the fix:** 29.88 pictures a second at both 120 FPS and unlimited; the movie plays to
    the end.
- **Shader cache (`divax_metal::shader_cache`):**
  - **What is recorded:** each new pipeline's inputs go to
    `library/PCSB01007/shaders/variants.jsonl`, one JSON line per pipeline:
    - the vertex program with its attribute and stream layout;
    - the fragment program and its F16 texture units;
    - the blend state, the surface format and whether there is a depth buffer.

    Both programs' GXP bytes go to `programs/<hash>.gxp`.
  - **At start-up:** the window compiles every recorded variant, plus the seed list, before the
    first frame. The 158 variants of a menu, movie and song session take 0.1–0.2 s once the
    system's Metal cache holds them.
  - **Seed list (`divax-cli/shaders/PCSB01007.jsonl`):** hashes and pipeline state only, no game
    data.
  - **Install stage 7 (`precache`):**
    - The program boots without a window until the game stops registering shader programs; it
      registers all 3,414 while it starts. Each one is kept as it is registered
      (`capture::registered`).
    - Then every variant whose programs are now on disk is compiled.
  - **Why programs are collected at run time:** `shader_psp2.farc` inside `data.psarc` is
    encrypted with the game's own key, which DivaX does not carry.
  - **Diagnostics:**
    - `DIVAX_LOG_FPS=1` reports every frame that still had to compile something.
    - `DIVAX_SHADER_CACHE=0` turns the cache off.
- **Keys:**
  - The install form asks only for the package and the licence.
  - The key file is found in this order:
    1. the one chosen before;
    2. `keys.txt` in the data folder;
    3. a `keys.txt` beside the package or the licence, which is then copied into the data folder.
  - Keys are still never part of the program.
- **Launcher:**
  - The Slint UI is in English, with a new layout:
    - sidebar navigation;
    - flat buttons;
    - segmented controls;
    - status dots;
    - a slim progress bar.
  - Installer messages and stage names are in English, with the new "Shader cache" stage.
- **Checked:**
  - 320 s scripted run at unlimited FPS: reached "Satisfaction" and scored; the save was
    written.
  - Opening movie at 60, 120 and unlimited: plays to the end at about 30 pictures a second.
  - 232 tests pass.

## Menus at 60 FPS, songs at the chosen rate (4 December 2026)

- **Problem.** At 120 and unlimited FPS the menus and their animations looked fast.
- **What the engine does.**
  - During a song, the PV clock (`0x810f30e0`) steps the dance and stage by the music's time.
    It asks for the refresh rate from `0x810f3120`.
  - The generic animation step (`0x813e49a0`, about 5,000 calls a second) scales by
    `60 / (refresh / interval)`.
  - Other menu code steps once a frame, with no time scale.
  - The scripted path (same presses at the same times) reached the first song at 54 s at
    120 FPS and at 63 s at 60 FPS.
- **Fix, no game code changed.**
  - When the native refresh-rate query (`g_81336dec`) is called from the PV clock (return
    address `0x810f3124`), it calls `divax_rt::system::song_tick()`.
  - `song_playing()` is true for 0.5 s after the last tick.
  - `effective_fps` in `divax-boot` returns the setting only while a song plays (the game's own 30
    always). Otherwise it returns 60, which also covers movies.
  - `wait_vblank` restarts its tick count when the rate in force changes. The last tick is in the
    old period's units, so going back from 120 to 60 would otherwise sleep far too long.
- **Measured (scripted run, frame rate per second).**
  - 120: about 60 in every menu, then 109–124 from the first second of the song.
  - Unlimited: about 60 in menus, then 118–171 in the song.
  - The song still plays at the right speed and looks right.
- The launcher's frame-rate note and the README say the setting applies during songs.

## No HLE left: the import dispatch is gone (4 December 2026)

- **Before:** every import stub that was neither linked to a bundled module nor bound natively
  went through `divax-boot`'s `hle.rs`, which was a table of about 250 handlers registered by
  NID. After the previous step no run reached it, but the table and its dispatch still existed.
- **Bound:**
  - **Live stubs:** the libraries' remaining system calls (threads, files, time, printf), the
    system dialogs, network, camera and motion start-up, photos and audio decoding are native in
    `divax_native::syslib`, `jpeg` and `audiodec`. `jpeg` and `audiodec` moved out of boot.
  - **Dead stubs:** the 82 eboot stubs that the generated code never calls go to `unreachable`
    (`syslib::DEAD`). Calling one stops the run with a fault.
  - **Libraries this platform lacks:** NpTus, NGS and AudioOut go to `unsupported`, which also
    stops the run.
  - Boot now always lists unbound stubs (`[unbound]`; `DIVAX_LIST_UNBOUND` is gone). No stub
    is reported.
- **Removed:**
  - `divax-boot/src/hle.rs`: the table, `register`, and about 1,570 lines of handlers (libc,
    math, strings, `__tls_get_addr`, malloc replacement and so on).
  - About 150 boot functions and constants that only the table used: handlers in `gxm`, `io`,
    `kernel`, `modules`, `devices` and `video`, plus the now-unused libc-parameter path.
    Boot's sources shrank from about 9,000 lines to about 6,350.
  - In `divax-rt`: the `Hle` type, `Program::hle`, the NID dispatch in `exec::call`, and
    `DIVAX_TRACE_IMPORTS`.
- **What a stub call does now:**
  - A linked stub goes to the bundled module's export.
  - A bound stub goes to the native function at its address.
  - Anything else stops with `Stop::MissingImport`. Nothing emulates a system call.
- **Kept in boot (`runtime.rs`):**
  - the driver heap, which holds guest memory for objects the system layer owns;
  - `guest_call`;
  - the TLS template;
  - memory-block stack space.

  Guest argument and memory helpers now come from `divax_native::guest::abi`.
- **Other changes:**
  - `divax imports` marks a stub as provided if a bundled module exports it or the native
    layer binds its address.
  - Tests that covered deleted boot handlers were removed. `tm_of`'s test moved to `syslib`.
  - The refresh-rate test now checks `refresh_rate_hz` directly.
- **Checked:**
  - **Song run:** 320 s, reaching "Satisfaction" with no stop. The save wrote `slot10.bin` and
    `SECURE.BIN`.
  - **FPS:** a clean 200 s rerun had a median of 180.2 at 2x. In the first run, two stray
    windows competed with the game for the first 140 s.
  - **Opening movie:** 1080 pictures in 36.0 s, about 30 a second.
  - **Tests:** 231 pass.

## The rest of the system layer: no import calls left (4 December 2026)

- **Where the calls came from:** the last 57 calls of a 320 s run.
  - **libc and libfios2 start-up, through the modules' own stubs:**
    - the standard streams, the process parameters, module info and the thread event handler
      (`0xe003c2dc`…`0xe003c36c`, `0xe003c19c`, `0xe003c23c`);
    - libc's malloc lock (`sceKernelCreate/Lock/UnlockLwMutex`, `CreateLwCond` at `0xe003c17c`,
      `0xe003c18c`, `0xe003c1dc`, `0xe003c24c`), 12 calls;
    - libfios2's process id and overlay list (`0xe0123e88`, `0xe0123ad8`).
  - **The engine:**
    - a few direct file calls (`sceIoOpen/Lseek/Pread/Close`, `sceIoDopen`);
    - `sceClibMemset`;
    - controller and touch set-up;
    - trophies and the trophy setup dialog;
    - NP start-up;
    - screenshots, power mode, camera, coredump and audio decoder start-up.
- **Replaced (`divax_native::system`):**
  - All of these are bound here.
  - So are their siblings in the eboot's import table: the remaining `sceIo*` calls (read,
    write, getstat, dread, dclose), memmove, the trophy and NP init/term pairs, unlock, the NP
    id, service state and restriction flags, and coredump/audiodec teardown.
  - The libc lw-mutex links go to the native `sync` functions.
  - The trophy setup dialog shares the common-dialog flag in `savedata::DIALOG`.
  - `SAMPLING_MODE`, `PROCESS_ID` and the standard stream ids are native constants; the boot
    layer uses them.
- **Platform side:**
  - New `kernel::Platform` fields: `file_read`, `file_write`, `file_seek`, `dir_open`,
    `dir_read`, `dir_close`, `process_param`, `module_info`.
  - In `divax-boot`, `io` and `modules` got CPU-less functions behind them (`read_file`,
    `write_file`, `seek_file`, `open_dir`, `read_dir`, `close_dir`, `process_param`,
    `module_info`).
  - The replaced `devices`, `modules` and `kernel` handlers were removed.
- **Measured:**
  - **Import calls in a 320 s run: 0.** That is down from 13.4 M when the native work began.
  - The 45 s movie run also makes 0 import calls.
  - Median FPS 179.5 at 2x.
- **Checked:**
  - A song ("Satisfaction").
  - The save wrote `slot10.bin` and `SECURE.BIN`.
  - The opening movie at 29.8 pictures a second.
  - New test: `touch_panels_and_trophy_dialog`.

## Sysmodule (4 December 2026)

- **Where the calls came from:** the engine loads 15 system libraries once at start-up
  (`0x812888ca`, ids 0x1…0x4c).
- **Replaced:** `divax_native::kernel::sysmodule` answers the engine's
  `sceSysmoduleLoadModule` (`0x81447850`) and `UnloadModule` (`0x81447840`) links. Every
  library the game asks for is already linked in at boot, as native code or recompiled
  modules, so loading and unloading only succeed. A null id gets
  `SCE_SYSMODULE_ERROR_INVALID_VALUE`, as from the system. The boot import table points at the
  same function.
- **Measured:**
  - Sysmodule imports: 0.
  - All import calls 72 → 57, of 40 functions.
  - Median FPS 183 at 2x.
- **Checked:** a song, and the opening movie at 29.8 pictures a second.

## ULT: the user-level thread library (4 December 2026)

- **Where the calls came from:**
  - the engine's job queue pushes to a `SceUltQueue` (`0x8135c970`), 16 times in a 320 s run;
  - its set-up asks for the work-area sizes of the runtime and the pools (`0x8135c7fa`…`0x8135c908`).
- **Replaced (`divax_native::ult`):** the whole library moved from `divax-boot` (`ult.rs`, now
  removed):
  - ulthreads;
  - mutexes and condition variables;
  - queues and their data pools;
  - the work-area sizes.
  - All 27 of the engine's `sceUlt*` links (`0x814487d0`…`0x81448970`) are bound here. The boot
    layer's import table points at the same functions.
- **Platform side:**
  - A new `kernel::Platform::spawn` starts guest code on a host thread with its own TLS and
    reports the exit status. `divax-boot` implements it as `kernel::spawn_guest`.
  - A ulthread without a context gets its stack from `memory::alloc_space`.
- **Measured:**
  - `sceUlt*` imports: 0.
  - All import calls 95 → 72, of 41 functions.
  - Median FPS 178.7 at 2x, with the display on.
- **Checked:**
  - A song ("Satisfaction") on screen.
  - The opening movie at 29.8 pictures a second (1 080 pictures in 36.3 s).
  - New test: `queue_holds_its_pool_size_in_order`.

## Save data: the save/load dialog and SceAppUtil (4 December 2026)

- **Where the calls came from:** about 50 calls in a 320 s run:
  - the engine's save step drives `sceSaveDataDialog*` from `0x81318b6c`…`0x81319dea`
    (init, status polling, continue, result, finish, term);
  - it writes the data with `sceAppUtilSaveDataDataSave` (`0x81313a16`) and reads slots with
    `SlotGetParam` (`0x81313fa6`).
- **Replaced (`divax_native::savedata`):**
  - The dialog's state machine moved from `divax-boot` (`savedialog.rs`, now removed). It still
    answers questions itself when no front end attends.
  - The guest-memory side of SceAppUtil moved too: slot parameters, save and remove items,
    and the modification time from the native clock.
  - The common-dialog "one at a time" flag (`DIALOG`) is native now; the boot layer's other
    dialogs share it.
  - The engine's links are bound here:
    - dialog Init `0x814479f0`, GetStatus `0x814478f0`, GetSubStatus `0x814479d0`,
      GetResult `0x814479c0`, Continue `0x81447870`, SubClose `0x814478c0`,
      Finish `0x814478e0`, Term `0x81447890`;
    - AppUtil Init `0x81447ae0`, SlotGetParam `0x81447a70`, SlotSetParam `0x81447a90`,
      DataSave `0x81447a50`, DataRemove `0x81447ad0`, DrmOpen/Close `0x81447a40`/`0x81447a60`;
    - the mount, unmount and shutdown calls, which answer 0.
- **Platform side (`divax-boot` `apputil`):** only host storage is left there, as
  `kernel::Platform::savedata` (`savedata::Storage`):
  - `read_slot`, `write_slot`, `remove_slot` on `savedata0:sce_sys/slot<N>.bin`;
  - `write_file`, `make_dir`, `remove` under `savedata0:`.
- **Measured:**
  - SaveData and AppUtil imports: 0.
  - All import calls 147 → 95, of 49 functions.
- **Checked:**
  - The run's save wrote `slot10.bin` and `MAIN000/SECURE.BIN`.
  - A song and the opening movie on screen.
  - FPS was capped at 120 for about 3 minutes while the display was off (median 162 for the
    run).

## Memory blocks (4 December 2026)

- **Where the calls came from:** the engine allocates its large pools as kernel memory blocks.
  That is about 35 calls in a 320 s run:
  - Alloc from `0x81326592`, `0x813618e8`, `0x81376dac` and others;
  - GetBase right after each Alloc;
  - Free from `0x813266e6` and `0x813769a0`.
- **Replaced (`divax_native::memory`):**
  - The block table, and the address space it hands out (`0x90000000`, 752 MiB), now live in
    the native layer.
  - The guest-address allocator moved too, from `divax-boot` to `divax_native::heap`.
  - The engine's links are bound here: `sceKernelAllocMemBlock` `0x81449580`,
    `GetMemBlockBase` `0x81449570`, `FreeMemBlock` `0x81449560`.
  - Size and alignment rules are as before: 4 KiB, 256 KiB for CDRAM, 1 MiB for physically
    contiguous memory, and the option block's alignment. A block reads as zero.
- **Boot side:**
  - The `sceKernel*MemBlock*` handlers, `FindMemBlockByAddr` and the guest thread stacks
    (`alloc_memblock_space`) use the same native table.
  - The boot layer's own copy of the table is gone.
- **Measured:**
  - Memory-block imports: 0.
  - All import calls 184 → 147, of 61 functions.
  - Median FPS 177 at 2x.
- **Checked:**
  - A song and the opening movie on screen.
  - New test: `blocks_are_aligned_zeroed_found_and_freed`.

## GXM set-up and transfers (4 December 2026)

- **Where the calls came from:** about 80 calls in a 270 s run, mostly at start-up and when
  render targets change:
  - the movie player's block copies (`sceGxmTransferCopy`/`Finish`, 18 each, from
    `0x8128957a` and `0x81289c00`);
  - memory maps, USSE maps, render targets, color and depth surfaces, sync objects, the
    context, the driver and the shader patcher.
- **Replaced:**
  - `divax_native::transfer`: the copy itself, on the CPU in guest memory. It handles linear,
    tiled and swizzled sides (tiles and Morton order from `divax_gfx::texture`) and writes the
    notification on success. The engine's links `0x81447500` and `0x814474f0` are bound to it,
    and the boot import table points at the same functions.
  - `divax_native::setup`: the engine's links to the set-up calls go to a new
    `gfx::Frontend::setup` (`gfx::Setup`):
    - `Initialize` `0x814485e0`, `CreateContext` `0x814486f0`;
    - `MapMemory` `0x81447520`, `UnmapMemory` `0x81447510`;
    - `MapVertexUsseMemory` `0x81448760`, `MapFragmentUsseMemory` `0x81448320`;
    - `GetRenderTargetMemSize` `0x814485f0`, `CreateRenderTarget` `0x81448400`;
    - `ColorSurfaceInit` `0x81448720`, `DepthStencilSurfaceInit` `0x81448680`;
    - `SyncObjectCreate` `0x81448510`, `ShaderPatcherCreate` `0x81448330`;
    - `SetTwoSidedEnable` `0x81448380` (renderer state);
    - tear-down through `Setup::destroy` (`gfx::Object`): `DestroyContext` `0x81448730`,
      `DestroyRenderTarget` `0x81448370`, `SyncObjectDestroy` `0x81448580`,
      `UnmapVertexUsseMemory` `0x81448360`, `UnmapFragmentUsseMemory` `0x81448560`; and
      `Terminate` `0x81448600`, `RenderTargetGetDriverMemBlock` `0x814484b0`,
      `ShaderPatcherDestroy` `0x81448700`;
    - `DepthStencilSurfaceSetForceStoreMode` `0x814483c0` and `SetVisibilityBuffer`
      `0x81448530` answer 0: the renderer always stores depth and counts no visibility samples.
- **Platform side (`divax-boot` `gxm`):** the set-up functions have plain entry points that
  take guest memory and the arguments (`initialize_with`, `create_context_with`,
  `map_memory_at`, `unmap_memory_at`, `map_usse_at`, `render_target_mem_size`,
  `create_render_target_with`, `color_surface_init_with`, `depth_stencil_surface_init_with`,
  `sync_object_create_at`, `destroy_object`, `terminate_driver`, `render_target_driver_block`).
  The `sceGxm*` handlers are wrappers over them. `shader_patcher_create_with` and
  `shader_patcher_destroy_with` still take the CPU, because the patcher's host allocator is
  guest code.
- **Measured (270 s scripted run):**
  - `sceGxm*` imports: 0.
  - All import calls about 260 → 184, of 62 functions.
  - Median FPS 174–180 at 2x.
- **Checked:** a song (Beginning Medley) and the opening movie on screen. The song run's
  render-target changes first showed the tear-down links, now bound too. The home menu now
  starts on Cloud Requests, so the press script drops `50:down`.
- New test: `linear_copy_with_offsets_and_tiled_source`.

## Movie decoder (4 December 2026)

- **Where the calls came from:** the engine's movie player calls the AVC decoder once per
  picture while a movie plays, about 1 600 calls for the opening movie:
  - set-up around `0x8128b2d8`;
  - the decode loop around `0x8128c81c`;
  - stop at `0x8128c270`;
  - tear-down at `0x8128b89a`.
- **Replaced (`divax_native::device`):**
  - The engine's `sceAvcdec` links go to the platform's decoder through
    `kernel::Platform::video` (`kernel::Video`):
    - `QueryDecoderMemSize` `0x814474b0`;
    - `CreateDecoder` `0x814474d0`;
    - `Decode` `0x814474c0`;
    - `DecodeStop` `0x814474a0`;
    - `DecodeAvailableSize` `0x81447480`;
    - `DeleteDecoder` `0x81447490`.
  - `sceVideodecInitLibrary` and `sceVideodecTermLibrary` (`0x814474e0`, `0x81447470`) answer 0.
- **Platform side (`divax-boot` `video`):**
  - The decoder (VideoToolbox, reordered into display order by `avc_order`) has plain entry
    points: `avc_query_mem_size`, `avc_create`, `avc_decode`, `avc_stop`, `avc_available_size`,
    `avc_flush` and `avc_delete`.
  - These take guest memory and the arguments, without a CPU. The `sceAvcdec` handlers are
    wrappers over them.
- **Measured:**
  - `sceAvcdec` and `sceVideodec` imports: 0.
  - A 60 s run with no presses decoded the opening movie at 30 pictures a second, more than
    1 560 pictures.
  - 270 s run: all import calls about 260, of 79 functions.
  - Median FPS is 181 at 2x.
- **Checked:**
  - The movie's frames on screen, and a song.
  - The scripted presses now drift after the customize screen. Earlier runs changed the save's
    module, so the script needs `200:circle,206:start,212:cross,218:cross,224:start` added to
    reach the song.
  - New test: `platform_decoder_checks_its_arguments_and_handles`.

## Thread lifecycle (4 December 2026)

- **Where the calls came from:**
  - the engine's thread class: create `0x8133538c`, start `0x813353ca`, join `0x8133523e`,
    destroy `0x8133529c`;
  - its job threads (around `0x8135cdae`);
  - libfios2's I/O threads.
- **Replaced (`divax_native::kernel`):**
  - The engine's links to `sceKernelCreateThread` (`0x81449490`), `sceKernelStartThread`
    (`0x814494e0`), `sceKernelWaitThreadEnd` (`0x814494b0`) and `sceKernelDeleteThread`
    (`0x81449590`) are bound to `kernel::Platform`'s `thread_create`, `thread_start`,
    `thread_wait_end` and `thread_delete`.
  - libfios2's create and start links (`0xe0123d68`, `0xe0123dd8`) are bound the same way.
  - The engine's `sceKernelDelayThread` link (`0x814495b0`) sleeps natively.
  - libfios2's `sceKernelChangeThreadVfpException` (`0xe0123ea8`) answers 0: host threads keep
    the default mask.
- **Platform side (`divax-boot` `kernel`):**
  - `thread_create`, `thread_start`, `thread_wait_end` and `thread_delete` are plain functions
    over the thread table. Each guest thread runs on a host thread of its own, with its TLS and
    stack.
  - The `sceKernel*Thread` handlers are wrappers over them.
  - A bad argument block is now an error code instead of a fault.
- **Measured (270 s scripted run):**
  - Thread calls: about 140 → 1 (`sceKernelRegisterThreadEventHandler` at start).
  - All import calls about 450 → 242.
  - The opening movie decoded its 1 584 pictures on its thread.
  - Median FPS is 178 at 2x with the display on; a run with the display off is held at 120.
- **Checked:**
  - A song played.
  - New test: `platform_threads_are_created_dormant_and_deleted`.

## Locks, semaphores, clock and time: the remaining links (4 December 2026)

- **Locks and conditions:**
  - The engine's own links to the lightweight mutex and condition calls are bound to
    `divax_native::sync`: create, delete, lock, unlock, try-lock, wait and signal
    (`0x814494a0`, `0x81449340`, `0x814493a0`, `0x81449420`, `0x81449450`, `0x814493b0`,
    `0x81449400`, `0x81449380`, `0x814494c0`).
  - The classes' constructors and destructors call these.
  - libfios2's constructor links (`0xe0123d78`, `0xe0123c28`) are bound too.
- **Semaphores are native:**
  - `divax_native::sync` now has `create_sema`, `delete_sema`, `wait_sema` and `signal_sema`, each
    semaphore with its own lock and wait queue. Their ids start at `0x41000001`.
  - The boot kernel's semaphore table is gone, and its import table points at the native
    functions.
  - The engine's links (`0x81449330`, `0x814495c0`, `0x81449310`, `0x814495d0`) are bound. Its
    movie player is the user.
  - The test moved with them.
- **Clock and time:**
  - The engine's links to `sceKernelGetThreadId`, `sceKernelGetProcessTime` and
    `sceKernelGetProcessTimeWide` (`0x81449320`, `0x814493c0`, `0x81449470`) are in
    `divax_native::kernel`.
  - The RTC moved from `divax-boot` into `divax_native::rtc`. `divax-boot` re-exports it for its
    own date work.
  - The engine's eight RTC links (`0x814475b0…`, `0x814487c0`) and libfios2's `GetTime64_t`
    (`0xe0123ba8`) are bound to it.
- **libfios2:** its `sceAppMgrIsGameProgram` (`0xe0123ed8`) and
  `sceFiosOverlayThreadSetDisabled02` (`0xe0123b08`) links answer 0. The program is the game,
  and there are no overlays.
- **Measured (270 s scripted run):**
  - All import calls about 1.3 k → 450.
  - A 60 s run with no presses decoded the whole opening movie: 1 590 pictures, with its
    semaphores native.
  - Median FPS is 177 at 2x.
  - The "waits 3 s" lines for `diva_glt_update01` at load are in every earlier run too.
- **Left (about 94 functions, 450 calls a run, all set-up or rare):**

  | Area | Calls per run |
  |---|---|
  | Thread lifecycle (create, start, wait, delete) | about 140 (now native, see Thread lifecycle) |
  | The movie player's AVC decoder | one call per picture while a movie plays (now native, see Movie decoder) |
  | ULT queue | 16 (now native, see ULT) |
  | `sceSysmoduleLoadModule` | 15 (now native, see Sysmodule) |
  | GXM set-up: render targets, surfaces, memory maps, transfers | about 80 (now native, see GXM set-up and transfers) |
  | Memory blocks | about 35 (now native, see Memory blocks) |
  | Save-data dialog and app util | about 50 (now native, see Save data) |
  | NP and trophies | about 10 |
  | Screenshot, power, camera, coredump, standard streams | 1 each |

## GXM layer, stage 5: texture creation (4 December 2026)

- **Where the calls came from:** the engine describes each texture it creates in two steps:
  - `Texture::initGxm` (`0x81367290`) keeps the description at `+0x10…+0x24` of the GXM texture
    and calls one of the `sceGxmTextureInit*` functions, chosen by the `SceGxmTextureType`;
  - the texture creation function then sets six sampler values inline: min, mag and mip filter,
    U and V address mode, and LOD bias.
  - Together that was about 6 000 calls in a 270 s run.
- **Replaced (`divax_native::gfx`):**
  - `g_81367290` describes the texture to the renderer through a new
    `Frontend::init_texture(texture, type, data, format, width, height, mips or stride)`.
    `divax-boot` implements it with `gxm::init_texture`, and the `sceGxmTextureInit*` handlers
    are wrappers over it.
  - The engine's six `sceGxmTextureSet*` links (`0x81448480`, `0x81448770`, `0x814483f0`,
    `0x81448490`, `0x814483b0`, `0x81448610`) are bound to `Frontend::set_texture_sampler`.
  - The type-to-link map was checked against the eboot's import table.
- **Measured (270 s scripted run):**
  - `sceGxmTexture*`: 0.
  - All import calls about 7.4 k → 1.3 k.
  - What is left is rare: thread and lock constructors, `sceRtc`, `sceAppMgrIsGameProgram`,
    semaphores, and `sceGxm` set-up at start (render targets, memory maps, transfers).
- **Checked:**
  - Menus and a song look right, including costumes, notes and stage textures.
  - Median FPS over the run is 179 at 2x.
  - New test: `init_texture_keeps_mips_or_stride`.

## libc's mutex (4 December 2026)

- **Where the calls came from:** libc guards its streams, heap and other shared state with a
  mutex of its own. It is four small functions over a lightweight mutex work: create
  `0xe00143a4` (recursive, attribute `0x2002`), delete `0xe00143da`, lock `0xe00143f4` and unlock
  `0xe0014412`. In a 270 s run they made about 3 400 lock/unlock pairs and about 450
  create/delete pairs.
- **Replaced (`divax_native::sync`):**
  - The four functions run on the same native lock table as the engine's and libfios2's classes.
  - Each returns 0 or the error code, and `EINVAL` for a null work, as libc's own code does.
  - `create_mutex` and `delete_mutex` are now plain functions, shared with the
    `sceKernelCreateLwMutex` and `sceKernelDeleteLwMutex` entry points.
- **Measured:**
  - `sceKernel*LwMutex` calls: about 8 k → about 530. The rest are the engine's mutex
    constructors and libfios2's.
  - All import calls about 15 k → 7.4 k.
  - What is left is mostly texture creation: `sceGxmTextureInit*` and `sceGxmTextureSet*`, about
    6 k.
- **Checked:**
  - A song played.
  - Median FPS over the run is 175 at 2x.
  - New test: `libc_mutex_is_recursive_and_checks_null`.

## Engine sleep and libc's TLS (4 December 2026)

- **Engine sleep:** the engine's `Thread::sleep(const u64 *micros)` (`0x8135cefa`) is replaced
  in `divax_native::kernel`. It sleeps when the time fits in 32 bits. Otherwise it returns the
  low word without sleeping, as the original does. It was about 11 600 `sceKernelDelayThread`
  calls a run (33 ms waits from a loader thread).
- **Library TLS:** libc's link to `sceKernelGetTLSAddr` (`0xe003c20c`) and libfios2's link
  (`0xe0123d38`) are bound to the calling thread's TLS slot (`tls_slot`, the same as libc's
  `__tls_get_addr`). libc reads errno and its other per-thread words through it. This was about
  10 000 calls a run.
- **Measured (270 s scripted run):**
  - `sceKernelDelayThread` and `sceKernelGetTLSAddr`: 0 from these callers.
  - All import calls about 33 k → 15 k.
  - Left: lw mutex create, lock and delete (about 8 k, libc), texture creation (`sceGxmTextureInit*`
    and `sceGxmTextureSet*`, about 6 k), thread starts.
- **Checked:**
  - A song played.
  - Median FPS over the run is 176 at 2x.
  - New test: `engine_sleep_skips_times_past_32_bits`.

## Files: libfios2's I/O on the platform (3 December 2026)

- **Where the calls came from:** libfios2, the engine's file system, does its I/O through a small
  platform layer of its own (`0xe0100b7c`…). Each function there is a one-line wrapper around a
  `sceIo` call, made from libfios2's I/O scheduler. Before every request, libfios2 also asked the
  system for an overlay scheduler (`0xe0100fec`).
- **Replaced (`divax_native::files`):**
  - libfios2's links to `sceIoOpen` (`0xe0123c68`), `sceIoPread` (`0xe0123c38`), `sceIoClose`
    (`0xe0123e38`), `sceIoGetstat` (`0xe0123d48`) and `sceIoGetstatByFd` (`0xe0123c58`) are
    bound to the platform's file system through `kernel::Platform` (`file_open`, `file_pread`,
    `file_close`, `file_stat`, `file_stat_fd`). It works the same way as libfios2's clock.
  - The overlay check returns 0. There are no file overlays on this platform.
- **Platform side (`divax-boot` `io`):**
  - `open_file`, `pread_file`, `close_file`, `stat_path` and `stat_fd` are plain functions over
    the mounted devices. The `sceIo` handlers that remain are thin wrappers over them.
  - `pread_file` reads with `pread(2)` (`FileExt::read_at`), so it no longer seeks and restores
    the file position.
- **Measured (270 s scripted run):**
  - `sceIoPread` 12 352 → 1 and `sceFiosOverlayGetRecommendedScheduler02` 13 860 → 0.
  - All import calls about 73 k → 33 k.
  - Left in files: the engine's own few `sceIo` calls at start-up (open, lseek, pread, dopen),
    and about 50 `sceFiosOverlayThreadSetDisabled02`.
- **Checked:**
  - Title, menus and a song played with streamed audio and PV.
  - Gameplay FPS at 2x is about 160–190.
  - New test: `platform_file_calls_read_at_an_offset`.

## Input and display (3 December 2026)

- **Replaced (`divax_native::device`):**
  - The eboot's import stubs for `sceCtrlPeekBufferPositive` (`0x81447540`), `sceTouchRead`
    (`0x81447570`) and `sceTouchPeek` (`0x814475a0`) are bound natively, in the same way as
    libfios2's clock. They read the window's pad and touch state through `kernel::Platform`
    (`ctrl_read`, `touch_read`), which `divax-boot` installs.
  - The engine's vertical-blank wait (`0x81367230`) and frame-buffer set (`0x81367238`) go to
    `Platform::wait_vblank` and `Platform::set_frame_buffer`.
  - App events (`0x81336d6a`) and the common-dialog update (`0x81284dcc`) return 0. There are no
    system events and no system dialogs on this platform.
- **Registration fix:** `SUBSYSTEMS` had lost `shader::ENGINE`. It now lists `sync`, `sound`,
  `gfx`, `shader`, `device` and `kernel`. Native functions outside every code range only take
  effect when they are in that list, because only listed functions reach `exec::install`.
- **Measured (270 s scripted run, title to a song and its pause menu):**
  - `sceCtrl`, `sceTouch`, `sceDisplay`, `sceAppMgr` and `sceCommonDialog` imports: 0.
  - All import calls about 141 k → 73 k.
  - Left: `sceKernelGetTLSAddr` from libc paths (14 k), `sceFiosOverlayGetRecommendedScheduler02`
    (14 k), `sceKernelDelayThread` (13 k), `sceIoPread` (12 k), and texture creation
    (`sceGxmTextureSet*`, about 1.2 k each).
- **Checked:**
  - Scripted presses reached a song.
  - Start opened the pause menu, and the song went on afterwards.
  - Gameplay FPS at 2x is about 180.

## libfios2's clock: a link bound natively (3 December 2026)

- **Where the calls came from:** about 35 000 `sceKernelGetProcessTimeWide` calls in a 140 s run,
  made in the middle of libfios2's I/O scheduler (`0xe011fa9c` and its neighbours, about 1.5 KB
  each). There is no small wrapper to replace.
- **Decision (user, 3 December 2026):** bind libfios2's import of the kernel clock to the native
  clock, instead of rewriting its I/O scheduler (that is part of the planned native files
  subsystem). It works as linking the library against a native kernel would.
- **How:**
  - `divax_native::kernel::g_e0123d28` sits at libfios2's import stub address.
  - Import stubs lie outside the module code ranges the dispatch tables cover. So
    `divax_rt::exec::install` now also keeps native functions at addresses outside every code
    range (`bound`).
  - `exec::call` takes such a binding before the import table.
  - Other modules' imports of the same function are unaffected.
- **Measured:**
  - `sceKernelGetProcessTimeWide` 35 000 → 2 (the engine's own start-up calls);
  - all import calls 0.27 M → 0.16 M (the rest of the drop is runs going at different speeds).
- **Checked:** a song played to its results screen, so libfios2 kept streaming. FPS at 2x: menu
  median 158, gameplay 177.

## GXM layer, stage 4: shader setup (3 December 2026)

- **What the engine does:** each shader object registers its GXP program with the shader
  patcher. It then builds a table of the uniforms it uploads and creates its patched variants:
  - vertex: two variants, the game's attribute layout and the engine's built-in one (14 entries
    at `0x814cad64`). A variant is made only if it feeds every attribute the program has; else
    it is 0.
  - fragment: nine variants. Without blending, all are the opaque program. With blending,
    variant 6 is opaque and the others blend (src alpha / one minus src alpha, add, and so on),
    but only for the output formats with alpha (1 and 5).
- **Native (`divax_native::shader`):** `0x813656fa` (fragment) and `0x81365a56` (vertex).
  - GXP program queries (find by name, category, type, components, array size, register) are
    read from the program binary itself.
  - The patcher is the renderer's frontend: register, program from id, create vertex and
    fragment programs, add reference.
  - Uniform table entries keep the engine's encoding: for floats, the register byte offset,
    source byte offset and byte count clamped to the parameter; otherwise the parameter, source
    offset and size with bit 28 set. The flags are in the top 3 bits.
- **Measured (140 s scripted run):**
  - `sceGxm*` calls 0.13 M → 5 000. What remains is texture creation and setup (`TextureInit*`
    and the five sampler setters, 706 each) and 12 transfer copies.
  - all import calls 0.31 M → 0.27 M.
- **Checked:**
  - a song with blending and glow, and the pause menu over it, look right;
  - FPS at 2x: menu median 151, gameplay 174;
  - 2 unit tests: blend variants and attribute sizes; the uniform table built from a synthetic
    program.

## Kernel hot path: TLS, time, thread id (3 December 2026)

- **Where the calls came from (130 s, per call site):**
  - `sceKernelGetTLSAddr(0x8c)`: 8.9 M, all from libc's `__tls_get_addr`;
  - `sceKernelGetThreadId`: 0.49 M, from one libfios2 wrapper;
  - `sceKernelGetProcessTimeWide`: 0.51 M, from the engine's timer class;
  - `sceDisplayGetRefreshRate`: 84 k and `sceKernelDelayThread`: 66 k, from one engine function each.
- **Native:**
  - TLS slots are read from the thread pointer (`TPIDRURO - 0x800`), as on the console. Only a
    thread whose TLS generation is stale still calls libc's update function (as guest code).
  - The timer's elapsed time keeps the engine's conversion exactly: `f64` scale, magnitude in two
    saturated 32-bit halves, then the sign.
  - The refresh rate comes from the platform (`kernel::Platform`), so it still follows the
    frame-rate setting.
- **Measured (140 s scripted run, every import call counted):** all import calls 12.2 M → 1.15 M.
  What remains is mostly libfios2/libc lightweight mutexes (0.49 M, already handled by
  `divax_native::sync`), the GXM leftovers, input polling, and libfios2's own clock (~40 k).
- **Checked:** menus and a song look and play right (screenshots at 60 s and 122 s). FPS at 2x:
  menu median 137, gameplay 169, the same as before within noise. The game thread was not the
  limit (see renderer step 2).

## Library locks: libfios2's mutex and condition (3 December 2026)

- **Where the calls came from:** 0.49 M lightweight mutex and condition calls in a 140 s run,
  97 % from libfios2's own mutex class (lock, unlock) and its condition (wait, signal, signal
  all). libc's locks made about 2 000.
- **Native:** the six methods call the native sync core directly. They keep the fields libfios2
  reads: owner thread id `+0x20`, recursion count `+0x24` (negative: not counted), the
  condition's mutex `+0x10`, and the "no thread" value (`0xe012cc20`) while waiting. libfios2
  asserts each call succeeds (a breakpoint on the console); here a failure is logged once.
- **Measured (140 s scripted run, every import call counted):**
  - lightweight mutex and condition calls 0.49 M → about 5 000;
  - all import calls 1.15 M → 0.61 M (13.4 M before the native work).
- **Checked:**
  - a song plays to the end (screenshots at 60 s and 122 s);
  - no new lock waits (the stuck-lock report shows only the known one at startup);
  - one unit test covers owner and count through try-lock, unlock and lock.
- **A/B, same session, scale 2:** FPS without the six methods 99/140 and 110/138 (menu/gameplay),
  with them 112/149, 117/154 and 106/145. No loss; the machine was slower in this session than
  in earlier ones.

## Sound step 1: native output (A18 Pro)

- **Cause of the crackle:** the old backend was an AudioQueue of three 5 ms buffers. The hardware
  cycle is 512 frames (10.7 ms), so AudioToolbox called the refill late about 187 times in every
  400 (gaps of 11–12 ms with 15 ms buffered). The queue ran dry inside AudioToolbox. Measured
  from the game's side the stream looked fine: no short pulls, and at least 240 frames queued.
- **Content checked:** a raw recording of everything pushed (`DIVAX_AUDIO_RAW=path`, 143 s) shows
  no clipping and no seams at buffer edges. The large sample steps it shows are drum transients,
  the same pattern each time.
- **Now:**
  - `divax_audio` drives the default output unit (`auou`/`def `). Its render callback, on the
    device's real-time thread, takes exactly the frames of each hardware cycle from a lock-free
    single-producer, single-consumer ring. It takes no lock and allocates nothing.
  - Where the stream runs short, the last frame fades out over about 1 ms instead of stepping to
    zero.
  - `sceAudioOutOutput` keeps one hardware cycle plus about 5 ms queued (at least ~12.5 ms). It
    sleeps for the computed time instead of polling every millisecond.
- **Measured (`DIVAX_TRACE_AUDIO=1`, 145 s scripted run):**
  - pulls of 512 frames every 10.7–10.9 ms;
  - no short pull in 73 reports;
  - at least 1024 frames queued (21 ms) whenever sound is playing.
- **Not yet native:** the mix itself. `SndNgs::update` still calls `sceNgsSystemUpdate`, which is
  `divax-boot/src/ngs.rs`.

## Sound step 2: native mixer (engine level)

- **The engine's sound system:** one system object, an output, and two racks of 0x70-byte voices
  routed to a master. Each voice has its own mutex (`+0x50`). A sound thread
  (`SndNgs::update`, `0x8138de8a`) looped `sceNgsSystemUpdate`, then `sceAudioOutOutput`. Sound
  effects play from memory (HEVAG ADPCM, 44.1 kHz). Music streams through two 2 KiB buffers that
  the engine's Ogg decoder refills from an NGS callback.
- **Replaced (16 functions, `divax_native::sound::ENGINE`):**
  - voice: volume, stop, play from memory, play a stream, route, unroute, is-playing;
  - rack: init and three destructors;
  - system: init and release;
  - output: init and release;
  - the sound thread.

  They keep the fields the rest of the engine reads: playing `+0x48`, state `+0x20`, volume
  `+0x38`, channels `+0x3c`, copied sound `+0x40`, stream `+0x44`. Engine helpers they need
  (allocators, constructors, destructors, the stream's fill function) are called as guest code.
- **Mixer:**
  - decodes 16-bit PCM and HEVAG;
  - resamples to 48 kHz;
  - mixes in `f32` and clamps once at the end (NGS clamped at every patch);
  - plays a voice's buffers as the engine set them: once, looped whole, or an intro and a loop.

  A streamed voice that has used up a buffer has it refilled by the engine's fill function. That
  runs on the sound thread under the voice's mutex, without the mixer's lock, so no lock order
  can deadlock.
- **No longer reached:** the two NGS callbacks (`0x8138c184`, `0x8138c242`) and the old output
  step (`0x8138e1fe`, `0x8138e244`). The thread itself is still created through the kernel layer
  (native threads are a later step).
- **Removed:**
  - the NGS layer (`divax-boot/src/ngs.rs`) and the `sceAudioOut*` port in `devices.rs`;
  - their 25 import handlers.

  A call that still reached one would stop the game with a missing-import error, not run an
  emulation. A 143 s scripted run after the removal made none, and played sound throughout.
  `set_audible` (a window's run plays on the device, a headless one keeps time silently) moved to
  `divax_native::sound`.
- **Checked:**
  - 143 s scripted run: 199 voice starts (NGS path: 200), 0 short device pulls, no stuck or
    crashed thread;
  - loudness per 10 s window matches the NGS path's recording (e.g. 40–50 s: 4479 vs 4524 RMS;
    110–120 s: 5353 vs 5434);
  - the sound thread is busy about 6 % of the time; the rest it waits for the device;
  - 7 unit tests: buffer layouts, resampling and volume, stream refill order, HEVAG.
- **Tracing:** `DIVAX_TRACE_SOUND=1` logs plays, stops, ends and volume changes.

## What is still the system layer (measured 3 December 2026)

140 s scripted run (title, menus, a song), counting every import call: about 13.4 million, about
95 000 a second.

| Family | Calls | Functions | Note |
|---|---|---|---|
| `sceKernel` TLS, thread id, time, delay | 9.28 M (now ~0) | 5 | `sceKernelGetTLSAddr` alone was 8.26 M; now native (see "Kernel hot path") |
| `sceGxm` | 3.52 M (now ~0.1 k) | 57 | native from the engine's device down (see "GXM layer", stages 1–5); left: start-up set-up, transfers |
| `sceKernel` sync | 0.44 M (now ~10) | 13 | libfios2's classes native (see "Library locks"); the rest are constructors and libc |
| `sceDisplay`, `sceTouch`, `sceCtrl`, `sceIo`, `sceFios`, `sceAppMgr`, `sceCommonDialog` | ~0.1 M (now < 100) | ~25 | input, display and libfios2 file I/O native (see "Input and display", "Files") |
| threads, RTC, save data, ULT, sysmodule, AVC decoder, NP, … | < 1000 | ~60 | rare |

Sound (NGS, audio out) is no longer in the list.

## Components set up by the launcher, one DivaX folder (4 December 2026)

- **Problem.** The installer took the runtime source from the folder `divaxctl` was built in, and
  Rust had to be installed by hand. So the app could only build the game on the Mac that built
  the app.
- **Runtime in the app.**
  - `scripts/bundle-macos.sh` puts the runtime's source into `Contents/Resources/runtime`
    (2.7 MB): every crate except the launcher, a workspace manifest without it, a lock file pruned
    to its 198 packages, and a `STAMP` with a content hash.
  - `divax_core::toolchain::runtime_source` picks the copy in `DivaX/Toolchain/runtime`. Outside
    the app it falls back to the workspace the programs were built from.
- **`divaxctl setup`**, which the launcher runs when it opens and anything is missing:
  1. Apple's Command Line Tools: `softwareupdate` behind `osascript … with administrator
     privileges`, so macOS shows its own password prompt. If no package is offered,
     `xcode-select --install` opens instead.
  2. Rust 1.88 or later: the Mac's own if it has one. Otherwise `rustup-init` (SHA-256 checked)
     installs into `DivaX/Toolchain`.
  3. The runtime source is copied into `DivaX/Toolchain/runtime` when its stamp differs.
  4. `cargo fetch --target <host>` gets the runtime's crates. The install then seeds the generated
     workspace's lock file from the runtime's lock and builds `--offline`.
- **One data folder.** `~/Library/Application Support/DivaX`:
  - visible folders: `Saves/` (mounted as `savedata0:`), `Backups/`, `Game/`, `Toolchain/`,
    `Logs/`;
  - files: `settings.toml`, `keys.txt`;
  - hidden folders: `.build/`, `.vita/ux0/`.
  - `Paths::resolve` moves an old `DivaXNative/` folder in once, by renaming. The save folder and
    each backup are flattened (`savedata/app_psp2_r/…` becomes `Saves/…`), and paths in the
    settings are rewritten.
- **Checked.**
  - The real data folder moved, with its saves and 6 backups.
  - The app's own `divaxctl setup` ran (Rust 1.99.1 from the Mac, runtime copied, crates
    fetched), then `install --rebuild` built against `DivaX/Toolchain/runtime` offline.
  - The rebuilt game reached *Satisfaction* at 120 FPS, at 2×.
  - 235 tests pass.
  - **Not exercised:** the Command Line Tools install and the rustup download. This Mac already
    has both.
