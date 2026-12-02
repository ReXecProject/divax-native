//! SceNgs, the console's sound synthesiser: voices that play sample buffers, routed by patches to
//! a master bus whose output the game fetches and hands to SceAudioOut.
//!
//! Behaviour follows Vita3K's `ngs`. Voices of two kinds exist here, the two the game asks for:
//! the master bus (an input mixer and an output module) and `Template1` (a player and modules this
//! leaves as pass-through, as Vita3K does). A player consumes its buffers as it makes sound, and
//! tells the game through the module callback when it moves to the next one, which is what drives
//! the game's streams.

use crate::hle::{driver_alloc, guest_call, read, read_u32, write, write_u32};
use divax_rt::{Cpu, GuestMemory};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

const SCE_NGS_ERROR: u32 = 0x804A_0001;
const SCE_NGS_ERROR_INVALID_ARG: u32 = 0x804A_0002;

const STATE_ACTIVE: u32 = 1;

const PLAYER_MODULE: u32 = 0x5CE6;
const END_OF_DATA: u32 = 0;
const SWAPPED_BUFFER: u32 = 1;
const LOOPED_BUFFER: u32 = 2;

/// `sizeof(SceNgsPlayerParams)`, and a size no other module's block exceeds.
const PLAYER_PARAMS: u32 = 84;
const OTHER_PARAMS: u32 = 0x200;
const BUFFERS: usize = 4;
/// Routes one output may have.
const PATCHES_MAX: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Master,
    Template1,
}

impl Kind {
    fn modules(self) -> usize {
        match self {
            Kind::Master => 2,
            Kind::Template1 => 10,
        }
    }
}

struct System {
    granularity: u32,
    rate: u32,
}

struct Rack {
    system: u32,
    voices: Vec<u32>,
    channels: u32,
    patches: u32,
    /// Whether it is a master bus or players.
    kind: Kind,
}

/// A module's parameter block in guest memory, and what it held when the game locked it: that is
/// what plays until the game unlocks it.
struct Module {
    params: u32,
    size: u32,
    locked: Option<Vec<u8>>,
    callback: u32,
    user: u32,
}

#[derive(Clone, Copy)]
struct Buffer {
    data: u32,
    bytes: i32,
    loops: i16,
    next: i16,
}

#[derive(Clone)]
struct PlayerParams {
    buffers: [Buffer; BUFFERS],
    frequency: f32,
    scalar: f32,
    start_bytes: i32,
    channels: usize,
    adpcm: bool,
    start_buffer: i32,
}

impl PlayerParams {
    fn parse(b: &[u8]) -> Self {
        let u = |at: usize| u32::from_le_bytes(std::array::from_fn(|i| b[at + i]));
        let h = |at: usize| i16::from_le_bytes([b[at], b[at + 1]]);
        let sane = |v: f32, max: f32, default: f32| {
            if (0.0..=max).contains(&v) { v } else { default }
        };
        Self {
            buffers: std::array::from_fn(|i| {
                let at = 8 + 12 * i;
                Buffer {
                    data: u(at),
                    bytes: u(at + 4) as i32,
                    loops: h(at + 8),
                    next: h(at + 10),
                }
            }),
            frequency: sane(f32::from_bits(u(56)), 192_000.0, 48_000.0),
            scalar: sane(f32::from_bits(u(60)), 10.0, 1.0),
            start_bytes: u(72) as i32,
            channels: match b[76] as i8 {
                1 => 1,
                _ => 2,
            },
            adpcm: b[79] != 0,
            start_buffer: i32::from(b[81] as i8),
        }
    }

    fn buffer(&self, index: i32) -> Option<Buffer> {
        let b = *self.buffers.get(usize::try_from(index).ok()?)?;
        (b.data != 0 && b.bytes > 0).then_some(b)
    }
}

/// A player's progress: the six words games read with `sceNgsVoiceGetStateData`, then what the
/// decoder and the resampler carry over.
#[derive(Default, Clone)]
struct Player {
    position: i32,
    buffer: i32,
    samples: i32,
    bytes: i32,
    samples_total: i32,
    bytes_total: i32,

    loops: i32,
    history: [[i32; 4]; 2],
    /// Bytes of an ADPCM frame cut by a buffer's end.
    partial: Vec<u8>,
    /// Decoded stereo frames at the stream's own rate, from which output is interpolated; `at` is
    /// the next output's place among them.
    frames: Vec<[f32; 2]>,
    at: f64,
}

impl Player {
    fn start(&mut self, p: &PlayerParams) {
        *self = Self {
            position: p.start_bytes,
            buffer: p.start_buffer,
            samples_total: self.samples_total,
            bytes_total: self.bytes_total,
            ..Self::default()
        };
    }

    fn state(&self) -> Vec<u8> {
        [
            self.position,
            self.buffer,
            self.samples,
            self.bytes,
            self.samples_total,
            self.bytes_total,
        ]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect()
    }

    /// Output frames ready, stepping `step` source frames each (one more source frame is needed
    /// to interpolate towards).
    fn ready(&self, step: f64) -> usize {
        let last = self.frames.len() as f64 - 1.0;
        if last <= self.at || step <= 0.0 {
            0
        } else {
            ((last - self.at) / step).ceil() as usize
        }
    }

    fn take(&mut self, count: usize, step: f64) -> Vec<[f32; 2]> {
        let out = (0..count)
            .map(|_| {
                let i = self.at as usize;
                let t = (self.at - i as f64) as f32;
                let (a, b) = (
                    self.frames.get(i).copied().unwrap_or_default(),
                    self.frames.get(i + 1).copied().unwrap_or_default(),
                );
                self.at += step;
                [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
            })
            .collect();
        let used = (self.at as usize).min(self.frames.len());
        self.frames.drain(..used);
        self.at -= used as f64;
        out
    }

    /// Decode a piece of the current buffer.
    fn decode(&mut self, bytes: &[u8], p: &PlayerParams) {
        let channels = p.channels;
        let mut push = |samples: &[i16]| {
            for f in samples.chunks_exact(channels) {
                let l = f32::from(f[0]) / 32768.0;
                let r = f32::from(f[channels - 1]) / 32768.0;
                self.frames.push([l, r]);
            }
        };
        if !p.adpcm {
            let samples: Vec<i16> = bytes
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]))
                .collect();
            push(&samples);
            return;
        }
        self.partial.extend_from_slice(bytes);
        let frame = 16 * channels;
        let whole = self.partial.len() / frame * frame;
        let mut out = vec![0i16; 28 * channels];
        for group in self.partial[..whole].chunks_exact(frame) {
            for (ch, f) in group.chunks_exact(16).enumerate() {
                hevag(f, &mut self.history[ch], &mut out, ch, channels);
            }
            push(&out);
        }
        self.partial.drain(..whole);
    }
}

/// One 16-byte HEVAG frame: 28 samples into `out`, `stride` apart from `first`.
fn hevag(f: &[u8], history: &mut [i32; 4], out: &mut [i16], first: usize, stride: usize) {
    let coefs = HEVAG
        .get(usize::from((f[1] & 0xF0) | (f[0] >> 4)))
        .unwrap_or(&HEVAG[0]);
    let shift = 20 - i32::from(f[0] & 0xF);
    let silent = f[1] & 0xF >= 7;
    for j in 0..28 {
        let byte = f[2 + j / 2];
        let nibble = if j & 1 == 1 { byte >> 4 } else { byte & 0xF };
        let sample = if silent {
            0
        } else {
            let scaled = (i32::from(nibble) << 28 >> 28) << shift;
            let predicted = history.iter().zip(coefs).fold(0i32, |sum, (h, c)| {
                sum.wrapping_add(h.wrapping_mul(i32::from(*c)))
            }) >> 5;
            scaled.wrapping_add(predicted) >> 8
        };
        out[first + j * stride] = sample.clamp(-32768, 32767) as i16;
        *history = [sample, history[0], history[1], history[2]];
    }
}

struct Voice {
    rack: u32,
    active: bool,
    /// Counts plays and kills, so an update notices one made by a callback it called.
    generation: u32,
    updates: u32,
    modules: Vec<Module>,
    player: Player,
    /// The master's last mix, 16-bit stereo, as its output module reports it.
    output: Vec<u8>,
}

struct Patch {
    source: u32,
    dest: u32,
    output: u32,
    sub: u32,
    input: u32,
    /// `[from channel][to channel]`.
    volume: [[f32; 2]; 2],
}

#[derive(Default)]
struct Ngs {
    definitions: HashMap<u32, Kind>,
    systems: HashMap<u32, System>,
    racks: HashMap<u32, Rack>,
    voices: HashMap<u32, Voice>,
    patches: HashMap<u32, Patch>,
    /// Voices in the order they were started.
    playing: Vec<u32>,
}

fn ngs() -> MutexGuard<'static, Ngs> {
    static NGS: OnceLock<Mutex<Ngs>> = OnceLock::new();
    NGS.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// What a player must tell the game before it can go on.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Event {
    reason: u32,
    detail: u32,
    pointer: u32,
}

/// Go on making one update's sound: `Err` is a callback to make first, `Ok(finished)` the end.
fn advance(
    player: &mut Player,
    p: &PlayerParams,
    need: usize,
    step: f64,
    mem: &GuestMemory,
) -> Result<bool, Event> {
    while player.ready(step) < need {
        let Some(buffer) = p.buffer(player.buffer) else {
            let next = usize::try_from(player.buffer)
                .ok()
                .and_then(|i| p.buffers.get(i))
                .map_or(-1, |b| i32::from(b.next));
            if next == player.buffer || p.buffer(next).is_none() {
                return Ok(true);
            }
            player.buffer = next;
            player.position = 0;
            player.loops = 0;
            continue;
        };
        if player.position >= buffer.bytes {
            let previous = player.buffer;
            player.position = 0;
            player.loops += 1;
            if buffer.loops == -1 || player.loops <= i32::from(buffer.loops) {
                return Err(Event {
                    reason: LOOPED_BUFFER,
                    detail: player.loops as u32,
                    pointer: buffer.data,
                });
            }
            player.buffer = i32::from(buffer.next);
            player.loops = 0;
            return Err(match p.buffer(player.buffer) {
                Some(next) => Event {
                    reason: SWAPPED_BUFFER,
                    detail: previous as u32,
                    pointer: next.data,
                },
                None => Event {
                    reason: END_OF_DATA,
                    detail: 0,
                    pointer: 0,
                },
            });
        }
        let missing = need - player.ready(step);
        let frames = (missing as f64 * step).ceil() as usize + 2;
        let wanted = if p.adpcm {
            frames.div_ceil(28) * 16 * p.channels
        } else {
            frames * 2 * p.channels
        };
        let left = (buffer.bytes - player.position) as usize;
        let take = wanted.min(left) as u32;
        let at = buffer.data.wrapping_add(player.position as u32);
        // A buffer the game took back plays as silence.
        let bytes = mem
            .read_bytes(at, take)
            .unwrap_or_else(|| vec![0; take as usize]);
        player.decode(&bytes, p);
        player.position += take as i32;
        player.bytes = player.bytes.wrapping_add(take as i32);
        player.bytes_total = player.bytes_total.wrapping_add(take as i32);
    }
    Ok(false)
}

/// Where a voice stands on the way to the master: sources are processed before what they feed.
fn height(ngs: &Ngs, voice: u32, depth: u32) -> u32 {
    if depth > 8 {
        return depth;
    }
    ngs.patches
        .values()
        .filter(|p| p.source == voice)
        .map(|p| 1 + height(ngs, p.dest, depth + 1))
        .max()
        .unwrap_or(0)
}

// ---- systems and racks -----------------------------------------------------------------------

/// `sceNgsSystemGetRequiredMemorySize(params, unsigned *size)`: the state is the host's.
pub fn system_memory_size(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[1];
    if out != 0 {
        write_u32(cpu, mem, out, 0x100);
    }
    cpu.r[0] = 0;
}

pub fn rack_memory_size(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[2];
    if out != 0 {
        write_u32(cpu, mem, out, 0x100);
    }
    cpu.r[0] = 0;
}

/// `sceNgsSystemInit(void *mem, size, params, SceNgsHandle *system)`: the memory is the handle.
/// Params: max racks, max voices, granularity, sample rate.
pub fn system_init(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (space, params, out) = (cpu.r[0], cpu.r[2], cpu.r[3]);
    let granularity = read_u32(cpu, mem, params + 8).clamp(1, 4096);
    let rate = match read_u32(cpu, mem, params + 12) {
        0 => 48_000,
        rate => rate,
    };
    ngs().systems.insert(space, System { granularity, rate });
    write_u32(cpu, mem, out, space);
    cpu.r[0] = 0;
}

pub fn system_release(cpu: &mut Cpu, _: &mut GuestMemory) {
    let system = cpu.r[0];
    let mut n = ngs();
    let racks: Vec<u32> = n
        .racks
        .iter()
        .filter(|(_, r)| r.system == system)
        .map(|(h, _)| *h)
        .collect();
    for rack in racks {
        release(&mut n, rack);
    }
    cpu.r[0] = match n.systems.remove(&system) {
        Some(_) => 0,
        None => SCE_NGS_ERROR_INVALID_ARG,
    };
}

fn release(n: &mut Ngs, rack: u32) -> bool {
    let Some(rack) = n.racks.remove(&rack) else {
        return false;
    };
    for voice in rack.voices {
        n.voices.remove(&voice);
        n.playing.retain(|v| *v != voice);
        n.patches
            .retain(|_, p| p.source != voice && p.dest != voice);
    }
    true
}

/// `sceNgsRackRelease(rack, callback)`: at once; the callback hears of it.
pub fn rack_release(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (rack, callback) = (cpu.r[0], cpu.r[1]);
    let found = release(&mut ngs(), rack);
    if found && callback != 0 {
        guest_call(cpu, mem, callback, &[rack]);
    }
    cpu.r[0] = if found { 0 } else { SCE_NGS_ERROR_INVALID_ARG };
}

/// `sceNgsVoiceDefGet*()`: a handle for the kind of voice.
fn definition(cpu: &mut Cpu, kind: Kind) {
    let mut n = ngs();
    let known = n
        .definitions
        .iter()
        .find(|(_, k)| **k == kind)
        .map(|(h, _)| *h);
    cpu.r[0] = known.unwrap_or_else(|| {
        let handle = driver_alloc(16);
        n.definitions.insert(handle, kind);
        handle
    });
}

pub fn def_template1(cpu: &mut Cpu, _: &mut GuestMemory) {
    definition(cpu, Kind::Template1);
}

pub fn def_master(cpu: &mut Cpu, _: &mut GuestMemory) {
    definition(cpu, Kind::Master);
}

/// `sceNgsRackInit(system, SceNgsBufferInfo *buffer, description, SceNgsHandle *rack)`.
/// Description: definition, voices, channels per voice, patches per input, patches per output.
pub fn rack_init(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (system, buffer, desc, out) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let word: [u32; 5] = std::array::from_fn(|i| read_u32(cpu, mem, desc + 4 * i as u32));
    let kind = ngs().definitions.get(&word[0]).copied();
    let (Some(kind), true) = (kind, word[1] <= 1024) else {
        cpu.r[0] = SCE_NGS_ERROR_INVALID_ARG;
        return;
    };
    let handle = match read_u32(cpu, mem, buffer) {
        0 => driver_alloc(16),
        data => data,
    };
    let mut voices = Vec::new();
    for _ in 0..word[1] {
        let voice = driver_alloc(16);
        let modules = (0..kind.modules())
            .map(|i| {
                let size = if kind == Kind::Template1 && i == 0 {
                    PLAYER_PARAMS
                } else {
                    OTHER_PARAMS
                };
                // Two copies side by side, as the library keeps them.
                let params = driver_alloc(2 * size);
                write(cpu, mem, params, &vec![0; 2 * size as usize]);
                Module {
                    params,
                    size,
                    locked: None,
                    callback: 0,
                    user: 0,
                }
            })
            .collect();
        ngs().voices.insert(
            voice,
            Voice {
                rack: handle,
                active: false,
                generation: 0,
                updates: 0,
                modules,
                player: Player::default(),
                output: Vec::new(),
            },
        );
        voices.push(voice);
    }
    ngs().racks.insert(
        handle,
        Rack {
            system,
            voices,
            channels: word[2],
            patches: word[4],
            kind,
        },
    );
    write_u32(cpu, mem, out, handle);
    cpu.r[0] = 0;
}

/// `sceNgsRackGetVoiceHandle(rack, index, SceNgsHandle *voice)`.
pub fn rack_get_voice(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (rack, index, out) = (cpu.r[0], cpu.r[1] as usize, cpu.r[2]);
    let voice = ngs()
        .racks
        .get(&rack)
        .and_then(|r| r.voices.get(index).copied());
    match voice {
        Some(voice) => {
            write_u32(cpu, mem, out, voice);
            cpu.r[0] = 0;
        }
        None => cpu.r[0] = SCE_NGS_ERROR_INVALID_ARG,
    }
}

// ---- voices ----------------------------------------------------------------------------------

/// `sceNgsVoiceLockParams(voice, module, paramsId, SceNgsBufferInfo *buffer)`: the module's own
/// block, for the game to change; what it held plays until it is unlocked.
pub fn lock_params(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (voice, module, id, out) = (cpu.r[0], cpu.r[1] as usize, cpu.r[2], cpu.r[3]);
    let mut n = ngs();
    let Some(m) = n
        .voices
        .get_mut(&voice)
        .and_then(|v| v.modules.get_mut(module))
    else {
        cpu.r[0] = SCE_NGS_ERROR_INVALID_ARG;
        return;
    };
    if m.locked.is_some() {
        cpu.r[0] = SCE_NGS_ERROR;
        return;
    }
    m.locked = Some(read(cpu, mem, m.params, m.size));
    write_u32(cpu, mem, m.params, id);
    write_u32(cpu, mem, out, m.params);
    write_u32(cpu, mem, out + 4, m.size);
    cpu.r[0] = 0;
}

pub fn unlock_params(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (voice, module) = (cpu.r[0], cpu.r[1] as usize);
    let mut n = ngs();
    cpu.r[0] = match n
        .voices
        .get_mut(&voice)
        .and_then(|v| v.modules.get_mut(module))
    {
        None => SCE_NGS_ERROR_INVALID_ARG,
        Some(m) => match m.locked.take() {
            Some(_) => 0,
            None => SCE_NGS_ERROR,
        },
    };
}

/// `sceNgsVoiceSetModuleCallback(voice, module, callback, userData)`.
pub fn set_module_callback(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (voice, module, callback, user) = (cpu.r[0], cpu.r[1] as usize, cpu.r[2], cpu.r[3]);
    let mut n = ngs();
    cpu.r[0] = match n
        .voices
        .get_mut(&voice)
        .and_then(|v| v.modules.get_mut(module))
    {
        Some(m) => {
            m.callback = callback;
            m.user = user;
            0
        }
        None => SCE_NGS_ERROR_INVALID_ARG,
    };
}

/// The player's parameters as it plays them now.
fn player_params(m: &Module, mem: &GuestMemory) -> Option<PlayerParams> {
    let bytes = match &m.locked {
        Some(held) => held.clone(),
        None => mem.read_bytes(m.params, m.size)?,
    };
    (bytes.len() >= PLAYER_PARAMS as usize).then(|| PlayerParams::parse(&bytes))
}

pub fn voice_play(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let handle = cpu.r[0];
    let mut n = ngs();
    let n = &mut *n;
    let Some(v) = n.voices.get_mut(&handle) else {
        cpu.r[0] = SCE_NGS_ERROR_INVALID_ARG;
        return;
    };
    if v.active {
        cpu.r[0] = SCE_NGS_ERROR;
        return;
    }
    v.active = true;
    v.generation += 1;
    if n.racks
        .get(&v.rack)
        .is_some_and(|r| r.kind == Kind::Template1)
        && let Some(p) = player_params(&v.modules[0], mem)
    {
        v.player.start(&p);
    }
    n.playing.push(handle);
    cpu.r[0] = 0;
}

fn stop(n: &mut Ngs, handle: u32) {
    if let Some(v) = n.voices.get_mut(&handle) {
        v.active = false;
        v.generation += 1;
    }
    n.playing.retain(|v| *v != handle);
}

pub fn voice_kill(cpu: &mut Cpu, _: &mut GuestMemory) {
    let handle = cpu.r[0];
    let mut n = ngs();
    cpu.r[0] = if n.voices.contains_key(&handle) {
        stop(&mut n, handle);
        0
    } else {
        SCE_NGS_ERROR_INVALID_ARG
    };
}

/// `sceNgsVoiceGetStateData(voice, module, void *mem, size)`: the player's progress, or the
/// master's mix; other modules have no state here.
pub fn get_state_data(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (voice, module, out, size) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3].min(0x8000));
    let state = {
        let n = ngs();
        n.voices
            .get(&voice)
            .map(|v| match (n.racks.get(&v.rack).map(|r| r.kind), module) {
                (Some(Kind::Template1), 0) => v.player.state(),
                (Some(Kind::Master), 1) => v.output.clone(),
                _ => Vec::new(),
            })
    };
    let Some(mut state) = state else {
        cpu.r[0] = SCE_NGS_ERROR_INVALID_ARG;
        return;
    };
    if out != 0 {
        state.resize(size as usize, 0);
        write(cpu, mem, out, &state);
    }
    cpu.r[0] = 0;
}

/// `sceNgsVoiceGetInfo(voice, SceNgsVoiceInfo *info)`: state, modules, inputs, outputs, patches
/// per output, updates passed.
pub fn voice_get_info(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (voice, out) = (cpu.r[0], cpu.r[1]);
    let info = {
        let n = ngs();
        n.voices.get(&voice).map(|v| {
            [
                if v.active { STATE_ACTIVE } else { 0 },
                v.modules.len() as u32,
                1,
                1,
                n.racks.get(&v.rack).map_or(0, |r| r.patches),
                v.updates,
            ]
        })
    };
    let Some(info) = info else {
        cpu.r[0] = SCE_NGS_ERROR_INVALID_ARG;
        return;
    };
    for (i, value) in info.into_iter().enumerate() {
        write_u32(cpu, mem, out + 4 * i as u32, value);
    }
    cpu.r[0] = 0;
}

// ---- patches ---------------------------------------------------------------------------------

/// `sceNgsPatchCreateRouting(setup, SceNgsHandle *patch)`: setup is source voice, output, sub
/// index (-1 for any), destination voice, input.
pub fn create_routing(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (setup, out) = (cpu.r[0], cpu.r[1]);
    let word: [u32; 5] = std::array::from_fn(|i| read_u32(cpu, mem, setup + 4 * i as u32));
    let [source, output, sub, dest, input] = word;
    let mut n = ngs();
    let taken: Vec<u32> = n
        .patches
        .values()
        .filter(|p| p.source == source && p.output == output)
        .map(|p| p.sub)
        .collect();
    let sub = if sub == u32::MAX {
        (0..PATCHES_MAX as u32).find(|i| !taken.contains(i))
    } else {
        (!taken.contains(&sub)).then_some(sub)
    };
    let known = n.voices.contains_key(&source) && n.voices.contains_key(&dest);
    let (Some(sub), true) = (sub, known) else {
        cpu.r[0] = SCE_NGS_ERROR;
        return;
    };
    let handle = driver_alloc(16);
    n.patches.insert(
        handle,
        Patch {
            source,
            dest,
            output,
            sub,
            input,
            volume: [[0.0; 2]; 2],
        },
    );
    write_u32(cpu, mem, out, handle);
    cpu.r[0] = 0;
}

pub fn remove_routing(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = match ngs().patches.remove(&cpu.r[0]) {
        Some(_) => 0,
        None => SCE_NGS_ERROR,
    };
}

/// `sceNgsPatchGetInfo(patch, audio properties *, delivery *)`.
pub fn patch_get_info(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (patch, props, delivery) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let info = {
        let n = ngs();
        let channels = |voice: u32| {
            n.voices
                .get(&voice)
                .and_then(|v| n.racks.get(&v.rack))
                .map_or(2, |r| r.channels)
        };
        n.patches.get(&patch).map(|p| {
            (
                [
                    channels(p.source),
                    channels(p.dest),
                    p.volume[0][0].to_bits(),
                    p.volume[0][1].to_bits(),
                    p.volume[1][0].to_bits(),
                    p.volume[1][1].to_bits(),
                ],
                [p.source, p.output, p.sub, p.dest, p.input],
            )
        })
    };
    let Some((a, d)) = info else {
        cpu.r[0] = SCE_NGS_ERROR_INVALID_ARG;
        return;
    };
    for (at, words) in [(props, &a[..]), (delivery, &d[..])] {
        for (i, w) in words.iter().enumerate().filter(|_| at != 0) {
            write_u32(cpu, mem, at + 4 * i as u32, *w);
        }
    }
    cpu.r[0] = 0;
}

/// `sceNgsVoicePatchSetVolumesMatrix(patch, const SceNgsVolumeMatrix *)`.
pub fn set_volumes_matrix(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (patch, matrix) = (cpu.r[0], cpu.r[1]);
    let v: [f32; 4] =
        std::array::from_fn(|i| f32::from_bits(read_u32(cpu, mem, matrix + 4 * i as u32)));
    cpu.r[0] = match ngs().patches.get_mut(&patch) {
        Some(p) => {
            p.volume = [[v[0], v[1]], [v[2], v[3]]];
            0
        }
        None => SCE_NGS_ERROR_INVALID_ARG,
    };
}

// ---- the update ------------------------------------------------------------------------------

/// `sceNgsSystemUpdate(system)`: one granularity of sound from every playing voice.
pub fn system_update(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let system = cpu.r[0];
    let (granularity, rate, order) = {
        let n = ngs();
        let Some(s) = n.systems.get(&system) else {
            cpu.r[0] = SCE_NGS_ERROR_INVALID_ARG;
            return;
        };
        let mut order: Vec<(u32, u32)> = n
            .playing
            .iter()
            .filter(|v| {
                n.voices
                    .get(v)
                    .and_then(|v| n.racks.get(&v.rack))
                    .is_some_and(|r| r.system == system)
            })
            .map(|v| (*v, height(&n, *v, 0)))
            .collect();
        order.sort_by_key(|(_, h)| std::cmp::Reverse(*h));
        (s.granularity as usize, s.rate, order)
    };
    let mut inputs: HashMap<u32, Vec<[f32; 2]>> = HashMap::new();
    for (handle, _) in order {
        let product = match kind_of(handle) {
            Some(Kind::Template1) => play(cpu, mem, handle, granularity, rate),
            Some(Kind::Master) => {
                let mixed = inputs
                    .remove(&handle)
                    .unwrap_or_else(|| vec![[0.0; 2]; granularity]);
                let mut n = ngs();
                if let Some(v) = n.voices.get_mut(&handle) {
                    v.output = mixed
                        .iter()
                        .flatten()
                        .flat_map(|s| ((s * 32768.0) as i16).to_le_bytes())
                        .collect();
                    v.updates = v.updates.wrapping_add(1);
                }
                continue;
            }
            None => continue,
        };
        let Some(product) = product else { continue };
        let n = ngs();
        let channels = |voice: u32| {
            n.voices
                .get(&voice)
                .and_then(|v| n.racks.get(&v.rack))
                .map_or(2, |r| r.channels)
        };
        for p in n.patches.values().filter(|p| p.source == handle) {
            let mut m = p.volume;
            if channels(p.source) == 1 {
                m[1] = [0.0; 2];
            }
            if channels(p.dest) == 1 {
                m[0][1] = 0.0;
                m[1][1] = 0.0;
            }
            let input = inputs
                .entry(p.dest)
                .or_insert_with(|| vec![[0.0; 2]; granularity]);
            for (to, from) in input.iter_mut().zip(&product) {
                for (c, to) in to.iter_mut().enumerate() {
                    *to = (*to + from[0] * m[0][c] + from[1] * m[1][c]).clamp(-1.0, 1.0);
                }
            }
        }
    }
    cpu.r[0] = 0;
}

fn kind_of(voice: u32) -> Option<Kind> {
    let n = ngs();
    let rack = n.voices.get(&voice)?.rack;
    Some(n.racks.get(&rack)?.kind)
}

/// A player's sound for one update, making its callbacks on the way; `None` if it stopped playing
/// before this (a callback killed it).
fn play(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    handle: u32,
    need: usize,
    rate: u32,
) -> Option<Vec<[f32; 2]>> {
    let generation = {
        let n = ngs();
        let v = n.voices.get(&handle)?;
        if !v.active {
            return None;
        }
        v.generation
    };
    loop {
        let mut guard = ngs();
        let n = &mut *guard;
        let v = n.voices.get_mut(&handle)?;
        if v.generation != generation {
            return None;
        }
        let p = player_params(&v.modules[0], mem)?;
        let step = f64::from(p.frequency) * f64::from(p.scalar) / f64::from(rate);
        match advance(&mut v.player, &p, need, step, mem) {
            Ok(finished) => {
                let count = v.player.ready(step).min(need);
                let mut sound = v.player.take(count, step);
                sound.resize(need, [0.0; 2]);
                let made = (count * p.channels) as i32;
                v.player.samples = v.player.samples.wrapping_add(made);
                v.player.samples_total = v.player.samples_total.wrapping_add(made);
                v.updates = v.updates.wrapping_add(1);
                if finished {
                    stop(n, handle);
                }
                return Some(sound);
            }
            Err(event) => {
                let (callback, user, rack) = (v.modules[0].callback, v.modules[0].user, v.rack);
                drop(guard);
                if callback == 0 {
                    continue;
                }
                // SceNgsCallbackInfo, on the thread's stack.
                let sp = cpu.r[13];
                let at = (sp - 32) & !7;
                let info = [
                    handle,
                    rack,
                    PLAYER_MODULE,
                    event.reason,
                    event.detail,
                    event.pointer,
                    user,
                ];
                for (i, w) in info.into_iter().enumerate() {
                    write_u32(cpu, mem, at + 4 * i as u32, w);
                }
                cpu.r[13] = at;
                guest_call(cpu, mem, callback, &[at]);
                cpu.r[13] = sp;
            }
        }
    }
}

/// HEVAG's predictors (vgmstream / Vita3K): four coefficients over the last four samples.
const HEVAG: [[i16; 4]; 128] = [
    [0, 0, 0, 0],
    [7680, 0, 0, 0],
    [14720, -6656, 0, 0],
    [12544, -7040, 0, 0],
    [15616, -7680, 0, 0],
    [14731, -7059, 0, 0],
    [14507, -7366, 0, 0],
    [13920, -7522, 0, 0],
    [13133, -7680, 0, 0],
    [12028, -7680, 0, 0],
    [10764, -7680, 0, 0],
    [9359, -7680, 0, 0],
    [7832, -7680, 0, 0],
    [6201, -7680, 0, 0],
    [4488, -7680, 0, 0],
    [2717, -7680, 0, 0],
    [910, -7680, 0, 0],
    [-910, -7680, 0, 0],
    [-2717, -7680, 0, 0],
    [-4488, -7680, 0, 0],
    [-6201, -7680, 0, 0],
    [-7832, -7680, 0, 0],
    [-9359, -7680, 0, 0],
    [-10764, -7680, 0, 0],
    [-12028, -7680, 0, 0],
    [-13133, -7680, 0, 0],
    [-13920, -7522, 0, 0],
    [-14507, -7366, 0, 0],
    [-14731, -7059, 0, 0],
    [5376, -9216, 3328, -3072],
    [-6400, -7168, -3328, -2304],
    [-10496, -7424, -3584, -1024],
    [-167, -2722, -494, -541],
    [-7430, -2221, -2298, 424],
    [-8001, -3166, -2814, 289],
    [6018, -4750, 2649, -1298],
    [3798, -6946, 3875, -1216],
    [-8237, -2596, -2071, 227],
    [9199, 1982, -1382, -2316],
    [13021, -3044, -3792, 1267],
    [13112, -4487, -2250, 1665],
    [-1668, -3744, -6456, 840],
    [7819, -4328, 2111, -506],
    [9571, -1336, -757, 487],
    [10032, -2562, 300, 199],
    [-4745, -4122, -5486, -1493],
    [-5896, 2378, -4787, -6947],
    [-1193, -9117, -1237, -3114],
    [2783, -7108, -1575, -1447],
    [-7334, -2062, -2212, 446],
    [6127, -2577, -315, -18],
    [9457, -1858, 102, 258],
    [7876, -4483, 2126, -538],
    [-7172, -1795, -2069, 482],
    [-7358, -2102, -2233, 440],
    [-9170, -3509, -2674, -391],
    [-2638, -2647, -1929, -1637],
    [1873, 9183, 1860, -5746],
    [9214, 1859, -1124, -2427],
    [13204, -3012, -4139, 1370],
    [12437, -4792, -256, 622],
    [-2653, -1144, -3182, -6878],
    [9331, -1048, -828, 507],
    [1642, -620, -946, -4229],
    [4246, -7585, -533, -2259],
    [-8988, -3891, -2807, 44],
    [-2562, -2735, -1730, -1899],
    [3182, -483, -714, -1421],
    [7937, -3844, 2821, -1019],
    [10069, -2609, 314, 195],
    [8400, -3297, 1551, -155],
    [-8529, -2775, -2432, -336],
    [9477, -1882, 108, 256],
    [75, -2241, -298, -6937],
    [-9143, -4160, -2963, 5],
    [-7270, -1958, -2156, 460],
    [-2740, 3745, 5936, -1089],
    [8993, 1948, -683, -2704],
    [13101, -2835, -3854, 1055],
    [9543, -1961, 130, 250],
    [5272, -4270, 3124, -3157],
    [-7696, -3383, -2907, -456],
    [7309, 2523, 434, -2461],
    [10275, -2867, 391, 172],
    [10940, -3721, 665, 97],
    [24, -310, -1262, 320],
    [-8122, -2411, -2311, -271],
    [-8511, -3067, -2337, 163],
    [326, -3846, 419, -933],
    [8895, 2194, -541, -2880],
    [12073, -1876, -2017, -601],
    [8729, -3423, 1674, -169],
    [12950, -3847, -3007, 1946],
    [10038, -2570, 302, 198],
    [9385, -2757, 1008, 41],
    [-4720, -5006, -2852, -1161],
    [7869, -4326, 2135, -501],
    [2450, -8597, 1299, -2780],
    [10192, -2763, 360, 181],
    [11313, -4213, 833, 53],
    [10154, -2716, 345, 185],
    [9638, -1417, -737, 482],
    [3854, -4554, 2843, -3397],
    [6699, -5659, 2249, -1074],
    [11082, -3908, 728, 80],
    [-1026, -9810, -805, -3462],
    [10396, -3746, 1367, -96],
    [10287, 988, -1915, -1437],
    [7953, 3878, -764, -3263],
    [12689, -3375, -3354, 2079],
    [6641, 3166, 231, -2089],
    [-2348, -7354, -1944, -4122],
    [9290, -4039, 1885, -246],
    [4633, -6403, 1748, -1619],
    [11247, -4125, 802, 61],
    [9807, -2284, 219, 222],
    [9736, -1536, -706, 473],
    [8440, -3436, 1562, -176],
    [9307, -1021, -835, 509],
    [1698, -9025, 688, -3037],
    [10214, -2791, 368, 179],
    [8390, 3248, -758, -2989],
    [7201, 3316, 46, -2614],
    [-88, -7809, -538, -4571],
    [6193, -5189, 2760, -1245],
    [12325, -1290, -3284, 253],
    [13064, -4075, -2824, 1877],
    [5333, 2999, 775, -1132],
];

#[cfg(test)]
mod tests {
    use super::*;

    fn params(buffers: [Buffer; BUFFERS], channels: usize) -> PlayerParams {
        PlayerParams {
            buffers,
            frequency: 48_000.0,
            scalar: 1.0,
            start_bytes: 0,
            channels,
            adpcm: false,
            start_buffer: 0,
        }
    }

    const EMPTY: Buffer = Buffer {
        data: 0,
        bytes: 0,
        loops: 0,
        next: -1,
    };

    fn buffer(data: u32, bytes: i32, loops: i16, next: i16) -> Buffer {
        Buffer {
            data,
            bytes,
            loops,
            next,
        }
    }

    /// Two buffers play one after the other, the game hearing of each change.
    #[test]
    fn buffers_play_in_turn_then_end() {
        let mut mem = GuestMemory::new(0x1000).unwrap();
        for i in 0..64u32 {
            mem.write_u16(0x100 + 2 * i, (i * 256) as u16).unwrap();
        }
        let p = params(
            [
                buffer(0x100, 32, 0, 1),
                buffer(0x120, 32, 0, -1),
                EMPTY,
                EMPTY,
            ],
            1,
        );
        let mut player = Player::default();
        player.start(&p);
        let swapped = Event {
            reason: SWAPPED_BUFFER,
            detail: 0,
            pointer: 0x120,
        };
        assert_eq!(advance(&mut player, &p, 24, 1.0, &mem), Err(swapped));
        assert_eq!(player.buffer, 1);
        assert_eq!(advance(&mut player, &p, 24, 1.0, &mem), Ok(false));
        let sound = player.take(24, 1.0);
        assert_eq!(sound[3], [3.0 / 128.0; 2]);
        assert_eq!(sound[20], [20.0 / 128.0; 2]);
        let end = Event {
            reason: END_OF_DATA,
            detail: 0,
            pointer: 0,
        };
        assert_eq!(advance(&mut player, &p, 24, 1.0, &mem), Err(end));
        assert_eq!(advance(&mut player, &p, 24, 1.0, &mem), Ok(true));
        assert_eq!(player.bytes, 64);
    }

    /// A looping buffer starts over as often as it says, or for ever.
    #[test]
    fn loops() {
        let mem = GuestMemory::new(0x1000).unwrap();
        let p = params([buffer(0x100, 8, 1, -1), EMPTY, EMPTY, EMPTY], 2);
        let mut player = Player::default();
        player.start(&p);
        let reasons: Vec<u32> = std::iter::from_fn(|| {
            advance(&mut player, &p, 100, 1.0, &mem)
                .err()
                .map(|e| e.reason)
        })
        .collect();
        assert_eq!(reasons, [LOOPED_BUFFER, END_OF_DATA]);
    }

    /// Half the rate: every other output frame is between two source frames.
    #[test]
    fn slower_streams_are_interpolated() {
        let mut player = Player {
            frames: vec![[0.0; 2], [1.0, -1.0], [0.0; 2]],
            ..Player::default()
        };
        assert_eq!(player.ready(0.5), 4);
        let sound = player.take(4, 0.5);
        assert_eq!(sound, [[0.0, 0.0], [0.5, -0.5], [1.0, -1.0], [0.5, -0.5]]);
    }

    /// No predictor, shift 8: nibbles times 16, low nibble first.
    #[test]
    fn hevag_without_prediction() {
        let mut frame = [0u8; 16];
        frame[0] = 8;
        frame[2] = 0xF1;
        let mut out = [0i16; 28];
        hevag(&frame, &mut [0; 4], &mut out, 0, 1);
        assert_eq!(&out[..3], &[16, -16, 0]);
        // Coefficient 1 keeps 7680/8192 of the last sample.
        let mut frame = [0u8; 16];
        frame[0] = 0x18;
        hevag(&frame, &mut [1000, 0, 0, 0], &mut out, 0, 1);
        assert_eq!(out[0], 937);
    }
}
