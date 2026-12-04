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

pub mod audiodec;
pub mod device;
pub mod files;
pub mod gfx;
pub mod guest;
pub mod heap;
pub mod jpeg;
pub mod kernel;
pub mod memory;
pub mod rtc;
pub mod savedata;
pub mod setup;
pub mod shader;
pub mod sound;
pub mod sync;
pub mod syslib;
pub mod system;
pub mod transfer;
pub mod ult;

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
    ult::ENGINE,
];

/// Every replaced engine function.
pub fn functions() -> impl Iterator<Item = (u32, GuestFn)> {
    SUBSYSTEMS.iter().flat_map(|s| s.iter().copied())
}

/// The guest addresses the recompiler must leave out.
pub fn replaced() -> impl Iterator<Item = u32> {
    functions().map(|(address, _)| address)
}
