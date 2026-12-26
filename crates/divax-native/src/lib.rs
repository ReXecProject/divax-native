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
pub mod vorbis_hook;

pub use divax_sound::set_mod_audio_hook;
pub use syslib::set_cross_save_hook;

use divax_rt::exec::GuestFn;
use divax_rt::{Cpu, GuestMemory};

/// The guest access `divax-sound`'s HLE runs against: this crate's guest helpers.
struct NativeGuestAccess;

impl divax_sound::GuestAccess for NativeGuestAccess {
    fn read_u32(&self, m: &GuestMemory, addr: u32) -> u32 {
        guest::r32(m, addr)
    }
    fn write_u32(&self, m: &mut GuestMemory, addr: u32, val: u32) {
        guest::w32(m, addr, val)
    }
    fn call(&self, c: &mut Cpu, m: &mut GuestMemory, function: u32, args: &[u32]) -> u32 {
        guest::call(c, m, function, args)
    }
    fn with_frame(&self, c: &mut Cpu, size: u32, f: &mut dyn FnMut(&mut Cpu, u32)) {
        guest::with_frame(c, size, |c2, frame| f(c2, frame));
    }
    fn alloc_space(&self, size: u32) -> u32 {
        memory::alloc_space(size).unwrap_or(0)
    }
}

fn register_sound_guest() {
    divax_sound::register_guest_access(std::sync::Arc::new(NativeGuestAccess));
}

/// Engine functions replaced by native code, by guest address, per subsystem. The sound
/// subsystem is the exception: it is selected at run time by [`direct_pcm`], so it is not
/// in this list (see [`native_functions`]).
pub static SUBSYSTEMS: &[&[(u32, GuestFn)]] = &[
    sync::ENGINE,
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
    vorbis_hook::ENGINE,
];

/// Direct-PCM sound on Project DIVA X, the default: the guest engine runs its own sound
/// system (its sound thread drives `sceNgsSystemUpdate`; module callbacks refill the
/// streams, exactly as on the console) and the final mixed PCM handed to
/// `sceAudioOutOutput` goes straight to the host device (`syslib::NGS` → `divax_sound::ngs`).
///
/// This is a build-time choice, not a run-time one: the recompiled guest bodies and the
/// mixer hooks export the same symbols, so codegen's replaced set and the linked symbols
/// must agree (see `build.rs`). Build with `DIVAX_SND_MIXER=1` in the environment of both
/// divaxctl and the game to link the native mixer (`sound::ENGINE`) instead.
pub fn direct_pcm() -> bool {
    !cfg!(snd_mixer)
}

/// The native engine functions for Project DIVA X under the selected sound path.
fn native_functions() -> Vec<(u32, GuestFn)> {
    let direct = direct_pcm();
    let mut out = Vec::new();
    for slice in SUBSYSTEMS {
        for &(address, function) in slice.iter() {
            // In direct mode the NGS/audio-out stubs bind to `syslib::NGS` instead of the
            // dead answers in `syslib::DEAD`.
            if direct && syslib::in_ngs(address) {
                continue;
            }
            out.push((address, function));
        }
    }
    if direct {
        out.extend(syslib::NGS.iter().copied());
    } else {
        out.extend(sound::ENGINE.iter().copied());
    }
    out
}

/// Every replaced engine function enabled in this build.
pub fn functions() -> impl Iterator<Item = (u32, GuestFn)> {
    register_sound_guest();
    #[cfg(feature = "game-divax")]
    let functions = native_functions();
    #[cfg(not(feature = "game-divax"))]
    let functions: Vec<(u32, GuestFn)> = Vec::new();
    functions.into_iter()
}

/// Every replaced engine function for a game: the full native engine on Project DIVA X, and the
/// timing + pure-Rust Vorbis + verified `SceLibc` + `gfx` state overrides on every title.
pub fn functions_for(has_native_overrides: bool, title_id: &str) -> Vec<(u32, GuestFn)> {
    register_sound_guest();
    gfx::set_title(title_id);
    let mut out = Vec::new();
    if has_native_overrides {
        out.extend(native_functions());
    }
    out.extend(timing::engine_for(title_id).iter().copied());
    if !has_native_overrides {
        out.extend(vorbis_hook::engine_for(title_id).iter().copied());
        out.extend(libc::engine_for(title_id).iter().copied());
        out.extend(gfx::engine_for(title_id).iter().copied());
    }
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
    } else {
        out.extend(vorbis_hook::engine_for(title_id).iter().map(|(a, _)| *a));
        out.extend(libc::engine_for(title_id).iter().map(|(a, _)| *a));
        out.extend(gfx::engine_for(title_id).iter().map(|(a, _)| *a));
    }
    out.extend(timing::engine_for(title_id).iter().map(|(address, _)| *address));
    out
}

#[cfg(test)]
mod direct_pcm_tests {
    #[test]
    #[cfg(not(snd_mixer))]
    fn direct_pcm_defaults_on_without_env() {
        assert!(super::direct_pcm());
        let fns = super::functions_for(true, "PCSB01007");
        assert!(fns.iter().any(|(a, _)| *a == 0x814482e0), "AudioOutOutput bound");
        assert!(!fns.iter().any(|(a, _)| *a == 0x8138de8a), "mixer sound thread not bound");
    }
}
