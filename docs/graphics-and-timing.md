# Graphics, sound and timing

## Rendering on Metal

- **The GPU reads guest memory directly.** All 4 GiB of guest memory is one Metal buffer. Vertex
  streams, index buffers and uniforms are read where the game wrote them, with no per-frame copy.
- **Native graphics device.** The engine's GXM device (see [Runtime](runtime.md)) calls the
  renderer's `Frontend` directly: set program, uniforms, vertex streams, textures and samplers,
  render state, draws, scenes and presentation. No `sceGxm*` call is made per frame.
- **Shaders.** The game's GXP programs (USSE bytecode) are parsed and translated to Metal Shading
  Language by `divax-gfx`, then compiled into pipelines by `divax-metal`.
- **Textures.** Vita texture formats are decoded and uploaded. To find changed textures, the renderer
  samples their contents instead of write-protecting memory (protecting pages that the GPU has mapped
  stalled it). Textures seen changing, such as movies and glyph atlases, are hashed every frame;
  the rest every 60 frames.
- **Partial surface copies.** The engine reads one part of a render surface while it draws another.
  For each copy of a surface, the renderer tracks the rectangle drawn since the copy was taken and
  refreshes only that rectangle. This cut the GPU time per frame from 7.0 to 4.7 ms.
- **Frames in flight.** The engine's vertex ring has three parts, so the GPU may run up to two frames
  behind the game.

## Resolution

The Vita renders at 960 × 544. DivaX renders at an **integer multiple** of that, from 1× to 6×
(6× is 5760 × 3264), so the game's pixel-aligned lyrics, notes and HUD stay sharp.

- **Auto:** the largest scale that fits the window or display, up to the user's ceiling.
- **Dynamic resolution:** while playing, the scale steps down when the frame does not fit the
  frame budget, and steps back up when there is room again. The decision uses the GPU time each frame adds,
  and is not made while a movie plays.
- **Low-end mode:** fewer render passes and a 1× ceiling, for weak GPUs.

## Shader cache

Compiling a Metal pipeline the first time it is needed causes a visible stutter. The cache avoids it:

- **Recording.** The first time a pipeline is created, its inputs are added to
  `Game/PCSB01007/shaders/variants.jsonl`, one JSON line per pipeline. The inputs are the vertex
  program with its attribute and stream layout, the fragment program, the blend state, the surface
  format and the depth buffer. Both programs' bytes are saved as `programs/<hash>.gxp`.
- **At start-up.** Before the first frame, the window compiles every recorded variant plus the seed
  list. The seed list is `crates/divax-cli/shaders/PCSB01007.jsonl`; it holds hashes and pipeline
  state only, no game data.
- **Install stage 7** (`divaxctl precache`). This stage boots the game without a window until the
  game stops registering shader programs; it registers all 3,414 at start. Then it compiles every
  variant whose programs are now on disk. So the first real session is already smooth.
- Programs are collected at run time because the game's shader archive inside `data.psarc` is
  encrypted with a key that DivaX does not carry.

## Frame rate

The player chooses **60 FPS, 120 FPS or Unlimited**. These rules decide which rate is used:

| Situation | Rate used |
| :--- | :--- |
| A song is being played | The chosen rate |
| Menus, loading, results | 60 |
| A movie is playing | 60 |
| The game's own 30 FPS mode | 30 |

The rules come from how the engine keeps time:

- **During a song** the engine's PV clock (`0x810f30e0`) steps the dance, stage and notes by the
  music's time, so a higher frame rate is just smoother. The native refresh-rate query
  (`g_81336dec`) can tell when the PV clock is the caller (return address `0x810f3124`). In that
  case it calls `divax_rt::system::song_tick()`. `song_playing()` stays true for 0.5 s after the
  last tick.
- **In menus** much of the animation steps once per frame, so at 120 FPS it would run twice as
  fast. Menus therefore stay at 60.
- **Movies:** the movie player takes the next picture only when a frame starts at least 16.667 ms
  after the previous one. At higher rates, movies stutter or stall. While a picture has been decoded
  in the last 250 ms, the rate is 60.

`divax-boot`'s `effective_fps` puts these rules together. The rate in force drives both the
frame pacing (`wait_vblank`) and the refresh rate reported to the game (`refresh_rate_hz`, twice
the rate, because the engine draws every second v-blank). When the rate changes, pacing restarts its
tick count. No game code is patched for any of this.

### VSync

With VSync on, frames are shown only at the display's vertical blanks. A game that kept its own
60.000 FPS clock would slowly drift against a display that refreshes at, say, 59.94 Hz, and show
a repeated or skipped frame every time the two slipped one refresh apart. So pacing follows the
display instead:

- Each presented drawable reports when it reached the screen (`addPresentedHandler`). That time
  is a vertical blank. `devices::note_presented` turns it into boot time and keeps the display's
  refresh period, the low quartile of the last 32 gaps between shown frames.
- `wait_vblank` puts frame starts on that grid, just after a vertical blank, when the display's
  rate is a whole multiple of the frame rate (within 1.5 %): 60 FPS on 60, 59.94 or 120 Hz, and
  120 FPS on 120 Hz. Rounding each target to the grid absorbs the error of the measured period.
- Otherwise (VSync off, a rate that does not fit, no frame shown for 250 ms, movies, the game's own
  30 FPS) it keeps the free-running clock.

## Game Mode

The installed game is an app, `Game/PCSB01007/bin/DivaX.app`, whose `Info.plist` puts it in the
games category (`LSApplicationCategoryType = public.app-category-games`). macOS turns Game Mode
on when such an app is full screen: the game gets the CPU and GPU first, and Bluetooth controllers
and AirPods are polled faster.

## Sound

- The engine's sound system (voices, racks, output and the sound thread) is replaced by
  `divax_native::sound`. It decodes 16-bit PCM and HEVAG ADPCM, and resamples everything to 48 kHz. It mixes
  in `f32` and clamps once at the end.
- Music streams through two buffers that the engine's Ogg decoder refills. The refill runs on the
  sound thread under the voice's mutex and outside the mixer's lock, so no lock order can
  deadlock.
- `divax-audio` drives Core Audio's default output unit. Its real-time callback takes exactly
  one hardware cycle of frames from a lock-free ring, and never locks or allocates. If the
  stream runs short, the output fades out over about 1 ms instead of clicking.
- The sound thread is clocked by the device. It runs in the real-time class (as Core Audio's own
  threads do), and after each update it waits on a Mach semaphore that the render callback
  signals after every pull, until no more than one hardware cycle plus 5 ms (at least 12.5 ms) is
  queued. Before, it slept for its own estimate, and a default-class sleep can wake milliseconds
  late: in a 150 s run with a song the ring ran dry 3 times (a 10.7 ms gap, heard as a crackle)
  and came within one cycle of it 5 more. After the change, runs of the same length had no
  dry pulls during the song. An update takes about 0.2–0.6 ms of the 10.7 ms it has.
- `DIVAX_TRACE_AUDIO=1` reports, every two seconds: pulls that found the ring short or empty,
  the least queued at a pull, the longest update, and how long a sample takes to be heard
  (queue + the device's latency, safety offset and buffer: about 34 ms on the built-in
  speakers). The window adds `[video]` lines: how long a frame takes from the game to the screen.

## Movies

The engine's AVC calls go to VideoToolbox through `kernel::Platform::video`. Decoded pictures are
reordered into display order (`avc_order`) and handed back to the engine's movie player, which
uploads them as a texture like any other. The opening movie plays at its full 29.97 pictures a
second.
