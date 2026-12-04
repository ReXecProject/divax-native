# Native runtime

On the console the game calls Sony's system libraries: GXM for graphics, NGS for sound,
`sceKernel` for threads, `sceIo` for files, and others. In DivaX none of those exist. Each call is
answered by native Rust in `crates/divax-native`. Some of those replacements sit at the level of
the **game engine's own functions**, above the system call.

## Two kinds of replacement

- **Engine level.** A whole engine function is replaced. For example, the engine's graphics
  device method that binds a shader, or its sound thread. The native version keeps every field
  the rest of the engine reads back. It calls engine helpers (allocators, constructors) as guest
  code when it needs them. This removes millions of system calls a second, not just their cost.
- **Link level.** The game's import stub for a system function is bound to a native function at
  the same address. Rare calls are handled this way: start-up, dialogs, save data.

Either way, the native code is linked in directly. Nothing is looked up at run time.

## Subsystems

| Subsystem | Module | How it works |
| :--- | :--- | :--- |
| Graphics device | `gfx`, `shader`, `setup`, `transfer` | The engine's GL-like device over GXM is native: shader binds, uniforms, draws, textures and samplers, render state, scenes, render targets, the full-screen pass, presentation, shader-program setup and texture creation. They call the Metal renderer's frontend. Surface transfers (linear, tiled, swizzled copies) run on the CPU, straight in guest memory. See [Graphics](graphics-and-timing.md). |
| Sound | `sound`, `audiodec` | The engine's voices, racks, output and sound thread are native. They decode HEVAG and PCM, resample to 48 kHz, mix in `f32` and feed Core Audio. NGS and AudioOut are not used. |
| Locks and conditions | `sync` | The engine's mutex and condition classes and libfios2's are native, and so are the lightweight mutex and condition calls of libc, and semaphores. Waiters are woken individually; there is no global lock. |
| Kernel | `kernel` | TLS (`__tls_get_addr`), clock and timers, sleep, thread id, the refresh-rate query, thread create, start, join and delete, and sysmodule load and unload. |
| User-level threads | `ult` | libult's user-level thread pools, queues and their waits. |
| Files | `files`, `system` | libfios2's file I/O and the engine's direct `sceIo*` calls go to the platform's file functions. |
| Input and display | `device` | Buttons, sticks and touch from keyboard and gamepads, and the display's v-blank and refresh rate. Keys and controller buttons follow the player's bindings (`divax_core::bindings`; controllers are read by `divax-input`). |
| Movies | `device` | The engine's `sceAvcdec` calls go to the platform's VideoToolbox decoder, which returns pictures in display order. |
| Save data | `savedata` | The save and load dialogs and `SceAppUtil` work on `DivaX/Saves`. |
| Memory | `memory`, `heap` | `sceKernelAllocMemBlock` and friends from a host-side table over the guest's memory-block range, and a guest-address allocator for `malloc` whose bookkeeping lives on the host. The guest's 4 GiB space is one anonymous `mmap`, so only the pages the game touches count as memory. A new block is cleared only where an earlier, freed block was, and a freed block's pages go back to the system (`madvise`). |
| Time and dates | `rtc` | RTC calls from the host clock. |
| Everything else | `syslib`, `system`, `jpeg` | Start-up parameters, trophies, NP, power, camera and motion start-up, screenshots, JPEG decoding. Dead stubs go to `unreachable`, and absent libraries go to `unsupported`. |

## Shared state

`divax_rt::system` holds what both sides need: the monotonic clock, the current guest thread
id, and the **song clock** (`song_tick()` / `song_playing()`), which the frame-rate rules use. See
[timing](graphics-and-timing.md#frame-rate).

## Adding a replacement

1. Find the engine function or import link, its address and its callers. Use `divaxctl dump`
   or `decode` for this, and count calls in a scripted run.
2. Write it in `divax-native` as `#[unsafe(no_mangle)] pub unsafe fn g_<address>(…)`, and add
   it to `FUNCTIONS`.
3. Keep every field and return value the engine reads afterwards.
4. Rebuild the game with `divaxctl install --rebuild` (a few minutes). The recompiler now leaves
   that address out.
5. Check the result with a scripted run (see [Development](development.md)): it must reach a song and play it,
   the save must be written, and the frame rate must not drop. Add a unit test.
