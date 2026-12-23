//! Capturing GXM work as a draw stream (`divax_engine::stream`): what each draw needs, gathered from
//! the GXM calls, one frame per display-queue entry. `DIVAX_DUMP_FRAMES=120,300` writes those
//! frames to `DIVAX_DUMP_DIR` (default `divax-dump`) as JSON, with every GXP program they use
//! (`programs/<hash>.gxp` and its parsed form) — test data for the shader and drawing work.
//! A live renderer ([`enable_live`]) is given frames with their data in memory instead, when it
//! asks for one ([`request_live`]).

use divax_engine::gxp::Program;
use divax_engine::stream::{
    Attribute, Blend, Blob, ColorSurface, DepthSurface, Draw, FragmentProgram, Frame, Scene, State,
    StreamLayout, Texture, VertexProgram,
};
use divax_rt::GuestMemory;
use divax_rt::exec::{FastMap, FastSet};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// A patched program handle's description.
#[derive(Debug, Clone)]
pub enum Patched {
    Vertex(VertexProgram),
    Fragment(FragmentProgram),
}

const FAST_STREAMS: usize = 16;
const FAST_TEXTURES: usize = 16;

/// Per-context state the next draw uses.
#[derive(Debug, Clone, Default)]
pub struct ContextState {
    vertex_streams: [u32; FAST_STREAMS],
    vertex_streams_mask: u16,
    extra_streams: BTreeMap<u32, u32>,
    textures: [Option<Texture>; FAST_TEXTURES],
    extra_textures: BTreeMap<u32, Texture>,
    pub state: State,
}

impl ContextState {
    pub fn set_vertex_stream(&mut self, index: u32, address: u32) {
        if let Some(slot) = self.vertex_streams.get_mut(index as usize) {
            *slot = address;
            self.vertex_streams_mask |= 1u16 << index;
        } else {
            self.extra_streams.insert(index, address);
        }
    }

    pub fn set_texture(&mut self, index: u32, texture: Texture) {
        if let Some(slot) = self.textures.get_mut(index as usize) {
            *slot = Some(texture);
        } else {
            self.extra_textures.insert(index, texture);
        }
    }

    fn collect_streams(&self) -> Vec<(u32, u32)> {
        let mut out = Vec::with_capacity(
            self.vertex_streams_mask.count_ones() as usize + self.extra_streams.len(),
        );
        let mut mask = self.vertex_streams_mask;
        while mask != 0 {
            let i = mask.trailing_zeros();
            out.push((i, self.vertex_streams[i as usize]));
            mask &= mask - 1;
        }
        out.extend(self.extra_streams.iter().map(|(&i, &a)| (i, a)));
        out
    }

    fn collect_textures(&self) -> Vec<(u32, Texture)> {
        let mut out = Vec::with_capacity(8 + self.extra_textures.len());
        for (i, t) in self.textures.iter().enumerate() {
            if let Some(t) = t {
                out.push((i as u32, *t));
            }
        }
        out.extend(self.extra_textures.iter().map(|(&i, &t)| (i, t)));
        out
    }
}

struct KeptEntry {
    blob: Blob,
    data: Arc<Vec<u8>>,
    used: u64,
    /// Frames in a row it was found unchanged.
    stable: u8,
    /// Write-watch epoch ([`divax_rt::watch`]) since which the data is known unchanged.
    watched: Option<u64>,
}

#[derive(Default)]
struct Capture {
    patched: FastMap<u32, Patched>,
    /// GXP bytes by hash, for dumping.
    gxp: BTreeMap<u64, Arc<Vec<u8>>>,
    contexts: FastMap<u32, ContextState>,
    frame: Frame,
    scene_open: bool,
    frame_draws: usize,
    frame_new_programs: usize,
    /// Frames to dump, and the programs seen so far (to report what is new).
    dump: BTreeSet<u64>,
    seen_programs: FastSet<u64>,
    /// The frame being recorded, and the memory blobs written so far.
    next: u64,
    blobs: BTreeSet<u64>,
    /// Where live frames go, and the data of the one being recorded.
    live: Option<SyncSender<LiveFrame>>,
    recording: Option<Recording>,
    /// Cached textures and large static vertex/index buffers of live frames, by address and size.
    kept: FastMap<(u32, u32), KeptEntry>,
    kept_bytes: usize,
    /// Units the fragment programs sample, by hash.
    samplers: FastMap<u64, Arc<Vec<u32>>>,
    /// Colour surfaces the live renderer draws, by address, with the last such frame.
    surfaces: FastMap<u32, u64>,
    /// Data problems already reported.
    reported: BTreeSet<String>,
    /// The largest index of index data by (address, bytes, index size), with the data's hash.
    index_max: FastMap<(u32, u32, u32), (u64, u32)>,
    /// Direct mode: frames given to the renderer whose GPU work the engine has not waited for.
    in_flight: std::collections::VecDeque<u64>,
}

/// Frames a texture or static buffer is kept for after it was last used.
const KEPT_FRAMES: u64 = 120;
/// Frames a kept buffer must stay the same before it is write-watched instead of hashed.
const STABLE_FRAMES: u8 = 8;
/// Upper RAM budget for live-capture kept buffers/textures (important for 8 GB systems).
const KEPT_MAX_BYTES: usize = 128 << 20;

/// The data of a live frame being recorded.
#[derive(Default)]
struct Recording {
    data: FastMap<u64, Arc<Vec<u8>>>,
    /// Buffers already hashed/read this frame, by address and size.
    cached: FastMap<(u32, u32), Blob>,
}

/// A frame with the programs and memory its draws use.
pub struct LiveFrame {
    pub frame: Frame,
    /// When the game handed the frame over.
    pub made: std::time::Instant,
    data: FastMap<u64, Arc<Vec<u8>>>,
}

/// The GXP bytes of a program the game registered, by hash. Parsed programs are cached in the
/// renderer, so this is only called the first time a program is drawn; keeping it out of every
/// frame removes a per-frame map build from the guest's display thread.
pub fn program_bytes(hash: u64) -> Option<Arc<Vec<u8>>> {
    capture().gxp.get(&hash).cloned()
}

impl divax_engine::raster::Store for LiveFrame {
    fn program(&self, hash: u64) -> Option<Arc<Vec<u8>>> {
        program_bytes(hash)
    }
    fn blob(&self, hash: u64) -> Option<Arc<Vec<u8>>> {
        self.data.get(&hash).cloned()
    }
}

/// How many more frames the renderer has asked for.
static WANTED: AtomicU32 = AtomicU32::new(0);

/// Ensure at least `min` upcoming frames are requested from the live capture loop.
pub fn request_live_min(min: u32) {
    WANTED.fetch_max(min, Ordering::AcqRel);
}

/// Give a renderer frames with bounded backpressure so fast guest loops do not overflow the
/// queue or force `render_gpu` to drop offscreen draw frames. One frame may wait while the
/// renderer draws the one it holds; deeper queues made the renderer draw several frames behind
/// for every presented frame at high frame rates, halving the presented rate and causing the
/// scale to pump.
pub fn enable_live() -> Receiver<LiveFrame> {
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let mut c = capture();
    c.live = Some(send);
    if c.recording.is_none() {
        c.recording = Some(Recording::default());
    }
    receive
}

// ---- direct mode ---------------------------------------------------------------------------
//
// The GPU reads the game's memory itself (one buffer over the whole guest space, no copy), the
// way the Vita's GPU does: a frame carries addresses, not data. The engine rotates what it
// writes per frame through three buffers, so before it starts frame k+1 the GPU must be done
// with frame k-2: the
// display-queue entry of frame k waits for that ([`end_frame`]).
//
// Measured: the engine's per-frame vertex ring has three parts it takes in turn (`0xa2700030`,
// `0xa2800030`, `0xa2900030`, then the first again), so frame k+1 overwrites what frame k-2
// drew from: the GPU may still be on frame k-1 then. `DIVAX_FRAMES_AHEAD=1` waits for k-1.

static DIRECT: AtomicBool = AtomicBool::new(false);
static GUEST: OnceLock<GuestMemory> = OnceLock::new();

/// Frames whose GPU work is done (or which were dropped unrendered), until the engine has waited.
fn done() -> &'static (Mutex<BTreeSet<u64>>, Condvar) {
    static D: OnceLock<(Mutex<BTreeSet<u64>>, Condvar)> = OnceLock::new();
    D.get_or_init(|| (Mutex::new(BTreeSet::new()), Condvar::new()))
}

/// Frames the GPU may still be drawing when the engine starts the next one.
/// How many frames the guest may be ahead of the renderer before its display
/// thread waits for the GPU: deeper absorbs a host burst (an upload-heavy
/// frame) without the guest stalling on it; the cost is one more frame of
/// guest buffers in flight, not present latency.
fn frames_ahead() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("DIVAX_FRAMES_AHEAD")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| (1..=4).contains(n))
            .unwrap_or(2)
    })
}

/// Draw from guest memory directly: every frame goes to the renderer, with no data copied.
pub fn enable_direct() {
    DIRECT.store(true, Ordering::Release);
}

pub(crate) fn direct() -> bool {
    DIRECT.load(Ordering::Acquire)
}

/// The guest space (host base, size) once the game has drawn.
pub fn guest_region() -> Option<(*mut u8, usize)> {
    GUEST.get().map(|m| (m.base(), m.size()))
}

/// The renderer is done with frame `index`: the GPU finished it, or it was dropped.
pub fn frame_done(index: u64) {
    let (set, changed) = done();
    set.lock().unwrap_or_else(|e| e.into_inner()).insert(index);
    changed.notify_all();
}

/// Wait until frame `index` is done. A renderer that stops answering (window closed, an error)
/// must not hang the game: after a while it goes on.
fn wait_done(index: u64) {
    let (set, changed) = done();
    let mut s = set.lock().unwrap_or_else(|e| e.into_inner());
    let started = std::time::Instant::now();
    let deadline = started + Duration::from_millis(250);
    // With `DIVAX_LOG_FPS`: every wait long enough to cost the game a frame.
    static LOG: OnceLock<bool> = OnceLock::new();
    let log = *LOG.get_or_init(|| std::env::var_os("DIVAX_LOG_FPS").is_some_and(|v| v != "0"));

    while !s.contains(&index) {
        let now = std::time::Instant::now();
        if now >= deadline {
            static ONCE: AtomicBool = AtomicBool::new(false);
            if !ONCE.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "[gxm] frame {index}: the GPU did not finish within 250 ms, continuing without waiting"
                );
            }
            break;
        }
        s = changed
            .wait_timeout(s, deadline - now)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    let waited = started.elapsed();
    if log && waited >= Duration::from_millis(4) {
        eprintln!(
            "[gxm] waited {:.1} ms for the GPU to finish frame {index}",
            waited.as_secs_f32() * 1000.0
        );
    }
    *s = s.split_off(&(index + 1));
}

/// A texture's contents' version: the same number while its memory is unchanged.
///
/// Not write-watched: protecting pages the GPU has mapped makes it rebuild its page tables, a
/// half-second stall. Checked at its first use in a frame instead: a sparse sample every frame
/// catches a texture loaded over another at once; a full hash, every frame for textures seen
/// changing (movie pictures, glyph atlases) and every [`FULL_EVERY`] frames for the rest, catches
/// small edits.
pub fn texture_version(address: u32, size: u32, frame: u64) -> u64 {
    let Some(mem) = GUEST.get() else {
        return 0;
    };
    let Some(bytes) = mem.slice(address, size) else {
        return 0;
    };
    texture_version_for_bytes(address, bytes, frame)
}

struct TexVersionEntry {
    version: u64,
    hash: u64,
    sample: u64,
    frame: u64,
    next_full: u64,
    changes: u32,
    changed: u64,
}

fn texture_versions() -> &'static Mutex<FastMap<(u32, u32), TexVersionEntry>> {
    static T: OnceLock<Mutex<FastMap<(u32, u32), TexVersionEntry>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(FastMap::default()))
}

/// Remove cached/versioned snapshots overlapping `[address, address + size)` after a CPU-side
/// write (`sceGxmTransferCopy`, `sceAvcdecDecode`) so the next draw sees the new pixels at once.
pub(crate) fn invalidate_range(address: u32, size: u32) {
    if address == 0 || size == 0 {
        return;
    }
    let start = u64::from(address);
    let end = start + u64::from(size);
    let overlaps = |a: u32, s: u32| -> bool {
        let a0 = u64::from(a);
        a0 < end && a0 + u64::from(s) > start
    };
    {
        let c = &mut *capture();
        let kept_bytes = &mut c.kept_bytes;
        c.kept.retain(|&(a, s), entry| {
            let gone = overlaps(a, s);
            if gone {
                *kept_bytes = kept_bytes.saturating_sub(entry.data.len());
            }
            !gone
        });
        if let Some(r) = &mut c.recording {
            r.cached.retain(|&(a, s), _| !overlaps(a, s));
        }
    }
    let mut tv = texture_versions()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    tv.retain(|&(a, s), _| !overlaps(a, s));
}

fn texture_version_for_bytes(address: u32, bytes: &[u8], frame: u64) -> u64 {
    let size = bytes.len() as u32;
    const FULL_EVERY: u64 = 60;
    /// Frames unchanged before a changing texture is checked like the rest again.
    const CALM: u64 = 300;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut t = texture_versions()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if t.len() > 8192 {
        t.retain(|_, e| frame.saturating_sub(e.frame) <= KEPT_FRAMES);
    }
    // Spread the full checks of textures over frames.
    let jitter = u64::from(address >> 12) % FULL_EVERY;
    if let Some(e) = t.get_mut(&(address, size)) {
        if e.frame == frame {
            return e.version;
        }
        e.frame = frame;
        let sample = sample_hash(bytes);
        let changing = e.changes >= 2 && frame.saturating_sub(e.changed) < CALM;
        if changing || sample != e.sample || frame >= e.next_full {
            e.next_full = frame + FULL_EVERY;
            let hash = divax_engine::fast_hash(bytes);
            if hash != e.hash {
                e.hash = hash;
                e.version = NEXT.fetch_add(1, Ordering::Relaxed);
                e.changes = e.changes.saturating_add(1);
                e.changed = frame;
            }
        }
        e.sample = sample;
        return e.version;
    }
    let version = NEXT.fetch_add(1, Ordering::Relaxed);
    let hash = divax_engine::fast_hash(bytes);
    t.insert(
        (address, size),
        TexVersionEntry {
            version,
            hash,
            sample: sample_hash(bytes),
            frame,
            next_full: frame + 1 + jitter,
            changes: 0,
            changed: 0,
        },
    );
    version
}

/// A hash of every 1024th word of `bytes`, and the last: cheap, and different for nearly any
/// new picture (full hash for tiny textures up to 64 bytes so `< 8`-byte updates are never missed).
fn sample_hash(bytes: &[u8]) -> u64 {
    if bytes.len() <= 64 {
        return divax_engine::fast_hash(bytes);
    }
    let mut h = bytes.len() as u64;
    for at in (0..bytes.len().saturating_sub(7))
        .step_by(1024)
        .chain([bytes.len().saturating_sub(8)])
    {
        if let Some(w) = bytes.get(at..at + 8) {
            let w = u64::from_le_bytes(w.try_into().unwrap_or_default());
            h = (h ^ w).wrapping_mul(0x517c_c1b7_2722_0a95).rotate_left(27);
        }
    }
    h
}

fn capture() -> MutexGuard<'static, Capture> {
    static C: OnceLock<Mutex<Capture>> = OnceLock::new();
    C.get_or_init(|| {
        let dump = std::env::var("DIVAX_DUMP_FRAMES")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        Mutex::new(Capture {
            dump,
            ..Capture::default()
        })
    })
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

static DUMP_NEXT: AtomicBool = AtomicBool::new(false);

/// Ask for the next full frame to be dumped to `DIVAX_DUMP_DIR` (bound to F12).
pub fn dump_next_frame() {
    DUMP_NEXT.store(true, Ordering::Relaxed);
}

fn dump_dir() -> PathBuf {
    std::env::var_os("DIVAX_DUMP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("divax-dump"))
}

/// Where the programs the game registers are kept (the shader cache's `programs`), if anywhere.
static PROGRAM_DIR: OnceLock<PathBuf> = OnceLock::new();
static REGISTERED: AtomicU64 = AtomicU64::new(0);

/// Keep every program the game registers in `dir`, as `<hash>.gxp`.
pub fn keep_programs_in(dir: PathBuf) {
    let _ = PROGRAM_DIR.set(dir);
}

/// How many programs the game has registered so far.
pub fn registered_programs() -> u64 {
    REGISTERED.load(Ordering::Relaxed)
}

/// The game registered the program at `header` with a shader patcher.
pub(crate) fn registered(mem: &GuestMemory, header: u32) {
    let hash = gxp_hash(mem, header);
    REGISTERED.fetch_add(1, Ordering::Relaxed);
    if let Some(dir) = PROGRAM_DIR.get() {
        let file = dir.join(format!("{hash:016x}.gxp"));
        if !file.is_file()
            && let Some(bytes) = capture().gxp.get(&hash).cloned()
        {
            let _ =
                std::fs::create_dir_all(dir).and_then(|()| std::fs::write(file, bytes.as_slice()));
        }
    }
}

/// The GXP at `header`: its hash, keeping its bytes for dumps.
fn gxp_hash(mem: &GuestMemory, header: u32) -> u64 {
    let size = mem
        .read_bytes(header, 16)
        .and_then(|h| divax_engine::gxp::declared_size(&h).ok())
        .unwrap_or(0)
        .min(1 << 20);
    let bytes = mem.read_bytes(header, size).unwrap_or_default();
    let hash = divax_engine::hash64(&bytes);
    // With `DIVAX_DUMP_DIR` every program the game patches is kept, drawn with or not.
    static DUMP_PROGRAMS: OnceLock<bool> = OnceLock::new();
    if *DUMP_PROGRAMS.get_or_init(|| std::env::var_os("DIVAX_DUMP_DIR").is_some())
        && !capture().gxp.contains_key(&hash)
    {
        let dir = dump_dir().join("programs");
        let file = dir.join(format!("{hash:016x}.gxp"));
        if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(file, &bytes)) {
            eprintln!("[gxm] cannot dump program {hash:016x}: {e}");
        }
    }
    capture().gxp.entry(hash).or_insert_with(|| Arc::new(bytes));
    hash
}

/// A vertex program patched from `gxp` with `count` 8-byte attributes and 4-byte streams.
pub(crate) fn patched_vertex(
    mem: &GuestMemory,
    handle: u32,
    gxp: u32,
    attributes: &[u8],
    streams: &[u8],
) {
    let hash = gxp_hash(mem, gxp);
    let attributes = attributes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|a| Attribute {
            stream: u16::from_le_bytes([a[0], a[1]]),
            offset: u16::from_le_bytes([a[2], a[3]]),
            format: a[4],
            components: a[5],
            register: u16::from_le_bytes([a[6], a[7]]),
        })
        .collect();
    let streams = streams
        .as_chunks::<4>()
        .0
        .iter()
        .map(|s| StreamLayout {
            stride: u16::from_le_bytes([s[0], s[1]]),
            index_source: u16::from_le_bytes([s[2], s[3]]),
        })
        .collect();
    capture().patched.insert(
        handle,
        Patched::Vertex(VertexProgram {
            gxp,
            hash,
            attributes,
            streams,
        }),
    );
}

pub(crate) fn patched_fragment(
    mem: &GuestMemory,
    handle: u32,
    gxp: u32,
    output_format: u32,
    msaa: u32,
    blend: Option<u32>,
) {
    let hash = gxp_hash(mem, gxp);
    capture().patched.insert(
        handle,
        Patched::Fragment(FragmentProgram {
            gxp,
            hash,
            output_format,
            msaa,
            blend: blend.map(Blend::from_word),
        }),
    );
}

pub(crate) fn released(handle: u32) {
    capture().patched.remove(&handle);
}

/// Change the state of context `ctx` for the draws that follow.
pub(crate) fn with_state(ctx: u32, f: impl FnOnce(&mut ContextState)) {
    f(capture().contexts.entry(ctx).or_default());
}

/// `sceGxmBeginScene`: a new scene on `color` (and `depth`).
pub(crate) fn begin_scene(color: ColorSurface, depth: Option<DepthSurface>) {
    let mut c = capture();
    let now = c.next;
    // Only what the live renderer will draw: frames it is not given are not there to sample.
    if c.recording.is_some() {
        c.surfaces.insert(color.data, now);
    }
    c.frame.scenes.push(Scene {
        color,
        depth,
        draws: Vec::new(),
    });
    c.scene_open = true;
}

pub(crate) fn end_scene() {
    capture().scene_open = false;
}

/// What a draw call adds to the stream.
pub struct DrawCall {
    pub ctx: u32,
    pub vertex_program: u32,
    pub fragment_program: u32,
    pub primitive: u32,
    pub index_format: u32,
    pub indices: u32,
    pub index_count: u32,
    pub vertex_uniforms: (u32, u32),
    pub fragment_uniforms: (u32, u32),
}

/// The memory a draw reads: indices, the vertex range they reach, uniforms, and the top level of
/// each texture its fragment program samples.
fn draw_data(c: &mut Capture, mem: &GuestMemory, draw: &Draw) -> Vec<Blob> {
    let index_bytes = if draw.index_format == 0 { 2 } else { 4 };
    let index_len = draw.index_count * index_bytes;
    let dumping = c.dump.contains(&c.next);
    let mut blobs = Vec::with_capacity(4 + draw.vertex_streams.len() + draw.textures.len());
    // The indices first: the vertex ranges depend on the largest one, which is known from the
    // last time the same index data was seen (static meshes draw the same buffer every frame).
    let mut last = 0;
    if let Some(blob) = range_blob(c, mem, (draw.indices, index_len), false, dumping) {
        let key = (draw.indices, index_len, index_bytes);
        last = match c.index_max.get(&key) {
            Some(&(hash, max)) if hash == blob.hash => max,
            _ => {
                let max = mem
                    .slice(draw.indices, index_len)
                    .map_or(0, |indices| max_index(indices, index_bytes));
                if c.index_max.len() > 16384 {
                    c.index_max.clear();
                }
                c.index_max.insert(key, (blob.hash, max));
                max
            }
        };
        blobs.push(blob);
    }
    let mut ranges = vec![draw.vertex_uniforms, draw.fragment_uniforms];
    if let Some(v) = &draw.vertex {
        for (index, address) in &draw.vertex_streams {
            // The last vertex may read past its stride: to the end of its furthest attribute.
            let reach = v
                .attributes
                .iter()
                .filter(|a| u32::from(a.stream) == *index)
                .map(|a| {
                    let elem = match a.format {
                        0 | 1 | 4 | 5 => 1u32,
                        2 | 3 | 6 | 7 | 8 => 2,
                        _ => 4,
                    };
                    u32::from(a.offset) + u32::from(a.components) * elem
                })
                .max();
            if let (Some(layout), Some(reach)) = (v.streams.get(*index as usize), reach) {
                ranges.push((*address, last * u32::from(layout.stride) + reach));
            }
        }
    }
    let samplers = draw
        .fragment
        .as_ref()
        .map(|f| samplers(c, f.hash))
        .unwrap_or_default();
    // A texture the renderer has as a surface is taken from there.
    let now = c.next;
    let surfaces = &c.surfaces;
    let drawn = |address: u32| {
        surfaces
            .get(&address)
            .is_some_and(|f| now.saturating_sub(*f) <= divax_engine::raster::surface_life())
    };
    let mut textures = BTreeSet::new();
    for (unit, texture) in &draw.textures {
        if samplers.contains(unit) {
            let skip = !dumping
                && divax_engine::texture::can_be_color_surface(texture)
                && drawn(texture.data);
            match divax_engine::texture::capture_size(texture) {
                Ok(size) if !skip => {
                    textures.insert((texture.data, size));
                }
                Ok(_) => {}
                Err(e) => {
                    let what = format!("unit {unit}: {e}");
                    if c.reported.insert(what.clone()) {
                        eprintln!("[gxm] dump: {what}");
                    }
                }
            }
        }
    }
    for key in ranges {
        blobs.extend(range_blob(c, mem, key, false, dumping));
    }
    for key in textures {
        blobs.extend(range_blob(c, mem, key, true, dumping));
    }
    blobs
}

/// The largest of the little-endian indices (`bytes` wide) in `indices`.
fn max_index(indices: &[u8], bytes: u32) -> u32 {
    if bytes == 2 {
        indices
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes(*b))
            .max()
            .map_or(0, u32::from)
    } else {
        indices
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32::from_le_bytes(*b))
            .max()
            .unwrap_or(0)
    }
}

/// The blob of `size` bytes at `address` for the frame being recorded: from the frame's or the
/// kept cache when it can be, else hashed (and, when recording, copied).
fn range_blob(
    c: &mut Capture,
    mem: &GuestMemory,
    (address, size): (u32, u32),
    is_tex: bool,
    dumping: bool,
) -> Option<Blob> {
    if address == 0 || size == 0 {
        return None;
    }
    // A hardware-decoded picture that stayed on the GPU: its key stands for the pixels, which
    // are not in the game's memory.
    #[cfg(unix)]
    if is_tex
        && !dumping
        && let Some(hash) = divax_engine::video_frames::key_at(address)
    {
        if crate::video::trace_video() {
            static SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                eprintln!("[gxm] texture 0x{address:08x}+{size}: a picture on the GPU");
            }
        }
        return Some(Blob {
            address,
            size,
            hash,
        });
    }
    let key = (address, size);
    // Only cache immutable-per-frame textures across draws in one frame; GXM scratch/ring
    // vertex/uniform/index buffers at the same guest address may be overwritten between draws.
    if is_tex
        && let Some(r) = &c.recording
        && let Some(blob) = r.cached.get(&key)
    {
        return Some(*blob);
    }
    if !dumping
        && (is_tex || size >= 2048)
        && let Some(blob) = kept_buffer(c, mem, key, is_tex)
    {
        return Some(blob);
    }
    let Some(slice) = mem.slice(address, size) else {
        eprintln!("[gxm] dump: cannot read 0x{address:08x}+{size}");
        return None;
    };
    let hash = if dumping {
        divax_engine::hash64(slice)
    } else {
        fast_hash64(slice)
    };
    if dumping && c.blobs.insert(hash) {
        let dir = dump_dir().join("blobs");
        let file = dir.join(format!("{hash:016x}.bin"));
        if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(file, slice)) {
            eprintln!("[gxm] dump: {e}");
        }
    }
    let blob = Blob {
        address,
        size,
        hash,
    };
    if let Some(r) = &mut c.recording {
        r.data
            .entry(hash)
            .or_insert_with(|| Arc::new(slice.to_vec()));
        if is_tex {
            r.cached.insert(key, blob);
        }
    }
    Some(blob)
}

/// The units the fragment program `hash` samples.
fn samplers(c: &mut Capture, hash: u64) -> Arc<Vec<u32>> {
    if let Some(units) = c.samplers.get(&hash) {
        return units.clone();
    }
    let units: Vec<u32> = c
        .gxp
        .get(&hash)
        .and_then(|b| Program::parse(b).ok())
        .map(|p| {
            p.parameters
                .iter()
                .filter(|p| p.category == divax_engine::gxp::Category::Sampler)
                .map(|p| p.resource_index)
                .collect()
        })
        .unwrap_or_default();
    let units = Arc::new(units);
    c.samplers.insert(hash, units.clone());
    units
}

/// Content hash for live capture deduplication (dumps use `hash64`): four independent lanes,
/// so hashing runs at memory speed instead of one dependent multiply per word.
fn fast_hash64(bytes: &[u8]) -> u64 {
    divax_engine::fast_hash(bytes)
}

/// Cache textures and large static buffers across live frames without copying unless their exact
/// hash changes.
fn kept_buffer(
    c: &mut Capture,
    mem: &GuestMemory,
    key: (u32, u32),
    cache_in_frame: bool,
) -> Option<Blob> {
    let now = c.next;
    let recording = c.recording.as_mut()?;
    // Not written since it was last read: no need to hash it again.
    if let Some(entry) = c.kept.get_mut(&key)
        && let Some(epoch) = entry.watched
        && !divax_rt::watch::written_since(mem, key.0, key.1, epoch)
    {
        entry.used = now;
        recording.data.insert(entry.blob.hash, entry.data.clone());
        if cache_in_frame {
            recording.cached.insert(key, entry.blob);
        }
        return Some(entry.blob);
    }
    // Data that stayed the same for a few frames is watched from here on. The pages are made
    // read-only before they are read, so that no write after the read goes unseen.
    // Skip write-watch on large active video frame buffers during playback to avoid per-frame
    // `mprotect` + SIGBUS faults at 60–180 FPS when 30 FPS video decodes repeat every 2–6 frames.
    let skip_video_watch = crate::video::decoder_active() && key.1 >= 128 * 1024;
    let watched = if !skip_video_watch && c.kept.get(&key).is_some_and(|e| e.stable >= STABLE_FRAMES) {
        divax_rt::watch::protect(mem, key.0, key.1)
    } else {
        None
    };
    let slice = mem.slice(key.0, key.1)?;
    let hash = fast_hash64(slice);
    let (blob, data) = match c.kept.get_mut(&key) {
        Some(entry) if entry.blob.hash == hash => {
            entry.used = now;
            entry.stable = entry.stable.saturating_add(1);
            entry.watched = watched;
            (entry.blob, entry.data.clone())
        }
        old => {
            if let Some(prev) = old {
                c.kept_bytes = c.kept_bytes.saturating_sub(prev.data.len());
            }
            let data = Arc::new(slice.to_vec());
            c.kept_bytes += data.len();
            let blob = Blob {
                address: key.0,
                size: key.1,
                hash,
            };
            c.kept.insert(
                key,
                KeptEntry {
                    blob,
                    data: data.clone(),
                    used: now,
                    stable: 0,
                    watched,
                },
            );
            (blob, data)
        }
    };
    recording.data.insert(hash, data);
    if cache_in_frame {
        recording.cached.insert(key, blob);
    }
    Some(blob)
}

pub(crate) fn draw(mem: &GuestMemory, call: DrawCall) {
    let mut c = capture();
    let v_hash = match c.patched.get(&call.vertex_program) {
        Some(Patched::Vertex(v)) => Some(v.hash),
        _ => None,
    };
    let f_hash = match c.patched.get(&call.fragment_program) {
        Some(Patched::Fragment(f)) => Some(f.hash),
        _ => None,
    };
    c.frame_draws += 1;
    for h in [v_hash, f_hash].into_iter().flatten() {
        c.frame_new_programs += usize::from(c.seen_programs.insert(h));
    }
    let dumping = c.dump.contains(&c.next);
    let direct = direct() && !dumping;
    if direct {
        GUEST.get_or_init(|| mem.view());
        if c.recording.is_none() {
            c.recording = Some(Recording::default());
        }
    }
    if !dumping && c.recording.is_none() {
        return;
    }
    let vertex = match c.patched.get(&call.vertex_program) {
        Some(Patched::Vertex(v)) => Some(v.clone()),
        _ => None,
    };
    let fragment = match c.patched.get(&call.fragment_program) {
        Some(Patched::Fragment(f)) => Some(f.clone()),
        _ => None,
    };
    let (vertex_streams, textures, state) = match c.contexts.get(&call.ctx) {
        Some(ctx) => (ctx.collect_streams(), ctx.collect_textures(), ctx.state),
        None => (Vec::new(), Vec::new(), State::default()),
    };
    let mut draw = Draw {
        vertex,
        fragment,
        vertex_streams,
        primitive: call.primitive,
        index_format: call.index_format,
        indices: call.indices,
        index_count: call.index_count,
        vertex_uniforms: call.vertex_uniforms,
        fragment_uniforms: call.fragment_uniforms,
        textures,
        state,
        data: Vec::new(),
    };
    if !direct {
        draw.data = draw_data(&mut c, mem, &draw);
    }
    if !c.scene_open || c.frame.scenes.is_empty() {
        c.frame.scenes.push(Scene::default());
    }
    if let Some(scene) = c.frame.scenes.last_mut() {
        scene.draws.push(draw);
    }
}

/// `DIVAX_STRIP_DOF=1`: drop the guest depth-of-field chain as a diagnostic aid. Depth of field
/// is part of the picture in all three titles and is kept by default.
fn maybe_strip_dof(frame: &mut divax_engine::stream::Frame) {
    static STRIP: OnceLock<bool> = OnceLock::new();
    if *STRIP.get_or_init(|| std::env::var_os("DIVAX_STRIP_DOF").is_some_and(|v| v != "0")) {
        strip_dof(frame);
    }
}

/// Remove the guest depth-of-field chain, when the frame has one: a run of
/// single-draw downsample scenes feeding from the main scene, then a composite
/// scene mixing the sharp main scene with the last blur. The blur and composite
/// scenes are dropped and every texture they fed is rebound to the sharp main
/// scene, so the picture stays sharp on every backend (the composite blits
/// simply mix the sharp texture with itself).
fn strip_dof(frame: &mut divax_engine::stream::Frame) {
    let area = |s: &divax_engine::stream::Scene| u64::from(s.color.width) * u64::from(s.color.height);
    for m in 0..frame.scenes.len() {
        let main_data = frame.scenes[m].color.data;
        if main_data == 0 {
            continue;
        }
        let mut j = m + 1;
        let mut prev_area = area(&frame.scenes[m]);
        while j < frame.scenes.len() && frame.scenes[j].draws.len() == 1 {
            let a = area(&frame.scenes[j]);
            let samples_prev = frame.scenes[j].draws[0]
                .textures
                .iter()
                .any(|(_, t)| t.data == frame.scenes[j - 1].color.data);
            if !samples_prev || a > prev_area || (j == m + 1 && a >= prev_area) {
                break;
            }
            prev_area = a;
            j += 1;
        }
        if j == m + 1 || j >= frame.scenes.len() {
            continue;
        }
        let last_blur = frame.scenes[j - 1].color.data;
        let is_composite = frame.scenes[j]
            .draws
            .iter()
            .any(|d| {
                d.textures.iter().any(|(_, t)| t.data == main_data)
                    && d.textures.iter().any(|(_, t)| t.data == last_blur)
            });
        if !is_composite || frame.scenes[j].color.data == frame.displayed {
            continue;
        }
        let main_color = frame.scenes[m].color;
        let removed: Vec<u32> = frame.scenes[m + 1..=j]
            .iter()
            .map(|s| s.color.data)
            .collect();
        for s in frame.scenes.iter_mut() {
            for d in &mut s.draws {
                for (_, t) in &mut d.textures {
                    if removed.contains(&t.data) {
                        t.data = main_data;
                        t.width = main_color.width;
                        t.height = main_color.height;
                        t.stride = 0;
                    }
                }
            }
        }
        frame.scenes.drain(m + 1..=j);
        return;
    }
}

/// A display-queue entry: the frame ends. Dumped if asked for.
pub(crate) fn end_frame(index: u64, displayed: u32) {
    let mut c = capture();
    let mut frame = std::mem::take(&mut c.frame);
    let draws = std::mem::take(&mut c.frame_draws);
    let new = std::mem::take(&mut c.frame_new_programs);
    c.next = index + 1;
    frame.index = index;
    frame.displayed = displayed;
    if new > 0 {
        eprintln!(
            "[gxm] frame {index}: {draws} draws, {new} new programs ({} in all)",
            c.seen_programs.len()
        );
    }
    if DUMP_NEXT.swap(false, Ordering::Relaxed) {
        c.dump.insert(index + 1);
        eprintln!("[gxm] F12: scheduled dump of frame {} -> {}", index + 1, dump_dir().display());
    }
    if c.dump.contains(&index)
        && let Err(e) = dump(&c, &frame)
    {
        eprintln!("[gxm] cannot dump frame {index}: {e}");
    }
    // Depth of field is kept; stripping it is an opt-in diagnostic (`DIVAX_STRIP_DOF=1`).
    maybe_strip_dof(&mut frame);
    let pending_live = if let Some(recording) = c.recording.take() {
        let cap = &mut *c;
        let kept_bytes = &mut cap.kept_bytes;
        cap.kept.retain(|_, entry| {
            let keep = index.saturating_sub(entry.used) <= KEPT_FRAMES;
            if !keep {
                *kept_bytes = kept_bytes.saturating_sub(entry.data.len());
            }
            keep
        });
        if c.kept_bytes > KEPT_MAX_BYTES {
            let mut by_age: Vec<((u32, u32), u64, usize)> = c
                .kept
                .iter()
                .map(|(&k, e)| (k, e.used, e.data.len()))
                .collect();
            by_age.sort_by_key(|x| x.1);
            let target = KEPT_MAX_BYTES * 3 / 4;
            for (k, _, len) in by_age {
                if c.kept_bytes <= target {
                    break;
                }
                if c.kept.remove(&k).is_some() {
                    c.kept_bytes = c.kept_bytes.saturating_sub(len);
                }
            }
        }
        let live = LiveFrame {
            made: std::time::Instant::now(),
            frame,
            data: recording.data,
        };
        c.live.clone().map(|tx| (tx, live))
    } else {
        None
    };
    let mut wait = Vec::new();
    if direct() && c.live.is_some() {
        // Every frame goes to the renderer. Before the engine writes the next frame, the GPU
        // must be done with the frame whose buffers that one reuses ([`frames_ahead`]).
        c.in_flight.push_back(index);
        while c.in_flight.len() > frames_ahead() {
            wait.extend(c.in_flight.pop_front());
        }
        c.recording = Some(Recording::default());
    } else if c.live.is_some() {
        // Every frame is recorded, not only those the renderer asked for: a frame left out is never
        // drawn, and what it draws off screen with it. The game draws some layers only when they
        // change (a song's header, a menu's background), so a frame skipped there left the layer
        // stale or empty: flicker, and white where it was shown. Bounded `sync_channel` applies
        // backpressure outside the capture lock instead of queueing stale frames to drop later.
        //
        // `fetch_update`, not its newer name `try_update` (Rust 1.95): installs build with
        // Rust 1.88.
        #[allow(deprecated)]
        let _ = WANTED.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
        c.recording = Some(Recording::default());
    }
    drop(c);
    if let Some((tx, live)) = pending_live
        && tx.send(live).is_err()
    {
        capture().live = None;
    }
    for p in wait {
        wait_done(p);
    }
}

/// The programs a frame's draws use.
fn used_programs(frame: &Frame) -> BTreeSet<u64> {
    frame
        .scenes
        .iter()
        .flat_map(|s| &s.draws)
        .flat_map(|d| {
            [
                d.vertex.as_ref().map(|v| v.hash),
                d.fragment.as_ref().map(|f| f.hash),
            ]
        })
        .flatten()
        .collect()
}

fn dump(c: &Capture, frame: &Frame) -> std::io::Result<()> {
    let dir = dump_dir();
    let programs = dir.join("programs");
    std::fs::create_dir_all(&programs)?;
    let json = serde_json::to_string_pretty(frame).map_err(std::io::Error::other)?;
    std::fs::write(dir.join(format!("frame_{}.json", frame.index)), json)?;
    let used = used_programs(frame);
    for hash in &used {
        let Some(bytes) = c.gxp.get(hash) else {
            continue;
        };
        std::fs::write(programs.join(format!("{hash:016x}.gxp")), bytes.as_slice())?;
        if let Ok(p) = Program::parse(bytes) {
            let json = serde_json::to_string_pretty(&p).map_err(std::io::Error::other)?;
            std::fs::write(programs.join(format!("{hash:016x}.json")), json)?;
        }
    }
    eprintln!(
        "[gxm] frame {} dumped: {} scenes, {} draws, {} programs → {}",
        frame.index,
        frame.scenes.len(),
        frame.draw_count(),
        used.len(),
        dir.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_hash64_detects_single_byte_change_anywhere_in_large_buffer() {
        let base = vec![0xA5u8; 16 * 1024];
        let h0 = fast_hash64(&base);
        for offset in [0usize, 100, 4100, 16383] {
            let mut mutated = base.clone();
            mutated[offset] ^= 1;
            assert_ne!(
                fast_hash64(&mutated),
                h0,
                "single-byte change at offset {offset} must change fast_hash64"
            );
        }
    }

    #[test]
    fn invalidated_buffers_leave_the_budget() {
        let entry = KeptEntry {
            blob: Blob { address: 0x9000_0000, size: 64, hash: 1 },
            data: Arc::new(vec![0; 64]),
            used: 0,
            stable: 0,
            watched: None,
        };
        let before = capture().kept_bytes;
        {
            let mut c = capture();
            c.kept.insert((0x9000_0000, 64), entry);
            c.kept_bytes += 64;
        }
        invalidate_range(0x9000_0020, 4);
        assert!(!capture().kept.contains_key(&(0x9000_0000, 64)));
        assert_eq!(capture().kept_bytes, before);
    }

    #[test]
    fn a_texture_loaded_over_another_has_a_new_version_at_once_and_an_edit_within_a_while() {
        let mem = GuestMemory::new(1 << 20).unwrap();
        let _ = GUEST.set(mem.view());
        let mem = GUEST.get().unwrap();
        let (address, size) = (0x1_0000u32, 0x4_0000u32);
        let write = |at: u32, v: u8| unsafe { *mem.base().add(at as usize) = v };
        for i in 0..size {
            write(address + i, (i % 251) as u8);
        }
        let v0 = texture_version(address, size, 1);
        assert_eq!(texture_version(address, size, 1), v0);
        assert_eq!(texture_version(address, size, 2), v0);
        // Another picture: every byte differs.
        for i in 0..size {
            write(address + i, (i % 241) as u8 ^ 0x5a);
        }
        let v1 = texture_version(address, size, 3);
        assert_ne!(v1, v0);
        // One byte that no sample reads: seen by the next full check.
        write(address + 5, 0xee);
        let seen = (4..4 + 61).any(|f| texture_version(address, size, f) != v1);
        assert!(seen);
    }

    fn dof_scene(
        data: u32,
        w: u32,
        h: u32,
        draws: &[&[u32]],
    ) -> divax_engine::stream::Scene {
        use divax_engine::stream::{ColorSurface, Draw, State, Texture};
        divax_engine::stream::Scene {
            color: ColorSurface {
                format: 0,
                surface_type: 0,
                scale_mode: 0,
                output_register_size: 0,
                width: w,
                height: h,
                stride_pixels: w,
                data,
            },
            depth: None,
            draws: draws
                .iter()
                .map(|tex| Draw {
                    vertex: None,
                    fragment: None,
                    vertex_streams: Vec::new(),
                    primitive: 0,
                    index_format: 0,
                    indices: 0,
                    index_count: 0,
                    vertex_uniforms: (0, 0),
                    fragment_uniforms: (0, 0),
                    textures: tex
                        .iter()
                        .enumerate()
                        .map(|(unit, &data)| {
                            (
                                unit as u32,
                                Texture {
                                    data,
                                    width: w,
                                    height: h,
                                    ..Default::default()
                                },
                            )
                        })
                        .collect(),
                    state: State::default(),
                    data: Vec::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn strip_dof_removes_blur_chain_and_rebinds_to_sharp() {
        let mut frame = divax_engine::stream::Frame {
            index: 0,
            displayed: 500,
            scenes: vec![
                dof_scene(100, 1024, 512, &[&[900], &[901]]),
                dof_scene(200, 256, 128, &[&[100]]),
                dof_scene(300, 128, 64, &[&[200]]),
                dof_scene(400, 1024, 512, &[&[300], &[100, 300]]),
                dof_scene(500, 960, 544, &[&[400, 300]]),
            ],
        };
        strip_dof(&mut frame);
        assert_eq!(frame.scenes.len(), 2);
        assert_eq!(frame.scenes[0].color.data, 100);
        assert_eq!(frame.scenes[1].color.data, 500);
        for (_, t) in &frame.scenes[1].draws[0].textures {
            assert_eq!(t.data, 100);
        }
        // No chain: untouched.
        let mut plain = divax_engine::stream::Frame {
            index: 0,
            displayed: 500,
            scenes: vec![
                dof_scene(100, 1024, 512, &[&[900]]),
                dof_scene(500, 960, 544, &[&[100]]),
            ],
        };
        strip_dof(&mut plain);
        assert_eq!(plain.scenes.len(), 2);
    }

    #[test]
    fn request_live_min_maintains_floor_without_unbounded_growth() {
        WANTED.store(0, Ordering::Release);
        request_live_min(2);
        assert_eq!(WANTED.load(Ordering::Acquire), 2);
        request_live_min(1);
        assert_eq!(WANTED.load(Ordering::Acquire), 2);
        request_live_min(2);
        assert_eq!(WANTED.load(Ordering::Acquire), 2);
        WANTED.store(0, Ordering::Release);
    }

    #[test]
    fn texture_version_is_stable_and_frames_ahead_protects_three_slot_ring() {
        if std::env::var_os("DIVAX_FRAMES_AHEAD").is_none() {
            assert_eq!(frames_ahead(), 2);
        }
        let bytes = [0x5Au8; 4096];
        let v0 = texture_version_for_bytes(0x9000_1234, &bytes, 1);
        for f in 2..=120 {
            assert_eq!(
                texture_version_for_bytes(0x9000_1234, &bytes, f),
                v0,
                "version bumped spuriously at frame {f}"
            );
        }
        let mut modified = bytes;
        modified[2048] ^= 0xFF;
        let v1 = texture_version_for_bytes(0x9000_1234, &modified, 121);
        assert_ne!(v1, v0);

        // 1x1 4-byte textures are hashed in full by sample_hash.
        let p0 = [1u8, 2, 3, 4];
        let p1 = [1u8, 2, 3, 5];
        assert_ne!(sample_hash(&p0), sample_hash(&p1));

        // invalidate_range forces a version bump immediately, even on the same frame.
        let v2 = texture_version_for_bytes(0x9000_5000, &p0, 200);
        assert_eq!(texture_version_for_bytes(0x9000_5000, &p0, 200), v2);
        invalidate_range(0x9000_5000, 4);
        let v3 = texture_version_for_bytes(0x9000_5000, &p1, 200);
        assert_ne!(v3, v2);
    }
}
