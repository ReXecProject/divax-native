//! Generic PS Vita `sceAudioOut*` and `sceNgs*` (Next Generation Sound) HLE.
//!
//! Used by games resolved via [`crate::imports`] (such as Project DIVA F 2nd) so they mix PCM and
//! HEVAG ADPCM voices through `sceNgsSystemUpdate` + `MasterBuss` and play them on the host audio
//! device via [`divax_audio::Output`].

use crate::dsp::{hevag, mix_f32_to_i16};
use crate::{alloc_space, call, is_audible, mix_mod_audio, r32, w32, with_frame};
use divax_rt::{Cpu, GuestMemory};
use divax_rt::exec::FastMap;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const VOICE_DEF_TEMPLATE1: u32 = 0x5ce6_0001;
const VOICE_DEF_MASTER_BUSS: u32 = 0x5ce6_0002;

const DEFAULT_RATE: u32 = 48_000;
const DEFAULT_GRANULARITY: usize = 512;

/// Whether a music voice has been playing continuously for over two seconds, as of the
/// last `system_update`: the host's song signal for titles whose PV clock never queries
/// the refresh rate (F/F2nd). Short sound effects never reach the threshold; the song
/// BGM and its preview do. Read by the frame pacing (`divax-boot` devices) to run menus
/// at the native 60 FPS cadence and songs at the target rate.
///
/// The signal latches: at a song's start the preview voice ends and the BGM voice is
/// re-keyed, so no single voice is over the threshold for several seconds while the
/// song is already playing. Dropping to the menu cadence mid-song freezes the dance
/// (its timing was set up at the song rate), so once music is detected it stays
/// detected while any voice keeps playing, until ten seconds pass with no long voice.
static MUSIC_PLAYING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// When a long-running voice was last seen ([`divax_rt::system::process_micros`]).
static MUSIC_LAST_LONG_MICROS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether music (a long-running voice) is playing right now.
pub fn music_playing() -> bool {
    MUSIC_PLAYING.load(std::sync::atomic::Ordering::Relaxed)
}

/// `SceNgsPlayerParams` struct size in bytes.
const PLAYER_PARAMS_SIZE: u32 = 0x54;

// ── AudioOut ─────────────────────────────────────────────────────────────────────────────────────

struct AudioPort {
    len: usize,
    rate: u32,
    channels: usize,
    volume: [f32; 2],
    output: Option<Arc<divax_audio::Output>>,
    until: Option<Instant>,
}

#[derive(Default)]
struct AudioOutState {
    next_port: u32,
    ports: FastMap<u32, AudioPort>,
}

fn audio_out() -> MutexGuard<'static, AudioOutState> {
    static STATE: OnceLock<Mutex<AudioOutState>> = OnceLock::new();
    STATE
        .get_or_init(|| {
            Mutex::new(AudioOutState {
                next_port: 1,
                ports: FastMap::default(),
            })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub unsafe fn audio_out_open_port(c: &mut Cpu, _: &mut GuestMemory) {
    // sceAudioOutOpenPort(type, len, freq, mode)
    let len = (c.r[1] as usize).max(64);
    let freq = if c.r[2] == 0 { DEFAULT_RATE } else { c.r[2] };
    let channels = if c.r[3] == 0 { 1 } else { 2 };
    if std::env::var_os("DIVAX_TRACE_AUDIO").is_some() {
        eprintln!("[audio] direct PCM port open: {freq} Hz, {channels} channels, len {len}");
    }
    let output = if is_audible() {
        divax_audio::Output::open(freq, channels).map(Arc::new)
    } else {
        None
    };
    let mut state = audio_out();
    let port = state.next_port;
    state.next_port = state.next_port.wrapping_add(1).max(1);
    state.ports.insert(
        port,
        AudioPort {
            len,
            rate: freq,
            channels,
            volume: [1.0, 1.0],
            output,
            until: None,
        },
    );
    c.r[0] = port;
}

pub unsafe fn audio_out_release_port(c: &mut Cpu, _: &mut GuestMemory) {
    audio_out().ports.remove(&c.r[0]);
    c.r[0] = 0;
}

pub unsafe fn audio_out_set_volume(c: &mut Cpu, m: &mut GuestMemory) {
    // sceAudioOutSetVolume(port, flag, vol)
    let (port, flag, vol_ptr) = (c.r[0], c.r[1], c.r[2]);
    if vol_ptr != 0 {
        let l = (r32(m, vol_ptr) as i32 as f32 / 32768.0).clamp(0.0, 2.0);
        let r = (r32(m, vol_ptr + 4) as i32 as f32 / 32768.0).clamp(0.0, 2.0);
        if trace_on() {
            eprintln!("[ngs] AudioOut port {port:#x} volume flag {flag} -> [{l:.4} {r:.4}]");
        }
        if let Some(p) = audio_out().ports.get_mut(&port) {
            if flag & 1 != 0 {
                p.volume[0] = l;
            }
            if flag & 2 != 0 {
                p.volume[1] = r;
            }
            if let Some(out) = &p.output {
                out.set_volume(p.volume);
            }
        }
    }
    c.r[0] = 0;
}

pub unsafe fn audio_out_output(c: &mut Cpu, m: &mut GuestMemory) {
    // sceAudioOutOutput(port, buf)
    let (port, buf) = (c.r[0], c.r[1]);
    let (len, rate, channels, output, sleep_dur) = {
        let mut state = audio_out();
        let Some(p) = state.ports.get_mut(&port) else {
            drop(state);
            std::thread::sleep(Duration::from_millis(5));
            c.r[0] = 0;
            return;
        };
        let audible = is_audible() && p.output.is_some();
        let sleep_dur = if !audible {
            let now = Instant::now();
            let due = p.until.unwrap_or(now).max(now);
            let step = Duration::from_micros(p.len as u64 * 1_000_000 / u64::from(p.rate.max(1)));
            p.until = Some(due + step);
            Some(due.saturating_duration_since(now))
        } else {
            None
        };
        (
            p.len,
            p.rate,
            p.channels,
            if audible { p.output.clone() } else { None },
            sleep_dur,
        )
    };

    if let Some(out) = output {
        if buf != 0 {
            let sample_count = len * channels;
            let byte_count = (sample_count * 2) as u32;
            thread_local! {
                static PCM: std::cell::RefCell<Vec<i16>> = const { std::cell::RefCell::new(Vec::new()) };
            }
            PCM.with(|cell| {
                let mut pcm = cell.borrow_mut();
                pcm.clear();
                pcm.reserve(sample_count);
                if let Some(raw) = m.slice(buf, byte_count) {
                    for &[lo, hi] in raw.as_chunks::<2>().0 {
                        pcm.push(i16::from_le_bytes([lo, hi]));
                    }
                } else {
                    pcm.resize(sample_count, 0);
                }
                mix_mod_audio(&mut pcm, channels);
                // Push in hardware-cycle chunks, pacing between them: the ring stays near
                // two periods queued instead of a whole guest block ahead of the device.
                let target = (out.cycle() * 2).max(128);
                let chunk = (out.cycle().max(64) * channels).max(1);
                for part in pcm.chunks(chunk) {
                    out.push(part);
                    out.wait_until_queued(target, Duration::from_millis(500));
                }
            });
        } else {
            out.wait_until_queued(0, Duration::from_millis(100));
        }
    } else if let Some(dur) = sleep_dur
        && !dur.is_zero()
    {
        std::thread::sleep(dur);
    }
    c.r[0] = 0;
}

// ── NGS (Next Generation Sound) ──────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Default, PartialEq)]
struct NgsBuffer {
    data: u32,
    bytes: u32,
    loops: i16,
    next: i16,
}

#[derive(Clone, PartialEq)]
struct PlayerParams {
    buffers: [NgsBuffer; 4],
    rate: f32,
    scalar: f32,
    start_byte: u32,
    channels: usize,
    adpcm: bool,
    start_buffer: usize,
}

impl Default for PlayerParams {
    fn default() -> Self {
        Self {
            buffers: [NgsBuffer::default(); 4],
            rate: DEFAULT_RATE as f32,
            scalar: 1.0,
            start_byte: 0,
            channels: 2,
            adpcm: false,
            start_buffer: 0,
        }
    }
}

struct NgsVoice {
    rack: u32,
    is_master: bool,
    channels: usize,
    playing: bool,
    paused: bool,
    generation: u32,
    params_guest: u32,
    locked_is_player: bool,
    params: PlayerParams,
    callback: Option<(u32, u32)>,
    finished_cb: Option<(u32, u32)>,
    current: usize,
    position: u32,
    played: i32,
    samples_since_key_on: u64,
    bytes_since_key_on: u64,
    samples_total: u64,
    bytes_total: u64,
    history: [[i32; 4]; 2],
    partial: Vec<u8>,
    frames: Vec<[f32; 2]>,
    at: f64,
    /// Latest mixed stereo PCM output for `MasterBuss` voices.
    master_pcm: Vec<i16>,
}

impl NgsVoice {
    fn new(rack: u32, is_master: bool, channels: usize) -> Self {
        Self {
            rack,
            is_master,
            channels: channels.clamp(1, 2),
            playing: false,
            paused: false,
            generation: 0,
            params_guest: 0,
            locked_is_player: false,
            params: PlayerParams::default(),
            callback: None,
            finished_cb: None,
            current: 0,
            position: 0,
            played: 0,
            samples_since_key_on: 0,
            bytes_since_key_on: 0,
            samples_total: 0,
            bytes_total: 0,
            history: [[0; 4]; 2],
            partial: Vec::new(),
            frames: Vec::new(),
            at: 0.0,
            master_pcm: Vec::new(),
        }
    }

    fn start(&mut self) {
        self.playing = true;
        self.paused = false;
        self.generation = self.generation.wrapping_add(1);
        self.current = self.params.start_buffer.min(3);
        self.position = self.params.start_byte;
        self.played = 0;
        self.samples_since_key_on = 0;
        self.bytes_since_key_on = 0;
        self.history = [[0; 4]; 2];
        self.partial.clear();
        self.frames.clear();
        self.at = 0.0;
    }

    fn stop(&mut self) {
        self.playing = false;
        self.paused = false;
        self.generation = self.generation.wrapping_add(1);
        self.frames.clear();
        self.partial.clear();
    }

    fn ready(&self, step: f64) -> usize {
        let last = self.frames.len() as f64 - 1.0;
        if last <= self.at {
            0
        } else {
            ((last - self.at) / step).ceil() as usize
        }
    }

    fn decode(&mut self, bytes: &[u8]) {
        let channels = self.params.channels.clamp(1, 2);
        if !self.params.adpcm {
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

    fn advance(&mut self, need: usize, step: f64, m: &GuestMemory) -> Option<VoiceEvent> {
        while self.ready(step) < need {
            let b = self.params.buffers[self.current];
            if b.data == 0 || b.bytes == 0 {
                return Some(VoiceEvent::Finished);
            }
            if self.position >= b.bytes {
                self.position = 0;
                self.played += 1;
                if b.loops == -1 || self.played <= i32::from(b.loops) {
                    continue;
                }
                let prev = self.current;
                self.played = 0;
                let Ok(next) = usize::try_from(b.next) else {
                    return Some(VoiceEvent::Finished);
                };
                if next >= 4 || self.params.buffers[next].data == 0 {
                    return Some(VoiceEvent::Finished);
                }
                self.current = next;
                if self.callback.is_some() {
                    return Some(VoiceEvent::SwappedBuffer { prev });
                }
                continue;
            }
            let missing = need - self.ready(step);
            let frames = (missing as f64 * step).ceil() as usize + 2;
            let channels = self.params.channels.clamp(1, 2);
            let wanted = if self.params.adpcm {
                frames.div_ceil(28) * 16 * channels
            } else {
                frames * 2 * channels
            } as u32;
            let take = wanted.min(b.bytes - self.position);
            let at = b.data.wrapping_add(self.position);
            match m.slice(at, take) {
                Some(bytes) => self.decode(bytes),
                None => self.decode(&vec![0; take as usize]),
            }
            self.position += take;
            self.bytes_since_key_on += u64::from(take);
            self.bytes_total += u64::from(take);
        }
        None
    }

    fn mix(&mut self, out: &mut [[f32; 2]], step: f64, matrix: [f32; 4]) {
        // Matrix layout: [m00 (L->L), m01 (L->R), m10 (R->L), m11 (R->R)].
        let [m00, m01, m10, m11] = matrix;
        let mut mixed_frames = 0u64;
        for o in out.iter_mut() {
            let i = self.at as usize;
            let (Some(a), Some(b)) = (self.frames.get(i), self.frames.get(i + 1)) else {
                break;
            };
            let t = (self.at - i as f64) as f32;
            let l = a[0] + (b[0] - a[0]) * t;
            let r = a[1] + (b[1] - a[1]) * t;
            o[0] += l * m00 + r * m10;
            o[1] += l * m01 + r * m11;
            self.at += step;
            mixed_frames += 1;
        }
        self.samples_since_key_on += mixed_frames;
        self.samples_total += mixed_frames;
        let used = (self.at as usize).min(self.frames.len());
        self.frames.drain(..used);
        self.at -= used as f64;
    }
}

enum VoiceEvent {
    SwappedBuffer { prev: usize },
    Finished,
}

#[derive(Clone, Copy)]
struct NgsPatch {
    source_voice: u32,
    dest_voice: u32,
    matrix: [f32; 4],
}

struct NgsSystem {
    granularity: usize,
    sample_rate: u32,
}

struct NgsRack {
    voices: Vec<u32>,
}

struct NgsState {
    next_handle: u32,
    systems: FastMap<u32, NgsSystem>,
    racks: FastMap<u32, NgsRack>,
    voices: FastMap<u32, NgsVoice>,
    patches: FastMap<u32, NgsPatch>,
}

impl NgsState {
    fn alloc_handle(&mut self) -> u32 {
        let h = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1).max(0x100);
        h
    }
}

fn ngs() -> MutexGuard<'static, NgsState> {
    static STATE: OnceLock<Mutex<NgsState>> = OnceLock::new();
    STATE
        .get_or_init(|| {
            Mutex::new(NgsState {
                next_handle: 0x100,
                systems: FastMap::default(),
                racks: FastMap::default(),
                voices: FastMap::default(),
                patches: FastMap::default(),
            })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn parse_player_params(m: &GuestMemory, addr: u32) -> PlayerParams {
    let mut buffers = [NgsBuffer::default(); 4];
    for (i, slot) in buffers.iter_mut().enumerate() {
        let base = addr + 8 + 12 * i as u32;
        let loops_next = r32(m, base + 8);
        *slot = NgsBuffer {
            data: r32(m, base),
            bytes: r32(m, base + 4),
            loops: (loops_next & 0xffff) as i16,
            next: (loops_next >> 16) as i16,
        };
    }
    let rate = f32::from_bits(r32(m, addr + 0x38));
    let scalar = f32::from_bits(r32(m, addr + 0x3c));
    let start_byte = r32(m, addr + 0x48);
    let channels = m.read_u8(addr + 0x4c).unwrap_or(2) as usize;
    let kind = m.read_u8(addr + 0x4f).unwrap_or(0);
    let start_buffer = m.read_u8(addr + 0x50).unwrap_or(0) as usize;
    PlayerParams {
        buffers,
        rate: if rate.is_finite() && rate > 0.0 {
            rate
        } else {
            DEFAULT_RATE as f32
        },
        scalar: if scalar.is_finite() && scalar > 0.0 {
            scalar
        } else {
            1.0
        },
        start_byte,
        channels: channels.clamp(1, 2),
        adpcm: kind != 0,
        start_buffer: start_buffer.min(3),
    }
}

fn fire_callback(
    c: &mut Cpu,
    m: &mut GuestMemory,
    (func, user_data): (u32, u32),
    voice: u32,
    rack: u32,
    module: u32,
    cb_data: i32,
) {
    if func == 0 {
        return;
    }
    // SceNgsCallbackInfo (0x1c bytes):
    // +0x00 voiceHandle, +0x04 rackHandle, +0x08 moduleID, +0x0c nCallbackData,
    // +0x10 nCallbackData2, +0x14 pCallbackData, +0x18 pUserData
    with_frame(c, 0x20, |c, info| {
        w32(m, info, voice);
        w32(m, info + 4, rack);
        w32(m, info + 8, module);
        w32(m, info + 0xc, cb_data as u32);
        w32(m, info + 0x10, 0);
        w32(m, info + 0x14, 0);
        w32(m, info + 0x18, user_data);
        call(c, m, func, &[info]);
    });
}

// ── Public HLE entry points ──────────────────────────────────────────────────────────────────────

pub unsafe fn system_get_required_mem(c: &mut Cpu, m: &mut GuestMemory) {
    if c.r[1] != 0 {
        w32(m, c.r[1], 4096);
    }
    c.r[0] = 0;
}

pub unsafe fn rack_get_required_mem(c: &mut Cpu, m: &mut GuestMemory) {
    if c.r[2] != 0 {
        w32(m, c.r[2], 4096);
    }
    c.r[0] = 0;
}

pub unsafe fn system_init(c: &mut Cpu, m: &mut GuestMemory) {
    // sceNgsSystemInit(mem, size, params, outHandle)
    let params = c.r[2];
    let granularity = if params != 0 {
        let g = r32(m, params + 8) as usize;
        if (64..=4096).contains(&g) {
            g
        } else {
            DEFAULT_GRANULARITY
        }
    } else {
        DEFAULT_GRANULARITY
    };
    let sample_rate = if params != 0 {
        let r = r32(m, params + 0xc);
        if (8000..=96000).contains(&r) {
            r
        } else {
            DEFAULT_RATE
        }
    } else {
        DEFAULT_RATE
    };
    let mut s = ngs();
    let handle = s.alloc_handle();
    s.systems.insert(
        handle,
        NgsSystem {
            granularity,
            sample_rate,
        },
    );
    drop(s);
    if c.r[3] != 0 {
        w32(m, c.r[3], handle);
    }
    c.r[0] = 0;
}

pub unsafe fn system_release(c: &mut Cpu, _: &mut GuestMemory) {
    ngs().systems.remove(&c.r[0]);
    c.r[0] = 0;
}

pub unsafe fn voice_def_template1(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = VOICE_DEF_TEMPLATE1;
}

pub unsafe fn voice_def_master_buss(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = VOICE_DEF_MASTER_BUSS;
}

pub unsafe fn rack_init(c: &mut Cpu, m: &mut GuestMemory) {
    // sceNgsRackInit(sysHandle, bufInfo, rackDesc, outHandle)
    let desc = c.r[2];
    let (is_master, count, channels) = if desc != 0 {
        let def = r32(m, desc);
        let n = (r32(m, desc + 4) as usize).clamp(1, 256);
        let ch = (r32(m, desc + 8) as usize).clamp(1, 2);
        if trace_on() {
            let words: Vec<String> = (0..12)
                .map(|i| {
                    let w = r32(m, desc + 4 * i);
                    format!("{}:{w}/{:.3}", 4 * i, f32::from_bits(w))
                })
                .collect();
            eprintln!("[ngs] rack_init desc {desc:#x}: {}", words.join(" "));
            if m.slice(def, 64).is_some() {
                let dwords: Vec<String> = (0..16)
                    .map(|i| {
                        let w = r32(m, def + 4 * i);
                        format!("{}:{w}/{:.3}", 4 * i, f32::from_bits(w))
                    })
                    .collect();
                eprintln!("[ngs] rack_init def@{def:#x}: {}", dwords.join(" "));
            }
        }
        (def == VOICE_DEF_MASTER_BUSS, n, ch)
    } else {
        (false, 1, 2)
    };
    let mut s = ngs();
    let rack_handle = s.alloc_handle();
    let mut voices = Vec::with_capacity(count);
    for _ in 0..count {
        let vh = s.alloc_handle();
        s.voices
            .insert(vh, NgsVoice::new(rack_handle, is_master, channels));
        voices.push(vh);
    }
    s.racks.insert(rack_handle, NgsRack { voices });
    drop(s);
    if c.r[3] != 0 {
        w32(m, c.r[3], rack_handle);
    }
    c.r[0] = 0;
}

pub unsafe fn rack_release(c: &mut Cpu, _: &mut GuestMemory) {
    let mut s = ngs();
    if let Some(rack) = s.racks.remove(&c.r[0]) {
        for vh in rack.voices {
            s.voices.remove(&vh);
        }
    }
    c.r[0] = 0;
}

pub unsafe fn rack_get_voice_handle(c: &mut Cpu, m: &mut GuestMemory) {
    // sceNgsRackGetVoiceHandle(rack, index, outHandle)
    let (rack, index, out) = (c.r[0], c.r[1] as usize, c.r[2]);
    let vh = ngs()
        .racks
        .get(&rack)
        .and_then(|r| r.voices.get(index).copied());
    if let Some(vh) = vh {
        if out != 0 {
            w32(m, out, vh);
        }
        c.r[0] = 0;
    } else {
        c.r[0] = 0x804a_0002;
    }
}

pub unsafe fn voice_init(c: &mut Cpu, _: &mut GuestMemory) {
    if let Some(v) = ngs().voices.get_mut(&c.r[0]) {
        v.stop();
        v.params = PlayerParams::default();
    }
    c.r[0] = 0;
}

pub unsafe fn voice_play(c: &mut Cpu, _: &mut GuestMemory) {
    if let Some(v) = ngs().voices.get_mut(&c.r[0]) {
        v.start();
    }
    c.r[0] = 0;
}

pub unsafe fn voice_kill(c: &mut Cpu, _: &mut GuestMemory) {
    if let Some(v) = ngs().voices.get_mut(&c.r[0]) {
        v.stop();
    }
    c.r[0] = 0;
}

pub unsafe fn voice_pause(c: &mut Cpu, _: &mut GuestMemory) {
    if let Some(v) = ngs().voices.get_mut(&c.r[0]) {
        v.paused = true;
    }
    c.r[0] = 0;
}

pub unsafe fn voice_resume(c: &mut Cpu, _: &mut GuestMemory) {
    if let Some(v) = ngs().voices.get_mut(&c.r[0]) {
        v.paused = false;
    }
    c.r[0] = 0;
}

pub unsafe fn voice_set_module_callback(c: &mut Cpu, _: &mut GuestMemory) {
    // sceNgsVoiceSetModuleCallback(voice, module, cb, userData)
    let (voice, _module, cb, user) = (c.r[0], c.r[1], c.r[2], c.r[3]);
    if let Some(v) = ngs().voices.get_mut(&voice) {
        v.callback = if cb != 0 { Some((cb, user)) } else { None };
    }
    c.r[0] = 0;
}

pub unsafe fn voice_set_finished_callback(c: &mut Cpu, _: &mut GuestMemory) {
    // sceNgsVoiceSetFinishedCallback(voice, cb, userData)
    let (voice, cb, user) = (c.r[0], c.r[1], c.r[2]);
    if let Some(v) = ngs().voices.get_mut(&voice) {
        v.finished_cb = if cb != 0 { Some((cb, user)) } else { None };
    }
    c.r[0] = 0;
}

pub unsafe fn voice_lock_params(c: &mut Cpu, m: &mut GuestMemory) {
    // sceNgsVoiceLockParams(voice, module, id, outBufInfo { ptr, size })
    let (voice, module, out) = (c.r[0], c.r[1], c.r[3]);
    let buf = {
        let mut s = ngs();
        let existing = s.voices.get(&voice).map_or(0, |v| v.params_guest);
        if existing != 0 {
            if let Some(v) = s.voices.get_mut(&voice) {
                v.locked_is_player = module == 0;
            }
            existing
        } else {
            drop(s);
            let alloc = alloc_space(256);
            if let Some(v) = ngs().voices.get_mut(&voice) {
                v.params_guest = alloc;
                v.locked_is_player = module == 0;
            }
            alloc
        }
    };
    if out != 0 {
        w32(m, out, buf);
        w32(m, out + 4, PLAYER_PARAMS_SIZE);
    }
    c.r[0] = 0;
}

/// `DIVAX_TRACE_SOUND=1`: gain-staging values the guest writes (player params, patch
/// matrices, port volumes), so a too-loud mix can be blamed on the exact field.
fn trace_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_SOUND").is_some())
}

pub unsafe fn voice_unlock_params(c: &mut Cpu, m: &mut GuestMemory) {
    // sceNgsVoiceUnlockParams(voice, module)
    let (voice, module) = (c.r[0], c.r[1]);
    let (guest_ptr, apply_player) = ngs()
        .voices
        .get(&voice)
        .map_or((0, false), |v| (v.params_guest, v.locked_is_player && module == 0));
    if guest_ptr != 0 && apply_player {
        let parsed = parse_player_params(m, guest_ptr);
        // The guest re-unlocks these params on every stream refill: only report changes,
        // or the trace itself becomes the load (a line per refill, on the sound thread).
        let changed = ngs().voices.get(&voice).is_some_and(|v| v.params != parsed);
        if trace_on() && changed {
            let w = |off: u32| r32(m, guest_ptr + off);
            eprintln!(
                "[ngs] voice {voice:#x} player params: rate {:.1} scalar {:.4} w40 {} ({:.4}) w44 {} ({:.4}) start_byte {} ch {} kind {} buf0 {:#x}/{} buf1 {:#x}/{}",
                parsed.rate,
                parsed.scalar,
                w(0x40),
                f32::from_bits(w(0x40)),
                w(0x44),
                f32::from_bits(w(0x44)),
                parsed.start_byte,
                parsed.channels,
                m.read_u8(guest_ptr + 0x4f).unwrap_or(0),
                parsed.buffers[0].data,
                parsed.buffers[0].bytes,
                parsed.buffers[1].data,
                parsed.buffers[1].bytes,
            );
        }
        if let Some(v) = ngs().voices.get_mut(&voice) {
            v.params = parsed;
            v.locked_is_player = false;
        }
    }
    c.r[0] = 0;
}

/// `DIVAX_TRACE_TIME=1`: NGS state/info callers by return address, delta
/// top-8 every 2000 calls (the PV clock polls the BGM voice position here).
fn trace_ngs(kind: u8, lr: u32) {
    use std::sync::{Mutex, OnceLock};
    use std::sync::atomic::{AtomicU64, Ordering};
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_TIME").is_some()) {
        return;
    }
    static COUNTS: OnceLock<Mutex<std::collections::HashMap<(u8, u32), u64>>> = OnceLock::new();
    static PREV: OnceLock<Mutex<std::collections::HashMap<(u8, u32), u64>>> = OnceLock::new();
    static TOTAL: AtomicU64 = AtomicU64::new(0);
    let n = TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
    let counts = COUNTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    *counts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry((kind, lr & !1))
        .or_insert(0) += 1;
    if n % 2000 == 0 {
        let prev = PREV.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        let cur = counts.lock().unwrap_or_else(|e| e.into_inner());
        let mut p = prev.lock().unwrap_or_else(|e| e.into_inner());
        let mut v: Vec<((u8, u32), u64)> = cur
            .iter()
            .map(|(k, c)| (*k, c.saturating_sub(p.get(k).copied().unwrap_or(0))))
            .filter(|(_, d)| *d > 0)
            .collect();
        v.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
        let top: Vec<String> = v
            .iter()
            .take(8)
            .map(|((kind, a), c)| format!("{kind}:{a:#010x}:{c}"))
            .collect();
        eprintln!("[ngs-trace] total={n} delta {}", top.join(" "));
        *p = cur.clone();
    }
}

pub unsafe fn voice_get_state_data(c: &mut Cpu, m: &mut GuestMemory) {
    trace_ngs(1, c.r[14]);
    // sceNgsVoiceGetStateData(voice, module, pMem, uMemSize)
    let (voice, module, mem_ptr, mem_size) = (c.r[0], c.r[1], c.r[2], c.r[3]);
    if mem_ptr == 0 || mem_size == 0 {
        c.r[0] = 0;
        return;
    }
    let s = ngs();
    let Some(v) = s.voices.get(&voice) else {
        c.r[0] = 0;
        return;
    };
    if v.is_master && module == 1 {
        // MasterBuss output module: copy mixed stereo i16 PCM into guest memory.
        let byte_len = (mem_size as usize).min(v.master_pcm.len() * 2);
        let samples = byte_len / 2;
        if let Some(dst) = m.slice_mut(mem_ptr, (samples * 2) as u32) {
            for (i, sample) in v.master_pcm[..samples].iter().enumerate() {
                let b = sample.to_le_bytes();
                dst[2 * i] = b[0];
                dst[2 * i + 1] = b[1];
            }
        }
    } else {
        // Player module state (SceNgsPlayerStates, 0x18 bytes):
        // +0x00 nCurrentBytePosition, +0x04 nCurrentBuffer, +0x08 nSamplesGeneratedSinceKeyOn,
        // +0x0c nBytesConsumedSinceKeyOn, +0x10 nSamplesGeneratedTotal, +0x14 nTotalBytesConsumed
        if mem_size >= 4 {
            w32(m, mem_ptr, v.position);
        }
        if mem_size >= 8 {
            w32(m, mem_ptr + 4, v.current as u32);
        }
        if mem_size >= 12 {
            w32(m, mem_ptr + 8, v.samples_since_key_on as u32);
        }
        if mem_size >= 16 {
            w32(m, mem_ptr + 12, v.bytes_since_key_on as u32);
        }
        if mem_size >= 20 {
            w32(m, mem_ptr + 16, v.samples_total as u32);
        }
        if mem_size >= 24 {
            w32(m, mem_ptr + 20, v.bytes_total as u32);
        }
    }
    c.r[0] = 0;
}

pub unsafe fn voice_get_info(c: &mut Cpu, m: &mut GuestMemory) {
    trace_ngs(2, c.r[14]);
    // sceNgsVoiceGetInfo(voice, outInfo)
    let (voice, out) = (c.r[0], c.r[1]);
    if out != 0 {
        let playing = ngs().voices.get(&voice).is_some_and(|v| v.playing);
        // SceNgsVoiceInfo: +0x00 uVoiceState (1 = active, 0 = available)
        w32(m, out, u32::from(playing));
        w32(m, out + 4, 1);
        w32(m, out + 8, 2);
        w32(m, out + 0xc, 2);
        w32(m, out + 0x10, 1);
        w32(m, out + 0x14, 0);
    }
    c.r[0] = 0;
}

pub unsafe fn patch_create_routing(c: &mut Cpu, m: &mut GuestMemory) {
    // sceNgsPatchCreateRouting(setupInfo, outPatchHandle)
    // SceNgsPatchSetupInfo: +0x00 sourceVoice, +0x04 outIdx, +0x08 outSubIdx, +0x0c destVoice, +0x10 inIdx
    let (info, out) = (c.r[0], c.r[1]);
    let (src, dst) = if info != 0 {
        (r32(m, info), r32(m, info + 0xc))
    } else {
        (0, 0)
    };
    let mut s = ngs();
    let handle = s.alloc_handle();
    s.patches.insert(
        handle,
        NgsPatch {
            source_voice: src,
            dest_voice: dst,
            matrix: [1.0, 0.0, 0.0, 1.0],
        },
    );
    drop(s);
    if out != 0 {
        w32(m, out, handle);
    }
    c.r[0] = 0;
}

pub unsafe fn patch_remove_routing(c: &mut Cpu, _: &mut GuestMemory) {
    ngs().patches.remove(&c.r[0]);
    c.r[0] = 0;
}

pub unsafe fn patch_get_info(c: &mut Cpu, m: &mut GuestMemory) {
    // sceNgsPatchGetInfo(patch, outRouteInfo, outVolMatrix)
    let (patch, route_out, vol_out) = (c.r[0], c.r[1], c.r[2]);
    let s = ngs();
    let Some(&p) = s.patches.get(&patch) else {
        c.r[0] = 0x804a_0002;
        return;
    };
    let out_ch = s
        .voices
        .get(&p.source_voice)
        .map_or(2, |v| v.channels) as u32;
    let in_ch = s
        .voices
        .get(&p.dest_voice)
        .map_or(2, |v| v.channels) as u32;
    drop(s);
    if route_out != 0 {
        w32(m, route_out, out_ch);
        w32(m, route_out + 4, in_ch);
    }
    if vol_out != 0 {
        for (i, g) in p.matrix.iter().enumerate() {
            w32(m, vol_out + 4 * i as u32, g.to_bits());
        }
    }
    c.r[0] = 0;
}

pub unsafe fn patch_set_volume_matrix(c: &mut Cpu, m: &mut GuestMemory) {
    // sceNgsPatchSetVolumeMatrix(patch, matrixPtr)
    let (patch, ptr) = (c.r[0], c.r[1]);
    if ptr != 0 {
        let matrix = std::array::from_fn(|i| {
            let v = f32::from_bits(r32(m, ptr + 4 * i as u32));
            if v.is_finite() { v } else { 0.0 }
        });
        if let Some(p) = ngs().patches.get_mut(&patch) {
            if trace_on() && p.matrix != matrix {
                eprintln!(
                    "[ngs] patch {patch:#x} {}->{} matrix [{:.4} {:.4} {:.4} {:.4}]",
                    p.source_voice, p.dest_voice, matrix[0], matrix[1], matrix[2], matrix[3]
                );
            }
            p.matrix = matrix;
        }
    }
    c.r[0] = 0;
}

pub unsafe fn system_update(c: &mut Cpu, m: &mut GuestMemory) {
    // sceNgsSystemUpdate(sysHandle)
    let sys_handle = c.r[0];
    let (granularity, sample_rate, active_voices) = {
        let s = ngs();
        let (gran, rate) = s
            .systems
            .get(&sys_handle)
            .map_or((DEFAULT_GRANULARITY, DEFAULT_RATE), |sys| {
                (sys.granularity, sys.sample_rate)
            });
        let mut active: Vec<u32> = s
            .voices
            .iter()
            .filter(|(_, v)| !v.is_master && v.playing && !v.paused)
            .map(|(h, _)| *h)
            .collect();
        active.sort_unstable();
        // Two seconds of continuous playback: music, not a sound effect. Latched (see
        // MUSIC_PLAYING): re-keyed BGM voices at song starts must not drop the signal.
        let long_voice = s.voices.values().any(|v| {
            !v.is_master && v.playing && !v.paused && v.samples_since_key_on > 2 * DEFAULT_RATE as u64
        });
        let now_micros = divax_rt::system::process_micros();
        if long_voice {
            MUSIC_LAST_LONG_MICROS.store(now_micros, std::sync::atomic::Ordering::Relaxed);
        }
        let last_long = MUSIC_LAST_LONG_MICROS.load(std::sync::atomic::Ordering::Relaxed);
        let any_playing = !active.is_empty();
        let music = long_voice
            || (last_long != 0
                && now_micros.saturating_sub(last_long) < 10_000_000
                && any_playing);
        let prev_music = MUSIC_PLAYING.swap(music, std::sync::atomic::Ordering::Relaxed);
        if prev_music != music && std::env::var_os("DIVAX_TRACE_MUSIC").is_some() {
            let playing: Vec<String> = s
                .voices
                .iter()
                .filter(|(_, v)| !v.is_master && v.playing)
                .map(|(h, v)| format!("{h:#x}:{}samp/{}tot/paused{}", v.samples_since_key_on, v.samples_total, u8::from(v.paused)))
                .collect();
            eprintln!(
                "[music] t={:.3} -> {} voices: {}",
                divax_rt::system::process_micros() as f64 / 1e6,
                music,
                playing.join(" ")
            );
        }
        (gran, rate, active)
    };

    // Accumulate mixed stereo audio per destination (master) voice.
    let mut mixes: HashMap<u32, Vec<[f32; 2]>> = HashMap::new();
    let mut default_mix = vec![[0.0f32; 2]; granularity];

    for vh in active_voices {
        loop {
            let mut s = ngs();
            let routes: Vec<(u32, [f32; 4])> = s
                .patches
                .values()
                .filter(|p| p.source_voice == vh)
                .map(|p| (p.dest_voice, p.matrix))
                .collect();
            let Some(v) = s.voices.get_mut(&vh) else {
                break;
            };
            if !v.playing || v.paused {
                break;
            }
            let step = f64::from(v.params.rate * v.params.scalar) / f64::from(sample_rate);
            let event = v.advance(granularity, step, m);
            match event {
                None => {
                    mix_into(v, step, &routes, &mut mixes, &mut default_mix, granularity);
                    break;
                }
                Some(VoiceEvent::Finished) => {
                    mix_into(v, step, &routes, &mut mixes, &mut default_mix, granularity);
                    v.playing = false;
                    v.generation = v.generation.wrapping_add(1);
                    let rack = v.rack;
                    let cb = v.callback;
                    let fin = v.finished_cb;
                    drop(s);
                    if let Some(cb) = cb {
                        fire_callback(c, m, cb, vh, rack, 0, 0);
                    }
                    if let Some(fin) = fin {
                        fire_callback(c, m, fin, vh, rack, 0, 0);
                    }
                    break;
                }
                Some(VoiceEvent::SwappedBuffer { prev }) => {
                    let generation = v.generation;
                    let rack = v.rack;
                    let cb = v.callback;
                    drop(s);
                    if let Some(cb) = cb {
                        fire_callback(c, m, cb, vh, rack, 0, prev as i32);
                    }
                    if ngs()
                        .voices
                        .get(&vh)
                        .is_none_or(|v| v.generation != generation || !v.playing)
                    {
                        break;
                    }
                }
            }
        }
    }

    // Write mixed stereo i16 PCM into each MasterBuss voice, through the master limiter:
    // a loud hit summed over the mix (or a hot guest-decoded stream) otherwise hard-clips
    // in the i16 conversion — heard as an explosion.
    thread_local! {
        static LIMITER_GAIN: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
    }
    let mut s = ngs();
    for (vh, v) in s.voices.iter_mut() {
        if !v.is_master {
            continue;
        }
        let buf = mixes.get_mut(vh).unwrap_or(&mut default_mix);
        let peak = buf
            .iter()
            .flat_map(|f| [f[0].abs(), f[1].abs()])
            .fold(0.0f32, f32::max);
        if trace_on() && peak > 1.0 {
            eprintln!("[ngs] master limiter peak {peak:.2}");
        }
        let prev = LIMITER_GAIN.with(|g| g.get());
        let gain = crate::dsp::limit_peak(buf, peak, prev);
        LIMITER_GAIN.with(|g| g.set(gain));
        mix_f32_to_i16(buf, &mut v.master_pcm);
    }

    c.r[0] = 0;
}

fn mix_into(
    v: &mut NgsVoice,
    step: f64,
    routes: &[(u32, [f32; 4])],
    mixes: &mut HashMap<u32, Vec<[f32; 2]>>,
    default_mix: &mut [[f32; 2]],
    granularity: usize,
) {
    if routes.is_empty() {
        // Unrouted voice: advance playback head silently.
        let mut scratch = vec![[0.0f32; 2]; granularity];
        v.mix(&mut scratch, step, [0.0; 4]);
    } else if routes.len() == 1 {
        let (dst, matrix) = routes[0];
        let target = mixes
            .entry(dst)
            .or_insert_with(|| vec![[0.0f32; 2]; granularity]);
        v.mix(target, step, matrix);
    } else {
        let mut temp = vec![[0.0f32; 2]; granularity];
        v.mix(&mut temp, step, [1.0, 0.0, 0.0, 1.0]);
        for &(dst, [m00, m01, m10, m11]) in routes {
            let target = mixes
                .entry(dst)
                .or_insert_with(|| vec![[0.0f32; 2]; granularity]);
            for (o, &[l, r]) in target.iter_mut().zip(&temp) {
                o[0] += l * m00 + r * m10;
                o[1] += l * m01 + r * m11;
            }
        }
    }
    let _ = default_mix;
}
