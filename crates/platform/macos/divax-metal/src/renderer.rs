//! The renderer.

use crate::WindowLayer;
use crate::fast::{HashMap, HashSet};
use crate::shader_cache::{ShaderCache, Variant};
use divax_engine::gxp::{Category, Kind, Program};
use divax_engine::msl::{self, Function};
use divax_engine::raster::{Store, secondary_attributes, surface_life};
use divax_engine::stream::{Blend, ColorSurface, Draw, Frame, Scene, Texture, VertexProgram};
use divax_engine::{Overlay, texture};
use divax_engine::usse::exec::Code;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSArray, NSString, NSURL};
use objc2_metal::*;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

type Object<T> = Retained<ProtocolObject<T>>;
type Tex = Object<dyn MTLTexture>;

/// Whether unseen textures/shaders skip the first draw while compiling asynchronously.
/// Disabled by default so persistent offscreen layers and transitions never drop a draw.
fn async_skip() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_ASYNC_SKIP").is_some_and(|v| v != "0"))
}

/// What rendering a frame did.
#[derive(Default)]
pub struct Outcome {
    /// What was skipped or approximated, with how often.
    pub notes: BTreeMap<String, usize>,
    pub draws: usize,
    /// Shaders and pipelines compiled for it.
    pub compiled: usize,
}

/// A parsed program with its decoded instructions and precomputed sampler info.
struct Parsed {
    program: Program,
    primary: Code,
    secondary: Code,
    sampler_units: Vec<u32>,
    cubes: u32,
}

/// A compiled function and what it reads.
struct Compiled {
    function: Object<dyn MTLFunction>,
    info: Function,
}

/// An `MTLFunction` handed to a pipeline worker thread.
// SAFETY: a created MTLFunction is immutable and thread-safe (Metal documentation);
// pipelines may be created from it on any thread.
struct SendFn(Object<dyn MTLFunction>);
// SAFETY: as above.
unsafe impl Send for SendFn {}
/// SAFETY: as above.
unsafe impl Sync for SendFn {}

/// The device, likewise: `MTLDevice` is documented thread-safe.
struct SendDevice(Object<dyn MTLDevice>);
// SAFETY: as above.
unsafe impl Send for SendDevice {}
/// SAFETY: as above.
unsafe impl Sync for SendDevice {}

/// An `MTLBinaryArchive` handed to pipeline worker threads for fast pre-cached lookup.
#[derive(Clone)]
struct SendArchive(Object<dyn MTLBinaryArchive>);
// SAFETY: `MTLBinaryArchive` lookup is thread-safe during PSO creation.
unsafe impl Send for SendArchive {}
/// SAFETY: as above.
unsafe impl Sync for SendArchive {}

/// A pipeline to build on a worker thread.
struct MetalJob {
    vertex: SendFn,
    fragment: SendFn,
    format: u32,
    depth: bool,
    blend: Option<Blend>,
    archive: Option<SendArchive>,
}

/// What `pipeline` answers while a worker builds it.
const COMPILING: &str = "compiling";

/// Per-frame texture-upload budget in bytes (`DIVAX_UPLOAD_MB`, default 4 MiB).
fn upload_budget_bytes() -> u64 {
    static MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("DIVAX_UPLOAD_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|mb| (1..=64).contains(mb))
            .map_or(4 << 20, |mb| mb << 20)
    })
}

/// A decoded texture: format, top-level pixels, bytes per row, and lower mip levels.
type DecodedTex = (MTLPixelFormat, Vec<u8>, usize, Vec<(Texture, Vec<u8>, usize)>);

/// Whether textures keep their mip chains (`DIVAX_MIPMAPS=0` reads only the top level).
fn mipmaps() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_MIPMAPS").is_none_or(|v| v != "0"))
}

fn scaled(dim: u32, scale: f32) -> u32 {
    ((f64::from(dim) * f64::from(scale)).round() as u32).max(1)
}

fn scaled_at(coord: u32, scale: f32) -> u32 {
    (f64::from(coord) * f64::from(scale)).round() as u32
}

/// Which shader translation the workers owe, by cache key.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ProgKey {
    Vertex(VertexKey),
    Fragment(u64, u32),
    /// Parse-only job for a program hash (the draw waits for it like a translation).
    Parse(u64),
}

/// One shader translation job, with everything it needs owned.
enum ProgJob {
    Vertex {
        program: Program,
        primary: Code,
        vp: VertexProgram,
    },
    Fragment {
        program: Program,
        primary: Code,
        natural: u32,
    },
    /// Parse a program's bytes (USSE decode is the same order of work as the
    /// translation that follows, and a scene brings dozens at once: frames
    /// must not pay it, measured 38 ms in one frame at song starts).
    Parse {
        bytes: Arc<Vec<u8>>,
    },
}

/// What a shader worker finished: a translation, or a parsed program.
enum ProgOutcome {
    Translated(Result<ProgDone, String>),
    Parsed(Result<Arc<Parsed>, String>),
}

/// Parse one program's bytes: header, primary and secondary USSE decode, and
/// the sampler/cube precomputation [`Parsed`] carries. Shared by the warm-up
/// path (synchronous, in bulk) and the parse workers.
fn parse_program(bytes: &[u8]) -> Result<Parsed, String> {
    let program = Program::parse(bytes).map_err(|e| e.to_string())?;
    let primary = Code::decode(&program.primary, false).map_err(|e| e.to_string())?;
    let secondary = Code::decode(&program.secondary, true).map_err(|e| e.to_string())?;
    let mut sampler_units: Vec<u32> = program
        .parameters
        .iter()
        .filter(|p| p.category == Category::Sampler)
        .map(|p| p.resource_index)
        .collect();
    sampler_units.sort_unstable();
    sampler_units.dedup();
    let cubes = program.cubes();
    Ok(Parsed {
        program,
        primary,
        secondary,
        sampler_units,
        cubes,
    })
}

/// A finished translation, before it joins the caches.
struct ProgDone {
    function: SendFn,
    info: Function,
}

const VERTEX_KEY_INLINE: usize = 64;

struct VertexKey {
    hash: u64,
    len: u32,
    inline: [u32; VERTEX_KEY_INLINE],
    extra: Option<Box<[u32]>>,
}

impl VertexKey {
    fn new(v: &VertexProgram) -> Self {
        let mut key = Self {
            hash: v.hash,
            len: 0,
            inline: [0; VERTEX_KEY_INLINE],
            extra: None,
        };
        let n = v.attributes.len() * 4 + 1 + v.streams.len();
        if n <= VERTEX_KEY_INLINE {
            let mut i = 0;
            for a in v.attributes.iter() {
                key.inline[i] = u32::from(a.stream);
                key.inline[i + 1] = u32::from(a.offset);
                key.inline[i + 2] = u32::from(a.format) << 8 | u32::from(a.components);
                key.inline[i + 3] = u32::from(a.register);
                i += 4;
            }
            key.inline[i] = u32::MAX;
            i += 1;
            for s in v.streams.iter() {
                key.inline[i] = u32::from(s.stride) << 16 | u32::from(s.index_source);
                i += 1;
            }
            key.len = i as u32;
        } else {
            let mut layout = Vec::with_capacity(n);
            for a in v.attributes.iter() {
                layout.extend([
                    u32::from(a.stream),
                    u32::from(a.offset),
                    u32::from(a.format) << 8 | u32::from(a.components),
                    u32::from(a.register),
                ]);
            }
            layout.push(u32::MAX);
            for s in v.streams.iter() {
                layout.push(u32::from(s.stride) << 16 | u32::from(s.index_source));
            }
            key.len = layout.len() as u32;
            key.extra = Some(layout.into_boxed_slice());
        }
        key
    }

    fn layout(&self) -> &[u32] {
        match &self.extra {
            Some(extra) => extra,
            None => &self.inline[..self.len as usize],
        }
    }
}

impl Clone for VertexKey {
    fn clone(&self) -> Self {
        Self {
            hash: self.hash,
            len: self.len,
            inline: self.inline,
            extra: self.extra.clone(),
        }
    }
}

impl PartialEq for VertexKey {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.layout() == other.layout()
    }
}

impl Eq for VertexKey {}

impl std::hash::Hash for VertexKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.hash, state);
        std::hash::Hash::hash(self.layout(), state);
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PipelineKey {
    vertex: VertexKey,
    fragment: (u64, u32),
    blend: Option<[u8; 7]>,
    format: u32,
    depth: bool,
}

/// A rectangle: x0, y0, x1, y1 (exclusive).
type Rect = [usize; 4];

const EVERYWHERE: Rect = [0, 0, usize::MAX, usize::MAX];

fn union(a: Option<Rect>, b: Rect) -> Option<Rect> {
    Some(match a {
        None => b,
        Some(a) => [
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[2].max(b[2]),
            a[3].max(b[3]),
        ],
    })
}

/// A colour surface.
struct Target {
    desc: ColorSurface,
    texture: Tex,
    /// The last frame that drew to it.
    drawn: u64,
}

/// Memory for one frame's buffers, reused when the GPU is done with that frame.
#[derive(Default)]
struct Arena {
    chunks: Vec<(Object<dyn MTLBuffer>, usize)>,
    current: usize,
    busy: Option<Object<dyn MTLCommandBuffer>>,
    /// Blobs already in it, by hash.
    blobs: HashMap<u64, (Object<dyn MTLBuffer>, usize)>,
}

const CHUNK: usize = if cfg!(target_os = "ios") { 4 << 20 } else { 8 << 20 };
/// Frames the CPU may be ahead of the GPU (triple buffered).
const IN_FLIGHT: usize = 3;
const CACHED_TEXTURES: usize = if cfg!(target_os = "ios") { 1024 } else { 1024 };
const DEFAULT_MAX_STATIC_BYTES: usize = if cfg!(target_os = "ios") { 16 << 20 } else { 64 << 20 };
const STATIC_BUFFER_THRESHOLD: usize = 4096;

struct CachedTex {
    texture: Tex,
    used: u64,
    bytes: usize,
}

struct StaticBuf {
    buffer: Object<dyn MTLBuffer>,
    used: u64,
    size: usize,
}

/// What the shader's `View` is.
#[repr(C)]
#[derive(Clone, Copy)]
struct View {
    offset: [f32; 3],
    scale: [f32; 3],
    size: [f32; 2],
    words: u32,
}

/// Fragment buffer 1 (`FragInfo` in MSL).
#[repr(C)]
#[derive(Clone, Copy)]
struct FragInfo {
    words: u32,
    inv_scale: f32,
}

/// A draw ready to encode.
struct Ready {
    pipeline: Object<dyn MTLRenderPipelineState>,
    vertex: Rc<Compiled>,
    fragment: Rc<Compiled>,
    vertex_sa: [u32; 256],
    fragment_sa: [u32; 256],
    view: View,
    vertex_uniforms: (Object<dyn MTLBuffer>, usize, u32),
    fragment_uniforms: (Object<dyn MTLBuffer>, usize, u32),
    streams: Vec<(u32, Object<dyn MTLBuffer>, usize)>,
    textures: Vec<(u32, Tex, Object<dyn MTLSamplerState>)>,
    depth: Option<Object<dyn MTLDepthStencilState>>,
    cull: MTLCullMode,
    scissor: MTLScissorRect,
    indices: (Object<dyn MTLBuffer>, usize, MTLIndexType, usize),
}

/// The game's memory as one GPU buffer, mapped without a copy (direct mode).
pub struct GuestView {
    base: *const u8,
    size: usize,
    buffer: Object<dyn MTLBuffer>,
    /// A texture's contents' version at (address, size, frame): equal while unchanged.
    version: fn(u32, u32, u64) -> u64,
}

/// Bytes a draw reads: from a recorded blob, or straight from guest memory.
enum Bytes {
    Blob(std::sync::Arc<Vec<u8>>, usize, usize),
    Guest(*const u8, usize),
}

impl std::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Bytes::Blob(b, at, len) => &b[*at..*at + *len],
            // SAFETY: checked against the guest block's size when made; the block lives for the
            // whole run.
            Bytes::Guest(p, len) => unsafe { std::slice::from_raw_parts(*p, *len) },
        }
    }
}

/// The GPU time the last finished frame added, in seconds (`f64` bits; 0 before the first).
static LAST_GPU: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// When the GPU finished the frame before (`f64` bits, GPU clock).
static LAST_END: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Time the render thread spent waiting on the GPU for a finished arena, and on the layer
/// for a drawable, in nanoseconds. Subtracted from the frame's CPU time for dynamic resolution
/// so vsync waits do not read as render work on phones.
static WAIT_GPU_NS: AtomicU64 = AtomicU64::new(0);
static WAIT_IMAGE_NS: AtomicU64 = AtomicU64::new(0);

/// The last frame's waits in milliseconds: (GPU arena, drawable).
pub fn last_waits() -> (f32, f32) {
    (
        WAIT_GPU_NS.load(Ordering::Relaxed) as f32 / 1_000_000.0,
        WAIT_IMAGE_NS.load(Ordering::Relaxed) as f32 / 1_000_000.0,
    )
}

/// Encoders made, by kind (pass, blit, clear), for `DIVAX_GPU_TIME`.
static ENCODERS: [std::sync::atomic::AtomicU32; 3] =
    [const { std::sync::atomic::AtomicU32::new(0) }; 3];

fn counted(kind: usize) {
    ENCODERS[kind].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// `DIVAX_GPU_TIME=1`: the GPU time of frames, averaged and printed every 120.
fn gpu_time(index: u64, seconds: f64) {
    static SUM: std::sync::Mutex<(f64, f64, u32)> = std::sync::Mutex::new((0.0, 0.0, 0));
    let mut s = SUM.lock().unwrap_or_else(|e| e.into_inner());
    s.0 += seconds;
    s.1 = s.1.max(seconds);
    s.2 += 1;
    if s.2 == 120 {
        let take =
            |k: usize| ENCODERS[k].swap(0, std::sync::atomic::Ordering::Relaxed) as f32 / 120.0;
        eprintln!(
            "[gpu] frame {index}: mean {:.2} ms, max {:.2} ms · per frame {:.1} passes, {:.1} copies, {:.1} clears",
            s.0 * 1000.0 / 120.0,
            s.1 * 1000.0,
            take(0),
            take(1),
            take(2)
        );
        *s = (0.0, 0.0, 0);
    }
}

/// Called with a frame's index once the GPU is done with it.
pub type Completed = fn(u64);

pub struct Renderer {
    shader_cache: Option<ShaderCache>,
    binary_archive: Option<(Object<dyn MTLBinaryArchive>, std::path::PathBuf)>,
    guest: Option<Rc<GuestView>>,
    completed: Option<Completed>,
    device: Object<dyn MTLDevice>,
    queue: Object<dyn MTLCommandQueue>,
    programs: HashMap<u64, Result<Arc<Parsed>, String>>,
    vertex: HashMap<VertexKey, Result<Rc<Compiled>, String>>,
    fragment: HashMap<(u64, u32), Result<Rc<Compiled>, String>>,
    pipelines: HashMap<PipelineKey, Result<Object<dyn MTLRenderPipelineState>, String>>,
    /// Run-time pipeline builds in flight on worker threads, and when each was handed
    /// over: a draw needing one is skipped until it lands instead of stalling the
    /// frame on a synchronous compile. Off while warming, which builds in bulk.
    compiling: HashMap<PipelineKey, std::time::Instant>,
    async_tx: Option<std::sync::mpsc::Sender<(PipelineKey, MetalJob)>>,
    async_rx:
        Option<std::sync::mpsc::Receiver<(PipelineKey, Result<Object<dyn MTLRenderPipelineState>, String>)>>,
    warming: bool,
    /// Shader translations in flight on worker threads (MSL generation and the
    /// library compile take longer than a frame budget on their own).
    pending_progs: HashMap<ProgKey, std::time::Instant>,
    prog_tx: Option<std::sync::mpsc::Sender<(ProgKey, ProgJob)>>,
    prog_rx: Option<std::sync::mpsc::Receiver<(ProgKey, ProgOutcome)>>,
    /// Texture decodes in flight, their finished pixels, and their failures.
    pending_textures: HashMap<(u64, Texture), std::time::Instant>,
    decoded_textures: HashMap<(u64, Texture), DecodedTex>,
    tex_errors: HashMap<(u64, Texture), String>,
    tex_tx: Option<std::sync::mpsc::Sender<((u64, Texture), Texture, Vec<u8>, Option<(MTLPixelFormat, usize)>)>>,
    tex_rx: Option<std::sync::mpsc::Receiver<((u64, Texture), Result<DecodedTex, String>)>>,
    /// Texture-upload bytes spent this frame (see `upload_budget`).
    upload_frame: u64,
    upload_bytes: u64,
    upload_count: u32,
    depth_states: HashMap<(u32, bool), Object<dyn MTLDepthStencilState>>,
    samplers: HashMap<(bool, bool, u32, bool, u32, u32), Object<dyn MTLSamplerState>>,
    textures: HashMap<(u64, Texture), CachedTex>,
    texture_bytes: usize,
    max_texture_bytes: usize,
    static_buffers: HashMap<(u64, usize), StaticBuf>,
    seen_static: HashSet<(u64, usize)>,
    static_bytes: usize,
    max_static_bytes: usize,
    /// Copies of surfaces a scene samples at another size or while drawing to them.
    copies: HashMap<(u32, u32, u32, u32), Tex>,
    /// What changed in each copy's surface since the copy was taken: a rectangle in surface
    /// pixels (scaled), or nothing. A copy is refreshed only there.
    stale: HashMap<(u32, u32, u32, u32), Option<Rect>>,
    depths: HashMap<(u32, u32), Tex>,
    surfaces: BTreeMap<u32, Target>,
    /// Surfaces from the previous render scale, kept until re-drawn so resize/fullscreen
    /// stretches their existing contents instead of flashing black.
    rescaled: BTreeMap<u32, Target>,
    arenas: [Arena; IN_FLIGHT],
    frame: usize,
    scale_q: u32,
    show: Option<Object<dyn MTLRenderPipelineState>>,
    blits: HashMap<MTLPixelFormat, Object<dyn MTLRenderPipelineState>>,
    over: Option<Object<dyn MTLRenderPipelineState>>,
    overlay: Option<Arc<Overlay>>,
    overlay_tex: Option<(Arc<Overlay>, Tex)>,
    /// YUV conversion pipelines by variant (601/709 × NV12/I420/NV21), built on first use.
    yuv: [Option<Object<dyn MTLRenderPipelineState>>; 6],
    /// Ring-buffered per-address YUV staging/output textures (keyed by `(frame_idx, data, w, h, format, stride)`).
    yuv_slots: HashMap<(usize, u32, u32, u32, u32, u32), YuvSlot>,
}

struct YuvSlot {
    luma: Tex,
    first: Tex,
    second: Option<Tex>,
    out: Tex,
    last_hash: Option<u64>,
    used: u64,
}

fn note(outcome: &mut Outcome, text: String) {
    *outcome.notes.entry(text).or_default() += 1;
}

/// The Metal format a colour surface is kept in.
fn surface_format(format: u32) -> Option<MTLPixelFormat> {
    match divax_engine::stream::base_surface_format(format) {
        0x0000_0000 | 0x1000_0000 | 0x3000_0000 | 0x4000_0000 | 0x5000_0000 | 0x6080_0000
        | 0x8080_0000 | 0xB080_0000 => Some(MTLPixelFormat::RGBA8Unorm),
        0x0100_0000 | 0xF000_0000 | 0x0080_0000 | 0x2100_0000 | 0x1080_0000 => {
            Some(MTLPixelFormat::RGBA16Float)
        }
        _ => None,
    }
}

fn blend_factor(code: u8) -> Option<MTLBlendFactor> {
    Some(match code {
        0 => MTLBlendFactor::Zero,
        1 => MTLBlendFactor::One,
        2 => MTLBlendFactor::SourceColor,
        3 => MTLBlendFactor::OneMinusSourceColor,
        4 => MTLBlendFactor::SourceAlpha,
        5 => MTLBlendFactor::OneMinusSourceAlpha,
        6 => MTLBlendFactor::DestinationColor,
        7 => MTLBlendFactor::OneMinusDestinationColor,
        8 => MTLBlendFactor::DestinationAlpha,
        9 => MTLBlendFactor::OneMinusDestinationAlpha,
        10 => MTLBlendFactor::SourceAlphaSaturated,
        _ => return None,
    })
}

/// The operation and its factors; none means the source as it is.
fn blend_func(
    func: u8,
    src: u8,
    dst: u8,
) -> Option<(MTLBlendOperation, MTLBlendFactor, MTLBlendFactor)> {
    let op = match func {
        1 => MTLBlendOperation::Add,
        2 => MTLBlendOperation::Subtract,
        3 => MTLBlendOperation::ReverseSubtract,
        4 => MTLBlendOperation::Min,
        5 => MTLBlendOperation::Max,
        _ => {
            return Some((
                MTLBlendOperation::Add,
                MTLBlendFactor::One,
                MTLBlendFactor::Zero,
            ));
        }
    };
    if matches!(func, 4 | 5) {
        return Some((op, MTLBlendFactor::One, MTLBlendFactor::One));
    }
    Some((op, blend_factor(src)?, blend_factor(dst)?))
}

fn compare(func: u32) -> MTLCompareFunction {
    match func >> 22 {
        0 => MTLCompareFunction::Never,
        1 => MTLCompareFunction::Less,
        2 => MTLCompareFunction::Equal,
        3 => MTLCompareFunction::LessEqual,
        4 => MTLCompareFunction::Greater,
        5 => MTLCompareFunction::NotEqual,
        6 => MTLCompareFunction::GreaterEqual,
        _ => MTLCompareFunction::Always,
    }
}

fn bytes_of<T: Copy>(v: &T) -> NonNull<c_void> {
    NonNull::from(v).cast()
}

impl Arena {
    /// Wait until the GPU is done with it and start over.
    fn reset(&mut self) {
        WAIT_GPU_NS.store(0, Ordering::Relaxed);
        if let Some(b) = self.busy.take() {
            let started = std::time::Instant::now();
            b.waitUntilCompleted();
            WAIT_GPU_NS.store(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        self.blobs.clear();
        self.current = 0;
        for (_, used) in &mut self.chunks {
            *used = 0;
        }
    }

    fn alloc(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        data: &[u8],
    ) -> Result<(Object<dyn MTLBuffer>, usize), String> {
        // Uniform reads are whole words; leave room after the last one.
        let size = data.len().next_multiple_of(4).max(16);
        while let Some((buffer, used)) = self.chunks.get_mut(self.current) {
            let at = used.next_multiple_of(256);
            if at + size <= buffer.length() {
                *used = at + size;
                // SAFETY: shared memory of `length` bytes; the range was just checked, and the GPU
                // is not reading it (the arena was reset after its last frame completed).
                unsafe {
                    let to = buffer.contents().as_ptr().cast::<u8>().add(at);
                    std::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len());
                }
                return Ok((buffer.clone(), at));
            }
            self.current += 1;
        }
        let buffer = device
            .newBufferWithLength_options(size.max(CHUNK), MTLResourceOptions::StorageModeShared)
            .ok_or("cannot allocate GPU memory")?;
        self.chunks.push((buffer, 0));
        self.current = self.chunks.len() - 1;
        self.alloc(device, data)
    }
}

/// The data of a draw.
struct Data<'a> {
    draw: &'a Draw,
    store: &'a dyn Store,
    /// Guest memory, when the draw carries no data of its own (direct mode).
    guest: Option<Rc<GuestView>>,
    frame: u64,
}

impl Data<'_> {
    fn direct(&self) -> Option<&GuestView> {
        self.guest.as_deref().filter(|_| self.draw.data.is_empty())
    }

    /// `size` bytes at `address`.
    fn bytes(&self, address: u32, size: u32) -> Option<Bytes> {
        if let Some(g) = self.direct() {
            let end = address as usize + size as usize;
            // SAFETY: inside the guest block.
            return (end <= g.size)
                .then(|| Bytes::Guest(unsafe { g.base.add(address as usize) }, size as usize));
        }
        let (hash, at) = self.find(address, size)?;
        let blob = self.store.blob(hash)?;
        Some(Bytes::Blob(blob, at, size as usize))
    }

    /// The blob holding `address`, and the offset in it. Captured ranges can overlap (one vertex
    /// stream's range may run a few bytes into the next stream), so of the ranges that hold it,
    /// the one with the most bytes after `address`: a stream found with `size` 1 must not be read
    /// from the tail of its neighbour's blob.
    fn find(&self, address: u32, size: u32) -> Option<(u64, usize)> {
        self.draw
            .data
            .iter()
            .filter_map(|b| {
                let at = address.checked_sub(b.address)?;
                (at.checked_add(size)? <= b.size).then(|| (b.size - at, b.hash, at as usize))
            })
            .max_by_key(|&(left, ..)| left)
            .map(|(_, hash, at)| (hash, at))
    }
}

/// Fill a texture with `(0, 0, 0, alpha)`.
fn black(
    texture: &ProtocolObject<dyn MTLTexture>,
    alpha: f64,
    commands: &ProtocolObject<dyn MTLCommandBuffer>,
) -> Result<(), String> {
    counted(2);
    let pass = MTLRenderPassDescriptor::new();
    // SAFETY: attachment 0 always exists.
    let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    color.setTexture(Some(texture));
    color.setLoadAction(MTLLoadAction::Clear);
    color.setClearColor(MTLClearColor {
        red: 0.0,
        green: 0.0,
        blue: 0.0,
        alpha,
    });
    color.setStoreAction(MTLStoreAction::Store);
    commands
        .renderCommandEncoderWithDescriptor(&pass)
        .ok_or("no clear encoder")?
        .endEncoding();
    Ok(())
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        divax_engine::msl::set_mipmaps(mipmaps());
        let device = MTLCreateSystemDefaultDevice().ok_or("no Metal device")?;
        let queue = device.newCommandQueue().ok_or("no Metal queue")?;
        Ok(Self {
            shader_cache: None,
            binary_archive: None,
            guest: None,
            completed: None,
            device,
            queue,
            programs: HashMap::default(),
            vertex: HashMap::default(),
            fragment: HashMap::default(),
            pipelines: HashMap::default(),
            compiling: HashMap::default(),
            async_tx: None,
            async_rx: None,
            warming: false,
            pending_progs: HashMap::default(),
            prog_tx: None,
            prog_rx: None,
            pending_textures: HashMap::default(),
            decoded_textures: HashMap::default(),
            tex_errors: HashMap::default(),
            tex_tx: None,
            tex_rx: None,
            upload_frame: 0,
            upload_bytes: 0,
            upload_count: 0,
            depth_states: HashMap::default(),
            samplers: HashMap::default(),
            textures: HashMap::default(),
            texture_bytes: 0,
            max_texture_bytes: divax_engine::texture_budget_bytes(),
            static_buffers: HashMap::default(),
            seen_static: HashSet::default(),
            static_bytes: 0,
            max_static_bytes: DEFAULT_MAX_STATIC_BYTES,
            copies: HashMap::default(),
            stale: HashMap::default(),
            depths: HashMap::default(),
            surfaces: BTreeMap::new(),
            rescaled: BTreeMap::new(),
            arenas: Default::default(),
            frame: 0,
            scale_q: 4,
            show: None,
            blits: HashMap::default(),
            over: None,
            overlay: None,
            overlay_tex: None,
            yuv: Default::default(),
            yuv_slots: HashMap::default(),
        })
    }

    /// Read draws' memory straight from the guest space at `base` (`size` bytes, page aligned):
    /// one GPU buffer over it, with no copy. `version` tells when a texture changed.
    pub fn set_guest(
        &mut self,
        base: *mut u8,
        size: usize,
        version: fn(u32, u32, u64) -> u64,
    ) -> Result<(), String> {
        let size = size.min(self.device.maxBufferLength());
        let pointer = NonNull::new(base.cast::<c_void>()).ok_or("no memory")?;
        // SAFETY: the block is page aligned, at least `size` long, and outlives the renderer
        // (it lives for the whole run); no deallocator, the guest owns it.
        let buffer = unsafe {
            self.device
                .newBufferWithBytesNoCopy_length_options_deallocator(
                    pointer,
                    size,
                    MTLResourceOptions::StorageModeShared,
                    None,
                )
                .ok_or("cannot map the game's memory for the GPU")?
        };
        self.guest = Some(Rc::new(GuestView {
            base,
            size,
            buffer,
            version,
        }));
        Ok(())
    }

    /// How long the GPU took for the last frame it finished: what the drawing scale costs,
    /// without the CPU work of a frame (texture decoding, shader compiles).
    pub fn gpu_seconds(&self) -> Option<f32> {
        let bits = LAST_GPU.load(std::sync::atomic::Ordering::Relaxed);
        (bits != 0).then(|| f64::from_bits(bits) as f32)
    }

    pub fn has_guest(&self) -> bool {
        self.guest.is_some()
    }

    /// Whether the GPU can read the game's memory in place ([`Renderer::set_guest`]).
    /// Off by default: copy mode snapshots dynamic vertex/uniform rings and avoids
    /// direct-mode CPU/GPU races; set `DIVAX_ZERO_COPY=1` to opt back in.
    pub fn can_read_guest(&self) -> bool {
        std::env::var_os("DIVAX_ZERO_COPY").is_some_and(|v| v != "0")
    }

    /// Call `f` with each frame's index once the GPU has finished it.
    pub fn on_completed(&mut self, f: Completed) {
        self.completed = Some(f);
    }

    /// After `commit`: report the frame done when the GPU is.
    fn report(&self, commands: &ProtocolObject<dyn MTLCommandBuffer>, index: u64) {
        static GPU_TIME: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let timed = *GPU_TIME.get_or_init(|| std::env::var_os("DIVAX_GPU_TIME").is_some());
        let completed = self.completed;
        let block =
            block2::RcBlock::new(move |done: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                // SAFETY: Metal passes the finished command buffer.
                let done = unsafe { done.as_ref() };
                // Frames in flight overlap on the GPU: count only what this one added to the time
                // the GPU was busy.
                let (start, end) = (done.GPUStartTime(), done.GPUEndTime());
                let previous = f64::from_bits(
                    LAST_END.swap(end.to_bits(), std::sync::atomic::Ordering::Relaxed),
                );
                let seconds = end - start.max(previous);
                if seconds > 0.0 {
                    LAST_GPU.store(seconds.to_bits(), std::sync::atomic::Ordering::Relaxed);
                }
                if timed {
                    gpu_time(index, seconds);
                }
                if let Some(f) = completed {
                    f(index)
                }
            });
        // SAFETY: the block is retained by the command buffer until it runs.
        unsafe { commands.addCompletedHandler(block2::RcBlock::as_ptr(&block)) };
    }

    /// Current internal render scale (`1..=8`).
    pub fn scale(&self) -> u32 {
        (self.scale_q / 4).max(1)
    }

    /// Current internal render scale in quarter-steps (`4..=32`).
    pub fn scale_q(&self) -> u32 {
        self.scale_q
    }

    /// Set the internal render scale (`1..=8`), reallocating render targets on change.
    pub fn set_scale(&mut self, scale: u32) {
        self.set_scale_q(scale.clamp(1, 8) * 4);
    }

    /// Render scale of a `width` × `height` surface: sub-native scene buffers (such as
    /// 720 × 408 for a 960 × 544 display) render at native output resolution unless
    /// `DIVAX_GAME_RESOLUTION=1`.
    fn surface_scale(&self, width: u32, height: u32) -> f32 {
        static GAME: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let base = self.scale_q as f32 / 4.0;
        let game = *GAME.get_or_init(|| {
            cfg!(target_os = "ios")
                || std::env::var_os("DIVAX_GAME_RESOLUTION").is_some_and(|v| v != "0")
        });
        let (sw, sh) = (960, 544);
        if game || width >= sw || height >= sh || width * 2 < sw || height * 2 < sh {
            return base;
        }
        let fill = (sw as f32 / width as f32).min(sh as f32 / height as f32);
        if (width as f32 * fill / sw as f32 - height as f32 * fill / sh as f32).abs() > 0.02 {
            return base;
        }
        base * fill
    }

    /// Set the internal render scale in quarter-steps (`4..=32`), preserving existing
    /// surfaces in `rescaled` so they stretch smoothly on next use instead of turning black.
    pub fn set_scale_q(&mut self, scale_q: u32) {
        let scale_q = scale_q.clamp(2, 32);
        if self.scale_q != scale_q {
            self.scale_q = scale_q;
            let old = std::mem::take(&mut self.surfaces);
            self.rescaled.extend(old);
            self.depths.clear();
            self.copies.clear();
            self.stale.clear();
        }
    }

    /// Draw `overlay` over the game in the window from the next frame on; `None` for nothing.
    pub fn set_overlay(&mut self, overlay: Option<Arc<Overlay>>) {
        self.overlay = overlay;
    }

    pub fn device_name(&self) -> String {
        self.device.name().to_string()
    }

    /// Select strict IEEE math (`MTLMathMode::Safe` on iOS 18+ / macOS 15+, falling back to
    /// `setFastMathEnabled(false)` on iOS 15–17 so shaders compile reliably across all OS versions).
    fn configure_compile_options(options: &MTLCompileOptions) {
        use objc2::runtime::Bool;
        use objc2::{msg_send, sel};
        // SAFETY: `respondsToSelector:` is standard NSObject introspection.
        let has_math_mode: Bool = unsafe { msg_send![options, respondsToSelector: sel!(setMathMode:)] };
        if has_math_mode.as_bool() {
            options.setMathMode(MTLMathMode::Safe);
        } else {
            #[allow(deprecated)]
            options.setFastMathEnabled(false);
        }
    }

    /// Compile MSL on an explicit device (the translation workers' path; see
    /// `compile` for the render thread's). Runs inside the caller's pool.
    fn compile_on(
        device: &Object<dyn MTLDevice>,
        source: &str,
        name: &str,
    ) -> Result<Object<dyn MTLFunction>, String> {
        if let Some(dir) = std::env::var_os("DIVAX_DUMP_MSL") {
            let dir = std::path::PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&dir);
            let file = dir.join(format!(
                "{name}-{:016x}.metal",
                divax_engine::hash64(source.as_bytes())
            ));
            let _ = std::fs::write(file, source);
        }
        let options = MTLCompileOptions::new();
        Self::configure_compile_options(&options);
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(source), Some(&options))
            .map_err(|e| format!("shader: {}", e.localizedDescription()))?;
        library
            .newFunctionWithName(&NSString::from_str(name))
            .ok_or_else(|| format!("{name} missing"))
    }

    /// Compile MSL; the function `name` of it.
    pub fn compile(&self, source: &str, name: &str) -> Result<Object<dyn MTLFunction>, String> {
        if let Some(dir) = std::env::var_os("DIVAX_DUMP_MSL") {
            let dir = std::path::PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&dir);
            let file = dir.join(format!(
                "{name}-{:016x}.metal",
                divax_engine::hash64(source.as_bytes())
            ));
            let _ = std::fs::write(file, source);
        }
        let options = MTLCompileOptions::new();
        // As the interpreter computes: no reordering, and NaN and infinity kept.
        Self::configure_compile_options(&options);
        let library = self
            .device
            .newLibraryWithSource_options_error(&NSString::from_str(source), Some(&options))
            .map_err(|e| format!("shader: {}", e.localizedDescription()))?;
        library
            .newFunctionWithName(&NSString::from_str(name))
            .ok_or_else(|| format!("{name} missing"))
    }

    fn parsed(&mut self, hash: u64, store: &dyn Store) -> Result<Arc<Parsed>, String> {
        if let Some(p) = self.programs.get(&hash) {
            return p.clone();
        }
        let bytes = store.program(hash).ok_or("program missing")?;
        let p = parse_program(&bytes).map(Arc::new);
        self.programs.insert(hash, p.clone());
        p
    }

    fn texture(
        &self,
        format: MTLPixelFormat,
        width: u32,
        height: u32,
        mip_levels: usize,
        usage: MTLTextureUsage,
        storage: MTLStorageMode,
    ) -> Result<Tex, String> {
        let mip_levels = mip_levels.max(1);
        // SAFETY: plain sizes; Metal validates them.
        let d = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format,
                width.max(1) as usize,
                height.max(1) as usize,
                mip_levels > 1,
            )
        };
        if mip_levels > 1 {
            // SAFETY: `mip_levels` is >= 2 and matches the decoded mip chain length.
            unsafe { d.setMipmapLevelCount(mip_levels) };
        }
        d.setUsage(usage);
        d.setStorageMode(storage);
        self.device
            .newTextureWithDescriptor(&d)
            .ok_or_else(|| "cannot allocate a GPU texture".to_string())
    }

    fn sampler(&mut self, t: &Texture) -> Result<Object<dyn MTLSamplerState>, String> {
        let key = (
            t.min_filter != 0,
            t.mag_filter != 0,
            t.mip_filter,
            t.min_filter == 3,
            t.u_addr,
            t.v_addr,
        );
        if let Some(s) = self.samplers.get(&key) {
            return Ok(s.clone());
        }
        let d = MTLSamplerDescriptor::new();
        let filter = |lin: bool| {
            if lin {
                MTLSamplerMinMagFilter::Linear
            } else {
                MTLSamplerMinMagFilter::Nearest
            }
        };
        d.setMinFilter(filter(key.0));
        d.setMagFilter(filter(key.1));
        d.setMipFilter(if key.2 == 0 {
            MTLSamplerMipFilter::NotMipmapped
        } else if key.3 {
            MTLSamplerMipFilter::Nearest
        } else {
            MTLSamplerMipFilter::Linear
        });
        let wrap = |mode| match mode {
            0 => MTLSamplerAddressMode::Repeat,
            1 => MTLSamplerAddressMode::MirrorRepeat,
            _ => MTLSamplerAddressMode::ClampToEdge,
        };
        d.setSAddressMode(wrap(key.4));
        d.setTAddressMode(wrap(key.5));
        let s = self
            .device
            .newSamplerStateWithDescriptor(&d)
            .ok_or("no sampler")?;
        self.samplers.insert(key, s.clone());
        Ok(s)
    }

    /// A texture in memory, decoded (or raw-unswizzled for BC1/BC2/BC3) and uploaded.
    /// Whether this frame may still take `cost` more bytes of texture uploads:
    /// a transition's worth of new textures is spread over frames (texture
    /// creation and buffer fills are host work, and dozens at once stall the
    /// frame they land in) instead of stalling one of them.
    fn upload_budget(&mut self, cost: u64) -> bool {
        if self.upload_frame != self.frame as u64 {
            self.upload_frame = self.frame as u64;
            self.upload_bytes = 0;
            self.upload_count = 0;
        }
        (self.upload_bytes == 0 && self.upload_count == 0)
            || (self.upload_bytes + cost <= upload_budget_bytes() && self.upload_count < 8)
    }

    fn upload_spend(&mut self, cost: u64) {
        if self.upload_frame != self.frame as u64 {
            self.upload_frame = self.frame as u64;
            self.upload_bytes = 0;
            self.upload_count = 0;
        }
        self.upload_bytes += cost;
        self.upload_count += 1;
    }

    fn uploaded(&mut self, t: &Texture, data: &Data) -> Result<Tex, String> {
        let size = texture::top_level_size(t).map_err(|e| e.to_string())?;
        let hash = match data.direct() {
            Some(g) => (g.version)(t.data, size, data.frame),
            None => {
                data.find(t.data, size)
                    .filter(|(_, at)| *at == 0)
                    .ok_or("no texture data")?
                    .0
            }
        };
        let now = self.frame as u64;
        if let Some(found) = self.textures.get_mut(&(hash, *t)) {
            found.used = now;
            return Ok(found.texture.clone());
        }
        let base = t.format >> 24;
        let swiz = (t.format >> 12) & 7;
        let cube = t.is_cube();
        let faces = if cube { 6 } else { 1 };
        // Photo and video textures (NV12/I420) sample as RGB through a GPU conversion
        // pass, as on Vulkan: the planes go up untouched, so a movie frame (a new
        // texture every frame) is never lost to the decode workers' race against the
        // guest overwriting it — the CPU path flickered such pictures black.
        if !cube
            && matches!(base, texture::YUV420P2 | texture::YUV420P3)
            && t.width.is_multiple_of(2)
            && t.height.is_multiple_of(2)
            && t.mip_count <= 1
        {
            let bytes = data.bytes(t.data, size).ok_or("no texture data")?;
            return self.upload_yuv(t, &bytes, hash, now);
        }
        let hw_bc = if cfg!(target_os = "macos")
            && swiz == 0
            && t.width >= 4
            && t.height >= 4
            && t.width.is_multiple_of(4)
            && t.height.is_multiple_of(4)
        {
            match base {
                texture::UBC1 => Some((MTLPixelFormat::BC1_RGBA, 8usize)),
                texture::UBC2 => Some((MTLPixelFormat::BC2_RGBA, 16usize)),
                texture::UBC3 => Some((MTLPixelFormat::BC3_RGBA, 16usize)),
                _ => None,
            }
        } else {
            None
        };
        let (format, raw, row, lower) = if !async_skip() {
            let end = if mipmaps() && !cube {
                match texture::mip_chain(t, if hw_bc.is_some() { 4 } else { 1 }) {
                    Ok(chain) if chain.len() > 1 => match chain.last() {
                        Some((last, offset)) => texture::top_level_size(last)
                            .map(|s| offset + s)
                            .unwrap_or(size),
                        None => size,
                    },
                    _ => size,
                }
            } else {
                size
            };
            let bytes = data
                .bytes(t.data, end)
                .or_else(|| data.bytes(t.data, size))
                .ok_or("no texture data")?;
            Self::decode_all(t, &bytes, hw_bc)?
        } else {
            // Decoding (unswizzle, RGBA expansion) is the slowest CPU work a new
            // texture brings, and transitions bring many at once: workers decode,
            // and this draw waits for the pixels instead of stalling the frame.
            self.drain_textures();
            if let Some(e) = self.tex_errors.get(&(hash, *t)) {
                return Err(e.clone());
            }
            let pending = self.pending_textures.get(&(hash, *t)).copied();
            if let Some((_, raw, _, lower)) = self.decoded_textures.get(&(hash, *t)) {
                let total: usize = raw.len() + lower.iter().map(|(_, p, _)| p.len()).sum::<usize>();
                if !self.upload_budget(total as u64) {
                    return Err(COMPILING.into());
                }
            }
            match self.decoded_textures.remove(&(hash, *t)) {
                Some(d) => d,
                None => match pending {
                    // Queued decode jobs back up for seconds at a transition (many
                    // textures at once): skipping the draw until the workers finish
                    // beats decoding on the frame thread. Only a job stale for half
                    // a minute (a lost worker) is re-queued; synchronous decode is
                    // solely the no-workers fallback below.
                    Some(at) if at.elapsed() < std::time::Duration::from_secs(30) => {
                        return Err(COMPILING.into());
                    }
                    // The texture's bytes are read only on the paths that consume
                    // them: copying every new texture up front cost ~18 ms in one
                    // frame at song starts (measured on Vulkan), most of it for
                    // draws that then waited on the workers anyway.
                    Some(_) | None => {
                        if matches!(pending, Some(_)) {
                            self.pending_textures.remove(&(hash, *t));
                        }
                        let end = if mipmaps() && !cube {
                            match texture::mip_chain(t, if hw_bc.is_some() { 4 } else { 1 }) {
                                Ok(chain) if chain.len() > 1 => match chain.last() {
                                    Some((last, offset)) => texture::top_level_size(last)
                                        .map(|s| offset + s)
                                        .unwrap_or(size),
                                    None => size,
                                },
                                _ => size,
                            }
                        } else {
                            size
                        };
                        let bytes = data
                            .bytes(t.data, end)
                            .or_else(|| data.bytes(t.data, size))
                            .ok_or("no texture data")?;
                        if self.enqueue_texture(hash, *t, hw_bc, bytes.to_vec()) {
                            return Err(COMPILING.into());
                        }
                        Self::decode_all(t, &bytes, hw_bc)?
                    }
                },
            }
        };
        let lower_bytes: usize = lower.iter().map(|(_, p, _)| p.len()).sum();
        let tex_bytes = raw.len() + lower_bytes;
        self.upload_spend(tex_bytes as u64);
        let mip_levels = if !cube && !lower.is_empty() {
            1 + lower.len()
        } else {
            1
        };
        let made = if cube {
            // SAFETY: a plain size; Metal validates it.
            let d = unsafe {
                MTLTextureDescriptor::textureCubeDescriptorWithPixelFormat_size_mipmapped(
                    format,
                    t.width as usize,
                    false,
                )
            };
            d.setUsage(MTLTextureUsage::ShaderRead);
            d.setStorageMode(MTLStorageMode::Shared);
            if t.width != t.height {
                return Err("cube face is not square".into());
            }
            self.device
                .newTextureWithDescriptor(&d)
                .ok_or("cannot allocate a GPU texture")?
        } else {
            self.texture(
                format,
                t.width,
                t.height,
                mip_levels,
                MTLTextureUsage::ShaderRead,
                MTLStorageMode::Shared,
            )?
        };
        let top_bytes = raw.len();
        let face = top_bytes / faces;
        for (slice_idx, pixels) in raw.chunks_exact(face.max(1)).enumerate() {
            // SAFETY: `pixels` holds the whole first level of the texture or of one face.
            unsafe {
                made.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                    region(t.width, t.height),
                    0,
                    slice_idx,
                    NonNull::new(pixels.as_ptr().cast_mut())
                        .ok_or("empty texture")?
                        .cast(),
                    row,
                    face,
                );
            }
        }
        for (idx, (lvl, pixels, lvl_row)) in lower.iter().enumerate() {
            // SAFETY: `pixels` holds mip level `idx + 1` of the 2D texture.
            unsafe {
                made.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                    region(lvl.width, lvl.height),
                    idx + 1,
                    0,
                    NonNull::new(pixels.as_ptr().cast_mut())
                        .ok_or("empty mip level")?
                        .cast(),
                    *lvl_row,
                    pixels.len(),
                );
            }
        }
        self.cache_texture(hash, t, &made, tex_bytes, now);
        Ok(made)
    }

    /// Cache a finished texture under its key, evicting gradually (destroying a whole
    /// over-budget working set in one insert stalls the frame on image/memory frees,
    /// measured 50 ms+ at scene transitions; the cap is soft, later inserts trim).
    fn cache_texture(&mut self, hash: u64, t: &Texture, made: &Tex, tex_bytes: usize, now: u64) {
        self.texture_bytes += tex_bytes;
        if self.texture_bytes > self.max_texture_bytes || self.textures.len() >= CACHED_TEXTURES {
            let mut order: Vec<((u64, Texture), u64, usize)> = self
                .textures
                .iter()
                .map(|(&k, v)| (k, v.used, v.bytes))
                .collect();
            order.sort_by_key(|x| x.1);
            let target_bytes = self.max_texture_bytes * 3 / 4;
            let target_count = CACHED_TEXTURES * 3 / 4;
            let mut evicted = 0usize;
            for (k, _, b) in order {
                if self.texture_bytes <= target_bytes && self.textures.len() < target_count {
                    break;
                }
                if self.textures.remove(&k).is_some() {
                    self.texture_bytes = self.texture_bytes.saturating_sub(b);
                    evicted += 1;
                    if evicted >= 8 {
                        break;
                    }
                }
            }
        }
        self.textures.insert(
            (hash, *t),
            CachedTex {
                texture: made.clone(),
                used: now,
                bytes: tex_bytes,
            },
        );
    }

    /// NV12 (`YUV420P2`) or I420 (`YUV420P3`) to RGBA8 on the GPU, as on Vulkan: the
    /// planes go up untouched and one full-screen pass converts, so a video frame
    /// never takes a CPU pass over its pixels (and never waits on a decode worker).
    fn upload_yuv(
        &mut self,
        t: &Texture,
        bytes: &[u8],
        hash: u64,
        now: u64,
    ) -> Result<Tex, String> {
        let two = t.format >> 24 == texture::YUV420P2;
        let yvu = ((t.format >> 12) & 1) != 0;
        let (w, h) = (t.width, t.height);
        let h_aligned = h.next_multiple_of(2);
        let stride = if t.stride != 0 {
            t.stride
        } else {
            w.next_multiple_of(8)
        } as usize;
        if stride < w as usize {
            return Err("YUV texture data truncated".into());
        }
        let luma_len = stride * h_aligned as usize;
        let chroma_len = (if two { stride } else { stride / 2 }) * (h_aligned / 2) as usize;
        let total = if two {
            luma_len + chroma_len
        } else {
            luma_len + 2 * chroma_len
        };
        if bytes.len() < total {
            return Err("YUV texture data truncated".into());
        }
        static SAID: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if SAID.set(()).is_ok() {
            eprintln!(
                "[yuv] {w}x{h} stride={stride} guest_stride={} total={total}: converted on the GPU (Metal)",
                t.stride
            );
        }
        let (cw, ch) = (w / 2, h_aligned / 2);
        let upload = |tex: &Tex, at: usize, pw: u32, ph: u32, row: usize, len: usize| -> Result<(), String> {
            // SAFETY: `bytes[at..at+len]` holds the plane rows at `row` bytes each.
            unsafe {
                tex.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                    region(pw, ph),
                    0,
                    0,
                    NonNull::new(bytes[at..at + len].as_ptr().cast_mut()).ok_or("empty texture")?.cast(),
                    row,
                    len,
                );
            }
            Ok(())
        };
        for ring in 0..IN_FLIGHT {
            if let Some(slot) = self.yuv_slots.get_mut(&(ring, t.data, w, h, t.format, stride as u32))
                && slot.last_hash == Some(hash)
            {
                slot.used = now;
                return Ok(slot.out.clone());
            }
        }
        let ring = self.frame % IN_FLIGHT;
        let slot_key = (ring, t.data, w, h, t.format, stride as u32);
        if !self.yuv_slots.contains_key(&slot_key) {
            if self.yuv_slots.len() >= 8 * IN_FLIGHT
                && let Some(oldest) = self
                    .yuv_slots
                    .iter()
                    .min_by_key(|(_, v)| v.used)
                    .map(|(&k, _)| k)
            {
                self.yuv_slots.remove(&oldest);
            }
            let luma = self.texture(
                MTLPixelFormat::R8Unorm,
                w,
                h_aligned,
                1,
                MTLTextureUsage::ShaderRead,
                MTLStorageMode::Shared,
            )?;
            let first = self.texture(
                if two {
                    MTLPixelFormat::RG8Unorm
                } else {
                    MTLPixelFormat::R8Unorm
                },
                cw,
                ch,
                1,
                MTLTextureUsage::ShaderRead,
                MTLStorageMode::Shared,
            )?;
            let second = if two {
                None
            } else {
                Some(self.texture(
                    MTLPixelFormat::R8Unorm,
                    cw,
                    ch,
                    1,
                    MTLTextureUsage::ShaderRead,
                    MTLStorageMode::Shared,
                )?)
            };
            let out = self.texture(
                MTLPixelFormat::RGBA8Unorm,
                w,
                h,
                1,
                MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget,
                MTLStorageMode::Private,
            )?;
            self.yuv_slots.insert(
                slot_key,
                YuvSlot {
                    luma,
                    first,
                    second,
                    out,
                    last_hash: None,
                    used: now,
                },
            );
        }
        let csc1 = ((t.format >> 13) & 1) as usize;
        // Decoded video planes are written as NV12 (U, V) even when the guest format sets bit 12
        // (`yvu`), matching Vulkan's `convert_yuv`; swapping U/V turns opening movies yellow.
        let _ = yvu;
        let variant = if !two { 2 + csc1 } else { csc1 };
        let pipeline = self.yuv_pipeline(variant)?;
        let (luma, first, second, out) = {
            let slot = self
                .yuv_slots
                .get_mut(&slot_key)
                .ok_or("missing yuv slot")?;
            slot.last_hash = Some(hash);
            slot.used = now;
            (
                slot.luma.clone(),
                slot.first.clone(),
                slot.second.clone(),
                slot.out.clone(),
            )
        };
        upload(&luma, 0, w, h_aligned, stride, luma_len)?;
        if two {
            upload(&first, luma_len, cw, ch, stride, chroma_len)?;
        } else {
            let (first_at, second_at) = if yvu {
                (luma_len + chroma_len, luma_len)
            } else {
                (luma_len, luma_len + chroma_len)
            };
            upload(&first, first_at, cw, ch, stride / 2, chroma_len)?;
            if let Some(sec) = &second {
                upload(sec, second_at, cw, ch, stride / 2, chroma_len)?;
            }
        }
        let commands = self.queue.commandBuffer().ok_or("no command buffer")?;
        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: attachment 0 always exists.
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        color.setTexture(Some(&out));
        color.setLoadAction(MTLLoadAction::Clear);
        color.setStoreAction(MTLStoreAction::Store);
        let e = commands
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or("no render encoder")?;
        e.setViewport(MTLViewport {
            originX: 0.0,
            originY: 0.0,
            width: f64::from(w),
            height: f64::from(h),
            znear: 0.0,
            zfar: 1.0,
        });
        e.setScissorRect(MTLScissorRect {
            x: 0,
            y: 0,
            width: w as usize,
            height: h as usize,
        });
        e.setRenderPipelineState(&pipeline);
        // SAFETY: the textures outlive the encoding; the draw is a bare triangle.
        unsafe {
            e.setFragmentTexture_atIndex(Some(&luma), 0);
            e.setFragmentTexture_atIndex(Some(&first), 1);
            if let Some(sec) = &second {
                e.setFragmentTexture_atIndex(Some(sec), 2);
            }
            e.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
        }
        e.endEncoding();
        commands.commit();
        self.upload_spend((w as usize * h as usize * 4) as u64);
        Ok(out)
    }

    /// The conversion pipeline for a variant (601/709 × two/three planes), built once.
    fn yuv_pipeline(&mut self, variant: usize) -> Result<Object<dyn MTLRenderPipelineState>, String> {
        if let Some(p) = &self.yuv[variant] {
            return Ok(p.clone());
        }
        const SOURCE: &str = "#include <metal_stdlib>
using namespace metal;
struct O { float4 p [[position]]; float2 t; };
vertex O vyuv(uint i [[vertex_id]]) {
  float2 t = float2(float((i << 1) & 2), float(i & 2));
  return { float4(t.x * 2.0 - 1.0, 1.0 - t.y * 2.0, 0.0, 1.0), t };
}
static float luma(float y) { return max(y - 16.0 / 255.0, 0.0) * (255.0 / 219.0); }
static float4 rgb601(float c, float u, float v) {
  return float4(clamp(c + 1.596027 * v, 0.0, 1.0),
                clamp(c - 0.391762 * u - 0.812968 * v, 0.0, 1.0),
                clamp(c + 2.017232 * u, 0.0, 1.0), 1.0);
}
static float4 rgb709(float c, float u, float v) {
  return float4(clamp(c + 1.792741 * v, 0.0, 1.0),
                clamp(c - 0.213249 * u - 0.532909 * v, 0.0, 1.0),
                clamp(c + 2.112402 * u, 0.0, 1.0), 1.0);
}
fragment float4 fyuv601(O in [[stage_in]], texture2d<float> y [[texture(0)]], texture2d<float> u [[texture(1)]]) {
  constexpr sampler s(filter::linear, address::clamp_to_edge);
  float2 c = u.sample(s, in.t).rg - 128.0 / 255.0;
  return rgb601(luma(y.sample(s, in.t).r), c.r, c.g);
}
fragment float4 fyuv709(O in [[stage_in]], texture2d<float> y [[texture(0)]], texture2d<float> u [[texture(1)]]) {
  constexpr sampler s(filter::linear, address::clamp_to_edge);
  float2 c = u.sample(s, in.t).rg - 128.0 / 255.0;
  return rgb709(luma(y.sample(s, in.t).r), c.r, c.g);
}
fragment float4 fyuv601_3p(O in [[stage_in]], texture2d<float> y [[texture(0)]], texture2d<float> u [[texture(1)]], texture2d<float> v [[texture(2)]]) {
  constexpr sampler s(filter::linear, address::clamp_to_edge);
  return rgb601(luma(y.sample(s, in.t).r), u.sample(s, in.t).r - 128.0 / 255.0, v.sample(s, in.t).r - 128.0 / 255.0);
}
fragment float4 fyuv709_3p(O in [[stage_in]], texture2d<float> y [[texture(0)]], texture2d<float> u [[texture(1)]], texture2d<float> v [[texture(2)]]) {
  constexpr sampler s(filter::linear, address::clamp_to_edge);
  return rgb709(luma(y.sample(s, in.t).r), u.sample(s, in.t).r - 128.0 / 255.0, v.sample(s, in.t).r - 128.0 / 255.0);
}
fragment float4 fyvu601(O in [[stage_in]], texture2d<float> y [[texture(0)]], texture2d<float> uv [[texture(1)]]) {
  constexpr sampler s(filter::linear, address::clamp_to_edge);
  float2 c = uv.sample(s, in.t).rg - 128.0 / 255.0;
  return rgb601(luma(y.sample(s, in.t).r), c.g, c.r);
}
fragment float4 fyvu709(O in [[stage_in]], texture2d<float> y [[texture(0)]], texture2d<float> uv [[texture(1)]]) {
  constexpr sampler s(filter::linear, address::clamp_to_edge);
  float2 c = uv.sample(s, in.t).rg - 128.0 / 255.0;
  return rgb709(luma(y.sample(s, in.t).r), c.g, c.r);
}";
        let entry = ["fyuv601", "fyuv709", "fyuv601_3p", "fyuv709_3p", "fyvu601", "fyvu709"][variant];
        let d = MTLRenderPipelineDescriptor::new();
        let (vertex, fragment) = (self.compile(SOURCE, "vyuv")?, self.compile(SOURCE, entry)?);
        d.setVertexFunction(Some(&vertex));
        d.setFragmentFunction(Some(&fragment));
        // SAFETY: attachment 0 always exists.
        let c = unsafe { d.colorAttachments().objectAtIndexedSubscript(0) };
        c.setPixelFormat(MTLPixelFormat::RGBA8Unorm);
        let made = self
            .device
            .newRenderPipelineStateWithDescriptor_error(&d)
            .map_err(|e| e.localizedDescription().to_string())?;
        self.yuv[variant] = Some(made.clone());
        Ok(made)
    }

    /// What a texture binding samples: a surface drawn earlier when there is one at its address
    /// (copied if its size differs, or if it is the one being drawn to), else its memory.
    fn bound(
        &mut self,
        t: &Texture,
        target: u32,
        data: &Data,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        copied: &mut HashMap<(u32, u32, u32), Tex>,
    ) -> Result<Tex, String> {
        if !texture::can_be_color_surface(t) {
            return self.uploaded(t, data);
        }
        if !self.surfaces.contains_key(&t.data)
            && let Some(old) = self.rescaled.get(&t.data)
        {
            let (desc, drawn) = (old.desc, old.drawn);
            self.target(desc, drawn, commands)?;
        }
        let Some(s) = self.surfaces.get(&t.data) else {
            return self.uploaded(t, data);
        };
        if t.data != target && (t.width, t.height) == (s.desc.width, s.desc.height) {
            return Ok(s.texture.clone());
        }
        let (source, desc) = (s.texture.clone(), s.desc);
        let s_data = desc.data;
        // One copy per scene: everything it samples is as it was when the scene began.
        let key = (t.data, t.width, t.height);
        if let Some(c) = copied.get(&key) {
            return Ok(c.clone());
        }
        let full = (t.data, t.width, t.height, desc.format);
        let s_scale = self.surface_scale(desc.width, desc.height);
        let (copy, created) = match self.copies.get(&full) {
            Some(c) => (c.clone(), false),
            None => {
                self.stale.insert(full, Some(EVERYWHERE));
                let c = self.texture(
                    source.pixelFormat(),
                    scaled(t.width, s_scale),
                    scaled(t.height, s_scale),
                    1,
                    MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead,
                    MTLStorageMode::Private,
                )?;
                // The copy may be larger than the surface.
                let clear_alpha = if divax_engine::stream::is_rgb_only_surface(desc.format) {
                    1.0
                } else {
                    0.0
                };
                black(&c, clear_alpha, commands)?;
                self.copies.insert(full, c.clone());
                (c, true)
            }
        };
        // Only what was drawn since the copy was last taken.
        let (width, height) = (
            (scaled(t.width.min(desc.width), s_scale) as usize).min(source.width()).min(copy.width()),
            (scaled(t.height.min(desc.height), s_scale) as usize).min(source.height()).min(copy.height()),
        );
        let Some([x0, y0, x1, y1]) = self.stale.get(&full).copied().unwrap_or(Some(EVERYWHERE))
        else {
            copied.insert(key, copy.clone());
            return Ok(copy);
        };
        self.stale.insert(full, None);
        if !created && [x0, y0, x1, y1] == EVERYWHERE && (width < copy.width() || height < copy.height()) {
            let clear_alpha = if divax_engine::stream::is_rgb_only_surface(desc.format) {
                1.0
            } else {
                0.0
            };
            black(&copy, clear_alpha, commands)?;
        }
        let (x1, y1) = (x1.min(width), y1.min(height));
        if x0 >= x1 || y0 >= y1 {
            copied.insert(key, copy.clone());
            return Ok(copy);
        }
        counted(1);
        static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *TRACE.get_or_init(|| std::env::var_os("DIVAX_TRACE_COPIES").is_some())
            && self.frame.is_multiple_of(600)
        {
            eprintln!(
                "[copy] frame {}: texture 0x{:08x} {}x{} format 0x{:08x} ← target 0x{:08x} {}x{} (drawn 0x{target:08x})",
                self.frame, t.data, t.width, t.height, t.format, s_data, desc.width, desc.height
            );
        }
        let blit = commands.blitCommandEncoder().ok_or("no copy encoder")?;
        // SAFETY: the region lies inside both textures.
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &source, 0, 0, MTLOrigin { x: x0, y: y0, z: 0 },
                MTLSize {
                    width: x1 - x0,
                    height: y1 - y0,
                    depth: 1,
                },
                &copy, 0, 0, MTLOrigin { x: x0, y: y0, z: 0 },
            );
        }
        blit.endEncoding();
        copied.insert(key, copy.clone());
        Ok(copy)
    }

    /// The functions and pipeline for one shader variant, compiled on first use. A new one is
    /// recorded in the shader cache, so the next start compiles it before the first frame.
    #[allow(clippy::type_complexity)]
    /// Shader translations finished on worker threads, moved into the caches.
    fn drain_progs(&mut self) {
        let Some(rx) = &self.prog_rx else { return };
        while let Ok((key, made)) = rx.try_recv() {
            self.pending_progs.remove(&key);
            match (key, made) {
                (ProgKey::Parse(hash), ProgOutcome::Parsed(p)) => {
                    self.programs.insert(hash, p);
                }
                (ProgKey::Vertex(k), ProgOutcome::Translated(m)) => {
                    let made = m.map(|d| {
                        Rc::new(Compiled {
                            function: d.function.0,
                            info: d.info,
                        })
                    });
                    self.vertex.insert(k, made);
                }
                (ProgKey::Fragment(fragment, natural), ProgOutcome::Translated(m)) => {
                    let made = m.map(|d| {
                        Rc::new(Compiled {
                            function: d.function.0,
                            info: d.info,
                        })
                    });
                    self.fragment.insert((fragment, natural), made);
                }
                // A mismatched outcome (a worker answering for the wrong job
                // kind): pending is cleared, the next draw re-enqueues.
                _ => {}
            }
        }
    }

    /// Hand a shader translation to the worker threads. False when they cannot
    /// take it: the caller translates synchronously then.
    fn enqueue_prog(&mut self, key: ProgKey, job: ProgJob) -> bool {
        let Some(tx) = self.prog_sender() else {
            return false;
        };
        self.pending_progs.insert(key.clone(), std::time::Instant::now());
        tx.send((key, job)).is_ok()
    }

    /// The parsed program for `hash`, or the draw waits: a program never seen
    /// is parsed on the workers (a scene brings dozens at once; parsing them
    /// on the frame thread was measured at 38 ms in a single frame). Only a
    /// job stale for half a minute (a lost worker) is re-queued, and the
    /// synchronous parse remains solely the no-workers fallback.
    fn parsed_or_parse(
        &mut self,
        hash: u64,
        store: &dyn Store,
        outcome: &mut Outcome,
    ) -> Result<Arc<Parsed>, String> {
        if let Some(p) = self.programs.get(&hash) {
            return p.clone();
        }
        if async_skip() {
            let key = ProgKey::Parse(hash);
            let stale = self
                .pending_progs
                .get(&key)
                .is_some_and(|at| at.elapsed() >= std::time::Duration::from_secs(30));
            if stale {
                self.pending_progs.remove(&key);
            }
            if self.pending_progs.contains_key(&key) {
                outcome.compiled += 1;
                return Err(COMPILING.into());
            }
            let Some(bytes) = store.program(hash) else {
                return Err("program missing".into());
            };
            let enqueued = self
                .prog_sender()
                .is_some_and(|tx| {
                    self.pending_progs.insert(key.clone(), std::time::Instant::now());
                    tx.send((key, ProgJob::Parse { bytes })).is_ok()
                });
            if enqueued {
                outcome.compiled += 1;
                return Err(COMPILING.into());
            }
        }
        self.parsed(hash, store)
    }

    /// The translation workers' channel, spawning them on first use. MSL
    /// generation is pure CPU work; the library compile runs on the shared
    /// device inside each worker's own autorelease pool.
    fn prog_sender(&mut self) -> Option<std::sync::mpsc::Sender<(ProgKey, ProgJob)>> {
        if self.prog_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<(ProgKey, ProgJob)>();
            let (done_tx, done_rx) = std::sync::mpsc::channel::<(ProgKey, ProgOutcome)>();
            self.prog_rx = Some(done_rx);
            let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx));
            let device = SendDevice(self.device.clone());
            for _ in 0..3 {
                let jobs = std::sync::Arc::clone(&jobs);
                let done_tx = done_tx.clone();
                let device = SendDevice(device.0.clone());
                std::thread::spawn(move || loop {
                    let msg = jobs.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((key, job)) = msg else { break };
                    let made = match job {
                        ProgJob::Parse { bytes } => ProgOutcome::Parsed(
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                parse_program(&bytes)
                            }))
                            .unwrap_or_else(|_| Err("program worker panicked".to_string()))
                            .map(Arc::new),
                        ),
                        ProgJob::Vertex { program, primary, vp } => {
                            ProgOutcome::Translated(
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    autoreleasepool(|_| -> Result<ProgDone, String> {
                                        let info = msl::vertex(&program, &primary, &vp)?;
                                        let function =
                                            Self::compile_on(&device.0, &info.source, "vmain")?;
                                        Ok(ProgDone { function: SendFn(function), info })
                                    })
                                }))
                                .unwrap_or_else(|_| Err("shader worker panicked".to_string())),
                            )
                        }
                        ProgJob::Fragment { program, primary, natural } => {
                            ProgOutcome::Translated(
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    autoreleasepool(|_| -> Result<ProgDone, String> {
                                        let info = msl::fragment(&program, &primary, natural)?;
                                        let function =
                                            Self::compile_on(&device.0, &info.source, "fmain")?;
                                        Ok(ProgDone { function: SendFn(function), info })
                                    })
                                }))
                                .unwrap_or_else(|_| Err("shader worker panicked".to_string())),
                            )
                        }
                    };
                    let _ = done_tx.send((key, made));
                });
            }
            self.prog_tx = Some(tx);
        }
        self.prog_tx.clone()
    }

    /// Texture decodes finished on worker threads, and their failures.
    fn drain_textures(&mut self) {
        let Some(rx) = &self.tex_rx else { return };
        while let Ok(((hash, t), made)) = rx.try_recv() {
            self.pending_textures.remove(&(hash, t));
            match made {
                Ok(d) => {
                    self.decoded_textures.insert((hash, t), d);
                }
                Err(e) => {
                    self.tex_errors.insert((hash, t), e);
                }
            }
        }
    }

    /// Hand a texture's decode to the worker threads (bytes already owned).
    fn enqueue_texture(
        &mut self,
        hash: u64,
        t: Texture,
        hw_bc: Option<(MTLPixelFormat, usize)>,
        bytes: Vec<u8>,
    ) -> bool {
        let Some(tx) = self.tex_sender() else {
            return false;
        };
        self.pending_textures.insert((hash, t), std::time::Instant::now());
        tx.send(((hash, t), t, bytes, hw_bc)).is_ok()
    }

    /// The decode workers' channel, spawning them on first use.
    fn tex_sender(
        &mut self,
    ) -> Option<std::sync::mpsc::Sender<((u64, Texture), Texture, Vec<u8>, Option<(MTLPixelFormat, usize)>)>> {
        if self.tex_tx.is_none() {
            let (tx, rx) =
                std::sync::mpsc::channel::<((u64, Texture), Texture, Vec<u8>, Option<(MTLPixelFormat, usize)>)>();
            let (done_tx, done_rx) =
                std::sync::mpsc::channel::<((u64, Texture), Result<DecodedTex, String>)>();
            self.tex_rx = Some(done_rx);
            let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx));
            for _ in 0..3 {
                let jobs = std::sync::Arc::clone(&jobs);
                let done_tx = done_tx.clone();
                std::thread::spawn(move || loop {
                    let msg = jobs.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((key, t, bytes, hw_bc)) = msg else { break };
                    let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        Self::decode_all(&t, &bytes, hw_bc)
                    }))
                    .unwrap_or_else(|_| Err("texture worker panicked".to_string()));
                    let _ = done_tx.send((key, made));
                });
            }
            self.tex_tx = Some(tx);
        }
        self.tex_tx.clone()
    }

    /// One level decoded: BC unswizzled in place, or expanded, with its row bytes.
    fn decode_level(
        t: &Texture,
        bytes: &[u8],
        hw_bc: Option<(MTLPixelFormat, usize)>,
    ) -> Result<(MTLPixelFormat, Vec<u8>, usize), String> {
        Ok(if let Some((fmt, block_bytes)) = hw_bc {
            let raw = texture::unswizzle_bc(t, bytes).map_err(|e| e.to_string())?;
            let row = (t.width.div_ceil(4) as usize) * block_bytes;
            (fmt, raw, row)
        } else if t.format >> 24 == texture::F16X4 {
            let raw = texture::decode_f16x4(t, bytes).map_err(|e| e.to_string())?;
            (MTLPixelFormat::RGBA16Float, raw, t.width as usize * 8)
        } else {
            let raw = texture::decode_rgba8(t, bytes).map_err(|e| e.to_string())?;
            (MTLPixelFormat::RGBA8Unorm, raw, t.width as usize * 4)
        })
    }

    /// Top level and (when enabled) lower mip levels decoded from `all`.
    fn decode_all(
        t: &Texture,
        all: &[u8],
        hw_bc: Option<(MTLPixelFormat, usize)>,
    ) -> Result<DecodedTex, String> {
        let size = texture::top_level_size(t).map_err(|e| e.to_string())? as usize;
        let (format, raw, row) = Self::decode_level(t, &all[..size.min(all.len())], hw_bc)?;
        let mut lower = Vec::new();
        if mipmaps() && !t.is_cube() {
            let chain = texture::mip_chain(t, if hw_bc.is_some() { 4 } else { 1 })
                .map_err(|e| e.to_string())?;
            for (level, offset) in &chain[1..] {
                let Some(slice) = all.get(*offset as usize..) else {
                    break;
                };
                match Self::decode_level(level, slice, hw_bc) {
                    Ok((_, pixels, lvl_row)) => lower.push((*level, pixels, lvl_row)),
                    Err(_) => break,
                }
            }
        }
        Ok((format, raw, row, lower))
    }

    fn prepare(
        &mut self,
        v: &Variant,
        (vs, fs): (&Parsed, &Parsed),
        store: &dyn Store,
        outcome: &mut Outcome,
    ) -> Result<
        (
            Rc<Compiled>,
            Rc<Compiled>,
            Object<dyn MTLRenderPipelineState>,
        ),
        String,
    > {
        let vp = &v.vertex;
        let vertex_key = VertexKey::new(vp);
        if !self.warming {
            self.drain_progs();
        }
        let vertex = match self.vertex.get(&vertex_key) {
            Some(f) => f.clone(),
            None => {
                if !self.warming && async_skip() {
                    // Queued translations back up for seconds when a scene brings
                    // many new programs at once: the draw waits for the workers
                    // instead of the frame thread translating synchronously (the
                    // old 300 ms fallback put whole translation queues onto one
                    // frame, measured at 38 ms at song starts). Only a job stale
                    // for half a minute (a lost worker) is re-queued.
                    let pkey = ProgKey::Vertex(vertex_key.clone());
                    let stale = self
                        .pending_progs
                        .get(&pkey)
                        .is_some_and(|at| at.elapsed() >= std::time::Duration::from_secs(30));
                    if stale {
                        self.pending_progs.remove(&pkey);
                    }
                    if self.pending_progs.contains_key(&pkey) {
                        outcome.compiled += 1;
                        return Err(COMPILING.into());
                    }
                    let job = ProgJob::Vertex {
                        program: vs.program.clone(),
                        primary: vs.primary.clone(),
                        vp: vp.clone(),
                    };
                    if self.enqueue_prog(pkey, job) {
                        outcome.compiled += 1;
                        return Err(COMPILING.into());
                    }
                }
                outcome.compiled += 1;
                let f = msl::vertex(&vs.program, &vs.primary, vp).and_then(|info| {
                    let function = self.compile(&info.source, "vmain")?;
                    Ok(Rc::new(Compiled { function, info }))
                });
                self.vertex.insert(vertex_key.clone(), f.clone());
                f
            }
        }
        .map_err(|e| format!("vertex {:016x}: {e}", vp.hash))?;
        let fragment_key = (v.fragment, v.natural);
        let fragment = match self.fragment.get(&fragment_key) {
            Some(f) => f.clone(),
            None => {
                if !self.warming && async_skip() {
                    let pkey = ProgKey::Fragment(fragment_key.0, fragment_key.1);
                    let stale = self
                        .pending_progs
                        .get(&pkey)
                        .is_some_and(|at| at.elapsed() >= std::time::Duration::from_secs(30));
                    if stale {
                        self.pending_progs.remove(&pkey);
                    }
                    if self.pending_progs.contains_key(&pkey) {
                        outcome.compiled += 1;
                        return Err(COMPILING.into());
                    }
                    let job = ProgJob::Fragment {
                        program: fs.program.clone(),
                        primary: fs.primary.clone(),
                        natural: v.natural,
                    };
                    if self.enqueue_prog(pkey, job) {
                        outcome.compiled += 1;
                        return Err(COMPILING.into());
                    }
                }
                outcome.compiled += 1;
                let f = msl::fragment(&fs.program, &fs.primary, v.natural).and_then(|info| {
                    let function = self.compile(&info.source, "fmain")?;
                    Ok(Rc::new(Compiled { function, info }))
                });
                self.fragment.insert(fragment_key, f.clone());
                f
            }
        }
        .map_err(|e| format!("fragment {:016x}: {e}", v.fragment))?;
        let key = PipelineKey {
            vertex: vertex_key,
            fragment: fragment_key,
            blend: v.blend.map(|b| {
                [
                    b.color_mask,
                    b.color_func,
                    b.alpha_func,
                    b.color_src,
                    b.color_dst,
                    b.alpha_src,
                    b.alpha_dst,
                ]
            }),
            format: v.format,
            depth: v.depth,
        };
        let fresh = !self.pipelines.contains_key(&key);
        let pipeline = match self.pipeline(key, &vertex, &fragment, v.blend, outcome) {
            Ok(p) => p,
            Err(e) if e == COMPILING => {
                if fresh && let Some(cache) = &mut self.shader_cache {
                    cache.record(v, store);
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        if fresh && let Some(cache) = &mut self.shader_cache {
            cache.record(v, store);
        }
        Ok((vertex, fragment, pipeline))
    }

    /// Use the shader cache in `dir`: variants compiled from now on are recorded there, and
    /// pre-compiled Metal GPU binaries are loaded/saved per GPU chip + OS version via
    /// `MTLBinaryArchive` so cold boots skip redundant driver shader compilation.
    pub fn set_shader_cache(&mut self, dir: &std::path::Path) {
        self.shader_cache = Some(ShaderCache::open(dir));
        let _ = std::fs::create_dir_all(dir);
        let os_ver = objc2_foundation::NSProcessInfo::processInfo()
            .operatingSystemVersionString()
            .to_string();
        let raw_tag = format!("{}-{os_ver}", self.device.name());
        let tag: String = raw_tag
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let archive_path = dir.join(format!("metal-archive-{tag}.bin"));
        let desc = MTLBinaryArchiveDescriptor::new();
        if archive_path.is_file()
            && let Some(path_str) = archive_path.to_str()
        {
            let url = NSURL::fileURLWithPath(&NSString::from_str(path_str));
            desc.setUrl(Some(&url));
            if let Ok(loaded) = self.device.newBinaryArchiveWithDescriptor_error(&desc) {
                self.binary_archive = Some((loaded, archive_path));
                return;
            }
        }
        let empty = MTLBinaryArchiveDescriptor::new();
        if let Ok(created) = self.device.newBinaryArchiveWithDescriptor_error(&empty) {
            self.binary_archive = Some((created, archive_path));
        }
    }

    /// Compile every variant the shader cache holds (with `seed`'s), before the game draws, so
    /// none of them is compiled in the middle of a frame. `progress(done, total)` follows it.
    /// Returns how many were ready.
    pub fn warm(&mut self, seed: &str, mut progress: impl FnMut(usize, usize)) -> usize {
        self.warm_with(seed, |_, done, all| progress(done, all))
    }

    pub fn warm_with(&mut self, seed: &str, mut progress: impl FnMut(&mut Self, usize, usize)) -> usize {
        let Some(cache) = self.shader_cache.take() else {
            return 0;
        };
        let variants = cache.variants(seed);
        let store = cache.store();
        let n = variants.len();
        let shown = |part: f64| ((part * n as f64).round() as usize).min(n);

        let mut parsed_variants: Vec<(&Variant, Arc<Parsed>, Arc<Parsed>)> = Vec::with_capacity(n);
        let mut vertex_jobs: Vec<(VertexKey, Arc<Parsed>, VertexProgram)> = Vec::new();
        let mut fragment_jobs: Vec<((u64, u32), Arc<Parsed>)> = Vec::new();
        let mut seen_v: HashSet<VertexKey> = HashSet::default();
        let mut seen_f: HashSet<(u64, u32)> = HashSet::default();

        for v in &variants {
            let parsed = self
                .parsed(v.vertex.hash, &store)
                .and_then(|vs| Ok((vs, self.parsed(v.fragment, &store)?)));
            if let Ok((vs, fs)) = parsed
                && fs.program.kind == Kind::Fragment
            {
                let vkey = VertexKey::new(&v.vertex);
                if !self.vertex.contains_key(&vkey) && seen_v.insert(vkey.clone()) {
                    vertex_jobs.push((vkey, Arc::clone(&vs), v.vertex.clone()));
                }
                let fkey = (v.fragment, v.natural);
                if !self.fragment.contains_key(&fkey) && seen_f.insert(fkey) {
                    fragment_jobs.push((fkey, Arc::clone(&fs)));
                }
                parsed_variants.push((v, vs, fs));
            }
        }

        let total_jobs = vertex_jobs.len() + fragment_jobs.len();
        if total_jobs > 0 {
            let max_threads = if cfg!(target_os = "ios") { 4 } else { 12 };
            let threads = std::env::var("DIVAX_WARM_THREADS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or_else(|| {
                    std::thread::available_parallelism()
                        .map_or(1, |k| k.get())
                        .clamp(1, max_threads)
                })
                .max(1);
            type MslSlot = Mutex<Option<Result<(SendFn, Function), String>>>;
            let v_count = vertex_jobs.len();
            let next = AtomicUsize::new(0);
            let done = AtomicUsize::new(0);
            let v_results: Vec<MslSlot> =
                (0..vertex_jobs.len()).map(|_| Mutex::new(None)).collect();
            let f_results: Vec<MslSlot> =
                (0..fragment_jobs.len()).map(|_| Mutex::new(None)).collect();
            let device = SendDevice(self.device.clone());

            std::thread::scope(|scope| {
                for _ in 0..threads.min(total_jobs) {
                    let device = &device;
                    let (next, done) = (&next, &done);
                    let (v_results, f_results) = (&v_results, &f_results);
                    let (vertex_jobs, fragment_jobs) = (&vertex_jobs, &fragment_jobs);
                    scope.spawn(move || {
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            if i >= total_jobs {
                                break;
                            }
                            let res = if i < v_count {
                                let (_, ref vs, ref vp) = vertex_jobs[i];
                                msl::vertex(&vs.program, &vs.primary, vp).and_then(|info| {
                                    autoreleasepool(|_| {
                                        let function =
                                            Self::compile_on(&device.0, &info.source, "vmain")?;
                                        Ok((SendFn(function), info))
                                    })
                                })
                            } else {
                                let fi = i - v_count;
                                let ((_, natural), ref fs) = fragment_jobs[fi];
                                msl::fragment(&fs.program, &fs.primary, natural).and_then(|info| {
                                    autoreleasepool(|_| {
                                        let function =
                                            Self::compile_on(&device.0, &info.source, "fmain")?;
                                        Ok((SendFn(function), info))
                                    })
                                })
                            };
                            if i < v_count {
                                *v_results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                            } else {
                                *f_results[i - v_count]
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = Some(res);
                            }
                            done.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
                loop {
                    let finished = done.load(Ordering::Relaxed);
                    progress(self, shown(finished as f64 / total_jobs as f64 * 0.35), n);
                    if finished >= total_jobs {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            });

            for ((key, _, _), made) in vertex_jobs.into_iter().zip(v_results) {
                if let Some(res) = made.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    let compiled = res.map(|(f, info)| Rc::new(Compiled { function: f.0, info }));
                    self.vertex.insert(key, compiled);
                }
            }
            for ((key, _), made) in fragment_jobs.into_iter().zip(f_results) {
                if let Some(res) = made.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    let compiled = res.map(|(f, info)| Rc::new(Compiled { function: f.0, info }));
                    self.fragment.insert(key, compiled);
                }
            }
        } else {
            progress(self, shown(0.35), n);
        }

        let mut ready = 0;
        let mut outcome = Outcome::default();
        let pv_len = parsed_variants.len().max(1);
        self.warming = true;
        for (i, (v, vs, fs)) in parsed_variants.into_iter().enumerate() {
            autoreleasepool(|_| {
                if self.prepare(v, (&vs, &fs), &store, &mut outcome).is_ok() {
                    ready += 1;
                }
            });
            progress(self, shown(0.35 + 0.65 * ((i + 1) as f64 / pv_len as f64)), n);
        }
        self.warming = false;
        if let Some((ref archive, ref archive_path)) = self.binary_archive
            && ready > 0
            && let Some(path_str) = archive_path.to_str()
        {
            let url = NSURL::fileURLWithPath(&NSString::from_str(path_str));
            let _ = archive.serializeToURL_error(&url);
        }
        progress(self, n, n);
        self.shader_cache = Some(cache);
        ready
    }

    /// Move pipelines finished on worker threads into the cache.
    fn drain_pending(&mut self) {
        let Some(rx) = &self.async_rx else { return };
        while let Ok((key, made)) = rx.try_recv() {
            self.compiling.remove(&key);
            self.pipelines.insert(key, made);
        }
    }

    /// Hand a pipeline build to the worker threads. False when they cannot take
    /// it: the caller builds synchronously then.
    fn enqueue_async(
        &mut self,
        key: PipelineKey,
        vertex_fn: &Object<dyn MTLFunction>,
        fragment_fn: &Object<dyn MTLFunction>,
        blend: Option<Blend>,
    ) -> bool {
        if surface_format(key.format).is_none() {
            return false;
        }
        let Some(tx) = self.async_sender() else {
            return false;
        };
        let job = MetalJob {
            vertex: SendFn(vertex_fn.clone()),
            fragment: SendFn(fragment_fn.clone()),
            format: key.format,
            depth: key.depth,
            blend,
            archive: self.binary_archive.as_ref().map(|(a, _)| SendArchive(a.clone())),
        };
        self.compiling.insert(key.clone(), std::time::Instant::now());
        tx.send((key, job)).is_ok()
    }

    /// The workers' job channel, spawning them on first use. Pipeline creation is
    /// thread-safe on Metal; descriptors are made inside each worker's own
    /// autorelease pool.
    fn async_sender(&mut self) -> Option<std::sync::mpsc::Sender<(PipelineKey, MetalJob)>> {
        if self.async_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<(PipelineKey, MetalJob)>();
            let (done_tx, done_rx) = std::sync::mpsc::channel::<(
                PipelineKey,
                Result<Object<dyn MTLRenderPipelineState>, String>,
            )>();
            self.async_rx = Some(done_rx);
            let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx));
            let device = SendDevice(self.device.clone());
            for _ in 0..3 {
                let jobs = std::sync::Arc::clone(&jobs);
                let done_tx = done_tx.clone();
                let device = SendDevice(device.0.clone());
                std::thread::spawn(move || loop {
                    let msg = jobs.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((key, job)) = msg else { break };
                    let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        Self::build_pso(
                            &device.0,
                            &job.vertex.0,
                            &job.fragment.0,
                            job.format,
                            job.depth,
                            job.blend,
                            job.archive.as_ref().map(|a| &a.0),
                            false,
                        )
                    }))
                    .unwrap_or_else(|_| Err("pipeline worker panicked".to_string()));
                    let _ = done_tx.send((key, made));
                });
            }
            self.async_tx = Some(tx);
        }
        self.async_tx.clone()
    }

    /// One pipeline state from two functions. Associated so worker threads build
    /// run-time pipelines with it; the descriptor lives in an autorelease pool.
    #[allow(clippy::too_many_arguments)]
    fn build_pso(
        device: &Object<dyn MTLDevice>,
        vertex_fn: &Object<dyn MTLFunction>,
        fragment_fn: &Object<dyn MTLFunction>,
        format: u32,
        depth: bool,
        blend: Option<Blend>,
        binary_archive: Option<&Object<dyn MTLBinaryArchive>>,
        save_to_archive: bool,
    ) -> Result<Object<dyn MTLRenderPipelineState>, String> {
        autoreleasepool(|_| {
            let d = MTLRenderPipelineDescriptor::new();
            d.setVertexFunction(Some(vertex_fn));
            d.setFragmentFunction(Some(fragment_fn));
            // SAFETY: attachment 0 always exists.
            let c = unsafe { d.colorAttachments().objectAtIndexedSubscript(0) };
            c.setPixelFormat(surface_format(format).ok_or("surface format")?);
            if depth {
                d.setDepthAttachmentPixelFormat(MTLPixelFormat::Depth32Float);
            }
            let rgb_only = divax_engine::stream::is_rgb_only_surface(format);
            if let Some(b) = blend {
                let mut mask = MTLColorWriteMask::empty();
                for (bit, channel) in [
                    (1, MTLColorWriteMask::Alpha),
                    (2, MTLColorWriteMask::Red),
                    (4, MTLColorWriteMask::Green),
                    (8, MTLColorWriteMask::Blue),
                ] {
                    if b.color_mask & bit != 0 {
                        mask |= channel;
                    }
                }
                if rgb_only {
                    mask.remove(MTLColorWriteMask::Alpha);
                }
                c.setWriteMask(mask);
                let none = || "blend factor".to_string();
                let (op, s, dst) =
                    blend_func(b.color_func, b.color_src, b.color_dst).ok_or_else(none)?;
                c.setRgbBlendOperation(op);
                c.setSourceRGBBlendFactor(s);
                c.setDestinationRGBBlendFactor(dst);
                let (op, s, dst) =
                    blend_func(b.alpha_func, b.alpha_src, b.alpha_dst).ok_or_else(none)?;
                c.setAlphaBlendOperation(op);
                c.setSourceAlphaBlendFactor(s);
                c.setDestinationAlphaBlendFactor(dst);
                c.setBlendingEnabled(true);
            } else if rgb_only {
                c.setWriteMask(
                    MTLColorWriteMask::Red | MTLColorWriteMask::Green | MTLColorWriteMask::Blue,
                );
            }
            if let Some(archive) = binary_archive {
                let list = NSArray::from_slice(&[&**archive]);
                d.setBinaryArchives(Some(&list));
                if save_to_archive {
                    let _ = archive.addRenderPipelineFunctionsWithDescriptor_error(&d);
                }
            }
            device
                .newRenderPipelineStateWithDescriptor_error(&d)
                .map_err(|e| format!("pipeline: {}", e.localizedDescription()))
        })
    }

    fn pipeline(
        &mut self,
        key: PipelineKey,
        vertex: &Compiled,
        fragment: &Compiled,
        blend: Option<Blend>,
        outcome: &mut Outcome,
    ) -> Result<Object<dyn MTLRenderPipelineState>, String> {
        if let Some(p) = self.pipelines.get(&key) {
            return p.clone();
        }
        if !self.warming && async_skip() {
            // A variant never drawn before: build it on a worker thread. The draw
            // is skipped for the few milliseconds that takes rather than stalling
            // this frame on the driver's pipeline compiler. Queued builds back
            // up for seconds at a scene change, so a queued key simply keeps the
            // draw skipped; only a build stale for half a minute (a lost worker)
            // is re-queued, and the synchronous path below remains solely for
            // builds the workers cannot take.
            self.drain_pending();
            if let Some(p) = self.pipelines.get(&key) {
                return p.clone();
            }
            let stale = self
                .compiling
                .get(&key)
                .is_some_and(|at| at.elapsed() >= std::time::Duration::from_secs(30));
            if stale {
                self.compiling.remove(&key);
            }
            if self.compiling.contains_key(&key) {
                outcome.compiled += 1;
                return Err(COMPILING.into());
            }
            if self.enqueue_async(key.clone(), &vertex.function, &fragment.function, blend) {
                outcome.compiled += 1;
                return Err(COMPILING.into());
            }
        }
        outcome.compiled += 1;
        let p = Self::build_pso(
            &self.device,
            &vertex.function,
            &fragment.function,
            key.format,
            key.depth,
            blend,
            self.binary_archive.as_ref().map(|(a, _)| a),
            self.warming,
        );
        self.pipelines.insert(key, p.clone());
        p
    }

    fn blob(
        &mut self,
        data: &Data,
        address: u32,
        size: u32,
        what: &str,
    ) -> Result<(Object<dyn MTLBuffer>, usize), String> {
        let missing = || format!("no {what} data");
        if let Some(g) = data.direct() {
            return if address as usize + size as usize <= g.size {
                Ok((g.buffer.clone(), address as usize))
            } else {
                Err(missing())
            };
        }
        let (hash, at) = data.find(address, size).ok_or_else(missing)?;
        let frame_idx = self.frame % IN_FLIGHT;
        if let Some((b, offset)) = self.arenas[frame_idx].blobs.get(&hash) {
            return Ok((b.clone(), offset + at));
        }
        let bytes = data.store.blob(hash).ok_or_else(missing)?;
        let len = bytes.len();
        if len >= STATIC_BUFFER_THRESHOLD {
            let now = self.frame as u64;
            let key = (hash, len);
            if let Some(sb) = self.static_buffers.get_mut(&key) {
                sb.used = now;
                return Ok((sb.buffer.clone(), at));
            }
            // Only promote buffers seen on at least two draws/frames so dynamic per-frame vertex
            // or uniform buffers stream through the ring arena without thrashing static caches.
            let first_seen = self.seen_static.insert(key);
            if self.seen_static.len() > 2048 {
                self.seen_static.clear();
            }
            if !first_seen {
                let buf = self
                    .device
                    .newBufferWithLength_options(len.max(16), MTLResourceOptions::StorageModeShared)
                    .ok_or("cannot allocate GPU memory")?;
                // SAFETY: shared buffer of `len` bytes just allocated; copy `bytes` into it.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        buf.contents().as_ptr().cast::<u8>(),
                        len,
                    );
                }
                self.static_bytes += len;
                if self.static_bytes > self.max_static_bytes {
                    let mut order: Vec<((u64, usize), u64, usize)> = self
                        .static_buffers
                        .iter()
                        .map(|(&k, v)| (k, v.used, v.size))
                        .collect();
                    order.sort_by_key(|x| x.1);
                    let target = self.max_static_bytes * 3 / 4;
                    for (k, _, sz) in order {
                        if self.static_bytes <= target {
                            break;
                        }
                        if self.static_buffers.remove(&k).is_some() {
                            self.static_bytes = self.static_bytes.saturating_sub(sz);
                        }
                    }
                }
                self.static_buffers.insert(
                    key,
                    StaticBuf {
                        buffer: buf.clone(),
                        used: now,
                        size: len,
                    },
                );
                return Ok((buf, at));
            }
        }
        let arena = &mut self.arenas[frame_idx];
        let (b, offset) = arena.alloc(&self.device, &bytes)?;
        arena.blobs.insert(hash, (b.clone(), offset));
        Ok((b, offset + at))
    }

    fn upload(&mut self, data: &[u8]) -> Result<(Object<dyn MTLBuffer>, usize), String> {
        self.arenas[self.frame % IN_FLIGHT].alloc(&self.device, data)
    }

    /// A draw's indices as a triangle list.
    fn indices(
        &mut self,
        data: &Data,
    ) -> Result<(Object<dyn MTLBuffer>, usize, MTLIndexType, usize), String> {
        let draw = data.draw;
        let wide = draw.index_format != 0;
        let size = draw.index_count * if wide { 4 } else { 2 };
        if draw.primitive >> 26 == 0
            && !(data.direct().is_some() && !draw.indices.is_multiple_of(4))
        {
            let (b, at) = self.blob(data, draw.indices, size, "indeks")?;
            let ty = if wide {
                MTLIndexType::UInt32
            } else {
                MTLIndexType::UInt16
            };
            return Ok((b, at, ty, draw.index_count as usize / 3 * 3));
        }
        let bytes = data.bytes(draw.indices, size).ok_or("no index data")?;
        if draw.primitive >> 26 == 0 {
            // A list at an address the GPU cannot take indices from: copied.
            let count = draw.index_count as usize / 3 * 3;
            let ty = if wide {
                MTLIndexType::UInt32
            } else {
                MTLIndexType::UInt16
            };
            let (b, at) = self.upload(&bytes)?;
            return Ok((b, at, ty, count));
        }
        let index: Vec<u32> = if wide {
            let words = bytes.as_chunks::<4>().0;
            words.iter().map(|b| u32::from_le_bytes(*b)).collect()
        } else {
            let halves = bytes.as_chunks::<2>().0;
            halves
                .iter()
                .map(|b| u32::from(u16::from_le_bytes(*b)))
                .collect()
        };
        let mut list: Vec<u8> = Vec::with_capacity(index.len() * 12);
        for i in 2..index.len() {
            let tri = match draw.primitive >> 26 {
                3 if i % 2 == 0 => [index[i - 2], index[i - 1], index[i]],
                3 => [index[i - 1], index[i - 2], index[i]],
                4 => [index[0], index[i - 1], index[i]],
                other => return Err(format!("primitive type {other}")),
            };
            list.extend(tri.iter().flat_map(|v| v.to_le_bytes()));
        }
        let count = list.len() / 4;
        let (b, at) = self.upload(&list)?;
        Ok((b, at, MTLIndexType::UInt32, count))
    }

    fn ready(
        &mut self,
        data: &Data,
        scene: &Scene,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        copied: &mut HashMap<(u32, u32, u32), Tex>,
        outcome: &mut Outcome,
    ) -> Result<Option<Ready>, String> {
        let (draw, desc) = (data.draw, scene.color);
        let vp = draw.vertex.as_ref().ok_or("no vertex program")?;
        let fp = draw.fragment.as_ref().ok_or("no fragment program")?;
        let view = draw.state.viewport;
        if !view.enabled {
            return Err("no viewport".into());
        }
        // The drawable rectangle: the surface, and the clip region when everything outside goes.
        let (mut left, mut top, mut right, mut bottom) = (0, 0, desc.width, desc.height);
        match draw.state.region_clip {
            (0x8000_0000, [x0, y0, x1, y1]) => {
                left = x0;
                top = y0;
                right = right.min(x1.saturating_add(1));
                bottom = bottom.min(y1.saturating_add(1));
            }
            (0, _) => {}
            (0x4000_0000, _) => return Ok(None),
            (mode, _) => return Err(format!("region clip mode 0x{mode:x}")),
        }
        if left >= right || top >= bottom || draw.index_count < 3 {
            return Ok(None);
        }
        let vs = self.parsed_or_parse(vp.hash, data.store, outcome)?;
        let fs = self.parsed_or_parse(fp.hash, data.store, outcome)?;
        if fs.program.kind != Kind::Fragment {
            return Err("not a fragment program".into());
        }
        // The textures the fragment program names (precomputed in `Parsed`).
        let mut textures = Vec::with_capacity(fs.sampler_units.len());
        let mut natural = 0;
        for &unit in &fs.sampler_units {
            let t = draw
                .textures
                .iter()
                .find(|(u, _)| *u == unit)
                .map(|(_, t)| *t)
                .ok_or(format!("texture unit {unit} is empty"))?;
            let bound = self
                .bound(&t, desc.data, data, commands, copied)
                .map_err(|e| format!("texture {unit}: {e}"))?;
            if t.format >> 24 == texture::F16X4 {
                natural |= 1 << unit;
            }
            if (fs.cubes >> unit & 1 != 0) != t.is_cube() {
                return Err(format!("texture {unit}: cube expectation does not match"));
            }
            textures.push((unit, bound, self.sampler(&t)?));
        }
        let (vertex, fragment, pipeline) = self.prepare(
            &Variant {
                vertex: vp.clone(),
                fragment: fp.hash,
                natural,
                blend: fp.blend,
                format: desc.format,
                depth: scene.depth.is_some(),
                fixed: None,
            },
            (&vs, &fs),
            data.store,
            outcome,
        )?;
        type PreparedAttributes = ([u32; 256], (Object<dyn MTLBuffer>, usize, u32));
        let mut attributes =
            |parsed: &Parsed, (address, size): (u32, u32)| -> Result<PreparedAttributes, String> {
                let size = size & !3;
                if size == 0 {
                    let (b, at) = self.upload(&[0; 16])?;
                    let sa = secondary_attributes(&parsed.program, &parsed.secondary, &[])?;
                    return Ok((sa, (b, at, 0)));
                }
                let uniforms = data.bytes(address, size).ok_or("no uniform data")?;
                let sa = secondary_attributes(&parsed.program, &parsed.secondary, &uniforms)?;
                let (b, at) = self.blob(data, address, size, "uniform")?;
                Ok((sa, (b, at, size / 4)))
            };
        let (vertex_sa, vertex_uniforms) = attributes(&vs, draw.vertex_uniforms)?;
        let (fragment_sa, fragment_uniforms) = attributes(&fs, draw.fragment_uniforms)?;
        let mut streams = Vec::with_capacity(vertex.info.streams.len());
        for &stream in &vertex.info.streams {
            let stream = u32::from(stream);
            let address = draw
                .vertex_streams
                .iter()
                .find(|(i, _)| *i == stream)
                .map(|(_, address)| *address)
                .ok_or("stream not bound")?;
            let (b, at) = self.blob(data, address, 1, "vertex")?;
            streams.push((stream, b, at));
        }
        let depth = if scene.depth.is_some() {
            let key = (draw.state.depth_func, draw.state.depth_write);
            let state = match self.depth_states.get(&key) {
                Some(s) => s.clone(),
                None => {
                    let d = MTLDepthStencilDescriptor::new();
                    d.setDepthCompareFunction(compare(key.0));
                    d.setDepthWriteEnabled(key.1);
                    let s = self
                        .device
                        .newDepthStencilStateWithDescriptor(&d)
                        .ok_or("depth state")?;
                    self.depth_states.insert(key, s.clone());
                    s
                }
            };
            Some(state)
        } else {
            None
        };
        let indices = self.indices(data)?;
        let scale = self.surface_scale(desc.width, desc.height);
        let sw = scaled(desc.width, scale) as usize;
        let sh = scaled(desc.height, scale) as usize;
        let sx = (scaled_at(left, scale) as usize).min(sw);
        let sy = (scaled_at(top, scale) as usize).min(sh);
        let ex = (scaled(right, scale) as usize).min(sw);
        let ey = (scaled(bottom, scale) as usize).min(sh);
        Ok(Some(Ready {
            pipeline,
            vertex,
            fragment,
            vertex_sa,
            fragment_sa,
            view: View {
                offset: view.offset,
                scale: view.scale,
                size: [desc.width as f32, desc.height as f32],
                words: vertex_uniforms.2,
            },
            vertex_uniforms,
            fragment_uniforms,
            streams,
            textures,
            depth,
            // Clockwise on screen is the back face for 1, the front for 2.
            cull: match draw.state.cull_mode {
                1 => MTLCullMode::Back,
                2 => MTLCullMode::Front,
                _ => MTLCullMode::None,
            },
            scissor: MTLScissorRect {
                x: sx,
                y: sy,
                width: ex.saturating_sub(sx),
                height: ey.saturating_sub(sy),
            },
            indices,
        }))
    }

    fn target(
        &mut self,
        desc: ColorSurface,
        frame: u64,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Result<Tex, String> {
        let format =
            surface_format(desc.format).ok_or(format!("surface format 0x{:08x}", desc.format))?;
        if let Some(s) = self.surfaces.get_mut(&desc.data)
            && (s.desc.width, s.desc.height, s.desc.format)
                == (desc.width, desc.height, desc.format)
        {
            s.drawn = frame;
            s.desc = desc;
            return Ok(s.texture.clone());
        }
        let scale = self.surface_scale(desc.width, desc.height);
        let texture = self.texture(
            format,
            scaled(desc.width, scale),
            scaled(desc.height, scale),
            1,
            MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead,
            MTLStorageMode::Private,
        )?;
        // Preserve the previous scale's surface contents across resize / dynamic-res switches.
        match self.rescaled.remove(&desc.data) {
            Some(old)
                if (old.desc.width, old.desc.height, old.desc.format)
                    == (desc.width, desc.height, desc.format)
                    && self.stretch(&old.texture, &texture, commands).is_ok() => {}
            _ => {
                let clear_alpha = if divax_engine::stream::is_rgb_only_surface(desc.format) {
                    1.0
                } else {
                    0.0
                };
                black(&texture, clear_alpha, commands)?;
            }
        }
        self.touched(desc.data, EVERYWHERE);
        let made = Target {
            desc,
            texture: texture.clone(),
            drawn: frame,
        };
        self.copies.retain(|&(addr, ..), _| addr != desc.data);
        self.stale.retain(|&(addr, ..), _| addr != desc.data);
        self.surfaces.insert(desc.data, made);
        Ok(texture)
    }

    fn expire_surfaces(&mut self, frame_index: u64) {
        let life = surface_life();
        for map in [&mut self.surfaces, &mut self.rescaled] {
            let mut expired: Vec<(u64, u32)> = map
                .iter()
                .filter(|(_, t)| frame_index.saturating_sub(t.drawn) > life)
                .map(|(&k, t)| (t.drawn, k))
                .collect();
            expired.sort_unstable();
            for (_, k) in expired.into_iter().take(8) {
                map.remove(&k);
                self.copies.retain(|c, _| c.0 != k);
                self.stale.retain(|c, _| c.0 != k);
            }
        }
    }

    /// Render every scene of a frame.
    pub fn render(&mut self, frame: &Frame, store: &dyn Store) -> Outcome {
        autoreleasepool(|_| {
            let mut outcome = Outcome::default();
            // Expired surfaces are let go gradually, oldest first: a whole
            // scene's surfaces share a last-drawn frame (the loading screen
            // after a menu), so they expire together, and dropping them all
            // here stalls this frame (measured 39 ms at song starts).
            self.expire_surfaces(frame.index);
            self.frame += 1;
            self.arenas[self.frame % IN_FLIGHT].reset();
            let Some(commands) = self.queue.commandBuffer() else {
                note(&mut outcome, "no command buffer".into());
                if let Some(f) = self.completed {
                    f(frame.index);
                }
                return outcome;
            };
            for scene in &frame.scenes {
                if let Err(e) = self.scene(frame, scene, store, &commands, &mut outcome) {
                    note(&mut outcome, e);
                }
            }
            self.report(&commands, frame.index);
            commands.commit();
            self.arenas[self.frame % IN_FLIGHT].busy = Some(commands);
            outcome
        })
    }

    /// Render every scene of a frame and present `display_address` on `layer` in one command
    /// buffer to avoid split submission overhead on macOS / low-end GPUs.
    pub fn render_and_present(
        &mut self,
        frame: &Frame,
        store: &dyn Store,
        display_address: u32,
        layer: &WindowLayer,
    ) -> (Outcome, Result<(), String>) {
        autoreleasepool(|_| {
            let mut outcome = Outcome::default();
            // Expired surfaces are let go gradually, oldest first: a whole
            // scene's surfaces share a last-drawn frame (the loading screen
            // after a menu), so they expire together, and dropping them all
            // here stalls this frame (measured 39 ms at song starts).
            self.expire_surfaces(frame.index);
            self.frame += 1;
            self.arenas[self.frame % IN_FLIGHT].reset();
            let Some(commands) = self.queue.commandBuffer() else {
                note(&mut outcome, "no command buffer".into());
                if let Some(f) = self.completed {
                    f(frame.index);
                }
                return (outcome, Err("no command buffer".into()));
            };
            for scene in &frame.scenes {
                if let Err(e) = self.scene(frame, scene, store, &commands, &mut outcome) {
                    note(&mut outcome, e);
                }
            }
            let shown = self.encode_present(display_address, layer, &commands);
            self.report(&commands, frame.index);
            commands.commit();
            self.arenas[self.frame % IN_FLIGHT].busy = Some(commands);
            (outcome, shown)
        })
    }

    /// Draws went to surface `address` inside `rect`: its copies are out of date there.
    fn touched(&mut self, address: u32, rect: Rect) {
        for (key, stale) in &mut self.stale {
            if key.0 == address {
                *stale = union(*stale, rect);
            }
        }
    }

    /// The rectangle a batch of draws may write.
    fn reach(batch: &[Ready]) -> Option<Rect> {
        batch.iter().fold(None, |acc, r| {
            let s = r.scissor;
            union(acc, [s.x, s.y, s.x + s.width, s.y + s.height])
        })
    }

    fn samples_surface(&mut self, draw: &Draw, surface: u32) -> bool {
        let Some(fp) = &draw.fragment else {
            return false;
        };
        let Some(Ok(fs)) = self.programs.get(&fp.hash) else {
            // If the fragment program is not cached yet, conservatively split when any bound
            // texture matches the current render target so first-frame feedback draws never miss.
            return draw.textures.iter().any(|(_, t)| t.data == surface);
        };
        fs.sampler_units.iter().any(|&unit| {
            draw.textures
                .iter()
                .any(|(u, t)| *u == unit && t.data == surface)
        })
    }

    fn encode_pass(
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        target: &ProtocolObject<dyn MTLTexture>,
        depth: Option<&ProtocolObject<dyn MTLTexture>>,
        first: bool,
        last: bool,
        inv_scale: f32,
        batch: &[Ready],
    ) -> Result<(), String> {
        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: attachment 0 always exists.
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        color.setTexture(Some(target));
        color.setStoreAction(MTLStoreAction::Store);
        // A surface keeps what was drawn to it before.
        color.setLoadAction(MTLLoadAction::Load);
        if let Some(texture) = depth {
            // The background depth is 1.
            let d = pass.depthAttachment();
            d.setTexture(Some(texture));
            d.setLoadAction(if first {
                MTLLoadAction::Clear
            } else {
                MTLLoadAction::Load
            });
            d.setClearDepth(1.0);
            d.setStoreAction(if last {
                MTLStoreAction::DontCare
            } else {
                MTLStoreAction::Store
            });
        }
        counted(0);
        let e = commands
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or("no render encoder")?;
        e.setFrontFacingWinding(MTLWinding::CounterClockwise);
        // Geometry in front of the near plane must go: clamped instead, what passes behind the
        // camera becomes screen-sized triangles over everything.
        e.setDepthClipMode(MTLDepthClipMode::Clip);
        let mut last_pipeline = usize::MAX;
        let mut last_depth: Option<usize> = None;
        let mut last_cull: Option<MTLCullMode> = None;
        for r in batch {
            let pipe = &*r.pipeline as *const ProtocolObject<dyn MTLRenderPipelineState>
                as *const () as usize;
            if pipe != last_pipeline {
                e.setRenderPipelineState(&r.pipeline);
                last_pipeline = pipe;
            }
            let depth_id = r
                .depth
                .as_ref()
                .map_or(0, |d| &**d as *const ProtocolObject<dyn MTLDepthStencilState> as *const () as usize);
            if last_depth != Some(depth_id) {
                e.setDepthStencilState(r.depth.as_deref());
                last_depth = Some(depth_id);
            }
            if last_cull != Some(r.cull) {
                e.setCullMode(r.cull);
                last_cull = Some(r.cull);
            }
            e.setScissorRect(r.scissor);
            // SAFETY: the pointers live across the call and the lengths are theirs; buffers are
            // kept alive by the arena until the GPU is done.
            unsafe {
                let words = (r.vertex.info.sa_words.max(4) * 4) as usize;
                e.setVertexBytes_length_atIndex(bytes_of(&r.vertex_sa), words, 0);
                e.setVertexBytes_length_atIndex(bytes_of(&r.view), size_of::<View>(), 1);
                let (b, at, _) = &r.vertex_uniforms;
                e.setVertexBuffer_offset_atIndex(Some(b), *at, 2);
                for (stream, b, at) in &r.streams {
                    let index = (msl::STREAM_BUFFERS + stream) as usize;
                    e.setVertexBuffer_offset_atIndex(Some(b), *at, index);
                }
                let words = (r.fragment.info.sa_words.max(4) * 4) as usize;
                e.setFragmentBytes_length_atIndex(bytes_of(&r.fragment_sa), words, 0);
                let (b, at, count) = &r.fragment_uniforms;
                let finfo = FragInfo {
                    words: *count,
                    inv_scale,
                };
                e.setFragmentBytes_length_atIndex(bytes_of(&finfo), size_of::<FragInfo>(), 1);
                e.setFragmentBuffer_offset_atIndex(Some(b), *at, 2);
                for (unit, t, s) in &r.textures {
                    e.setFragmentTexture_atIndex(Some(t), *unit as usize);
                    e.setFragmentSamplerState_atIndex(Some(s), *unit as usize);
                }
                let (b, at, ty, count) = &r.indices;
                if *count != 0 {
                    e.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset(
                        MTLPrimitiveType::Triangle,
                        *count,
                        *ty,
                        b,
                        *at,
                    );
                }
            }
        }
        e.endEncoding();
        Ok(())
    }

    fn scene(
        &mut self,
        frame: &Frame,
        scene: &Scene,
        store: &dyn Store,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        outcome: &mut Outcome,
    ) -> Result<(), String> {
        let desc = scene.color;
        if desc.width == 0 || desc.height == 0 {
            return Err("no colour surface".into());
        }
        if desc.surface_type != 0 {
            note(outcome, format!("surface layout 0x{:x}", desc.surface_type));
        }
        if desc.scale_mode != 0 {
            note(outcome, "approximate: no multisample resolve".into());
        }
        let target = self.target(desc, frame.index, commands)?;
        let scale = self.surface_scale(desc.width, desc.height);
        let depth = if scene.depth.is_some() {
            let key = (scaled(desc.width, scale), scaled(desc.height, scale));
            let texture = match self.depths.get(&key) {
                Some(d) => d.clone(),
                None => {
                    let d = self.texture(
                        MTLPixelFormat::Depth32Float,
                        key.0,
                        key.1,
                        1,
                        MTLTextureUsage::RenderTarget,
                        MTLStorageMode::Private,
                    )?;
                    self.depths.insert(key, d.clone());
                    d
                }
            };
            Some(texture)
        } else {
            None
        };
        let inv_scale = 1.0 / scale;
        let mut copied = HashMap::default();
        let mut batch = Vec::with_capacity(scene.draws.len());
        let mut first = true;
        for draw in &scene.draws {
            // Drain newly parsed programs first so `samples_surface` sees programs
            // ready in the same frame and never misses a pass split before `bound`.
            self.drain_progs();
            // If a draw samples the surface being drawn into after earlier draws wrote to it, flush
            // the current render pass first so the blit in `bound` captures those writes.
            if !batch.is_empty() && self.samples_surface(draw, desc.data) {
                if let Some(rect) = Self::reach(&batch) {
                    self.touched(desc.data, rect);
                }
                Self::encode_pass(
                    commands,
                    &target,
                    depth.as_deref(),
                    first,
                    false,
                    inv_scale,
                    &batch,
                )?;
                first = false;
                batch.clear();
                copied.clear();
            }
            let data = Data {
                draw,
                store,
                guest: self.guest.clone(),
                frame: frame.index,
            };
            match self.ready(&data, scene, commands, &mut copied, outcome) {
                Ok(r) => {
                    outcome.draws += 1;
                    batch.extend(r);
                }
                Err(e) => note(outcome, e),
            }
            if !mipmaps()
                && draw
                    .textures
                    .iter()
                    .any(|(_, t)| t.mip_count > 1 && t.mip_filter != 0)
            {
                note(outcome, "approximate: the mip chain is not used".into());
            }
        }
        if let Some(rect) = Self::reach(&batch) {
            self.touched(desc.data, rect);
        }
        if first || !batch.is_empty() {
            Self::encode_pass(
                commands,
                &target,
                depth.as_deref(),
                first,
                true,
                inv_scale,
                &batch,
            )?;
        }
        Ok(())
    }

    /// The surfaces there are.
    pub fn surfaces(&self) -> Vec<u32> {
        self.surfaces.keys().copied().collect()
    }

    /// A surface's visible part as 8-bit RGB: width, height, rows.
    pub fn read(&self, address: u32) -> Result<(u32, u32, Vec<u8>), String> {
        let s = self
            .surfaces
            .get(&address)
            .or_else(|| self.rescaled.get(&address))
            .ok_or("no surface")?;
        let (w, h) = (s.texture.width() as u32, s.texture.height() as u32);
        let half = s.texture.pixelFormat() == MTLPixelFormat::RGBA16Float;
        let row = w as usize * if half { 8 } else { 4 };
        let buffer = self
            .device
            .newBufferWithLength_options(row * h as usize, MTLResourceOptions::StorageModeShared)
            .ok_or("cannot allocate GPU memory")?;
        let commands = self.queue.commandBuffer().ok_or("no command buffer")?;
        let blit = commands.blitCommandEncoder().ok_or("no copy encoder")?;
        // SAFETY: the buffer holds `h` rows of `row` bytes.
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                &s.texture, 0, 0, MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize { width: w as usize, height: h as usize, depth: 1 },
                &buffer, 0, row, row * h as usize,
            );
        }
        blit.endEncoding();
        commands.commit();
        commands.waitUntilCompleted();
        // SAFETY: the GPU is done writing the whole buffer.
        let bytes = unsafe {
            std::slice::from_raw_parts(buffer.contents().as_ptr().cast::<u8>(), row * h as usize)
        };
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        if half {
            for p in bytes.as_chunks::<8>().0 {
                for c in 0..3 {
                    let v = texture::half(u16::from_le_bytes([p[2 * c], p[2 * c + 1]]));
                    rgb.push((v.clamp(0.0, 1.0) * 255.0).round() as u8);
                }
            }
        } else {
            for p in bytes.as_chunks::<4>().0 {
                rgb.extend_from_slice(&p[..3]);
            }
        }
        Ok((w, h, rgb))
    }

    fn blit_pipeline(&mut self, format: MTLPixelFormat) -> Result<Object<dyn MTLRenderPipelineState>, String> {
        if let Some(p) = self.blits.get(&format) {
            return Ok(p.clone());
        }
        const SOURCE: &str = "#include <metal_stdlib>
using namespace metal;
struct O { float4 p [[position]]; float2 t; };
vertex O vblit(uint i [[vertex_id]]) {
  float2 t = float2((i << 1) & 2, i & 2);
  return { float4(t.x * 2 - 1, 1 - t.y * 2, 0, 1), t };
}
fragment float4 fblit(O in [[stage_in]], texture2d<float> x [[texture(0)]]) {
  constexpr sampler s(filter::linear, address::clamp_to_edge);
  return x.sample(s, in.t);
}";
        let d = MTLRenderPipelineDescriptor::new();
        let (vertex, fragment) = (
            self.compile(SOURCE, "vblit")?,
            self.compile(SOURCE, "fblit")?,
        );
        d.setVertexFunction(Some(&vertex));
        d.setFragmentFunction(Some(&fragment));
        // SAFETY: attachment 0 always exists.
        let c = unsafe { d.colorAttachments().objectAtIndexedSubscript(0) };
        c.setPixelFormat(format);
        let made = self
            .device
            .newRenderPipelineStateWithDescriptor_error(&d)
            .map_err(|e| e.localizedDescription().to_string())?;
        self.blits.insert(format, made.clone());
        Ok(made)
    }

    fn stretch(
        &mut self,
        source: &Tex,
        dest: &Tex,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Result<(), String> {
        let pipeline = self.blit_pipeline(dest.pixelFormat())?;
        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: attachment 0 always exists.
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        color.setTexture(Some(dest));
        color.setLoadAction(MTLLoadAction::DontCare);
        color.setStoreAction(MTLStoreAction::Store);
        let e = commands
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or("no render encoder")?;
        e.setViewport(MTLViewport {
            originX: 0.0,
            originY: 0.0,
            width: dest.width() as f64,
            height: dest.height() as f64,
            znear: 0.0,
            zfar: 1.0,
        });
        e.setRenderPipelineState(&pipeline);
        // SAFETY: three vertices, no buffers.
        unsafe {
            e.setFragmentTexture_atIndex(Some(source), 0);
            e.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
        }
        e.endEncoding();
        Ok(())
    }

    fn over_pipeline(&mut self) -> Result<Object<dyn MTLRenderPipelineState>, String> {
        if let Some(p) = &self.over {
            return Ok(p.clone());
        }
        const SOURCE: &str = "#include <metal_stdlib>
using namespace metal;
struct O { float4 p [[position]]; float2 t; };
vertex O vover(uint i [[vertex_id]]) {
  float2 t = float2((i << 1) & 2, i & 2);
  return { float4(t.x * 2 - 1, 1 - t.y * 2, 0, 1), t };
}
fragment float4 fover(O in [[stage_in]], texture2d<float> x [[texture(0)]]) {
  constexpr sampler s(filter::linear, address::clamp_to_edge);
  return x.sample(s, in.t);
}";
        let d = MTLRenderPipelineDescriptor::new();
        let (vertex, fragment) = (
            self.compile(SOURCE, "vover")?,
            self.compile(SOURCE, "fover")?,
        );
        d.setVertexFunction(Some(&vertex));
        d.setFragmentFunction(Some(&fragment));
        // SAFETY: attachment 0 always exists.
        let c = unsafe { d.colorAttachments().objectAtIndexedSubscript(0) };
        c.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        c.setBlendingEnabled(true);
        c.setRgbBlendOperation(MTLBlendOperation::Add);
        c.setSourceRGBBlendFactor(MTLBlendFactor::One);
        c.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        c.setAlphaBlendOperation(MTLBlendOperation::Add);
        c.setSourceAlphaBlendFactor(MTLBlendFactor::One);
        c.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        let made = self
            .device
            .newRenderPipelineStateWithDescriptor_error(&d)
            .map_err(|e| e.localizedDescription().to_string())?;
        self.over = Some(made.clone());
        Ok(made)
    }

    fn overlay_texture(&mut self) -> Result<Option<Tex>, String> {
        let Some(overlay) = self.overlay.clone() else {
            self.overlay_tex = None;
            return Ok(None);
        };
        if let Some((shown, tex)) = &self.overlay_tex
            && Arc::ptr_eq(shown, &overlay)
        {
            return Ok(Some(tex.clone()));
        }
        let (w, h) = (overlay.width.max(1), overlay.height.max(1));
        if overlay.pixels.len() < (w * h * 4) as usize {
            return Err("overlay picture too small".into());
        }
        let tex = self.texture(
            MTLPixelFormat::RGBA8Unorm,
            w,
            h,
            1,
            MTLTextureUsage::ShaderRead,
            MTLStorageMode::Shared,
        )?;
        let row = w as usize * 4;
        // SAFETY: `overlay.pixels` contains at least `row * h` bytes.
        unsafe {
            tex.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                region(w, h),
                0,
                0,
                NonNull::new(overlay.pixels.as_ptr().cast_mut())
                    .ok_or("empty overlay")?
                    .cast(),
                row,
                row * h as usize,
            );
        }
        self.overlay_tex = Some((overlay, tex.clone()));
        Ok(Some(tex))
    }

    fn encode_present(
        &mut self,
        address: u32,
        layer: &WindowLayer,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Result<(), String> {
        let texture = self
            .surfaces
            .get(&address)
            .or_else(|| self.rescaled.get(&address))
            .ok_or("no surface")?
            .texture
            .clone();
        if self.show.is_none() {
            self.show = Some(self.show_pipeline()?);
        }
        let overlay = self.overlay_texture()?;
        let over = if overlay.is_some() {
            Some(self.over_pipeline()?)
        } else {
            None
        };
        WAIT_IMAGE_NS.store(0, Ordering::Relaxed);
        let wait_started = std::time::Instant::now();
        let drawable = layer.next();
        WAIT_IMAGE_NS.store(wait_started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let Some(drawable) = drawable else {
            return Ok(());
        };
        let onto = objc2_quartz_core::CAMetalDrawable::texture(&*drawable);
        let (ww, wh) = (onto.width() as f64, onto.height() as f64);
        if ww <= 0.0 || wh <= 0.0 {
            return Ok(());
        }
        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: attachment 0 always exists.
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        color.setTexture(Some(&onto));
        color.setLoadAction(MTLLoadAction::Clear);
        color.setStoreAction(MTLStoreAction::Store);
        let e = commands
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or("no render encoder")?;
        // Use the acquired drawable's actual dimensions so concurrent resize never mismatches.
        e.setViewport(MTLViewport {
            originX: 0.0,
            originY: 0.0,
            width: ww,
            height: wh,
            znear: 0.0,
            zfar: 1.0,
        });
        if let Some(show) = &self.show {
            e.setRenderPipelineState(show);
        }
        // SAFETY: three vertices, no buffers.
        unsafe {
            e.setFragmentTexture_atIndex(Some(&texture), 0);
            e.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
        }
        if let (Some(ov_tex), Some(ov_pso)) = (overlay, over) {
            e.setRenderPipelineState(&ov_pso);
            // SAFETY: three vertices, no buffers.
            unsafe {
                e.setFragmentTexture_atIndex(Some(&ov_tex), 0);
                e.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
            }
        }
        e.endEncoding();
        crate::layer::watch_presented(&drawable);
        commands.presentDrawable(ProtocolObject::from_ref(&*drawable));
        Ok(())
    }

    /// Show surface `address` in a window, its shape kept.
    pub fn present(&mut self, address: u32, layer: &WindowLayer) -> Result<(), String> {
        autoreleasepool(|_| {
            let commands = self.queue.commandBuffer().ok_or("no command buffer")?;
            self.encode_present(address, layer, &commands)?;
            commands.commit();
            Ok(())
        })
    }

    /// Show an RGBA8 loading screen generated on the fly while shader warming runs.
    pub fn present_picture(
        &mut self,
        layer: &WindowLayer,
        make: impl FnOnce(u32, u32) -> Vec<u8>,
    ) -> Result<(), String> {
        autoreleasepool(|_| {
            let pso = self.blit_pipeline(MTLPixelFormat::BGRA8Unorm)?;
            let Some(drawable) = layer.next() else {
                return Ok(());
            };
            let onto = objc2_quartz_core::CAMetalDrawable::texture(&*drawable);
            let (w, h) = (onto.width() as u32, onto.height() as u32);
            if w == 0 || h == 0 {
                return Ok(());
            }
            let rgba = make(w, h);
            if rgba.len() < (w * h * 4) as usize {
                return Err("loading picture too small".into());
            }
            let src = self.texture(
                MTLPixelFormat::RGBA8Unorm,
                w,
                h,
                1,
                MTLTextureUsage::ShaderRead,
                MTLStorageMode::Shared,
            )?;
            let row = w as usize * 4;
            // SAFETY: `rgba` holds at least `row * h` bytes.
            unsafe {
                src.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                    region(w, h),
                    0,
                    0,
                    NonNull::new(rgba.as_ptr().cast_mut())
                        .ok_or("empty picture")?
                        .cast(),
                    row,
                    row * h as usize,
                );
            }
            let commands = self.queue.commandBuffer().ok_or("no command buffer")?;
            let pass = MTLRenderPassDescriptor::new();
            // SAFETY: attachment 0 always exists.
            let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            color.setTexture(Some(&onto));
            color.setLoadAction(MTLLoadAction::Clear);
            color.setStoreAction(MTLStoreAction::Store);
            let e = commands
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or("no render encoder")?;
            e.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: f64::from(w),
                height: f64::from(h),
                znear: 0.0,
                zfar: 1.0,
            });
            e.setRenderPipelineState(&pso);
            // SAFETY: three vertices, no vertex buffer.
            unsafe {
                e.setFragmentTexture_atIndex(Some(&src), 0);
                e.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
            }
            e.endEncoding();
            crate::layer::watch_presented(&drawable);
            commands.presentDrawable(ProtocolObject::from_ref(&*drawable));
            commands.commit();
            Ok(())
        })
    }

    fn show_pipeline(&self) -> Result<Object<dyn MTLRenderPipelineState>, String> {
        const SOURCE: &str = "#include <metal_stdlib>
using namespace metal;
struct O { float4 p [[position]]; float2 t; };
vertex O vshow(uint i [[vertex_id]]) {
  float2 t = float2((i << 1) & 2, i & 2);
  return { float4(t.x * 2 - 1, 1 - t.y * 2, 0, 1), t };
}
fragment float4 fshow(O in [[stage_in]], texture2d<float> x [[texture(0)]]) {
  constexpr sampler s(filter::linear, address::clamp_to_edge);
  return float4(x.sample(s, in.t).rgb, 1);
}";
        const SOURCE_FXAA: &str = "#include <metal_stdlib>
using namespace metal;
struct O { float4 p [[position]]; float2 t; };
vertex O vshow(uint i [[vertex_id]]) {
  float2 t = float2((i << 1) & 2, i & 2);
  return { float4(t.x * 2 - 1, 1 - t.y * 2, 0, 1), t };
}
inline float luma(float3 c) { return dot(c, float3(0.299f, 0.587f, 0.114f)); }
fragment float4 fshow(O in [[stage_in]], texture2d<float> x [[texture(0)]]) {
  constexpr sampler s(filter::linear, address::clamp_to_edge);
  float2 texel = 1.0f / float2(x.get_width(), x.get_height());
  float3 c = x.sample(s, in.t, level(0.0f)).rgb;
  float lc = luma(c);
  float ln = luma(x.sample(s, in.t + float2(0.0f, -texel.y), level(0.0f)).rgb);
  float ls = luma(x.sample(s, in.t + float2(0.0f, texel.y), level(0.0f)).rgb);
  float le = luma(x.sample(s, in.t + float2(texel.x, 0.0f), level(0.0f)).rgb);
  float lw = luma(x.sample(s, in.t + float2(-texel.x, 0.0f), level(0.0f)).rgb);
  float lmin = min(lc, min(min(ln, ls), min(le, lw)));
  float lmax = max(lc, max(max(ln, ls), max(le, lw)));
  if (lmax - lmin < max(lmax * 0.25f, 1.0f / 128.0f)) {
    return float4(c, 1.0f);
  }
  float2 dir = float2(-((ln + ls) - 2.0f * lc), (le + lw) - 2.0f * lc);
  float dir_reduce = max((ln + ls + le + lw) * 0.03125f, 1.0f / 128.0f);
  float rcp = 1.0f / (min(abs(dir.x), abs(dir.y)) + dir_reduce);
  dir = clamp(dir * rcp, float2(-8.0f), float2(8.0f)) * texel;
  float3 a = 0.5f * (x.sample(s, in.t + dir * (1.0f / 3.0f - 0.5f), level(0.0f)).rgb
                   + x.sample(s, in.t + dir * (2.0f / 3.0f - 0.5f), level(0.0f)).rgb);
  float3 b = 0.5f * a + 0.25f * (x.sample(s, in.t - dir * 0.5f, level(0.0f)).rgb
                               + x.sample(s, in.t + dir * 0.5f, level(0.0f)).rgb);
  float lb = luma(b);
  return float4((lb < lmin || lb > lmax) ? a : b, 1.0f);
}";
        // FXAA is a full output-resolution post pass with nine taps per pixel: on a phone the
        // GPU budget is better spent on the game's own picture. `DIVAX_FXAA=1` re-enables it.
        let fxaa = std::env::var_os("DIVAX_FXAA").is_some_and(|v| v != "0")
            || (std::env::var_os("DIVAX_FXAA").is_none() && !cfg!(target_os = "ios"));
        let src = if fxaa { SOURCE_FXAA } else { SOURCE };
        let d = MTLRenderPipelineDescriptor::new();
        let (vertex, fragment) = (
            self.compile(src, "vshow")?,
            self.compile(src, "fshow")?,
        );
        d.setVertexFunction(Some(&vertex));
        d.setFragmentFunction(Some(&fragment));
        // SAFETY: attachment 0 always exists.
        let c = unsafe { d.colorAttachments().objectAtIndexedSubscript(0) };
        c.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        self.device
            .newRenderPipelineStateWithDescriptor_error(&d)
            .map_err(|e| e.localizedDescription().to_string())
    }

    /// Wait until the GPU has done everything asked so far.
    pub fn finish(&mut self) {
        for a in &mut self.arenas {
            if let Some(b) = &a.busy {
                b.waitUntilCompleted();
            }
        }
    }
}

fn region(width: u32, height: u32) -> MTLRegion {
    MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: width as usize,
            height: height as usize,
            depth: 1,
        },
    }
}

impl Renderer {
    /// Drop every surface, as if nothing had been drawn.
    pub fn forget_surfaces(&mut self) {
        self.surfaces.clear();
        self.rescaled.clear();
        self.copies.clear();
        self.stale.clear();
    }
}
