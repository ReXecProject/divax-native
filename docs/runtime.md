# Native runtime

On the PS Vita, games call system libraries (`SceGxm`, `SceNgs`, `SceKernelThreadMgr`, `SceIofilemgr`, `SceFios2`, `SceCtrl`, `SceTouch`, `SceAvcdec`, `SceAppUtil`). DivaX provides a clean-room native runtime in `crates/divax-native` with two layers that serve the supported *Project DIVA* trilogy:

1. **Shared Vita OS / library HLE:** Standard `sce*` import implementations (`sceGxm*`, `sceNgs*` + `sceAudioOut*`, `sceKernel*` + `sceUlt*`, `sceFios2*` + `sceIo*`, `sceAvcdec*` + `sceAudiodec*` + `sceJpeg*`, `sceCtrl*` + `sceTouch*`, `sceAppUtil*` + `sceSaveDataDialog*`, `sceRtc*`) shared cleanly by *Project DIVA X*, *Project DIVA F 2nd*, and *Project DIVA f*.
2. **Optional per-game native fast paths (`game-divax`):** Direct engine-level function replacements (`g_<address>`) enabled when targeting *Project DIVA X*, removing high-frequency system calls during gameplay while keeping *Project DIVA F 2nd* and *Project DIVA f* cleanly isolated.

## Subsystems

| Subsystem | Modules | Responsibility |
| :--- | :--- | :--- |
| Graphics & GXM | `gfx`, `gxm_hle`, `shader`, `setup`, `transfer` | Native GXM contexts, mapped memory, render targets, sync objects, shader patcher, surface transfers, and direct calls to `divax-gpu` renderers |
| Sound & audio decoding | `sound`, `ngs`, `audiodec` | Multi-voice PCM & HEVAG ADPCM synthesis/mixing (`sceNgs`, `sceAudioOut`, `sceAudiodec`) routed to `divax-audio` |
| Sync & ULT | `sync`, `ult` | Host mutexes, semaphores, condition variables, rwlocks, and user-level thread pools (`libult`) |
| Kernel & memory | `kernel`, `memory`, `heap`, `rtc` | TLS (`__tls_get_addr`), monotonic timers, threads, memory blocks (`sceKernelAllocMemBlock`), guest allocator, host wall clock |
| Files & FIOS2 | `files`, `system` | Virtual Vita mount points (`app0:`, `savedata0:`, `ux0:`) mapped to host files & asynchronous read-ahead |
| Input, display & video | `device`, `system` | Controller, touch screen, Star/Double Star mappings, v-blank pacing, and H.264 movie decoding |
| Save data & dialogs | `savedata` | `SceAppUtil` / `SceCommonDialog` save/load slots under `DivaX/Saves/<Game>/` with automatic snapshots |
| System stubs | `syslib`, `imports`, `jpeg` | Startup metadata, NP/trophy stubs, JPEG decode, and explicit `unreachable` / `unsupported` guards |

## Shared state (`divax_rt::system`)

Shared cross-thread state tracks the monotonic clock, active guest thread identity, and active song clock so platform pacing and native runtime stay decoupled cleanly.
