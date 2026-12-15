//! The native layer: the game engine's own subsystems, rewritten in Rust and linked in place of
//! their recompiled ARM code.
//!
//! Each replaced engine function keeps its symbol (`g_<address>`): `divaxctl recompile` leaves
//! the addresses in [`REPLACED`] out of the generated crates, so every call to them, direct or
//! through [`FUNCTIONS`], lands here. The engine below them never reaches the PS Vita system
//! layer for what these subsystems do.
//!
//! Subsystems so far:
//! - [`sync`]: the engine's mutex and condition-variable classes, and the system calls the
//!   libraries still make on the same objects.
//! - [`gfx`]: the engine's graphics device (shaders, uniforms, draws, render state,
//!   textures, scenes), straight to the renderer's frontend.
//! - [`transfer`]: GXM block copies between surfaces, on the CPU.
//! - [`setup`]: GXM's set-up (driver, contexts, mapped memory, render targets, surfaces, sync
//!   objects, shader patcher), through the renderer's frontend.
//! - [`shader`]: the engine's shader objects (patcher registration, uniform tables, variants).
//! - [`device`]: input and display (controller, touch, vertical blank, frame buffer).
//! - [`memory`]: memory blocks (`sceKernelAllocMemBlock` and friends) over the guest's block
//!   range, with the guest-address allocator [`heap`].
//! - [`files`]: libfios2's file I/O (open, read, close, stat) on the platform's file system.
//! - [`kernel`]: the hottest system calls (TLS lookup, timers, sleep, refresh rate, thread id),
//!   answered in place.
//! - [`savedata`]: the save/load dialog and SceAppUtil's save data, with the files on the
//!   platform.
//! - [`ult`]: the user-level thread library (ulthreads, mutexes, condition variables,
//!   queues).
//! - [`system`]: the rest of the system layer: start-up queries, direct file calls, input
//!   set-up, trophies, NP, and what this platform does not have.
//! - [`syslib`]: the libraries' remaining system calls (threads, files, time, printf), system
//!   dialogs, network, camera and motion start-up, photos ([`jpeg`]), audio decoding
//!   ([`audiodec`]), and every import stub the game cannot reach any more.
//! - [`rtc`]: the real-time clock (ticks and dates from the host clock).
//! - [`sound`]: the engine's sound system (voices, racks, mixer thread, output) without NGS and
//!   audio-out.
//! - [`libc`]: SceLibc's memory/string functions (`memcpy` and friends), whose Thumb originals
//!   move one word at a time through guest-memory helpers.

pub mod audiodec;
pub mod device;
pub mod files;
pub mod gfx;
pub mod guest;
pub mod gxm_hle;
pub mod heap;
pub mod imports;
pub mod jpeg;
pub mod ngs;
pub mod kernel;
pub mod libc;
pub mod memory;
pub mod rtc;
pub mod savedata;
pub mod setup;
pub mod shader;
pub mod sound;
pub mod sync;
pub mod syslib;
pub mod system;
pub mod timing;
pub mod transfer;
pub mod ult;

pub use sound::set_mod_audio_hook;
pub use syslib::set_cross_save_hook;

use divax_rt::exec::GuestFn;

/// Engine functions replaced by native code, by guest address, per subsystem.
pub static SUBSYSTEMS: &[&[(u32, GuestFn)]] = &[
    sync::ENGINE,
    sound::ENGINE,
    gfx::ENGINE,
    shader::ENGINE,
    transfer::ENGINE,
    setup::ENGINE,
    device::ENGINE,
    files::ENGINE,
    memory::ENGINE,
    rtc::ENGINE,
    savedata::ENGINE,
    kernel::ENGINE,
    system::ENGINE,
    syslib::ENGINE,
    syslib::DEAD,
    libc::LIBC,
    ult::ENGINE,
];

/// Every replaced engine function enabled in this build.
pub fn functions() -> impl Iterator<Item = (u32, GuestFn)> {
    #[cfg(feature = "game-divax")]
    let slices = SUBSYSTEMS;
    #[cfg(not(feature = "game-divax"))]
    let slices: &[&[(u32, GuestFn)]] = &[];
    slices.iter().flat_map(|s| s.iter().copied())
}

/// Every replaced engine function for a game: the full native engine on Project DIVA X, and the
/// timing accessors on every title (their frozen guest FPS step would otherwise drift at
/// unlimited frame rates).
pub fn functions_for(has_native_overrides: bool, title_id: &str) -> Vec<(u32, GuestFn)> {
    let mut out = Vec::new();
    if has_native_overrides {
        out.extend(SUBSYSTEMS.iter().flat_map(|s| s.iter().copied()));
    }
    out.extend(timing::engine_for(title_id).iter().copied());
    out
}

/// The guest addresses the recompiler must leave out for this build.
pub fn replaced() -> impl Iterator<Item = u32> {
    functions()
        .map(|(address, _)| address)
        .chain(timing::engine_for("PCSB01007").iter().map(|(a, _)| *a))
}

/// Resolve a standard PS Vita import name to its native HLE function (game-independent).
pub fn resolve_import(name: &str) -> Option<GuestFn> {
    imports::resolve(name)
}

/// The guest addresses the recompiler must leave out for a specific game.
pub fn replaced_for(has_native_overrides: bool, title_id: &str) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    if has_native_overrides {
        out.extend(
            SUBSYSTEMS
                .iter()
                .flat_map(|s| s.iter().map(|(address, _)| *address)),
        );
    }
    out.extend(timing::engine_for(title_id).iter().map(|(address, _)| *address));
    out
}
