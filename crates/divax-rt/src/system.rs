//! What both the system layer and the native layer read about the running process: its clock
//! and which guest thread the calling host thread is.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// The id of the main guest thread (as `sceKernelGetThreadId` reports it).
pub const MAIN_THREAD: u32 = 0x4001_0003;

thread_local! {
    static THREAD: Cell<u32> = const { Cell::new(MAIN_THREAD) };
}

/// The guest thread id of the calling host thread.
pub fn thread_id() -> u32 {
    THREAD.with(Cell::get)
}

/// Make the calling host thread guest thread `id`.
pub fn set_thread_id(id: u32) {
    THREAD.with(|t| t.set(id));
}

/// Microseconds since the process started (`sceKernelGetProcessTimeWide`'s clock).
pub fn process_micros() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// When a song last advanced its picture clock ([`process_micros`]; `0` = never). See
/// [`song_playing`].
static SONG_TICK_MICROS: AtomicU64 = AtomicU64::new(0);

/// Note that a song advanced its picture clock now. The engine's PV clock (the dance and stage
/// follow the music's time) runs only while a song is being played.
pub fn song_tick() {
    SONG_TICK_MICROS.store(process_micros().max(1), Ordering::Relaxed);
}

/// Whether a song is being played: its picture clock moved in the last half second. Pauses and
/// the result screen count as not playing.
pub fn song_playing() -> bool {
    if FORCE_SONG_FPS.load(Ordering::Relaxed) != 0 {
        return true;
    }
    let last = SONG_TICK_MICROS.load(Ordering::Relaxed);
    last != 0 && process_micros().saturating_sub(last) < 500_000
}

/// F/F2nd have no PV-clock refresh query to tick from (their engines never call
/// `sceDisplayGetRefreshRate` per frame, traced), so the song gate that holds
/// menus at 60 would cap their songs there too. For those games the target
/// rate applies everywhere instead; their UI animation is delta-timed, unlike
/// DivaX's frame-stepped menus.
static FORCE_SONG_FPS: AtomicU64 = AtomicU64::new(0);

pub fn set_force_song_fps(on: bool) {
    FORCE_SONG_FPS.store(u64::from(on), Ordering::Relaxed);
}
