//! The sound layer shared by all titles: the `SceNgs`/`SceAudioOut` HLE ([`ngs`]), the DSP
//! it and the DivaX mixer need ([`dsp`]: HEVAG decode, f32→i16 mixdown), and direct output
//! through [`divax_audio`] (ALSA on Linux — hardware device first, lowest latency).
//!
//! The HLE runs against guest memory and guest code (stream fills, module callbacks), so
//! the host engine provides those operations through [`GuestAccess`], registered once at
//! startup by `divax-native` (see `register_guest_access`).

use divax_rt::{Cpu, GuestMemory};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

pub mod dsp;
pub mod ngs;

/// Guest access the sound HLE needs from the host engine: memory reads/writes, guest code
/// calls, stack frames, and guest-space allocation.
pub trait GuestAccess: Send + Sync {
    fn read_u32(&self, m: &GuestMemory, addr: u32) -> u32;
    fn write_u32(&self, m: &mut GuestMemory, addr: u32, val: u32);
    fn call(&self, c: &mut Cpu, m: &mut GuestMemory, function: u32, args: &[u32]) -> u32;
    fn with_frame(&self, c: &mut Cpu, size: u32, f: &mut dyn FnMut(&mut Cpu, u32));
    fn alloc_space(&self, size: u32) -> u32;
}

static ACCESS: OnceLock<Arc<dyn GuestAccess>> = OnceLock::new();

/// Register the host engine's guest access (called by `divax-native` at startup).
pub fn register_guest_access(access: Arc<dyn GuestAccess>) {
    let _ = ACCESS.set(access);
}

pub(crate) fn access() -> &'static Arc<dyn GuestAccess> {
    ACCESS
        .get()
        .expect("divax-sound guest access registered by divax-native")
}

pub(crate) fn r32(m: &GuestMemory, a: u32) -> u32 {
    access().read_u32(m, a)
}

pub(crate) fn w32(m: &mut GuestMemory, a: u32, v: u32) {
    access().write_u32(m, a, v)
}

pub(crate) fn call(c: &mut Cpu, m: &mut GuestMemory, function: u32, args: &[u32]) -> u32 {
    access().call(c, m, function, args)
}

pub(crate) fn with_frame(c: &mut Cpu, size: u32, f: impl FnOnce(&mut Cpu, u32)) {
    let mut f = Some(f);
    access().with_frame(c, size, &mut |c2, frame| {
        if let Some(f) = f.take() {
            f(c2, frame);
        }
    });
}

pub(crate) fn alloc_space(size: u32) -> u32 {
    access().alloc_space(size)
}

/// Whether sound plays on the host device (a window's run), or only keeps time.
static AUDIBLE: AtomicBool = AtomicBool::new(false);

pub fn set_audible(on: bool) {
    AUDIBLE.store(on, Ordering::Relaxed);
}

pub fn is_audible() -> bool {
    AUDIBLE.load(Ordering::Relaxed)
}

static MOD_AUDIO_HOOK: OnceLock<fn(&mut [i16], usize)> = OnceLock::new();

/// Register an external 48 kHz interleaved audio mixer hook (used by `divax-sdk` for custom
/// songs and mod audio playback).
pub fn set_mod_audio_hook(f: fn(&mut [i16], usize)) {
    let _ = MOD_AUDIO_HOOK.set(f);
}

pub fn mix_mod_audio(pcm: &mut [i16], channels: usize) {
    if let Some(hook) = MOD_AUDIO_HOOK.get() {
        hook(pcm, channels);
    }
}
