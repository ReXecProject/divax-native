//! The engine's sound system (`Snd*`, `0x8138c1aa–0x8138e1fd`), native: voices, racks, the mixer
//! thread and the output, without the PS Vita NGS or audio-out layer.
//!
//! The engine keeps its own objects: a system with an output and two racks of 0x70-byte voices,
//! each guarded by its own mutex (`+0x50`). The functions that drove NGS through them are replaced
//! here; they keep every field the rest of the engine reads (`+0x48` playing, `+0x20` state,
//! `+0x38` volume, `+0x3c` channels, `+0x40` copied sound, `+0x44` stream), and the sound itself
//! lives in [`Mixer`]: decoded (16-bit PCM or HEVAG ADPCM), resampled to 48 kHz, mixed in `f32`, and
//! handed to the host's output ([`divax_audio`]) from the engine's own sound thread, which the
//! device's clock paces.
//!
//! A streamed voice (BGM, through the engine's Ogg decoder) plays two buffers in turn. When one is
//! used up, the engine's fill function refills it, called on the sound thread with the voice's
//! mutex held, as the engine did from its NGS callback.

use crate::guest::{call, r32, stack_arg, w32};
use crate::sync::{g_81356fbc as lock_mutex, g_81356fd0 as unlock_mutex};
use divax_rt::{Cpu, GuestMemory, exec::GuestFn};
use divax_rt::exec::FastMap;
use divax_sound::dsp::{hevag, mix_f32_to_i16, HEVAG_IDX128, HEVAG_OVER};
use divax_sound::mix_mod_audio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

// ---- the engine's own functions and objects -----------------------------------------------------

/// `free(pointer)`.
const FREE: u32 = 0x8138_7aa8;
/// `malloc(size, 0)`.
const ALLOC: u32 = 0x8138_7a32;
/// `operator new(size)`.
const NEW: u32 = 0x8138_7ac4;
const VOICE_CONSTRUCT: u32 = 0x8138_c890;
const VOICE_DESTROY: u32 = 0x8138_c8dc;
const STREAM_INIT: u32 = 0x8138_c5d8;
/// The stream class's vtable (0x814ede44), past its two header words.
const STREAM_VTABLE: u32 = 0x814e_de4c;
const RACK_CONSTRUCT: u32 = 0x8138_d550;
const RACK_VTABLE: u32 = 0x814e_debc + 8;
const BASE_VTABLE: u32 = 0x814e_9300 + 8;
const THREAD_NAME: u32 = 0x814c_be20;
const THREAD_ENTRY: u32 = 0x8138_de8b;
// The kernel's thread calls (still the system layer: native threads are a later step).
const CREATE_THREAD: u32 = 0x8144_9490;
const START_THREAD: u32 = 0x8144_94e0;
const WAIT_THREAD_END: u32 = 0x8144_94b0;
const DELETE_THREAD: u32 = 0x8144_9590;

// Voice (0x70 bytes).
const V_HANDLE: u32 = 0x04;
const V_ROUTE: u32 = 0x08;
const V_PATCH: u32 = 0x1c;
const V_STATE: u32 = 0x20;
const V_VOLUME: u32 = 0x38;
const V_CHANNELS: u32 = 0x3c;
const V_COPY: u32 = 0x40;
const V_STREAM: u32 = 0x44;
const V_PLAYING: u32 = 0x48;
const V_MUTEX: u32 = 0x50;
const VOICE_SIZE: u32 = 0x70;
// Stream (0x18 bytes): vtable, fill, its argument, buffer size, two buffers.
const S_FILL: u32 = 0x04;
const S_USER: u32 = 0x08;
const S_SIZE: u32 = 0x0c;
const S_BUFFERS: u32 = 0x10;
// Rack (0x2c bytes): six parameter words from +4, then handle and voices.
const R_COUNT: u32 = 0x08;
const R_MEMORY: u32 = 0x1c;
const R_HANDLE: u32 = 0x24;
const R_VOICES: u32 = 0x28;
const RACK_SIZE: u32 = 0x2c;
// Output (0x20 bytes).
const O_RACK: u32 = 0x04;
const O_MASTER: u32 = 0x08;
const O_BUFFERS: u32 = 0x0c;
const O_BYTES: u32 = 0x14;
const O_PORT: u32 = 0x1c;
// System.
const SYS_HANDLE: u32 = 0x20;
const SYS_OUTPUT: u32 = 0x24;
const SYS_RACKS: u32 = 0x28;
const SYS_THREAD: u32 = 0x2c;
const SYS_QUIT: u32 = 0x30;

/// What the rack parameters name instead of NGS voice definitions.
const PLAYER: u32 = 0x5ce6_0001;
const MASTER: u32 = 0x5ce6_0002;
const SYSTEM: u32 = 0x5ce6_0000;

const RATE: u32 = 48_000;
/// Frames mixed per update: 2.67 ms at 48 kHz, small enough that the output ring stays at a few
/// milliseconds instead of a whole 10 ms quanta ahead of the device.
const GRANULARITY: usize = 128;

pub use divax_sound::is_audible;
pub use divax_sound::set_audible;
/// `DIVAX_TRACE_SOUND=1`: plays, stops, ends and volume changes of the engine's voices.
fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_SOUND").is_some())
}

fn lock(c: &mut Cpu, m: &mut GuestMemory, voice: u32) {
    c.r[0] = voice + V_MUTEX;
    // SAFETY: the native mutex only reads its argument and guest memory.
    unsafe { lock_mutex(c, m) };
}
fn unlock(c: &mut Cpu, m: &mut GuestMemory, voice: u32) {
    c.r[0] = voice + V_MUTEX;
    // SAFETY: as above.
    unsafe { unlock_mutex(c, m) };
}

// ---- the mixer -----------------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct Buffer {
    data: u32,
    bytes: u32,
    /// Times played again after the first; -1 for ever.
    loops: i16,
    /// The buffer after this one; -1 for the end.
    next: i16,
}

#[derive(Default)]
struct Voice {
    playing: bool,
    /// Counts starts and stops, so the sound thread notices one made while it called the engine.
    generation: u32,
    routed: bool,
    volume: f32,
    buffers: [Buffer; 2],
    current: usize,
    position: u32,
    played: i32,
    rate: f32,
    channels: usize,
    adpcm: bool,
    /// The engine's fill function and its argument, for a streamed voice.
    stream: Option<(u32, u32)>,
    history: [[i32; 4]; 2],
    /// Bytes of an ADPCM frame cut by a buffer's end.
    partial: Vec<u8>,
    /// Decoded frames at the voice's own rate; `at` is the next output's place among them.
    frames: Vec<[f32; 2]>,
    at: f64,
    /// Largest single-frame contribution this voice made to the last mix (before summing):
    /// what the limiter trace blames when the mix overshoots.
    last_peak: f32,
}

impl Voice {
    fn start(&mut self, buffers: [Buffer; 2], rate: f32, channels: usize, adpcm: bool) {
        *self = Voice {
            playing: true,
            generation: self.generation.wrapping_add(1),
            routed: self.routed,
            volume: self.volume,
            buffers,
            rate,
            channels,
            adpcm,
            ..Voice::default()
        };
    }

    fn stop(&mut self) {
        self.playing = false;
        self.stream = None;
        self.generation = self.generation.wrapping_add(1);
        self.frames.clear();
    }

    /// Output frames ready, `step` source frames apart (one more is needed to interpolate to).
    fn ready(&self, step: f64) -> usize {
        let last = self.frames.len() as f64 - 1.0;
        if last <= self.at {
            0
        } else {
            ((last - self.at) / step).ceil() as usize
        }
    }

    fn decode(&mut self, bytes: &[u8]) {
        let channels = self.channels;
        if !self.adpcm {
            for f in bytes.chunks_exact(2 * channels) {
                let l = i16::from_le_bytes([f[0], f[1]]);
                let r = i16::from_le_bytes([f[2 * channels - 2], f[2 * channels - 1]]);
                self.frames
                    .push([f32::from(l) / 32768.0, f32::from(r) / 32768.0]);
            }
            return;
        }
        self.partial.extend_from_slice(bytes);
        let frame = 16 * channels;
        let whole = self.partial.len() / frame * frame;
        let mut out = [[0i16; 28]; 2];
        for group in self.partial[..whole].chunks_exact(frame) {
            for (ch, f) in group.as_chunks::<16>().0.iter().enumerate() {
                hevag(f, &mut self.history[ch], &mut out[ch]);
            }
            for (l, r) in out[0].iter().zip(&out[channels - 1]) {
                self.frames
                    .push([f32::from(*l) / 32768.0, f32::from(*r) / 32768.0]);
            }
        }
        self.partial.drain(..whole);
    }
}

/// Where a voice must stop for the engine before it can go on.
enum Event {
    /// A streamed buffer was used up: the engine refills it.
    Refill {
        buffer: usize,
    },
    Finished,
}

impl Voice {
    /// Decode until `need` output frames are ready, or something must happen first.
    fn advance(&mut self, need: usize, step: f64, m: &GuestMemory) -> Option<Event> {
        while self.ready(step) < need {
            let b = self.buffers[self.current];
            if b.data == 0 || b.bytes == 0 {
                return Some(Event::Finished);
            }
            if self.position >= b.bytes {
                self.position = 0;
                self.played += 1;
                if b.loops == -1 || self.played <= i32::from(b.loops) {
                    continue;
                }
                let previous = self.current;
                self.played = 0;
                let Ok(next) = usize::try_from(b.next) else {
                    return Some(Event::Finished);
                };
                if next >= 2 || self.buffers[next].data == 0 {
                    return Some(Event::Finished);
                }
                self.current = next;
                if self.stream.is_some() {
                    return Some(Event::Refill { buffer: previous });
                }
                continue;
            }
            let missing = need - self.ready(step);
            let frames = (missing as f64 * step).ceil() as usize + 2;
            let wanted = if self.adpcm {
                frames.div_ceil(28) * 16 * self.channels
            } else {
                frames * 2 * self.channels
            } as u32;
            let take = wanted.min(b.bytes - self.position);
            let at = b.data.wrapping_add(self.position);
            match m.slice(at, take) {
                Some(bytes) => self.decode(bytes),
                None => self.decode(&vec![0; take as usize]),
            }
            self.position += take;
        }
        None
    }

    /// Add `out.len()` frames at `step` into `out`, with the voice's volume.
    fn mix(&mut self, out: &mut [[f32; 2]], step: f64) {
        let gain = if self.routed { self.volume } else { 0.0 };
        let mut peak = 0.0f32;
        // A voice at the output's own rate (the engine's 48 kHz streams and samples) needs no
        // interpolation: its frames go in one after another, which the compiler vectorizes.
        // The lookahead stays one frame, as the interpolating path has it.
        if step == 1.0 && self.at == 0.0 {
            let n = out.len().min(self.frames.len().saturating_sub(1));
            if gain == 0.0 {
                self.at = n as f64;
            } else {
                for (o, f) in out[..n].iter_mut().zip(&self.frames[..n]) {
                    peak = peak.max(f[0].abs()).max(f[1].abs());
                    o[0] += f[0] * gain;
                    o[1] += f[1] * gain;
                }
                peak *= gain.abs();
                self.at = n as f64;
            }
        } else {
            for o in out.iter_mut() {
                let i = self.at as usize;
                let (Some(a), Some(b)) = (self.frames.get(i), self.frames.get(i + 1)) else {
                    break;
                };
                let t = (self.at - i as f64) as f32;
                let v0 = (a[0] + (b[0] - a[0]) * t) * gain;
                let v1 = (a[1] + (b[1] - a[1]) * t) * gain;
                peak = peak.max(v0.abs()).max(v1.abs());
                o[0] += v0;
                o[1] += v1;
                self.at += step;
            }
        }
        self.last_peak = peak;
        let used = (self.at as usize).min(self.frames.len());
        self.frames.drain(..used);
        self.at -= used as f64;
    }
}

#[derive(Default)]
struct Mixer {
    voices: FastMap<u32, Voice>,
    output: Option<std::sync::Arc<divax_audio::Output>>,
    /// Without a sound device: when the next update is due.
    until: Option<Instant>,
}

fn mixer() -> MutexGuard<'static, Mixer> {
    static MIXER: std::sync::OnceLock<Mutex<Mixer>> = std::sync::OnceLock::new();
    MIXER
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// One update: `GRANULARITY` frames of every playing voice, mixed; the engine's fill functions
/// are called on the way, without the mixer's lock (they take the voice's mutex, as the game's
/// own threads do before they take the mixer's). `playing` is a reusable scratch list, so the
/// real-time sound thread does not allocate each quantum.
fn update(
    c: &mut Cpu,
    m: &mut GuestMemory,
    out: &mut Vec<[f32; 2]>,
    playing: &mut Vec<u32>,
) {
    out.clear();
    out.resize(GRANULARITY, [0.0f32; 2]);
    {
        let x = mixer();
        playing.clear();
        for (address, v) in x.voices.iter() {
            if v.playing {
                playing.push(*address);
            }
        }
    }
    playing.sort_unstable();
    for &address in playing.iter() {
        loop {
            let mut x = mixer();
            let Some(v) = x.voices.get_mut(&address) else {
                break;
            };
            if !v.playing {
                break;
            }
            let step = f64::from(v.rate) / f64::from(RATE);
            match v.advance(GRANULARITY, step, m) {
                None => {
                    v.mix(out, step);
                    break;
                }
                Some(Event::Finished) => {
                    if trace() {
                        eprintln!("[snd] {address:#x} ended (stream {})", v.stream.is_some());
                    }
                    v.mix(out, step);
                    v.playing = false;
                    v.generation = v.generation.wrapping_add(1);
                    drop(x);
                    w32(m, address + V_STATE, 0);
                    break;
                }
                Some(Event::Refill { buffer }) => {
                    let (generation, b) = (v.generation, v.buffers[buffer]);
                    drop(x);
                    refill(c, m, address, b);
                    if mixer()
                        .voices
                        .get(&address)
                        .is_none_or(|v| v.generation != generation)
                    {
                        break;
                    }
                }
            }
        }
    }
}

/// The engine's stream callback: under the voice's mutex, if it still plays a stream, set its
/// volume again and have the stream's fill function refill the buffer just played.
fn refill(c: &mut Cpu, m: &mut GuestMemory, voice: u32, b: Buffer) {
    lock(c, m, voice);
    let stream = r32(m, voice + V_STREAM);
    if m.read_u8(voice + V_PLAYING).unwrap_or(0) != 0 && stream != 0 {
        let fill = r32(m, stream + S_FILL);
        if fill != 0 {
            apply_volume(m, voice);
            let user = r32(m, stream + S_USER);
            call(c, m, fill, &[b.data, b.bytes, user]);
        }
    }
    unlock(c, m, voice);
}

/// HEVAG decoder instrumentation (see `hevag`): samples decoded outside the i16 range, and
/// frames whose coefficient index fell back to the zero predictor. Both stay 0 for well-formed
/// streams; a burst that correlates with them is a decode problem, not a loud mix.

/// Mix updates handed to the device since the sound thread started (for limiter trace times).
static QUANTUMS: AtomicU64 = AtomicU64::new(0);

// The limiter's gain at the end of the last update it touched (the sound thread only).
thread_local! {
    static LIMITER_GAIN: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
}

/// Scale one mixed update so its peak stays under full scale: fast attack (with a per-sample
/// ceiling guard) and smooth ~150 ms release so loud treble passages never pump or crackle.
fn limit(samples: &mut [[f32; 2]], peak: f32) -> f32 {
    let needed = if peak > 1.0 && peak.is_finite() {
        0.999 / peak
    } else {
        1.0
    };
    let prev = LIMITER_GAIN.with(|g| g.get());
    let target = if needed < prev {
        needed
    } else {
        let dt = samples.len().max(1) as f32 / RATE as f32;
        let coeff = 1.0 - (-dt / 0.150).exp();
        let next = prev + (1.0 - prev) * coeff;
        let next = next.min(needed);
        if 1.0 - next < 1e-4 { 1.0 } else { next }
    };
    if prev == 1.0 && target == 1.0 {
        return 1.0;
    }
    let attack = target < prev;
    let n = samples.len().max(1) as f32;
    for (i, s) in samples.iter_mut().enumerate() {
        let t = if attack {
            ((i + 1) as f32 / 16.0).min(1.0)
        } else {
            (i + 1) as f32 / n
        };
        let mut g = prev + (target - prev) * t;
        // Guard against hard-clipping spikes that land inside the attack ramp.
        let sample_peak = s[0].abs().max(s[1].abs());
        if sample_peak.is_finite() && sample_peak * g > 0.999 {
            g = 0.999 / sample_peak;
        }
        s[0] *= g;
        s[1] *= g;
    }
    LIMITER_GAIN.with(|g| g.set(target));
    target
}

/// Hand an update to the device, and wait for it as the device's clock says. `pcm` is the
/// sound thread's reusable conversion buffer.
fn output(samples: &mut [[f32; 2]], pcm: &mut Vec<i16>) {
    QUANTUMS.fetch_add(1, Ordering::Relaxed);
    let mut x = mixer();
    let audible = is_audible();
    let device = if audible { x.output.clone() } else { None };
    let Some(out) = device else {
        // Silent (or in the background): keep the mix's real-time pace without touching the
        // sound device, whose callback may be stopped while the app is suspended.
        let now = Instant::now();
        let due = x.until.unwrap_or(now).max(now);
        x.until =
            Some(due + Duration::from_micros(GRANULARITY as u64 * 1_000_000 / u64::from(RATE)));
        drop(x);
        std::thread::sleep(due - now);
        return;
    };
    let peak = samples
        .iter()
        .flat_map(|f| [f[0].abs(), f[1].abs()])
        .fold(0.0f32, f32::max);
    if trace() && peak > 1.0 {
        let mut voices: Vec<(f32, u32, f32, f32, bool, bool)> = x
            .voices
            .iter()
            .filter(|(_, v)| v.playing)
            .map(|(a, v)| (v.last_peak, *a, v.volume, v.rate, v.adpcm, v.stream.is_some()))
            .collect();
        voices.sort_by(|a, b| b.0.total_cmp(&a.0));
        let top: Vec<String> = voices
            .iter()
            .take(3)
            .map(|(p, a, vol, rate, adpcm, stream)| {
                format!("{a:#x} peak {p:.2} vol {vol:.2} {rate:.0}Hz adpcm {adpcm} stream {stream}")
            })
            .collect();
        eprintln!(
            "[snd] limiter t={:.2}s peak {peak:.2} | {} | hevag over {} idx128 {}",
            QUANTUMS.load(Ordering::Relaxed) as f64 * GRANULARITY as f64 / RATE as f64,
            top.join("; "),
            HEVAG_OVER.load(Ordering::Relaxed),
            HEVAG_IDX128.load(Ordering::Relaxed),
        );
    }
    limit(samples, peak);
    mix_f32_to_i16(samples, pcm);
    // The lock is not held while waiting: the game's threads start and stop voices meanwhile.
    drop(x);
    mix_mod_audio(pcm, 2);
    out.push(pcm);
    // Keep two hardware periods queued (about 4 ms on the direct ALSA path): enough slack that
    // the device never runs dry, low enough that input and picture stay in step with the sound.
    let target = (out.cycle() * 2).max(128).max(GRANULARITY);
    out.wait_until_queued(target, Duration::from_millis(500));
}

// ---- voices --------------------------------------------------------------------------------------

/// `Voice::applyVolume(this)` (`0x8138c1aa`): the routed voice plays at `+0x38`; `+0x3c` says how
/// many channels it has, and a mono voice goes to both sides (as the decoder already does).
fn apply_volume(m: &GuestMemory, voice: u32) {
    if r32(m, voice + V_PATCH) == 0 {
        return;
    }
    let volume = f32::from_bits(r32(m, voice + V_VOLUME));
    let mut x = mixer();
    let v = x.voices.entry(voice).or_default();
    let next = if volume.is_finite() {
        volume.max(0.0)
    } else {
        0.0
    };
    if trace() && next != v.volume {
        eprintln!("[snd] {voice:#x} volume {:.3} → {next:.3}", v.volume);
    }
    v.volume = next;
}

/// `Voice::stop(this)` (`0x8138c2de`): silence and end the voice, free what it played from.
fn stop(c: &mut Cpu, m: &mut GuestMemory, voice: u32) {
    if trace() && mixer().voices.get(&voice).is_some_and(|v| v.playing) {
        eprintln!("[snd] {voice:#x} durdur");
    }
    {
        let mut x = mixer();
        let v = x.voices.entry(voice).or_default();
        v.volume = 0.0;
        v.stop();
    }
    if r32(m, voice + V_HANDLE) != 0 {
        let _ = m.write_u8(voice + V_PLAYING, 0);
        w32(m, voice + V_STATE, 0);
    }
    let copy = r32(m, voice + V_COPY);
    if copy != 0 {
        call(c, m, FREE, &[copy]);
        w32(m, voice + V_COPY, 0);
    }
    let stream = r32(m, voice + V_STREAM);
    if stream != 0 {
        for f in [S_FILL, S_USER, S_SIZE] {
            w32(m, stream + f, 0);
        }
        for i in 0..2 {
            let b = r32(m, stream + S_BUFFERS + 4 * i);
            if b != 0 {
                call(c, m, FREE, &[b]);
                w32(m, stream + S_BUFFERS + 4 * i, 0);
            }
        }
        let delete = r32(m, r32(m, stream) + 4);
        call(c, m, delete, &[stream]);
        w32(m, voice + V_STREAM, 0);
    }
}

/// What a failed play leaves: volume and channels 0, stopped.
fn reset(c: &mut Cpu, m: &mut GuestMemory, voice: u32) {
    lock(c, m, voice);
    w32(m, voice + V_VOLUME, 0);
    apply_volume(m, voice);
    w32(m, voice + V_CHANNELS, 0);
    apply_volume(m, voice);
    stop(c, m, voice);
    unlock(c, m, voice);
}

/// The buffers of a sound played from memory: once (`start == end`), looped whole (`start == 0`),
/// or an intro up to `start` and a loop from `start` to `end`.
fn pcm_buffers(data: u32, size: u32, start: u32, end: u32) -> [Buffer; 2] {
    let (mut lo, mut hi) = (start.min(size), end.min(size));
    if hi < lo {
        std::mem::swap(&mut lo, &mut hi);
    }
    let none = Buffer::default();
    if lo == hi {
        [
            Buffer {
                data,
                bytes: size,
                loops: 0,
                next: -1,
            },
            none,
        ]
    } else if lo == 0 {
        [
            Buffer {
                data,
                bytes: hi,
                loops: -1,
                next: -1,
            },
            none,
        ]
    } else {
        [
            Buffer {
                data,
                bytes: lo,
                loops: 0,
                next: 1,
            },
            Buffer {
                data: data + lo,
                bytes: hi - lo,
                loops: -1,
                next: -1,
            },
        ]
    }
}

/// `Voice::play(this, data, size, channels, rate, copy, loopStart, loopEnd, adpcm)` (`0x8138c3b2`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138c3b2(c: &mut Cpu, m: &mut GuestMemory) {
    let (voice, data, size, channels) = (c.r[0], c.r[1], c.r[2], c.r[3]);
    let rate = stack_arg(c, m, 0);
    let copy = stack_arg(c, m, 1) & 0xff != 0;
    let (start, end) = (stack_arg(c, m, 2), stack_arg(c, m, 3));
    let adpcm = stack_arg(c, m, 4) & 0xff != 0;
    lock(c, m, voice);
    stop(c, m, voice);
    let mut ok = false;
    'play: {
        if data == 0 || size == 0 || !(1..=2).contains(&channels) || rate == 0 {
            break 'play;
        }
        let mut from = data;
        if copy {
            let buffer = call(c, m, ALLOC, &[size, 0]);
            w32(m, voice + V_COPY, buffer);
            if buffer == 0 {
                break 'play;
            }
            let _ = m.copy_within(data, buffer, size);
            from = buffer;
        }
        w32(m, voice + V_CHANNELS, channels);
        apply_volume(m, voice);
        mixer().voices.entry(voice).or_default().start(
            pcm_buffers(from, size, start, end),
            rate as f32,
            channels as usize,
            adpcm,
        );
        let _ = m.write_u8(voice + V_PLAYING, 1);
        w32(m, voice + V_STATE, 1);
        if trace() {
            eprintln!(
                "[snd] {voice:#x} play {data:#x} {size} B, {channels} channels, {rate} Hz, adpcm {adpcm}, loop {start}..{end}, copy {copy}"
            );
        }
        ok = true;
    }
    unlock(c, m, voice);
    if !ok {
        reset(c, m, voice);
    }
    c.r[0] = u32::from(ok);
}

/// `Voice::playStream(this, fill, user, bufferSize, channels, rate, adpcm)` (`0x8138c66e`): two
/// buffers in turn, each filled by `fill(buffer, size, user)` before it plays.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138c66e(c: &mut Cpu, m: &mut GuestMemory) {
    let (voice, fill, user, size) = (c.r[0], c.r[1], c.r[2], c.r[3]);
    let channels = stack_arg(c, m, 0);
    let rate = stack_arg(c, m, 1);
    let adpcm = stack_arg(c, m, 2) & 0xff != 0;
    lock(c, m, voice);
    stop(c, m, voice);
    let mut ok = false;
    'play: {
        if fill == 0 || size == 0 || !(1..=2).contains(&channels) || rate == 0 {
            break 'play;
        }
        let stream = call(c, m, NEW, &[0x18]);
        if stream != 0 {
            w32(m, stream, STREAM_VTABLE);
            for f in (4..0x18).step_by(4) {
                w32(m, stream + f, 0);
            }
        }
        w32(m, voice + V_STREAM, stream);
        if stream == 0 || call(c, m, STREAM_INIT, &[stream, fill, user, size]) == 0 {
            break 'play;
        }
        w32(m, voice + V_CHANNELS, channels);
        apply_volume(m, voice);
        let _ = m.write_u8(voice + V_PLAYING, 1);
        let bytes = r32(m, stream + S_SIZE);
        let buffers: [Buffer; 2] = std::array::from_fn(|i| Buffer {
            data: r32(m, stream + S_BUFFERS + 4 * i as u32),
            bytes,
            loops: 0,
            next: (1 - i) as i16,
        });
        for b in buffers {
            call(c, m, fill, &[b.data, b.bytes, user]);
        }
        let mut x = mixer();
        let v = x.voices.entry(voice).or_default();
        v.start(buffers, rate as f32, channels as usize, adpcm);
        v.stream = Some((fill, user));
        drop(x);
        w32(m, voice + V_STATE, 1);
        if trace() {
            eprintln!(
                "[snd] {voice:#x} stream {fill:#x}({user:#x}) {bytes} B, {channels} channels, {rate} Hz, adpcm {adpcm}"
            );
        }
        ok = true;
    }
    unlock(c, m, voice);
    if !ok {
        reset(c, m, voice);
    }
    c.r[0] = u32::from(ok);
}

/// `Voice::applyVolume(this)` (`0x8138c1aa`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138c1aa(c: &mut Cpu, m: &mut GuestMemory) {
    apply_volume(m, c.r[0]);
}

/// `Voice::stop(this)` (`0x8138c2de`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138c2de(c: &mut Cpu, m: &mut GuestMemory) {
    let voice = c.r[0];
    stop(c, m, voice);
}

/// `Voice::unroute(this)` (`0x8138c9c4`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138c9c4(c: &mut Cpu, m: &mut GuestMemory) {
    unroute(m, c.r[0]);
}

fn unroute(m: &mut GuestMemory, voice: u32) {
    if r32(m, voice + V_PATCH) != 0 {
        mixer().voices.entry(voice).or_default().routed = false;
        w32(m, voice + V_PATCH, 0);
    }
}

/// `Voice::route(this, destination)` (`0x8138c9d6`): to the master, at volume 0; true if made.
/// An existing route is removed instead (and false returned), as the engine did.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138c9d6(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = u32::from(route(m, c.r[0], c.r[1]));
}

fn route(m: &mut GuestMemory, voice: u32, destination: u32) -> bool {
    let handle = r32(m, voice + V_HANDLE);
    if destination == 0 || destination == handle || r32(m, voice + V_PATCH) != 0 {
        unroute(m, voice);
        return false;
    }
    // The routing setup the engine keeps: source, output 0, any sub-output, destination, input 0.
    for (i, w) in [handle, 0, u32::MAX, destination, 0]
        .into_iter()
        .enumerate()
    {
        w32(m, voice + V_ROUTE + 4 * i as u32, w);
    }
    w32(m, voice + V_PATCH, voice | 1);
    mixer().voices.entry(voice).or_default().routed = true;
    w32(m, voice + V_VOLUME, 0);
    apply_volume(m, voice);
    true
}

/// `Voice::isPlaying(this)` (`0x8138caec`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138caec(c: &mut Cpu, m: &mut GuestMemory) {
    let voice = c.r[0];
    lock(c, m, voice);
    let playing = mixer().voices.get(&voice).is_some_and(|v| v.playing);
    w32(m, voice + V_STATE, u32::from(playing));
    unlock(c, m, voice);
    c.r[0] = u32::from(playing);
}

// ---- racks ---------------------------------------------------------------------------------------

/// `Rack::init(this, system, params)` (`0x8138d788`): the parameters are kept, and the rack's
/// voices made (the engine's own class) and registered with the mixer.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138d788(c: &mut Cpu, m: &mut GuestMemory) {
    let (rack, system, params) = (c.r[0], c.r[1], c.r[2]);
    c.r[0] = u32::from(rack_init(c, m, rack, system, params));
}

fn rack_init(c: &mut Cpu, m: &mut GuestMemory, rack: u32, system: u32, params: u32) -> bool {
    if system != 0 && params != 0 {
        for i in 0..6 {
            let w = r32(m, params + 4 * i);
            w32(m, rack + 4 + 4 * i, w);
        }
        w32(m, rack + R_MEMORY, 0);
        w32(m, rack + R_MEMORY + 4, 0);
        w32(m, rack + R_HANDLE, rack);
        let count = r32(m, rack + R_COUNT);
        let array = call(c, m, NEW, &[count * VOICE_SIZE + 8]);
        if array != 0 {
            w32(m, array, VOICE_SIZE);
            w32(m, array + 4, count);
            for i in 0..count {
                call(c, m, VOICE_CONSTRUCT, &[array + 8 + i * VOICE_SIZE]);
            }
            let voices = array + 8;
            w32(m, rack + R_VOICES, voices);
            let mut x = mixer();
            for i in 0..count {
                let voice = voices + i * VOICE_SIZE;
                w32(m, voice + V_HANDLE, voice);
                x.voices.insert(voice, Voice::default());
            }
            return true;
        }
    }
    rack_release(c, m, rack);
    false
}

/// What the three rack destructors share: voices ended and destroyed, then freed.
fn rack_release(c: &mut Cpu, m: &mut GuestMemory, rack: u32) {
    let voices = r32(m, rack + R_VOICES);
    if voices != 0 {
        let count = r32(m, rack + R_COUNT);
        for i in 0..count {
            call(c, m, VOICE_DESTROY, &[voices + i * VOICE_SIZE]);
        }
        let size = r32(m, voices - 8);
        let made = r32(m, voices - 4);
        let destroy = r32(m, r32(m, voices));
        for i in (0..made).rev() {
            call(c, m, destroy, &[voices + i * size]);
        }
        call(c, m, FREE, &[voices - 8]);
        w32(m, rack + R_VOICES, 0);
        let mut x = mixer();
        for i in 0..made {
            x.voices.remove(&(voices + i * size));
        }
    }
    w32(m, rack + R_HANDLE, 0);
    let memory = r32(m, rack + R_MEMORY);
    if memory != 0 {
        call(c, m, FREE, &[memory]);
        w32(m, rack + R_MEMORY, 0);
        w32(m, rack + R_MEMORY + 4, 0);
    }
}

/// `Rack::release(this)` (`0x8138d574`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138d574(c: &mut Cpu, m: &mut GuestMemory) {
    let rack = c.r[0];
    rack_release(c, m, rack);
}

/// `Rack::~Rack(this)` (`0x8138d60e`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138d60e(c: &mut Cpu, m: &mut GuestMemory) {
    let rack = c.r[0];
    w32(m, rack, RACK_VTABLE);
    rack_release(c, m, rack);
    w32(m, rack, BASE_VTABLE);
    c.r[0] = rack;
}

/// The deleting `Rack::~Rack(this)` (`0x8138d6c8`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138d6c8(c: &mut Cpu, m: &mut GuestMemory) {
    let rack = c.r[0];
    w32(m, rack, RACK_VTABLE);
    rack_release(c, m, rack);
    w32(m, rack, BASE_VTABLE);
    call(c, m, FREE, &[rack]);
}

// ---- the system ----------------------------------------------------------------------------------

/// `Output::init(this, system, portType, granularity, rate, voices)` (`0x8138e0a4`): the master
/// rack (one voice, which every voice is routed to) and the host's sound device.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138e0a4(c: &mut Cpu, m: &mut GuestMemory) {
    let (out, system) = (c.r[0], c.r[1]);
    let rate = stack_arg(c, m, 0);
    let voices = stack_arg(c, m, 1);
    c.r[0] = 0;
    if voices == 0 {
        return;
    }
    let rack = call(c, m, NEW, &[RACK_SIZE]);
    if rack != 0 {
        call(c, m, RACK_CONSTRUCT, &[rack]);
    }
    w32(m, out + O_RACK, rack);
    if rack == 0 {
        return;
    }
    // Rack parameters on the guest stack: master, one voice, stereo, `voices` inputs.
    let params = (c.r[13] - 0x40) & !7;
    for (i, w) in [MASTER, 1, 2, voices, 0, 0].into_iter().enumerate() {
        w32(m, params + 4 * i as u32, w);
    }
    let sp = c.r[13];
    c.r[13] = params - 8;
    let made = rack_init(c, m, rack, system, params);
    c.r[13] = sp;
    if !made {
        output_release(c, m, out);
        return;
    }
    let master = r32(m, rack + R_VOICES);
    w32(
        m,
        out + O_MASTER,
        if master != 0 {
            r32(m, master + V_HANDLE)
        } else {
            0
        },
    );
    let audible = is_audible();
    let device = audible
        .then(|| divax_audio::Output::open(rate.max(1), 2))
        .flatten();
    if audible && device.is_none() {
        eprintln!("[audio] no sound device: continuing silently");
    }
    {
        let mut x = mixer();
        x.output = device.map(std::sync::Arc::new);
        x.until = None;
    }
    w32(m, out + O_PORT, 1);
    c.r[0] = 1;
}

fn output_release(c: &mut Cpu, m: &mut GuestMemory, out: u32) {
    if r32(m, out + O_PORT) as i32 > 0 {
        mixer().output = None;
        w32(m, out + O_PORT, u32::MAX);
    }
    let rack = r32(m, out + O_RACK);
    if rack != 0 {
        rack_release(c, m, rack);
        let delete = r32(m, r32(m, rack) + 4);
        call(c, m, delete, &[rack]);
        w32(m, out + O_RACK, 0);
    }
    for i in 0..2 {
        let b = r32(m, out + O_BUFFERS + 4 * i);
        if b != 0 {
            call(c, m, FREE, &[b]);
            w32(m, out + O_BUFFERS + 4 * i, 0);
        }
    }
    w32(m, out + O_BYTES, 0);
}

/// `Output::release(this)` (`0x8138e04e`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138e04e(c: &mut Cpu, m: &mut GuestMemory) {
    let out = c.r[0];
    output_release(c, m, out);
}

/// `SoundSystem::init(this, voices0, voices1, threadParams)` (`0x8138dc5e`): the output, two racks
/// of voices routed to the master, and the sound thread.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138dc5e(c: &mut Cpu, m: &mut GuestMemory) {
    let (system, first, second, thread) = (c.r[0], c.r[1], c.r[2], c.r[3]);
    let voices = first + second;
    for (at, w) in [
        (0x4, 3),
        (0x8, voices + 1),
        (0xc, GRANULARITY as u32),
        (0x10, RATE),
        (0x14, voices * 10 + 1),
    ] {
        w32(m, system + at, w);
    }
    w32(m, system + 0x18, 0);
    w32(m, system + 0x1c, 0);
    w32(m, system + SYS_HANDLE, SYSTEM);
    let out = r32(m, system + SYS_OUTPUT);
    let sp = c.r[13];
    // Arguments past the fourth, and the racks' parameters, below the caller's stack.
    let frame = (sp - 0x80) & !7;
    c.r[13] = frame;
    let ok = 'init: {
        let made = call(
            c,
            m,
            0x8138_e0a4,
            &[out, SYSTEM, 0, GRANULARITY as u32, RATE, voices],
        );
        let master = if made != 0 { r32(m, out + O_MASTER) } else { 0 };
        let racks = r32(m, system + SYS_RACKS);
        for (i, count) in [first, second].into_iter().enumerate() {
            if count == 0 {
                continue;
            }
            let rack = racks + RACK_SIZE * i as u32;
            let params = frame + 0x40;
            for (j, w) in [PLAYER, count, 2, 0, 1, 0].into_iter().enumerate() {
                w32(m, params + 4 * j as u32, w);
            }
            if !rack_init(c, m, rack, SYSTEM, params) || master == 0 {
                continue;
            }
            let array = r32(m, rack + R_VOICES);
            for j in 0..r32(m, rack + R_COUNT) {
                route(m, array + j * VOICE_SIZE, master);
            }
        }
        let _ = m.write_u8(system + SYS_QUIT, 0);
        let (priority, stack, affinity) = (r32(m, thread), r32(m, thread + 4), r32(m, thread + 8));
        let id = call(
            c,
            m,
            CREATE_THREAD,
            &[THREAD_NAME, THREAD_ENTRY, priority, stack, 0, affinity, 0],
        );
        w32(m, system + SYS_THREAD, id);
        if (id as i32) < 0 {
            break 'init false;
        }
        let argument = frame + 0x60;
        w32(m, argument, system);
        (call(c, m, START_THREAD, &[id, 4, argument]) as i32) >= 0
    };
    c.r[13] = sp;
    if !ok {
        system_release(c, m, system);
    }
    c.r[0] = u32::from(ok);
}

fn system_release(c: &mut Cpu, m: &mut GuestMemory, system: u32) {
    let thread = r32(m, system + SYS_THREAD);
    if (thread as i32) > 0 {
        let _ = m.write_u8(system + SYS_QUIT, 1);
        call(c, m, WAIT_THREAD_END, &[thread, 0, 0]);
        call(c, m, DELETE_THREAD, &[thread]);
        w32(m, system + SYS_THREAD, 0);
    }
    let _ = m.write_u8(system + SYS_QUIT, 0);
    let racks = r32(m, system + SYS_RACKS);
    if racks != 0 {
        for i in 0..2 {
            let rack = racks + RACK_SIZE * i;
            if r32(m, rack + R_HANDLE) != 0 {
                let voices = r32(m, rack + R_VOICES);
                if voices != 0 {
                    for j in 0..r32(m, rack + R_COUNT) {
                        unroute(m, voices + j * VOICE_SIZE);
                    }
                }
            }
            rack_release(c, m, rack);
        }
    }
    let out = r32(m, system + SYS_OUTPUT);
    if out != 0 {
        output_release(c, m, out);
    }
    w32(m, system + SYS_HANDLE, 0);
    let memory = r32(m, system + 0x18);
    if memory != 0 {
        call(c, m, FREE, &[memory]);
        w32(m, system + 0x18, 0);
    }
    w32(m, system + 0x1c, 0);
}

/// `SoundSystem::release(this)` (`0x8138dadc`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138dadc(c: &mut Cpu, m: &mut GuestMemory) {
    let system = c.r[0];
    system_release(c, m, system);
}

/// The sound thread (`0x8138de8a`, argument: the system): mix an update, give it to the device,
/// until asked to quit.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(all(feature = "game-divax", snd_mixer), unsafe(no_mangle))]
pub unsafe fn g_8138de8a(c: &mut Cpu, m: &mut GuestMemory) {
    let system = if c.r[1] != 0 { r32(m, c.r[1]) } else { 0 };
    if system == 0 {
        c.r[0] = 0;
        return;
    }
    // Real time, as Core Audio's own threads: an update every 2.67 ms, a fraction of a millisecond
    // of work, done well within the few milliseconds that are queued ahead.
    let quantum = Duration::from_micros(GRANULARITY as u64 * 1_000_000 / u64::from(RATE));
    divax_audio::realtime_thread(quantum, quantum / 4, quantum / 2);
    let traced = divax_audio::trace::on();
    // Reused every quantum: the mix and its i16 conversion allocate nothing in steady state.
    let mut mixed = Vec::new();
    let mut pcm = Vec::new();
    let mut playing = Vec::new();
    loop {
        if m.read_u8(system + SYS_QUIT).unwrap_or(0) != 0 {
            let _ = m.write_u8(system + SYS_QUIT, 0);
            break;
        }
        let started = traced.then(Instant::now);
        update(c, m, &mut mixed, &mut playing);
        if let Some(started) = started {
            divax_audio::trace::worked(started.elapsed().as_micros() as u64);
        }
        output(&mut mixed, &mut pcm);
    }
    let out = r32(m, system + SYS_OUTPUT);
    if out != 0 {
        w32(m, out + O_MASTER, 0);
    }
    c.r[0] = 0;
}

/// The engine entry points this module replaces. Two NGS callbacks (`0x8138c184`, `0x8138c242`)
/// and the old output step (`0x8138e1fe`, `0x8138e244`) are no longer reached: the sound thread
/// above does their work.
pub static ENGINE: &[(u32, GuestFn)] = &[
    (0x8138_c1aa, g_8138c1aa),
    (0x8138_c2de, g_8138c2de),
    (0x8138_c3b2, g_8138c3b2),
    (0x8138_c66e, g_8138c66e),
    (0x8138_c9c4, g_8138c9c4),
    (0x8138_c9d6, g_8138c9d6),
    (0x8138_caec, g_8138caec),
    (0x8138_d574, g_8138d574),
    (0x8138_d60e, g_8138d60e),
    (0x8138_d6c8, g_8138d6c8),
    (0x8138_d788, g_8138d788),
    (0x8138_dadc, g_8138dadc),
    (0x8138_dc5e, g_8138dc5e),
    (0x8138_de8a, g_8138de8a),
    (0x8138_e04e, g_8138e04e),
    (0x8138_e0a4, g_8138e0a4),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sound_plays_once_loops_whole_or_loops_after_an_intro() {
        let once = pcm_buffers(0x1000, 400, 0, 0);
        assert_eq!((once[0].bytes, once[0].loops, once[0].next), (400, 0, -1));
        let whole = pcm_buffers(0x1000, 400, 0, 300);
        assert_eq!((whole[0].bytes, whole[0].loops), (300, -1));
        let intro = pcm_buffers(0x1000, 400, 500, 100);
        assert_eq!((intro[0].bytes, intro[0].next), (100, 1));
        assert_eq!(
            (intro[1].data, intro[1].bytes, intro[1].loops),
            (0x1064, 300, -1)
        );
    }

    fn memory_with(samples: &[i16]) -> GuestMemory {
        let mut m = GuestMemory::new(1 << 16).unwrap();
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        m.write_bytes(0x1000, &bytes).unwrap();
        m
    }

    #[test]
    #[ignore]
    fn bench_mixer_cost() {
        use std::time::Instant;
        // One second of stereo at 48 kHz through 16 voices, through `Voice::mix` as the mixer
        // runs it: the voices' frames are refilled each update (as `advance` decodes them) and
        // the mixed result converted, once.
        let voices = 16;
        let out_frames = 512;
        let updates = 48_000 / out_frames;
        let sources: Vec<Vec<[f32; 2]>> = (0..voices)
            .map(|v| (0..out_frames + 1).map(|i| [((i + v) % 64) as f32 / 64.0, 0.5]).collect())
            .collect();
        let mut mixers: Vec<Voice> = (0..voices)
            .map(|_| Voice {
                routed: true,
                volume: 0.25,
                rate: 48_000.0,
                ..Voice::default()
            })
            .collect();
        let mut pcm = Vec::new();
        let start = Instant::now();
        let mut sum = 0.0f32;
        for _ in 0..updates {
            let mut out = [[0.0f32; 2]; 512];
            for (v, mixer) in mixers.iter_mut().enumerate() {
                mixer.frames.clear();
                mixer.frames.extend_from_slice(&sources[v]);
                mixer.at = 0.0;
                mixer.mix(&mut out, 1.0);
            }
            sum += out[0][0];
            mix_f32_to_i16(&out, &mut pcm);
            sum += pcm[0] as f32;
        }
        eprintln!("mixer: 1 s of audio through {voices} voices took {:?} (sum {sum})", start.elapsed());
    }

    #[test]
    fn a_voice_resamples_mixes_at_its_volume_and_finishes() {
        let m = memory_with(&[16384; 100]);
        let mut v = Voice {
            routed: true,
            volume: 0.5,
            ..Voice::default()
        };
        v.start(pcm_buffers(0x1000, 200, 0, 0), 24_000.0, 1, false);
        let mut out = vec![[0.0f32; 2]; 64];
        assert!(v.advance(64, 0.5, &m).is_none());
        v.mix(&mut out, 0.5);
        assert!(
            out.iter()
                .all(|f| (f[0] - 0.25).abs() < 1e-6 && f[0] == f[1])
        );
        // 100 source frames at half speed: about 200 out, then the end.
        let mut rest = vec![[0.0f32; 2]; 512];
        assert!(matches!(v.advance(512, 0.5, &m), Some(Event::Finished)));
        v.mix(&mut rest, 0.5);
        assert!(rest[100][0] > 0.2 && rest[200][0] == 0.0);
    }

    #[test]
    fn a_stream_asks_for_the_buffer_it_just_played() {
        let m = memory_with(&[1000; 64]);
        let mut v = Voice {
            routed: true,
            volume: 1.0,
            ..Voice::default()
        };
        let b = |data| Buffer {
            data,
            bytes: 64,
            loops: 0,
            next: 0,
        };
        v.start(
            [
                Buffer {
                    next: 1,
                    ..b(0x1000)
                },
                b(0x1040),
            ],
            48_000.0,
            2,
            false,
        );
        v.stream = Some((0x2001, 7));
        // 16 stereo frames per buffer: asking for 40 crosses into the second, then back.
        assert!(matches!(
            v.advance(40, 1.0, &m),
            Some(Event::Refill { buffer: 0 })
        ));
        assert!(matches!(
            v.advance(40, 1.0, &m),
            Some(Event::Refill { buffer: 1 })
        ));
        assert!(v.advance(40, 1.0, &m).is_none());
        assert_eq!(v.current, 0);
    }

    #[test]
    fn limiter_scales_a_burst_under_full_scale_and_recovers() {
        LIMITER_GAIN.with(|g| g.set(1.0));
        let mut samples = vec![[0.0f32; 2]; 128];
        samples[100] = [2.0, -2.0];
        let mut g = limit(&mut samples, 2.0);
        assert!(g < 0.5, "gain {g}");
        assert!(samples[100][0].abs() <= 1.0, "peak {}", samples[100][0]);
        // Recovery ramps smoothly over ~150 ms instead of pumping back in 2.67 ms.
        let mut quiet = vec![[0.5f32; 2]; 128];
        let g1 = limit(&mut quiet, 0.5);
        assert!(g1 > g && g1 < 0.6, "smooth release first step {g} -> {g1}");
        assert!(
            quiet[0][0] > 0.2 && quiet[0][0] < 0.5,
            "first recovered frame {}",
            quiet[0][0]
        );
        g = g1;
        for _ in 0..600 {
            quiet.fill([0.5, 0.5]);
            g = limit(&mut quiet, 0.5);
        }
        assert_eq!(g, 1.0);
    }

    #[test]
    fn a_silent_hevag_frame_decodes_to_silence_and_a_flat_one_to_its_value() {
        let mut v = Voice {
            channels: 1,
            adpcm: true,
            ..Voice::default()
        };
        let mut frame = [0u8; 16];
        frame[1] = 7; // flags: silent
        v.decode(&frame[..10]);
        assert!(v.frames.is_empty(), "half a frame waits for the rest");
        v.decode(&frame[10..]);
        assert_eq!(v.frames.len(), 28);
        assert!(v.frames.iter().all(|f| f[0] == 0.0));
    }


}
