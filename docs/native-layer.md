# The native layer: how a guest becomes a program, and what a new target adds

DivaX Native does not emulate: a decrypted guest ELF is **translated once** into
Rust, and that Rust is compiled into an ordinary native program. After that the
game runs as native code; the only guest-shaped parts left are the HLE services
(kernel, file, audio, display queues) implemented natively by the runtime, and
the GPU translation of the game's shaders (also done once, cached).

This document is the map of that layer: which crates are generic, which are
PS Vita-specific today, and what adding a second target (another console's
decrypted ELF) takes. The pipeline seam is `divax-translate`.

```text
decrypted ELF(s) ──► divax-translate ──► generated Rust workspace ──► cargo build
                          │  uses              │
              divax-loader (ELF+reloc)   divax-boot (module layout)
              divax-analyze  (discovery) divax-native (HLE replacements)
              divax-codegen  (Thumb-2 → Rust)
                          │
native program ──► divax-cli (main_with_game / install / window)
                          │
        divax-boot ── divax-rt (guest memory, CPU exec loop, ops)
           │   └──── divax-native (HLE: kernel, files, audio, sync, input)
           └──── divax-engine ── divax-vulkan (Linux/Android)
                              divax-metal (macOS)
                              divax-d3d12 (Windows, Xbox One)
```

## The stages

1. **Load** (`divax-loader`): ELF32 parsing, program placement, relocation
   application, module-info/import parsing. Generic ARM ELF; the Vita flavour
   (module info, import stubs, `SceModuleInfo`) is read, not assumed.
2. **Discover** (`divax-analyze`): which addresses are function entries —
   exports, call targets, prologue/pointer/leaf heuristics, NID-verified
   imports. Input to the translator is the `Module` struct below.
3. **Translate** (`divax-codegen`, orchestrated by `divax-translate::module`):
   ARMv7 Thumb-2 / VFPv3 / NEON → Rust functions (`divax_rt::ops` semantics).
   Output is source text plus a function table; nothing is interpreted after
   this point.
4. **Write the workspace** (`divax-translate::write`): generated crates
   `g00..g47`, a `divax` binary (plus Android/Xbox variants) that links the
   tables and calls `divax_cli::main_with_game`, and the runtime dependency
   wiring. Engine functions with native replacements are dropped here
   (`divax-native::replaced_for`) so the HLE/native implementation wins.
5. **Build** (`divax-cli install`, `divax-core::toolchain::BuildSettings`):
   the workspace compiles against the runtime snapshot in
   `Toolchain/runtime` (or the dev tree), offline, with the detected
   `target-cpu`, LTO settings, and optional PGO (`--pgo`).
6. **Run** (`divax-boot`): places every module, installs the native layer,
   starts `module_start` on the guest-main thread. Guest threads created
   through HLE run on pinned physical cores (`platform::guest_thread`).
7. **Services** (`divax-native`, `divax-rt`): the Vita OS surface the game
   calls — threading/sync, file I/O over the mounted app tree, audio mixing,
   timers, display queues. This is the one genuinely console-specific layer
   besides shaders. The sync primitives are native-layer objects (owner word
   plus a futex-backed per-waiter condvar used only when a thread truly
   blocks), resolved from thread-local caches — the hot lock/unlock/signal
   path takes no global lock and dispatches nothing.
8. **Graphics** (`divax-engine` + one backend crate): USSE/GXP → WGSL (shared)
   → SPIR-V/Metal/DXIL (per backend). The backend trait surface is small
   (`Renderer::prepare/warm/render` in `divax-gpu`); pipeline and texture
   compile/decode run on worker threads in every backend, draws needing a
   not-yet-built variant are skipped rather than stalling the frame.
9. **Media/input**: video decode (platform decoders, VA-API/NVDEC/VideoToolbox/
   Media Foundation/MediaCodec), audio (`divax-audio`), pads/haptics
   (`divax-input`, per-OS backends behind one `RawGamepad` shape).

## Generic vs. console-specific today

| Piece | Generic | Vita-specific |
|---|---|---|
| ELF load/reloc (`divax-loader`) | ELF32, placements, patching | module-info/stub shapes |
| Discovery (`divax-analyze`) | entry heuristics | bundled NID map |
| Translation (`divax-codegen`) | IR, walker, Rust emission | Thumb-2/VFP/NEON decoder in `divax-rt::alu/ops` |
| Orchestration (`divax-translate`) | pipeline + workspace writing | `GameId` (3 Vita titles), `divax_boot::module_layout`, `divax_native::replaced_for` |
| Runtime exec/memory (`divax-rt`) | guest memory, call loop, CPU state | Vita FPSCR initial state |
| HLE (`divax-native`, `divax-boot`) | thread/file/audio service shapes | every `sce*` entry point, GXM, app0 mounts |
| Shaders (`divax-engine`) | backend trait, caches, async compile | USSE semantics, GXP formats |
| Backends (`divax-vulkan/metal/d3d12`) | Vulkan/Metal/D3D12 presentation | — |
| Build/install (`divax-core`, `divax-cli`) | toolchain detection (CPU levels, PGO), staging, settings | game specs (title IDs, save dirs) in `divax-core::game` |

## Adding a target

1. **Loader**: if the target's executable is ELF-like, reuse `divax-loader`;
   add its module-info/import flavour behind the same `Elf32`/`ModuleInfo`
   reads (or a second reader with the same output shape).
2. **Discovery**: `divax_analyze::analyze` takes the loader info + a NID map;
   supply the new target's map (or none — exports/calls still work).
3. **Decoder**: the ISA decoder lives in `divax-codegen`/`divax-rt::alu`.
   A second ISA (e.g. MIPS for PSP) implements the same `recomp::Module`
   input contract: word reader, code range, entries, patched set.
4. **Runtime services**: implement the target's HLE surface as a new crate
   shaped like `divax-native` (register functions by name/address, mount the
   game tree, own the thread pool). `divax-boot`'s placement/boot flow is the
   template; keep the guest-thread placement (`platform::guest_thread`).
5. **Graphics**: if the GPU ISA differs, add a translator next to
   `divax-engine::wgsl` producing the same backend-facing shader products; the
   Vulkan/Metal/D3D12 backends, async compile queues, and pipeline caches are
   reused unchanged.
6. **Identity**: add the target's games to `divax_core::game::GameId` (or a
   sibling spec table) — install, saves, shader seeds and the generated
   workspace's `main_with_game` selection key off it.

## Debug tooling is one module, not scattered hooks

`divax-debug` owns everything diagnostic: `.divaxsave` save containers
(export/inspect/import, system-tagged in the manifest), gdb-MI stack
sampling (`profile`), and trace-log reduction (`trace`). The launcher's
save buttons and the `divax-debug` CLI both drive it. Production code
keeps only its long-standing env-gated traces (`DIVAX_TRACE_FRAMES`,
`DIVAX_LOG_FPS`, `DIVAX_TRACE_IO`); anything session-specific belongs in
`divax-debug`, so shipped binaries carry no profiling weight. A future
target adds its saves under its own `system` name in the same container
format — nothing else changes.

The rule that keeps this honest: **nothing interprets guest code at run time.**
Discovery may guess, translation must be total, and anything the translator
cannot lower becomes a reported trap (see `Report::traps`), never a slow path
the game only discovers mid-frame.
