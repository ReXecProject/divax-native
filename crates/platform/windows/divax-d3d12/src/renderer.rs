//! The renderer: the Vulkan renderer's rules (`divax-vulkan`), on Direct3D 12.
//!
//! - One command allocator per frame, up to three frames in flight; each frame has an [`Arena`]
//!   (upload-heap buffer chunks, a slice of the shader-visible descriptor heap, a fence value)
//!   reused once the GPU is done.
//! - Draws read every buffer as a raw SRV (see [`divax_engine::wgsl`] and [`crate::hlsl`]), so there
//!   is no input layout. One root signature serves every draw and the window's show pass: a table
//!   of SRVs `t0`–`t39`, the sampler heap (`s0`, space 1), and the sampler-index buffer (`t0`,
//!   space 2) as a root SRV.
//! - Each texture's state is tracked and changed where it is used (render target, shader
//!   resource, copy source or destination). Commands run in the order they are recorded, so the
//!   state at recording is the state on the GPU.
//! - Cull mode and depth state are part of a pipeline in Direct3D 12, so pipelines are keyed on
//!   them too. Compiled shaders (DXBC) are kept in the shader cache: FXC is slow.
//! - Resources a frame's commands use are held by its arena until its fence value is reached,
//!   so caches may drop them at any time.

use crate::context::{self, Context};
use crate::layer::WindowLayer;
use divax_engine::gxp::{Category, Kind, Program};
use divax_engine::raster::{Store, secondary_attributes, surface_life};
use divax_engine::screen::{scale_coord, scale_dim};
use divax_engine::shader_cache::{ShaderCache, Variant};
use divax_engine::stream::{Blend, ColorSurface, Draw, Frame, Scene, Texture, VertexProgram};
use divax_engine::texture;
use divax_engine::usse::exec::Code;
use divax_engine::wgsl::{
    self, FRAGMENT_BINDINGS, Function, MAX_UNITS, SAMPLER_BINDINGS, STREAM_BINDINGS,
    TEXTURE_BINDINGS, fragment_info, vertex_info,
};
use std::any::Any;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{CloseHandle, HANDLE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::Interface;

/// What rendering a frame did.
#[derive(Default)]
pub struct Outcome {
    /// What was skipped or approximated, with how often.
    pub notes: BTreeMap<String, usize>,
    pub draws: usize,
    /// Shaders and pipelines compiled for it.
    pub compiled: usize,
}

fn note(outcome: &mut Outcome, text: String) {
    *outcome.notes.entry(text).or_default() += 1;
}

fn err(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// Called with a frame's index once the GPU is done with it.
pub type Completed = fn(u64);

/// SRVs per draw: `t0`–`t39` (buffers up to `t22`, textures from `t24`).
const TABLE: u32 = TEXTURE_BINDINGS + MAX_UNITS;
/// Entries in a draw's sampler-index buffer: one per binding up to the last sampler's.
const SAMPLER_SLOTS: usize = (SAMPLER_BINDINGS + MAX_UNITS) as usize;
/// The sampler heap (naga's `nagaSamplerHeap[2048]`).
const SAMPLER_HEAP: u32 = 2048;
/// Shader-visible SRV descriptors per frame in flight.
const DESCRIPTORS_PER_FRAME: u32 = 1 << 17;
/// Raw buffer views start on 16 bytes (`D3D12_RAW_UAV_SRV_BYTE_ALIGNMENT`).
const RAW_ALIGN: usize = 16;

const CHUNK: usize = 8 << 20;
/// Frames the CPU may be ahead of the GPU.
const IN_FLIGHT: usize = 3;
const CACHED_TEXTURES: usize = 1024;
const DEPTH_FORMAT: DXGI_FORMAT = DXGI_FORMAT_D32_FLOAT;

/// The last frame's waits in µs: for the GPU to finish the frame whose resources this one
/// reuses, and for the swapchain to take another frame. See [`last_waits`].
static WAITS: (AtomicU32, AtomicU32) = (AtomicU32::new(0), AtomicU32::new(0));

/// The last frame's waits in ms: for the GPU (a frame in flight), and for the swapchain.
pub fn last_waits() -> (f32, f32) {
    let ms = |a: &AtomicU32| a.load(Ordering::Relaxed) as f32 / 1000.0;
    (ms(&WAITS.0), ms(&WAITS.1))
}

/// A one-descriptor heap that is not shader-visible: where a texture keeps its view.
fn view_heap(device: &ID3D12Device, kind: D3D12_DESCRIPTOR_HEAP_TYPE, count: u32) -> Result<ID3D12DescriptorHeap, String> {
    // SAFETY: plain object creation.
    unsafe {
        device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: kind,
            NumDescriptors: count,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        })
    }
    .map_err(err("descriptor heap"))
}

/// A texture or render target, with its views and its current state. Released when the last
/// holder lets go.
struct Image {
    resource: ID3D12Resource,
    srv: Option<ID3D12DescriptorHeap>,
    rtv: Option<ID3D12DescriptorHeap>,
    dsv: Option<ID3D12DescriptorHeap>,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
    state: Cell<D3D12_RESOURCE_STATES>,
}

impl Image {
    fn cpu(heap: &Option<ID3D12DescriptorHeap>) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: a plain query of a live heap.
        heap.as_ref()
            .map(|h| unsafe { h.GetCPUDescriptorHandleForHeapStart() })
            .unwrap_or_default()
    }
}

type Tex = Rc<Image>;

/// An upload-heap buffer, mapped for its whole life.
struct Buffer {
    resource: ID3D12Resource,
    data: *mut u8,
    size: usize,
    gpu: u64,
}

type Buf = Rc<Buffer>;

fn heap(cx: &Context, kind: D3D12_HEAP_TYPE) -> D3D12_HEAP_PROPERTIES {
    if kind == D3D12_HEAP_TYPE_UPLOAD
        && cx.cache_coherent_uma
        && cx.vendor == context::GpuVendor::Intel
    {
        // Intel CacheCoherentUMA keeps upload buffers in write-back L0/LLC instead of uncached WC.
        return D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
    }
    D3D12_HEAP_PROPERTIES {
        Type: kind,
        ..Default::default()
    }
}

fn buffer_desc(size: usize) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size as u64,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

/// A buffer in `kind` memory (upload or readback), mapped.
fn buffer(cx: &Context, size: usize, kind: D3D12_HEAP_TYPE) -> Result<Buf, String> {
    let state = if kind == D3D12_HEAP_TYPE_READBACK {
        D3D12_RESOURCE_STATE_COPY_DEST
    } else {
        D3D12_RESOURCE_STATE_GENERIC_READ
    };
    // SAFETY: plain object creation and mapping of a CPU-visible buffer.
    unsafe {
        let mut resource: Option<ID3D12Resource> = None;
        cx.device
            .CreateCommittedResource(
                &heap(cx, kind),
                D3D12_HEAP_FLAG_NONE,
                &buffer_desc(size),
                state,
                None,
                &mut resource,
            )
            .map_err(|e| format!("cannot allocate GPU memory: {e}"))?;
        let resource = resource.ok_or("cannot allocate GPU memory")?;
        let mut data = std::ptr::null_mut();
        resource.Map(0, None, Some(&mut data)).map_err(err("GPU memory"))?;
        Ok(Rc::new(Buffer {
            gpu: resource.GetGPUVirtualAddress(),
            resource,
            data: data.cast(),
            size,
        }))
    }
}

/// A transition barrier, without taking a reference to the resource.
fn transition(resource: &ID3D12Resource, from: D3D12_RESOURCE_STATES, to: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer, never released through the barrier.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: from,
                StateAfter: to,
            }),
        },
    }
}

/// Move `image` to `to`, adding the barrier to `barriers` when its state changes.
fn want(barriers: &mut Vec<D3D12_RESOURCE_BARRIER>, image: &Image, to: D3D12_RESOURCE_STATES) {
    let from = image.state.replace(to);
    if from != to {
        barriers.push(transition(&image.resource, from, to));
    }
}

fn barrier(list: &ID3D12GraphicsCommandList, barriers: &[D3D12_RESOURCE_BARRIER]) {
    if !barriers.is_empty() {
        // SAFETY: a list being recorded; the resources are held by the arena.
        unsafe { list.ResourceBarrier(barriers) };
    }
}

/// A parsed program with its decoded instructions and precomputed sampler info.
struct Parsed {
    program: Program,
    primary: Code,
    secondary: Code,
    sampler_units: Vec<u32>,
    cubes: u32,
}

/// A compiled shader and what it reads.
struct Compiled {
    code: Vec<u8>,
    info: Function,
}

/// A pipeline to build on a worker thread: the compiled shader bytes (owned, so the
/// build outlives the draw that asked for it) and the state to build them with.
struct D3dJob {
    vertex: Vec<u8>,
    fragment: Vec<u8>,
    format: DXGI_FORMAT,
    blend: Option<Blend>,
    raster: Raster,
}

/// What `prepare` answers while a worker builds the pipeline.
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

/// A decoded texture: format and pixels.
type DecodedTex = (DXGI_FORMAT, Vec<u8>);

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
        dxbc_dir: Option<std::path::PathBuf>,
    },
    Fragment {
        program: Program,
        primary: Code,
        natural: u32,
        dxbc_dir: Option<std::path::PathBuf>,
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
    Translated(Result<Compiled, String>),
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

#[derive(Clone, PartialEq, Eq, Hash)]
struct VertexKey {
    hash: u64,
    layout: Vec<u32>,
}

impl VertexKey {
    fn new(v: &VertexProgram) -> Self {
        let mut layout = Vec::new();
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
        Self {
            hash: v.hash,
            layout,
        }
    }
}

/// A draw's fixed-function state that Direct3D 12 keeps in the pipeline.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Raster {
    /// 0 none, 1 back, 2 front.
    cull: u32,
    /// The depth test's function and whether it writes, when the scene has depth.
    depth: Option<(u32, bool)>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PipelineKey {
    vertex: VertexKey,
    fragment: (u64, u32),
    blend: Option<[u8; 7]>,
    format: u32,
    raster: Raster,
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
    drawn: u64,
}

/// Waits for fence values with an event of its own.
struct Waiter(HANDLE);

impl Waiter {
    fn new() -> Result<Self, String> {
        // SAFETY: plain object creation.
        unsafe { CreateEventW(None, false, false, None) }
            .map(Self)
            .map_err(err("event"))
    }

    /// Block until the context's fence reaches `value`.
    fn wait(&self, cx: &Context, value: u64, timeout_ms: u32) -> bool {
        // SAFETY: a fence of this device and an event of this waiter.
        unsafe {
            if cx.fence.GetCompletedValue() >= value {
                return true;
            }
            if cx.fence.SetEventOnCompletion(value, self.0).is_err() {
                return false;
            }
            WaitForSingleObject(self.0, timeout_ms).0 == 0
        }
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        // SAFETY: the event is not used after this.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

// SAFETY: an event handle may be waited on from any thread.
unsafe impl Send for Waiter {}

/// One frame's memory, commands and descriptors, reused when the GPU is done with that frame.
struct Arena {
    chunks: Vec<(Buf, usize)>,
    current: usize,
    /// Blobs already in it, by hash.
    blobs: HashMap<u64, (Buf, usize)>,
    allocator: ID3D12CommandAllocator,
    /// The list being recorded, and a second one: a frame's draws and its present go to the GPU
    /// apart ([`Renderer::submit_draws`]).
    list: ID3D12GraphicsCommandList,
    spare: ID3D12GraphicsCommandList,
    /// The fence value the frame's last submission signals (0: nothing pending).
    fence: u64,
    /// Its slice of the shader-visible descriptor heap: first descriptor and how many are used.
    descriptors: (u32, u32),
    /// What the frame's commands use, until the GPU is done with them.
    held: Vec<Rc<dyn Any>>,
    /// The game's frame index, told to `completed` once done.
    index: Option<u64>,
    /// Whether the frame was reported to the completion thread (its draws went apart).
    reported: bool,
    recording: bool,
}

impl Arena {
    fn new(cx: &Context, first_descriptor: u32) -> Result<Self, String> {
        // SAFETY: plain object creation; the lists are closed until the arena is reset.
        unsafe {
            let allocator: ID3D12CommandAllocator = cx
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .map_err(err("command allocator"))?;
            let list = |_| -> Result<ID3D12GraphicsCommandList, String> {
                let l: ID3D12GraphicsCommandList = cx
                    .device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .map_err(err("command list"))?;
                l.Close().map_err(err("command list"))?;
                Ok(l)
            };
            Ok(Self {
                chunks: Vec::new(),
                current: 0,
                blobs: HashMap::new(),
                list: list(0)?,
                spare: list(1)?,
                allocator,
                fence: 0,
                descriptors: (first_descriptor, 0),
                held: Vec::new(),
                index: None,
                recording: false,
                reported: false,
            })
        }
    }

    /// Wait until the GPU is done with it; returns the frame it held.
    fn wait(&mut self, cx: &Context, waiter: &Waiter) -> Option<u64> {
        if self.fence != 0 {
            waiter.wait(cx, self.fence, INFINITE);
            self.fence = 0;
        }
        self.held.clear();
        self.index.take()
    }

    /// Wait until the GPU is done with it, start over, and begin recording.
    fn reset(&mut self, cx: &Context, waiter: &Waiter) -> (Option<u64>, Result<(), String>) {
        let done = self.wait(cx, waiter);
        self.blobs.clear();
        self.current = 0;
        for (_, used) in &mut self.chunks {
            *used = 0;
        }
        self.descriptors.1 = 0;
        self.reported = false;
        // SAFETY: nothing recorded from the allocator is pending (its fence value was reached).
        let begun = unsafe {
            self.allocator
                .Reset()
                .and_then(|()| self.list.Reset(&self.allocator, None))
        };
        self.recording = begun.is_ok();
        (done, begun.map_err(err("command list")))
    }

    fn alloc(&mut self, cx: &Context, data: &[u8], align: usize) -> Result<(Buf, usize), String> {
        let (b, at) = self.space(cx, data.len(), align)?;
        // SAFETY: mapped memory; the range was just reserved, and the GPU is not reading it (the
        // arena was reset after its last frame completed).
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), b.data.add(at), data.len()) };
        Ok((b, at))
    }

    /// `len` bytes of this frame's upload memory, at an offset aligned to `align`.
    fn space(&mut self, cx: &Context, len: usize, align: usize) -> Result<(Buf, usize), String> {
        // Reads are whole words; leave room after the last one.
        let size = len.next_multiple_of(4).max(16);
        while let Some((buffer, used)) = self.chunks.get_mut(self.current) {
            let at = used.next_multiple_of(align.max(256));
            if at + size <= buffer.size {
                *used = at + size;
                return Ok((buffer.clone(), at));
            }
            self.current += 1;
        }
        self.chunks
            .push((buffer(cx, (size + align).max(CHUNK), D3D12_HEAP_TYPE_UPLOAD)?, 0));
        self.current = self.chunks.len() - 1;
        self.space(cx, len, align)
    }
}

/// The data of a draw.
struct Data<'a> {
    draw: &'a Draw,
    store: &'a dyn Store,
}

impl Data<'_> {
    /// `size` bytes at `address`.
    fn bytes(&self, address: u32, size: u32) -> Option<Vec<u8>> {
        let (hash, at) = self.find(address, size)?;
        let blob = self.store.blob(hash)?;
        blob.get(at..at + size as usize).map(<[u8]>::to_vec)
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
                (at.checked_add(size)? <= b.size).then_some((b.size - at, b.hash, at as usize))
            })
            .max_by_key(|&(left, ..)| left)
            .map(|(_, hash, at)| (hash, at))
    }
}

/// A buffer binding: the buffer at an offset a raw view takes, and the bytes left over.
struct Binding {
    buffer: Buf,
    offset: usize,
    rest: u32,
}

/// A draw ready to encode.
struct Ready {
    pipeline: ID3D12PipelineState,
    vertex_sa: (Buf, usize),
    fragment_sa: (Buf, usize),
    vertex_info: (Buf, usize),
    fragment_info: (Buf, usize),
    vertex_uniforms: Binding,
    fragment_uniforms: Binding,
    streams: Vec<(u32, Binding)>,
    textures: Vec<(u32, Tex, u32)>,
    scissor: RECT,
    /// Buffer, offset, format, index count, bytes.
    indices: (Buf, usize, DXGI_FORMAT, usize, usize),
}

pub struct Renderer {
    cx: Arc<Context>,
    shader_cache: Option<ShaderCache>,
    /// Compiled shaders (DXBC), by the hash of their HLSL: `<shader cache>/d3d12`.
    dxbc_dir: Option<std::path::PathBuf>,
    completed: Option<Completed>,
    root: ID3D12RootSignature,
    /// Shader-visible descriptor heaps: SRVs (a slice per arena) and samplers.
    views: ID3D12DescriptorHeap,
    samplers_heap: ID3D12DescriptorHeap,
    view_size: u32,
    sampler_size: u32,
    /// Null views for `t0`–`t39`, copied to every draw's table before its own.
    nulls: ID3D12DescriptorHeap,
    /// Render target views of the swapchain's buffers.
    back_rtv: ID3D12DescriptorHeap,
    /// The show pass's pipeline by back buffer format.
    show: HashMap<i32, ID3D12PipelineState>,
    programs: HashMap<u64, Result<Arc<Parsed>, String>>,
    vertex: HashMap<VertexKey, Result<Rc<Compiled>, String>>,
    fragment: HashMap<(u64, u32), Result<Rc<Compiled>, String>>,
    pipelines: HashMap<PipelineKey, Result<ID3D12PipelineState, String>>,
    /// Run-time pipeline builds in flight on worker threads, and when each was handed
    /// over: a draw needing one is skipped until it lands instead of stalling the
    /// frame on a synchronous compile. Off while warming, which builds in bulk.
    compiling: HashMap<PipelineKey, std::time::Instant>,
    async_tx: Option<std::sync::mpsc::Sender<(PipelineKey, D3dJob)>>,
    async_rx: Option<std::sync::mpsc::Receiver<(PipelineKey, Result<ID3D12PipelineState, String>)>>,
    /// Shader translations in flight on worker threads (WGSL generation and the
    /// DXBC compile take longer than a frame budget on their own).
    pending_progs: HashMap<ProgKey, std::time::Instant>,
    prog_tx: Option<std::sync::mpsc::Sender<(ProgKey, ProgJob)>>,
    prog_rx: Option<std::sync::mpsc::Receiver<(ProgKey, ProgOutcome)>>,
    /// Texture decodes in flight, their finished pixels, and their failures.
    pending_textures: HashMap<(u64, Texture), std::time::Instant>,
    decoded_textures: HashMap<(u64, Texture), DecodedTex>,
    tex_errors: HashMap<(u64, Texture), String>,
    tex_tx: Option<std::sync::mpsc::Sender<((u64, Texture), Texture, Vec<u8>, Option<DXGI_FORMAT>)>>,
    tex_rx: Option<std::sync::mpsc::Receiver<((u64, Texture), Result<DecodedTex, String>)>>,
    /// Texture-upload bytes spent this frame (see `upload_budget`).
    upload_frame: u64,
    upload_bytes: u64,
    upload_count: u32,
    warming: bool,
    /// Sampler heap slots by (linear, u wrap, v wrap); slot 0 is the show pass's.
    samplers: HashMap<(bool, u32, u32), u32>,
    textures: HashMap<(u64, Texture), (Tex, u64, usize)>,
    texture_bytes: usize,
    max_texture_bytes: usize,
    copies: HashMap<(u32, u32, u32, u32), Tex>,
    stale: HashMap<(u32, u32, u32, u32), Option<Rect>>,
    depths: HashMap<(u32, u32), Tex>,
    surfaces: BTreeMap<u32, Target>,
    arenas: Vec<Arena>,
    frame: usize,
    scale_q: u32,
    /// Whether front faces wind counter-clockwise: yes, as on Metal (whose clip space Direct3D
    /// shares); `DIVAX_FRONT_FACE=cw` flips it.
    front_ccw: bool,
    /// The last value signalled on the context's fence.
    signalled: u64,
    waiter: Waiter,
    /// With a completion callback: the thread that waits for frames' fence values.
    done: Option<std::sync::mpsc::Sender<(u64, u64)>>,
    /// A present recorded and waiting for its frame's commands.
    pending: bool,
    bound: Option<ID3D12PipelineState>,
}

/// The format a colour surface is kept in.
fn surface_format(format: u32) -> Option<DXGI_FORMAT> {
    match divax_engine::stream::base_surface_format(format) {
        0x0000_0000 | 0x1000_0000 | 0x3000_0000 | 0x4000_0000 | 0x5000_0000 | 0x6080_0000
        | 0x8080_0000 | 0xB080_0000 => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
        0x0100_0000 | 0xF000_0000 | 0x0080_0000 | 0x2100_0000 | 0x1080_0000 => {
            Some(DXGI_FORMAT_R16G16B16A16_FLOAT)
        }
        _ => None,
    }
}

/// A blend factor; for the alpha channel the colour factors are their alpha twins, as
/// Direct3D asks (and as they act on alpha anyway).
fn blend_factor(code: u8, alpha: bool) -> Option<D3D12_BLEND> {
    Some(match code {
        0 => D3D12_BLEND_ZERO,
        1 => D3D12_BLEND_ONE,
        2 if alpha => D3D12_BLEND_SRC_ALPHA,
        2 => D3D12_BLEND_SRC_COLOR,
        3 if alpha => D3D12_BLEND_INV_SRC_ALPHA,
        3 => D3D12_BLEND_INV_SRC_COLOR,
        4 => D3D12_BLEND_SRC_ALPHA,
        5 => D3D12_BLEND_INV_SRC_ALPHA,
        6 if alpha => D3D12_BLEND_DEST_ALPHA,
        6 => D3D12_BLEND_DEST_COLOR,
        7 if alpha => D3D12_BLEND_INV_DEST_ALPHA,
        7 => D3D12_BLEND_INV_DEST_COLOR,
        8 => D3D12_BLEND_DEST_ALPHA,
        9 => D3D12_BLEND_INV_DEST_ALPHA,
        10 => D3D12_BLEND_SRC_ALPHA_SAT,
        _ => return None,
    })
}

/// The operation and its factors; none means the source as it is.
fn blend_func(func: u8, src: u8, dst: u8, alpha: bool) -> Option<(D3D12_BLEND_OP, D3D12_BLEND, D3D12_BLEND)> {
    let op = match func {
        1 => D3D12_BLEND_OP_ADD,
        2 => D3D12_BLEND_OP_SUBTRACT,
        3 => D3D12_BLEND_OP_REV_SUBTRACT,
        4 => D3D12_BLEND_OP_MIN,
        5 => D3D12_BLEND_OP_MAX,
        _ => return Some((D3D12_BLEND_OP_ADD, D3D12_BLEND_ONE, D3D12_BLEND_ZERO)),
    };
    // MIN and MAX ignore the factors, which must then be ONE.
    if matches!(func, 4 | 5) {
        return Some((op, D3D12_BLEND_ONE, D3D12_BLEND_ONE));
    }
    Some((op, blend_factor(src, alpha)?, blend_factor(dst, alpha)?))
}

fn compare(func: u32) -> D3D12_COMPARISON_FUNC {
    match func >> 22 {
        0 => D3D12_COMPARISON_FUNC_NEVER,
        1 => D3D12_COMPARISON_FUNC_LESS,
        2 => D3D12_COMPARISON_FUNC_EQUAL,
        3 => D3D12_COMPARISON_FUNC_LESS_EQUAL,
        4 => D3D12_COMPARISON_FUNC_GREATER,
        5 => D3D12_COMPARISON_FUNC_NOT_EQUAL,
        6 => D3D12_COMPARISON_FUNC_GREATER_EQUAL,
        _ => D3D12_COMPARISON_FUNC_ALWAYS,
    }
}

fn words_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn shader_bytecode(code: &[u8]) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE {
        pShaderBytecode: code.as_ptr().cast(),
        BytecodeLength: code.len(),
    }
}

/// The root signature every draw and the show pass use (see the module's notes).
fn root_signature(device: &ID3D12Device) -> Result<ID3D12RootSignature, String> {
    let views = [D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: TABLE,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: 0,
    }];
    let samplers = [D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER,
        NumDescriptors: SAMPLER_HEAP,
        BaseShaderRegister: crate::hlsl::SAMPLER_HEAP,
        RegisterSpace: u32::from(crate::hlsl::SAMPLER_HEAP_SPACE),
        OffsetInDescriptorsFromTableStart: 0,
    }];
    let table = |ranges: &[D3D12_DESCRIPTOR_RANGE]| D3D12_ROOT_PARAMETER {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                NumDescriptorRanges: ranges.len() as u32,
                pDescriptorRanges: ranges.as_ptr(),
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let parameters = [
        table(&views),
        table(&samplers),
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR {
                    ShaderRegister: crate::hlsl::SAMPLER_INDICES,
                    RegisterSpace: u32::from(crate::hlsl::SAMPLER_INDICES_SPACE),
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: parameters.len() as u32,
        pParameters: parameters.as_ptr(),
        NumStaticSamplers: 0,
        pStaticSamplers: std::ptr::null(),
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };
    let mut blob = None;
    let mut errors = None;
    // SAFETY: the description and what it points to live across the calls.
    unsafe {
        let serialized =
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, Some(&mut errors));
        let blob: windows::Win32::Graphics::Direct3D::ID3DBlob = match (serialized, blob) {
            (Ok(()), Some(b)) => b,
            (e, _) => {
                let text = errors
                    .map(|e| {
                        let bytes = std::slice::from_raw_parts(
                            e.GetBufferPointer().cast::<u8>(),
                            e.GetBufferSize(),
                        );
                        String::from_utf8_lossy(bytes).into_owned()
                    })
                    .unwrap_or_else(|| format!("{e:?}"));
                return Err(format!("root signature: {text}"));
            }
        };
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes).map_err(err("root signature"))
    }
}

/// A raw (`ByteAddressBuffer`) view of `buffer` from `offset` (16-byte aligned) to its end.
fn raw_view(offset: usize, size: usize) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: (offset / 4) as u64,
                NumElements: (size.saturating_sub(offset) / 4).max(1) as u32,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    }
}

fn texture_view(format: DXGI_FORMAT, cube: bool) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: if cube {
            D3D12_SRV_DIMENSION_TEXTURECUBE
        } else {
            D3D12_SRV_DIMENSION_TEXTURE2D
        },
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: if cube {
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                TextureCube: D3D12_TEXCUBE_SRV {
                    MipLevels: 1,
                    ..Default::default()
                },
            }
        } else {
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MipLevels: 1,
                    ..Default::default()
                },
            }
        },
    }
}

fn offset(handle: D3D12_CPU_DESCRIPTOR_HANDLE, index: u32, size: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: handle.ptr + (index * size) as usize,
    }
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        let cx = context::get()?;
        let device = &cx.device;
        let root = root_signature(device)?;
        // SAFETY: plain object creation and descriptor writes into heaps made here.
        let (views, samplers_heap, view_size, sampler_size, nulls, back_rtv) = unsafe {
            let views: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: DESCRIPTORS_PER_FRAME * IN_FLIGHT as u32,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(err("descriptor heap"))?;
            let samplers_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                    NumDescriptors: SAMPLER_HEAP,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(err("sampler heap"))?;
            let view_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            let sampler_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER);
            let nulls = view_heap(device, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, TABLE)?;
            let start = nulls.GetCPUDescriptorHandleForHeapStart();
            for i in 0..TABLE {
                let desc = if i < TEXTURE_BINDINGS {
                    raw_view(0, 16)
                } else {
                    texture_view(DXGI_FORMAT_R8G8B8A8_UNORM, false)
                };
                device.CreateShaderResourceView(None, Some(&desc), offset(start, i, view_size));
            }
            // The show pass's sampler: linear, clamped.
            device.CreateSampler(
                &D3D12_SAMPLER_DESC {
                    Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    MaxLOD: 0.0,
                    ..Default::default()
                },
                samplers_heap.GetCPUDescriptorHandleForHeapStart(),
            );
            let back_rtv = view_heap(device, D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1)?;
            (views, samplers_heap, view_size, sampler_size, nulls, back_rtv)
        };
        let mut arenas = Vec::new();
        for i in 0..IN_FLIGHT {
            arenas.push(Arena::new(&cx, i as u32 * DESCRIPTORS_PER_FRAME)?);
        }
        Ok(Self {
            cx,
            shader_cache: None,
            dxbc_dir: None,
            completed: None,
            root,
            views,
            samplers_heap,
            view_size,
            sampler_size,
            nulls,
            back_rtv,
            show: HashMap::new(),
            programs: HashMap::new(),
            vertex: HashMap::new(),
            fragment: HashMap::new(),
            pipelines: HashMap::new(),
            compiling: HashMap::new(),
            async_tx: None,
            async_rx: None,
            warming: false,
            pending_progs: HashMap::new(),
            prog_tx: None,
            prog_rx: None,
            pending_textures: HashMap::new(),
            decoded_textures: HashMap::new(),
            tex_errors: HashMap::new(),
            tex_tx: None,
            tex_rx: None,
            upload_frame: 0,
            upload_bytes: 0,
            upload_count: 0,
            samplers: HashMap::new(),
            textures: HashMap::new(),
            texture_bytes: 0,
            max_texture_bytes: divax_engine::texture_budget_bytes(),
            copies: HashMap::new(),
            stale: HashMap::new(),
            depths: HashMap::new(),
            surfaces: BTreeMap::new(),
            arenas,
            frame: 0,
            scale_q: 4,
            front_ccw: !std::env::var("DIVAX_FRONT_FACE").is_ok_and(|v| v == "cw"),
            signalled: 0,
            waiter: Waiter::new()?,
            done: None,
            pending: false,
            bound: None,
        })
    }

    /// The game's memory read in place (`OpenExistingHeapFromAddress`) is not written yet: every
    /// frame's data is copied.
    pub fn can_read_guest(&self) -> bool {
        false
    }

    pub fn set_guest(
        &mut self,
        _base: *mut u8,
        _size: usize,
        _version: fn(u32, u32, u64) -> u64,
    ) -> Result<(), String> {
        Err("Direct3D 12 copies frame data".into())
    }

    pub fn has_guest(&self) -> bool {
        false
    }

    /// GPU time per frame is not measured yet; the caller then judges by the frame's own time.
    pub fn gpu_seconds(&self) -> Option<f32> {
        None
    }

    /// Call `f` with each frame's index once the GPU has finished it: a thread waits for each
    /// frame's fence value.
    pub fn on_completed(&mut self, f: Completed) {
        self.completed = Some(f);
        if self.done.is_some() {
            return;
        }
        let cx = self.cx.clone();
        let Ok(waiter) = Waiter::new() else { return };
        let (send, receive) = std::sync::mpsc::channel::<(u64, u64)>();
        let started = std::thread::Builder::new()
            .name("divax-gpu-done".into())
            .spawn(move || {
                for (value, index) in receive {
                    if (0..10).any(|_| waiter.wait(&cx, value, 200)) {
                        f(index);
                    }
                }
            });
        if started.is_ok() {
            self.done = Some(send);
        }
    }

    pub fn scale(&self) -> u32 {
        (self.scale_q / 4).max(1)
    }

    pub fn scale_q(&self) -> u32 {
        self.scale_q
    }

    /// Set the internal render scale (`1..=8`), reallocating render targets on change.
    pub fn set_scale(&mut self, scale: u32) {
        self.set_scale_q(scale.clamp(1, 8) * 4);
    }

    /// Set the internal render scale in quarter-steps (`4..=32`), reallocating render targets on change.
    pub fn set_scale_q(&mut self, scale_q: u32) {
        let scale_q = scale_q.clamp(2, 32);
        if self.scale_q != scale_q {
            self.scale_q = scale_q;
            self.surfaces.clear();
            self.depths.clear();
            self.copies.clear();
            self.stale.clear();
        }
    }

    pub fn device_name(&self) -> String {
        self.cx.name.clone()
    }

    fn arena(&mut self) -> &mut Arena {
        &mut self.arenas[self.frame % IN_FLIGHT]
    }

    fn list(&self) -> ID3D12GraphicsCommandList {
        self.arenas[self.frame % IN_FLIGHT].list.clone()
    }

    fn hold(&mut self, what: Rc<dyn Any>) {
        self.arena().held.push(what);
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

    /// A new texture or target, in `state`, with the views its use needs.
    fn image(
        &mut self,
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
        flags: D3D12_RESOURCE_FLAGS,
        cube: bool,
        state: D3D12_RESOURCE_STATES,
    ) -> Result<Tex, String> {
        let device = &self.cx.device;
        let (width, height) = (width.max(1), height.max(1));
        let faces = if cube { 6 } else { 1 };
        let depth = format == DEPTH_FORMAT;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: faces as u16,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: flags,
            ..Default::default()
        };
        let clear = if depth {
            Some(D3D12_CLEAR_VALUE {
                Format: format,
                Anonymous: D3D12_CLEAR_VALUE_0 {
                    DepthStencil: D3D12_DEPTH_STENCIL_VALUE { Depth: 1.0, Stencil: 0 },
                },
            })
        } else if flags.contains(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET) {
            Some(D3D12_CLEAR_VALUE {
                Format: format,
                Anonymous: D3D12_CLEAR_VALUE_0 { Color: [0.0; 4] },
            })
        } else {
            None
        };
        // SAFETY: plain object creation; views are written into heaps of their own.
        let made = unsafe {
            let mut resource: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &heap(&self.cx, D3D12_HEAP_TYPE_DEFAULT),
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    state,
                    clear.as_ref().map(|c| c as *const _),
                    &mut resource,
                )
                .map_err(|e| format!("cannot allocate a GPU texture: {e}"))?;
            let resource = resource.ok_or("cannot allocate a GPU texture")?;
            let srv = if flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE) {
                None
            } else {
                let h = view_heap(device, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1)?;
                device.CreateShaderResourceView(
                    &resource,
                    Some(&texture_view(format, cube)),
                    h.GetCPUDescriptorHandleForHeapStart(),
                );
                Some(h)
            };
            let rtv = if flags.contains(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET) {
                let h = view_heap(device, D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1)?;
                device.CreateRenderTargetView(&resource, None, h.GetCPUDescriptorHandleForHeapStart());
                Some(h)
            } else {
                None
            };
            let dsv = if depth {
                let h = view_heap(device, D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1)?;
                device.CreateDepthStencilView(&resource, None, h.GetCPUDescriptorHandleForHeapStart());
                Some(h)
            } else {
                None
            };
            Rc::new(Image {
                resource,
                srv,
                rtv,
                dsv,
                format,
                width,
                height,
                state: Cell::new(state),
            })
        };
        self.hold(made.clone());
        Ok(made)
    }

    /// A colour target that draws, is sampled and is copied.
    fn target_image(&mut self, format: DXGI_FORMAT, width: u32, height: u32) -> Result<Tex, String> {
        self.image(
            format,
            width,
            height,
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            false,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        )
    }

    /// Fill a colour target with zeros.
    fn black(&mut self, image: &Image) {
        let list = self.list();
        let mut barriers = Vec::new();
        want(&mut barriers, image, D3D12_RESOURCE_STATE_RENDER_TARGET);
        barrier(&list, &barriers);
        // SAFETY: a list being recorded; the image has a render target view.
        unsafe { list.ClearRenderTargetView(Image::cpu(&image.rtv), &[0.0; 4], None) };
    }

    /// The sampler heap slot for a texture's filter and wrap modes, made on first use.
    fn sampler(&mut self, t: &Texture) -> Result<u32, String> {
        let key = (t.mag_filter != 0, t.u_addr, t.v_addr);
        if let Some(s) = self.samplers.get(&key) {
            return Ok(*s);
        }
        let slot = self.samplers.len() as u32 + 1;
        if slot >= SAMPLER_HEAP {
            return Err("too many samplers".into());
        }
        let wrap = |mode| match mode {
            0 => D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            1 => D3D12_TEXTURE_ADDRESS_MODE_MIRROR,
            _ => D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        };
        // SAFETY: a sampler written into the renderer's own heap, at a slot no draw uses yet.
        unsafe {
            self.cx.device.CreateSampler(
                &D3D12_SAMPLER_DESC {
                    Filter: if key.0 {
                        D3D12_FILTER_MIN_MAG_MIP_LINEAR
                    } else {
                        D3D12_FILTER_MIN_MAG_MIP_POINT
                    },
                    AddressU: wrap(key.1),
                    AddressV: wrap(key.2),
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    MaxLOD: 0.0,
                    ..Default::default()
                },
                offset(
                    self.samplers_heap.GetCPUDescriptorHandleForHeapStart(),
                    slot,
                    self.sampler_size,
                ),
            );
        }
        self.samplers.insert(key, slot);
        Ok(slot)
    }

    /// A texture in memory, decoded (or raw-unswizzled for BC1/BC2/BC3) and uploaded.
    /// Whether this frame may still take `cost` more bytes of texture uploads:
    /// a transition's worth of new textures is spread over frames (resource
    /// creation and staging copies are host work, and dozens at once stall
    /// the frame they land in) instead of stalling one of them.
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
        let hash = data
            .find(t.data, size)
            .filter(|(_, at)| *at == 0)
            .ok_or("no texture data")?
            .0;
        let now = self.frame as u64;
        if let Some(found) = self.textures.get_mut(&(hash, *t)) {
            found.1 = now;
            let tex = found.0.clone();
            self.hold(tex.clone());
            return Ok(tex);
        }
        let base = t.format >> 24;
        let swiz = (t.format >> 12) & 7;
        let cube = t.is_cube();
        let faces = if cube { 6 } else { 1 };
        let hw_bc = (swiz == 0
            && t.width >= 4
            && t.height >= 4
            && t.width.is_multiple_of(4)
            && t.height.is_multiple_of(4))
        .then_some(match base {
            texture::UBC1 => Some(DXGI_FORMAT_BC1_UNORM),
            texture::UBC2 => Some(DXGI_FORMAT_BC2_UNORM),
            texture::UBC3 => Some(DXGI_FORMAT_BC3_UNORM),
            _ => None,
        })
        .flatten();
        // Decoding (unswizzle, RGBA expansion) is the slowest CPU work a new
        // texture brings, and transitions bring many at once: workers decode,
        // and this draw waits for the pixels instead of stalling the frame.
        self.drain_textures();
        if let Some(e) = self.tex_errors.get(&(hash, *t)) {
            return Err(e.clone());
        }
        let pending = self.pending_textures.get(&(hash, *t)).copied();
        if let Some((_, raw)) = self.decoded_textures.get(&(hash, *t)) {
            if !self.upload_budget(raw.len() as u64) {
                return Err(COMPILING.into());
            }
        }
        let (format, raw) = match self.decoded_textures.remove(&(hash, *t)) {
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
                    let bytes = data.bytes(t.data, size).ok_or("no texture data")?;
                    if self.enqueue_texture(hash, *t, hw_bc, bytes.clone()) {
                        return Err(COMPILING.into());
                    }
                    Self::decode_now(t, &bytes, hw_bc)?
                }
            },
        };
        self.upload_spend(raw.len() as u64);
        if cube && t.width != t.height {
            return Err("cube face is not square".into());
        }
        let made = self.image(
            format,
            t.width,
            t.height,
            D3D12_RESOURCE_FLAG_NONE,
            cube,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        self.upload_image(&made, &raw, faces)?;
        let tex_bytes = raw.len();
        self.texture_bytes += tex_bytes;
        if self.texture_bytes > self.max_texture_bytes || self.textures.len() >= CACHED_TEXTURES {
            let mut order: Vec<((u64, Texture), u64, usize)> = self
                .textures
                .iter()
                .map(|(&k, v)| (k, v.1, v.2))
                .collect();
            order.sort_by_key(|x| x.1);
            let target_bytes = self.max_texture_bytes * 3 / 4;
            let target_count = CACHED_TEXTURES * 3 / 4;
            // Evict gradually: destroying a whole over-budget working set in
            // one insert stalls the frame on image/memory frees (measured
            // 50 ms+ at scene transitions). The cap is soft; later inserts
            // keep trimming toward the target.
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
        self.textures.insert((hash, *t), (made.clone(), now, tex_bytes));
        Ok(made)
    }

    /// Copy tightly packed `raw` (every face in turn) into `image`, through this frame's upload
    /// memory laid out as the GPU takes it (rows on 256 bytes).
    fn upload_image(&mut self, image: &Image, raw: &[u8], faces: usize) -> Result<(), String> {
        let cx = self.cx.clone();
        // SAFETY: a plain query of a live resource.
        let desc = unsafe { image.resource.GetDesc() };
        let mut layouts = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); faces];
        let mut rows = vec![0u32; faces];
        let mut row_bytes = vec![0u64; faces];
        let mut total = 0u64;
        // SAFETY: the outputs hold one entry per face.
        unsafe {
            cx.device.GetCopyableFootprints(
                &desc,
                0,
                faces as u32,
                0,
                Some(layouts.as_mut_ptr()),
                Some(rows.as_mut_ptr()),
                Some(row_bytes.as_mut_ptr()),
                Some(&mut total),
            );
        }
        let (staging, at) = self
            .arena()
            .space(&cx, total as usize, D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT as usize)?;
        let face = raw.len() / faces;
        for f in 0..faces {
            let (layout, rows, row) = (layouts[f], rows[f] as usize, row_bytes[f] as usize);
            let pitch = layout.Footprint.RowPitch as usize;
            for r in 0..rows {
                let from = f * face + r * row;
                let Some(src) = raw.get(from..from + row) else {
                    return Err("texture data is short".into());
                };
                // SAFETY: inside the reserved staging range (the footprint's own size).
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        src.as_ptr(),
                        staging.data.add(at + layout.Offset as usize + r * pitch),
                        row,
                    );
                }
            }
        }
        let list = self.list();
        let mut barriers = Vec::new();
        want(&mut barriers, image, D3D12_RESOURCE_STATE_COPY_DEST);
        barrier(&list, &barriers);
        for (f, layout) in layouts.iter().enumerate() {
            let mut placed = *layout;
            placed.Offset += at as u64;
            let dst = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: borrowed, not released through the location.
                pResource: unsafe { std::mem::transmute_copy(&image.resource) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: f as u32,
                },
            };
            let src = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(&staging.resource) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: placed,
                },
            };
            // SAFETY: both resources are held by the arena; the footprint fits the image.
            unsafe { list.CopyTextureRegion(&dst, 0, 0, 0, &src, None) };
        }
        Ok(())
    }

    /// What a texture binding samples: a surface drawn earlier when there is one at its address
    /// (copied if its size differs, or if it is the one being drawn to), else its memory.
    fn bound(
        &mut self,
        t: &Texture,
        target: u32,
        data: &Data,
        copied: &mut HashMap<(u32, u32, u32), Tex>,
    ) -> Result<Tex, String> {
        let Some(s) = self.surfaces.get(&t.data) else {
            return self.uploaded(t, data);
        };
        if t.data != target && (t.width, t.height) == (s.desc.width, s.desc.height) {
            let tex = s.texture.clone();
            self.hold(tex.clone());
            return Ok(tex);
        }
        let (source, desc) = (s.texture.clone(), s.desc);
        // One copy per scene: everything it samples is as it was when the scene began.
        let key = (t.data, t.width, t.height);
        if let Some(c) = copied.get(&key) {
            return Ok(c.clone());
        }
        let full = (t.data, t.width, t.height, desc.format);
        let copy = match self.copies.get(&full) {
            Some(c) => {
                let c = c.clone();
                self.hold(c.clone());
                c
            }
            None => {
                self.stale.insert(full, Some(EVERYWHERE));
                let c = self.target_image(
                    source.format,
                    scale_dim(t.width, self.scale_q),
                    scale_dim(t.height, self.scale_q),
                )?;
                // The copy may be larger than the surface.
                self.black(&c);
                self.copies.insert(full, c.clone());
                c
            }
        };
        self.hold(source.clone());
        // Only what was drawn since the copy was last taken.
        let (width, height) = (
            scale_dim(t.width.min(desc.width), self.scale_q) as usize,
            scale_dim(t.height.min(desc.height), self.scale_q) as usize,
        );
        let Some([x0, y0, x1, y1]) = self.stale.get(&full).copied().unwrap_or(Some(EVERYWHERE))
        else {
            copied.insert(key, copy.clone());
            return Ok(copy);
        };
        self.stale.insert(full, None);
        let (x1, y1) = (x1.min(width), y1.min(height));
        if x0 >= x1 || y0 >= y1 {
            copied.insert(key, copy.clone());
            return Ok(copy);
        }
        let list = self.list();
        let mut barriers = Vec::new();
        want(&mut barriers, &source, D3D12_RESOURCE_STATE_COPY_SOURCE);
        want(&mut barriers, &copy, D3D12_RESOURCE_STATE_COPY_DEST);
        barrier(&list, &barriers);
        let location = |image: &Image| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: borrowed, not released through the location.
            pResource: unsafe { std::mem::transmute_copy(&image.resource) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let region = D3D12_BOX {
            left: x0 as u32,
            top: y0 as u32,
            front: 0,
            right: x1 as u32,
            bottom: y1 as u32,
            back: 1,
        };
        // SAFETY: the region lies inside both images, which the arena holds.
        unsafe {
            list.CopyTextureRegion(&location(&copy), x0 as u32, y0 as u32, 0, &location(&source), Some(&region));
        }
        copied.insert(key, copy.clone());
        Ok(copy)
    }

    /// DXBC for `entry` of the WGSL `source`: from the cache folder, else translated, compiled
    /// and kept there.
    fn compile(&self, source: &str, entry: &str, stage: naga::ShaderStage) -> Result<Vec<u8>, String> {
        compile_dxbc(self.dxbc_dir.as_deref(), source, entry, stage)
    }

    /// The shaders for one shader variant, compiled on first use.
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
                    self.vertex.insert(k, m.map(Rc::new));
                }
                (ProgKey::Fragment(fragment, natural), ProgOutcome::Translated(m)) => {
                    self.fragment.insert((fragment, natural), m.map(Rc::new));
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
        self.drain_progs();
        if let Some(p) = self.programs.get(&hash) {
            return p.clone();
        }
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
        self.parsed(hash, store)
    }

    /// The translation workers' channel, spawning them on first use. WGSL
    /// generation is pure CPU work; `compile_dxbc` creates its compiler per
    /// call and shares only the on-disk DXBC cache, keyed by shader hash.
    fn prog_sender(&mut self) -> Option<std::sync::mpsc::Sender<(ProgKey, ProgJob)>> {
        if self.prog_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<(ProgKey, ProgJob)>();
            let (done_tx, done_rx) = std::sync::mpsc::channel::<(ProgKey, ProgOutcome)>();
            self.prog_rx = Some(done_rx);
            let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx));
            let threads = if self.cx.is_xbox_one { 2 } else { 3 };
            for _ in 0..threads {
                let jobs = std::sync::Arc::clone(&jobs);
                let done_tx = done_tx.clone();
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
                        ProgJob::Vertex { program, primary, vp, dxbc_dir } => {
                            ProgOutcome::Translated(
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    wgsl::vertex(&program, &primary, &vp).and_then(|info| {
                                        let code = compile_dxbc(dxbc_dir.as_deref(), &info.source, "vmain", naga::ShaderStage::Vertex)?;
                                        Ok(Compiled { code, info })
                                    })
                                }))
                                .unwrap_or_else(|_| Err("shader worker panicked".to_string())),
                            )
                        }
                        ProgJob::Fragment { program, primary, natural, dxbc_dir } => {
                            ProgOutcome::Translated(
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    wgsl::fragment(&program, &primary, natural).and_then(|info| {
                                        let code = compile_dxbc(dxbc_dir.as_deref(), &info.source, "fmain", naga::ShaderStage::Fragment)?;
                                        Ok(Compiled { code, info })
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
        hw_bc: Option<DXGI_FORMAT>,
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
    ) -> Option<std::sync::mpsc::Sender<((u64, Texture), Texture, Vec<u8>, Option<DXGI_FORMAT>)>> {
        if self.tex_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<((u64, Texture), Texture, Vec<u8>, Option<DXGI_FORMAT>)>();
            let (done_tx, done_rx) =
                std::sync::mpsc::channel::<((u64, Texture), Result<DecodedTex, String>)>();
            self.tex_rx = Some(done_rx);
            let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx));
            let threads = if self.cx.is_xbox_one { 2 } else { 3 };
            for _ in 0..threads {
                let jobs = std::sync::Arc::clone(&jobs);
                let done_tx = done_tx.clone();
                std::thread::spawn(move || loop {
                    let msg = jobs.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((key, t, bytes, hw_bc)) = msg else { break };
                    let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        Self::decode_now(&t, &bytes, hw_bc)
                    }))
                    .unwrap_or_else(|_| Err("texture worker panicked".to_string()));
                    let _ = done_tx.send((key, made));
                });
            }
            self.tex_tx = Some(tx);
        }
        self.tex_tx.clone()
    }

    /// One texture decoded: BC unswizzled in place, or expanded.
    fn decode_now(
        t: &Texture,
        bytes: &[u8],
        hw_bc: Option<DXGI_FORMAT>,
    ) -> Result<DecodedTex, String> {
        Ok(if let Some(fmt) = hw_bc {
            (fmt, texture::unswizzle_bc(t, bytes).map_err(|e| e.to_string())?)
        } else if t.format >> 24 == texture::F16X4 {
            (
                DXGI_FORMAT_R16G16B16A16_FLOAT,
                texture::decode_f16x4(t, bytes).map_err(|e| e.to_string())?,
            )
        } else {
            (
                DXGI_FORMAT_R8G8B8A8_UNORM,
                texture::decode_rgba8(t, bytes).map_err(|e| e.to_string())?,
            )
        })
    }

    fn shaders(
        &mut self,
        v: &Variant,
        (vs, fs): (&Parsed, &Parsed),
        outcome: &mut Outcome,
    ) -> Result<(Rc<Compiled>, Rc<Compiled>), String> {
        let vp = &v.vertex;
        let vertex_key = VertexKey::new(vp);
        if !self.warming {
            self.drain_progs();
        }
        let vertex = match self.vertex.get(&vertex_key) {
            Some(f) => f.clone(),
            None => {
                if !self.warming {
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
                        dxbc_dir: self.dxbc_dir.clone(),
                    };
                    if self.enqueue_prog(pkey, job) {
                        outcome.compiled += 1;
                        return Err(COMPILING.into());
                    }
                }
                outcome.compiled += 1;
                let f = wgsl::vertex(&vs.program, &vs.primary, vp).and_then(|info| {
                    let code = self.compile(&info.source, "vmain", naga::ShaderStage::Vertex)?;
                    Ok(Rc::new(Compiled { code, info }))
                });
                self.vertex.insert(vertex_key, f.clone());
                f
            }
        }
        .map_err(|e| format!("vertex {:016x}: {e}", vp.hash))?;
        let fragment_key = (v.fragment, v.natural);
        let fragment = match self.fragment.get(&fragment_key) {
            Some(f) => f.clone(),
            None => {
                if !self.warming {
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
                        dxbc_dir: self.dxbc_dir.clone(),
                    };
                    if self.enqueue_prog(pkey, job) {
                        outcome.compiled += 1;
                        return Err(COMPILING.into());
                    }
                }
                outcome.compiled += 1;
                let f = wgsl::fragment(&fs.program, &fs.primary, v.natural).and_then(|info| {
                    let code = self.compile(&info.source, "fmain", naga::ShaderStage::Fragment)?;
                    Ok(Rc::new(Compiled { code, info }))
                });
                self.fragment.insert(fragment_key, f.clone());
                f
            }
        }
        .map_err(|e| format!("fragment {:016x}: {e}", v.fragment))?;
        Ok((vertex, fragment))
    }

    /// The shaders and pipeline for one shader variant and raster state, made on first use. A
    /// new variant is recorded in the shader cache, so the next start compiles its shaders before
    /// the first frame.
    fn prepare(
        &mut self,
        v: &Variant,
        parsed: (&Parsed, &Parsed),
        raster: Raster,
        store: &dyn Store,
        outcome: &mut Outcome,
    ) -> Result<(Rc<Compiled>, Rc<Compiled>, ID3D12PipelineState), String> {
        let (vertex, fragment) = self.shaders(v, parsed, outcome)?;
        let key = PipelineKey {
            vertex: VertexKey::new(&v.vertex),
            fragment: (v.fragment, v.natural),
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
            raster,
        };
        if let Some(p) = self.pipelines.get(&key) {
            return Ok((vertex, fragment, p.clone()?));
        }
        if !self.warming {
            // A variant never drawn before: build it on a worker thread. The draw
            // is skipped for the few milliseconds that takes rather than stalling
            // this frame on the driver's pipeline compiler. Queued builds back
            // up for seconds at a scene change, so a queued key simply keeps the
            // draw skipped; only a build stale for half a minute (a lost worker)
            // is re-queued, and the synchronous path below remains solely for
            // builds the workers cannot take.
            self.drain_pending();
            if let Some(p) = self.pipelines.get(&key) {
                return Ok((vertex, fragment, p.clone()?));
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
            if self.enqueue_async(key.clone(), &vertex.code, &fragment.code, v.blend, raster.clone()) {
                if let Some(cache) = &mut self.shader_cache {
                    cache.record(v, store);
                }
                outcome.compiled += 1;
                return Err(COMPILING.into());
            }
        }
        outcome.compiled += 1;
        let made = surface_format(key.format)
            .ok_or_else(|| "surface format".to_string())
            .and_then(|format| self.build((&vertex.code, &fragment.code), format, v.blend, raster))
            .map_err(|e| format!("{e} (vertex {:016x}, fragment {:016x})", v.vertex.hash, v.fragment));
        self.pipelines.insert(key, made.clone());
        if made.is_ok()
            && let Some(cache) = &mut self.shader_cache
        {
            cache.record(v, store);
        }
        Ok((vertex, fragment, made?))
    }

    /// Use the shader cache in `dir`: variants compiled from now on are recorded there, and
    /// their compiled shaders are kept there too.
    pub fn set_shader_cache(&mut self, dir: &std::path::Path) {
        self.shader_cache = Some(ShaderCache::open(dir));
        self.dxbc_dir = Some(dir.join("d3d12"));
    }

    /// Compile the shaders of every variant the shader cache holds (with `seed`'s), before the
    /// game draws, so none of them is compiled in the middle of a frame. Pipelines, which also
    /// depend on each draw's cull and depth state, are made when first drawn (quick, from the
    /// compiled shaders). Returns how many variants were ready.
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
        let mut seen_v: HashSet<VertexKey> = HashSet::new();
        let mut seen_f: HashSet<(u64, u32)> = HashSet::new();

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
            let threads = std::env::var("DIVAX_WARM_THREADS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or_else(|| {
                    if cfg!(target_vendor = "uwp") {
                        4
                    } else {
                        std::thread::available_parallelism()
                            .map_or(1, |k| k.get())
                            .clamp(1, 12)
                    }
                })
                .max(1);
            type DxbcSlot = Mutex<Option<Result<(Vec<u8>, Function), String>>>;
            let dxbc_dir = self.dxbc_dir.clone();
            let v_count = vertex_jobs.len();
            let next = AtomicUsize::new(0);
            let done = AtomicUsize::new(0);
            let v_results: Vec<DxbcSlot> =
                (0..vertex_jobs.len()).map(|_| Mutex::new(None)).collect();
            let f_results: Vec<DxbcSlot> =
                (0..fragment_jobs.len()).map(|_| Mutex::new(None)).collect();

            std::thread::scope(|scope| {
                for _ in 0..threads.min(total_jobs) {
                    scope.spawn(|| {
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            if i >= total_jobs {
                                break;
                            }
                            if i < v_count {
                                let (_, ref vs, ref vp) = vertex_jobs[i];
                                let res = wgsl::vertex(&vs.program, &vs.primary, vp).and_then(
                                    |info| {
                                        let code = compile_dxbc(
                                            dxbc_dir.as_deref(),
                                            &info.source,
                                            "vmain",
                                            naga::ShaderStage::Vertex,
                                        )?;
                                        Ok((code, info))
                                    },
                                );
                                *v_results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                            } else {
                                let fi = i - v_count;
                                let ((_, natural), ref fs) = fragment_jobs[fi];
                                let res =
                                    wgsl::fragment(&fs.program, &fs.primary, natural).and_then(
                                        |info| {
                                            let code = compile_dxbc(
                                                dxbc_dir.as_deref(),
                                                &info.source,
                                                "fmain",
                                                naga::ShaderStage::Fragment,
                                            )?;
                                            Ok((code, info))
                                        },
                                    );
                                *f_results[fi].lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(res);
                            }
                            done.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
                loop {
                    let finished = done.load(Ordering::Relaxed);
                    progress(self, shown(finished as f64 / total_jobs as f64 * 0.8), n);
                    if finished >= total_jobs {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            });

            for ((key, _, _), made) in vertex_jobs.into_iter().zip(v_results) {
                if let Some(res) = made.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    self.vertex.insert(
                        key,
                        res.map(|(code, info)| Rc::new(Compiled { code, info })),
                    );
                }
            }
            for ((key, _), made) in fragment_jobs.into_iter().zip(f_results) {
                if let Some(res) = made.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    self.fragment.insert(
                        key,
                        res.map(|(code, info)| Rc::new(Compiled { code, info })),
                    );
                }
            }
        } else {
            progress(self, shown(0.8), n);
        }

        let mut ready = 0;
        let mut outcome = Outcome::default();
        let pv_len = parsed_variants.len().max(1);
        self.warming = true;
        for (i, (v, vs, fs)) in parsed_variants.into_iter().enumerate() {
            let raster = match v.fixed {
                Some([cull, func, write]) => Raster {
                    cull: cull.min(3),
                    depth: (v.depth && func != u32::MAX).then_some((func, write != 0)),
                },
                None => {
                    if v.depth {
                        Raster {
                            cull: 2,
                            depth: Some((0x00C0_0000, true)),
                        }
                    } else {
                        Raster {
                            cull: 0,
                            depth: None,
                        }
                    }
                }
            };
            if self
                .prepare(v, (&vs, &fs), raster, &store, &mut outcome)
                .is_ok()
            {
                ready += 1;
            }
            progress(self, shown(0.8 + 0.2 * ((i + 1) as f64 / pv_len as f64)), n);
        }
        self.warming = false;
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
        vertex: &[u8],
        fragment: &[u8],
        blend: Option<Blend>,
        raster: Raster,
    ) -> bool {
        let Some(format) = surface_format(key.format) else {
            return false;
        };
        let Some(tx) = self.async_sender() else {
            return false;
        };
        let job = D3dJob {
            vertex: vertex.to_vec(),
            fragment: fragment.to_vec(),
            format,
            blend,
            raster,
        };
        self.compiling.insert(key.clone(), std::time::Instant::now());
        tx.send((key, job)).is_ok()
    }

    /// The workers' job channel, spawning them on first use. `CreateGraphicsPipelineState`
    /// is thread-safe and shares the device; the root signature outlives every build
    /// (it belongs to the renderer). Xbox One gets fewer workers: its Jaguar cores are
    /// also running the game.
    fn async_sender(&mut self) -> Option<std::sync::mpsc::Sender<(PipelineKey, D3dJob)>> {
        if self.async_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<(PipelineKey, D3dJob)>();
            let (done_tx, done_rx) =
                std::sync::mpsc::channel::<(PipelineKey, Result<ID3D12PipelineState, String>)>();
            self.async_rx = Some(done_rx);
            let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx));
            let device = self.cx.device.clone();
            let root = self.root.clone();
            let front_ccw = self.front_ccw;
            let threads = if self.cx.is_xbox_one { 2 } else { 3 };
            for _ in 0..threads {
                let jobs = std::sync::Arc::clone(&jobs);
                let done_tx = done_tx.clone();
                let device = device.clone();
                let root = root.clone();
                std::thread::spawn(move || loop {
                    let msg = jobs.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((key, job)) = msg else { break };
                    let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        Self::build_pso(
                            &device,
                            &root,
                            front_ccw,
                            &job.vertex,
                            &job.fragment,
                            job.format,
                            job.blend,
                            job.raster,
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

    fn build(
        &self,
        (vertex, fragment): (&[u8], &[u8]),
        format: DXGI_FORMAT,
        blend: Option<Blend>,
        raster: Raster,
    ) -> Result<ID3D12PipelineState, String> {
        Self::build_pso(&self.cx.device, &self.root, self.front_ccw, vertex, fragment, format, blend, raster)
    }

    /// One pipeline state, made from compiled shaders. Associated so worker threads
    /// build run-time pipelines with it (see `enqueue_async`); plain object creation.
    fn build_pso(
        device: &ID3D12Device,
        root: &ID3D12RootSignature,
        front_ccw: bool,
        vertex: &[u8],
        fragment: &[u8],
        format: DXGI_FORMAT,
        blend: Option<Blend>,
        raster: Raster,
    ) -> Result<ID3D12PipelineState, String> {
        let mut target = D3D12_RENDER_TARGET_BLEND_DESC {
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_ZERO,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_ZERO,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            ..Default::default()
        };
        if let Some(b) = blend {
            let mut mask = 0u8;
            for (bit, channel) in [
                (1, D3D12_COLOR_WRITE_ENABLE_ALPHA),
                (2, D3D12_COLOR_WRITE_ENABLE_RED),
                (4, D3D12_COLOR_WRITE_ENABLE_GREEN),
                (8, D3D12_COLOR_WRITE_ENABLE_BLUE),
            ] {
                if b.color_mask & bit != 0 {
                    mask |= channel.0 as u8;
                }
            }
            let none = || "blend factor".to_string();
            let (cop, cs, cd) = blend_func(b.color_func, b.color_src, b.color_dst, false).ok_or_else(none)?;
            let (aop, as_, ad) = blend_func(b.alpha_func, b.alpha_src, b.alpha_dst, true).ok_or_else(none)?;
            target = D3D12_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                RenderTargetWriteMask: mask,
                SrcBlend: cs,
                DestBlend: cd,
                BlendOp: cop,
                SrcBlendAlpha: as_,
                DestBlendAlpha: ad,
                BlendOpAlpha: aop,
                ..target
            };
        }
        let mut blend_state = D3D12_BLEND_DESC::default();
        blend_state.RenderTarget[0] = target;
        let (depth_enable, write, func) = match raster.depth {
            Some((func, write)) => (true, write, compare(func)),
            None => (false, false, D3D12_COMPARISON_FUNC_ALWAYS),
        };
        let mut formats = [DXGI_FORMAT_UNKNOWN; 8];
        formats[0] = format;
        let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: borrowed for the call, not released through the description.
            pRootSignature: unsafe { std::mem::transmute_copy(root) },
            VS: shader_bytecode(vertex),
            PS: shader_bytecode(fragment),
            BlendState: blend_state,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: match raster.cull {
                    1 => D3D12_CULL_MODE_BACK,
                    2 => D3D12_CULL_MODE_FRONT,
                    _ => D3D12_CULL_MODE_NONE,
                },
                FrontCounterClockwise: front_ccw.into(),
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: depth_enable.into(),
                DepthWriteMask: if write {
                    D3D12_DEPTH_WRITE_MASK_ALL
                } else {
                    D3D12_DEPTH_WRITE_MASK_ZERO
                },
                DepthFunc: func,
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            RTVFormats: formats,
            DSVFormat: if raster.depth.is_some() {
                DEPTH_FORMAT
            } else {
                DXGI_FORMAT_UNKNOWN
            },
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: every structure referenced lives across the call.
        unsafe { device.CreateGraphicsPipelineState(&desc) }.map_err(err("pipeline"))
    }

    /// Bytes for this frame's commands.
    fn upload(&mut self, data: &[u8]) -> Result<(Buf, usize), String> {
        let cx = self.cx.clone();
        self.arena().alloc(&cx, data, 256)
    }

    /// A blob of the frame in this frame's memory: buffer and offset of `address`.
    fn blob(&mut self, data: &Data, address: u32, size: u32, what: &str) -> Result<(Buf, usize), String> {
        let missing = || format!("no {what} data");
        let (hash, at) = data.find(address, size).ok_or_else(missing)?;
        if let Some((b, offset)) = self.arena().blobs.get(&hash) {
            return Ok((b.clone(), offset + at));
        }
        let bytes = data.store.blob(hash).ok_or_else(missing)?;
        let (b, offset) = self.upload(&bytes)?;
        self.arena().blobs.insert(hash, (b.clone(), offset));
        Ok((b, offset + at))
    }

    /// A raw view binding of `buffer` from `offset`, at an offset the view takes.
    fn binding(&self, buffer: Buf, offset: usize) -> Binding {
        let aligned = offset / RAW_ALIGN * RAW_ALIGN;
        Binding {
            buffer,
            offset: aligned,
            rest: (offset - aligned) as u32,
        }
    }

    /// A draw's indices as a triangle list.
    fn indices(&mut self, data: &Data) -> Result<(Buf, usize, DXGI_FORMAT, usize, usize), String> {
        let draw = data.draw;
        let wide = draw.index_format != 0;
        let unit = if wide { 4 } else { 2 };
        let size = draw.index_count * unit;
        let format = if wide {
            DXGI_FORMAT_R32_UINT
        } else {
            DXGI_FORMAT_R16_UINT
        };
        if draw.primitive >> 26 == 0 {
            let count = draw.index_count as usize / 3 * 3;
            let (b, at) = self.blob(data, draw.indices, size, "index")?;
            if at.is_multiple_of(unit as usize) {
                return Ok((b, at, format, count, size as usize));
            }
            // An offset the GPU cannot take indices from: copied.
            let bytes = data.bytes(draw.indices, size).ok_or("no index data")?;
            let (b, at) = self.upload(&bytes)?;
            return Ok((b, at, format, count, size as usize));
        }
        let bytes = data.bytes(draw.indices, size).ok_or("no index data")?;
        let index: Vec<u32> = if wide {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| u32::from_le_bytes(*b))
                .collect()
        } else {
            bytes
                .as_chunks::<2>()
                .0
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
        Ok((b, at, DXGI_FORMAT_R32_UINT, count, list.len()))
    }

    fn ready(
        &mut self,
        data: &Data,
        scene: &Scene,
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
                .bound(&t, desc.data, data, copied)
                .map_err(|e| format!("texture {unit}: {e}"))?;
            if t.format >> 24 == texture::F16X4 {
                natural |= 1 << unit;
            }
            if (fs.cubes >> unit & 1 != 0) != t.is_cube() {
                return Err(format!("texture {unit}: cube expectation does not match"));
            }
            textures.push((unit, bound, self.sampler(&t)?));
        }
        let depth = scene.depth.is_some();
        let raster = Raster {
            cull: draw.state.cull_mode.min(3),
            depth: depth.then_some((draw.state.depth_func, draw.state.depth_write)),
        };
        let (vertex, fragment, pipeline) = self.prepare(
            &Variant {
                vertex: vp.clone(),
                fragment: fp.hash,
                natural,
                blend: fp.blend,
                format: desc.format,
                depth,
                fixed: None,
            },
            (&vs, &fs),
            raster,
            data.store,
            outcome,
        )?;
        // Secondary attributes, and the uniform buffer.
        let mut attributes = |parsed: &Parsed, (address, size): (u32, u32)| {
            let size = size & !3;
            if size == 0 {
                let (b, at) = self.upload(&[0; 16])?;
                let sa = secondary_attributes(&parsed.program, &parsed.secondary, &[])?;
                return Ok::<_, String>((sa, b, at, 0));
            }
            let uniforms = data.bytes(address, size).ok_or("no uniform data")?;
            let sa = secondary_attributes(&parsed.program, &parsed.secondary, &uniforms)?;
            let (b, at) = self.blob(data, address, size, "uniform")?;
            Ok((sa, b, at, size / 4))
        };
        let (vertex_sa, vub, vat, vwords) = attributes(&vs, draw.vertex_uniforms)?;
        let (fragment_sa, fub, fat, fwords) = attributes(&fs, draw.fragment_uniforms)?;
        let vertex_uniforms = self.binding(vub, vat);
        let fragment_uniforms = self.binding(fub, fat);
        if !vertex_uniforms.rest.is_multiple_of(4) || !fragment_uniforms.rest.is_multiple_of(4) {
            return Err("uniforms at an unaligned address".into());
        }
        let mut streams = Vec::with_capacity(vertex.info.streams.len());
        for &s in &vertex.info.streams {
            let address = draw
                .vertex_streams
                .iter()
                .find(|(i, _)| *i == s)
                .map(|(_, address)| *address)
                .ok_or("stream not bound")?;
            let (b, at) = self.blob(data, address, 1, "vertex")?;
            streams.push((s, self.binding(b, at)));
        }
        let mut vinfo = [0u32; vertex_info::LEN];
        vinfo[vertex_info::OFFSET..vertex_info::OFFSET + 3]
            .copy_from_slice(&view.offset.map(f32::to_bits));
        vinfo[vertex_info::SCALE..vertex_info::SCALE + 3]
            .copy_from_slice(&view.scale.map(f32::to_bits));
        vinfo[vertex_info::SIZE] = (desc.width as f32).to_bits();
        vinfo[vertex_info::SIZE + 1] = (desc.height as f32).to_bits();
        vinfo[vertex_info::WORDS] = vwords;
        vinfo[vertex_info::UB_BASE] = vertex_uniforms.rest / 4;
        for (s, b) in &streams {
            vinfo[vertex_info::STREAM_BASE + *s as usize] = b.rest;
        }
        let mut finfo = [0u32; fragment_info::LEN];
        finfo[fragment_info::WORDS] = fwords;
        finfo[fragment_info::INV_SCALE] = (4.0 / self.scale_q as f32).to_bits();
        finfo[fragment_info::UB_BASE] = fragment_uniforms.rest / 4;
        let sa_len = |c: &Compiled| (c.info.sa_words.max(4) as usize).min(256);
        let vertex_sa = self.upload(&words_bytes(&vertex_sa[..sa_len(&vertex)]))?;
        let fragment_sa = self.upload(&words_bytes(&fragment_sa[..sa_len(&fragment)]))?;
        let vertex_info = self.upload(&words_bytes(&vinfo))?;
        let fragment_info = self.upload(&words_bytes(&finfo))?;
        let indices = self.indices(data)?;
        let q = self.scale_q;
        Ok(Some(Ready {
            pipeline,
            vertex_sa,
            fragment_sa,
            vertex_info,
            fragment_info,
            vertex_uniforms,
            fragment_uniforms,
            streams,
            textures,
            scissor: RECT {
                left: scale_coord(left, q) as i32,
                top: scale_coord(top, q) as i32,
                right: scale_dim(right, q) as i32,
                bottom: scale_dim(bottom, q) as i32,
            },
            indices,
        }))
    }

    fn target(&mut self, desc: ColorSurface, frame: u64) -> Result<Tex, String> {
        let format =
            surface_format(desc.format).ok_or(format!("surface format 0x{:08x}", desc.format))?;
        if let Some(s) = self.surfaces.get_mut(&desc.data)
            && (s.desc.width, s.desc.height, s.desc.format)
                == (desc.width, desc.height, desc.format)
        {
            s.drawn = frame;
            s.desc = desc;
            let tex = s.texture.clone();
            self.hold(tex.clone());
            return Ok(tex);
        }
        let texture = self.target_image(
            format,
            scale_dim(desc.width, self.scale_q),
            scale_dim(desc.height, self.scale_q),
        )?;
        // Now, not at its first draw: the scene may sample it before.
        self.black(&texture);
        self.touched(desc.data, EVERYWHERE);
        self.surfaces.insert(
            desc.data,
            Target {
                desc,
                texture: texture.clone(),
                drawn: frame,
            },
        );
        Ok(texture)
    }

    /// Bind what every pass needs on a list that was just reset.
    fn start_list(&self, list: &ID3D12GraphicsCommandList) {
        // SAFETY: a list being recorded; the heaps and root signature live with the renderer.
        unsafe {
            list.SetDescriptorHeaps(&[Some(self.views.clone()), Some(self.samplers_heap.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetGraphicsRootDescriptorTable(1, self.samplers_heap.GetGPUDescriptorHandleForHeapStart());
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        }
    }

    /// Start a frame: wait for its arena and begin recording.
    fn begin(&mut self, frame: &Frame) -> Result<(), String> {
        // Expired surfaces are let go gradually, oldest first: a whole scene's
        // surfaces share a last-drawn frame (the loading screen after a menu),
        // so they expire together, and dropping them all here — resource
        // releases — stalls this frame (measured 39 ms at song starts).
        let life = surface_life();
        let mut expired: Vec<(u64, u32)> = self
            .surfaces
            .iter()
            .filter(|(_, t)| frame.index.saturating_sub(t.drawn) > life)
            .map(|(&k, t)| (t.drawn, k))
            .collect();
        expired.sort_unstable();
        for (_, k) in expired.into_iter().take(8) {
            self.surfaces.remove(&k);
        }
        self.frame += 1;
        self.bound = None;
        let cx = self.cx.clone();
        let waited = std::time::Instant::now();
        let arena = &mut self.arenas[self.frame % IN_FLIGHT];
        let (done, begun) = arena.reset(&cx, &self.waiter);
        WAITS.0.store(waited.elapsed().as_micros() as u32, Ordering::Relaxed);
        if let (Some(i), Some(f)) = (done, self.completed) {
            f(i);
        }
        begun?;
        self.arena().index = Some(frame.index);
        let list = self.list();
        self.start_list(&list);
        Ok(())
    }

    /// Close the list being recorded and hand it to the GPU; the fence value it signals.
    fn execute(&mut self) -> Result<u64, String> {
        let cx = self.cx.clone();
        let arena = &mut self.arenas[self.frame % IN_FLIGHT];
        if !arena.recording {
            return Err("no command list".into());
        }
        arena.recording = false;
        // SAFETY: the list was reset by this arena and is closed once.
        unsafe { arena.list.Close() }.map_err(err("command list"))?;
        let list: ID3D12CommandList = arena.list.cast().map_err(err("command list"))?;
        self.signalled += 1;
        let value = self.signalled;
        let queue = cx.queue.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the queue is used by this thread alone while the lock is held.
        unsafe {
            queue.ExecuteCommandLists(&[Some(list)]);
            queue.Signal(&cx.fence, value).map_err(err("fence"))?;
        }
        arena.fence = value;
        Ok(value)
    }

    /// Hand the frame's draws to the GPU now, before its present, and report the frame done
    /// when they are. Recording goes on in the arena's second list.
    fn submit_draws(&mut self) -> Result<(), String> {
        let value = self.execute()?;
        let arena = &mut self.arenas[self.frame % IN_FLIGHT];
        if let (Some(index), Some(send)) = (arena.index, &self.done) {
            let _ = send.send((value, index));
            arena.reported = true;
        }
        std::mem::swap(&mut arena.list, &mut arena.spare);
        // SAFETY: the allocator was reset with the frame; the other list was closed.
        unsafe { arena.list.Reset(&arena.allocator, None) }.map_err(err("command list"))?;
        arena.recording = true;
        let list = arena.list.clone();
        self.start_list(&list);
        self.bound = None;
        Ok(())
    }

    /// End the frame's commands, hand them to the GPU, and present if a present was recorded.
    fn submit(&mut self, layer: Option<&mut WindowLayer>) -> Result<(), String> {
        let value = self.execute()?;
        let arena = &self.arenas[self.frame % IN_FLIGHT];
        // Reported here unless the draws went apart and were reported then.
        if let (Some(index), Some(send)) = (arena.index, &self.done)
            && !arena.reported
        {
            let _ = send.send((value, index));
        }
        if std::mem::take(&mut self.pending)
            && let Some(layer) = layer
        {
            layer.present(crate::layer::now_ns())?;
        }
        Ok(())
    }

    /// Render every scene of a frame.
    pub fn render(&mut self, frame: &Frame, store: &dyn Store) -> Outcome {
        let mut outcome = Outcome::default();
        if let Err(e) = self.begin(frame) {
            note(&mut outcome, e);
            return outcome;
        }
        for scene in &frame.scenes {
            if let Err(e) = self.scene(frame, scene, store, &mut outcome) {
                note(&mut outcome, e);
            }
        }
        if let Err(e) = self.submit(None) {
            note(&mut outcome, e);
        }
        outcome
    }

    /// Render every scene of a frame and present `display_address` on `layer`: the draws in
    /// one submission and the present in a second one.
    pub fn render_and_present(
        &mut self,
        frame: &Frame,
        store: &dyn Store,
        display_address: u32,
        layer: &mut WindowLayer,
    ) -> (Outcome, Result<(), String>) {
        let mut outcome = Outcome::default();
        if let Err(e) = self.begin(frame) {
            note(&mut outcome, e.clone());
            return (outcome, Err(e));
        }
        for scene in &frame.scenes {
            if let Err(e) = self.scene(frame, scene, store, &mut outcome) {
                note(&mut outcome, e);
            }
        }
        if let Err(e) = self.submit_draws() {
            note(&mut outcome, e);
        }
        let shown = self.encode_present(display_address, layer);
        let submitted = self.submit(Some(layer));
        (outcome, shown.and(submitted))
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
            union(
                acc,
                [s.left as usize, s.top as usize, s.right as usize, s.bottom as usize],
            )
        })
    }

    fn samples_surface(&mut self, draw: &Draw, surface: u32, store: &dyn Store) -> bool {
        let Some(fp) = &draw.fragment else {
            return false;
        };
        // Cache only: an unparsed program's draws are skipped this frame
        // anyway (see `parsed_or_parse`), so no pass is recorded for it yet.
        let Some(Ok(fs)) = self.programs.get(&fp.hash) else {
            return false;
        };
        fs.sampler_units.iter().any(|&unit| {
            draw.textures
                .iter()
                .any(|(u, t)| *u == unit && t.data == surface)
        })
    }

    /// `count` descriptors of this frame's slice of the shader-visible heap: CPU and GPU handles.
    fn table(&mut self, count: u32) -> Result<(D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_GPU_DESCRIPTOR_HANDLE), String> {
        let size = self.view_size;
        let (cpu, gpu) = {
            // SAFETY: plain queries of a live heap.
            unsafe {
                (
                    self.views.GetCPUDescriptorHandleForHeapStart(),
                    self.views.GetGPUDescriptorHandleForHeapStart(),
                )
            }
        };
        let arena = self.arena();
        let (first, used) = arena.descriptors;
        if used + count > DESCRIPTORS_PER_FRAME {
            return Err("too many draws in one frame for the descriptor heap".into());
        }
        arena.descriptors.1 += count;
        let at = first + used;
        Ok((
            offset(cpu, at, size),
            D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: gpu.ptr + u64::from(at * size),
            },
        ))
    }

    /// Write a draw's views (and its sampler indices) and return the table and the index buffer.
    fn write_table(&mut self, r: &Ready) -> Result<(D3D12_GPU_DESCRIPTOR_HANDLE, u64), String> {
        let device = self.cx.device.clone();
        let size = self.view_size;
        let (cpu, gpu) = self.table(TABLE)?;
        // SAFETY: descriptor writes into this frame's slice, which the GPU is not reading.
        unsafe {
            device.CopyDescriptorsSimple(
                TABLE,
                cpu,
                self.nulls.GetCPUDescriptorHandleForHeapStart(),
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            );
            let raw = |slot: u32, b: &Buf, at: usize| {
                device.CreateShaderResourceView(
                    &b.resource,
                    Some(&raw_view(at, b.size)),
                    offset(cpu, slot, size),
                );
            };
            raw(0, &r.vertex_sa.0, r.vertex_sa.1);
            raw(1, &r.vertex_info.0, r.vertex_info.1);
            raw(2, &r.vertex_uniforms.buffer, r.vertex_uniforms.offset);
            raw(FRAGMENT_BINDINGS, &r.fragment_sa.0, r.fragment_sa.1);
            raw(FRAGMENT_BINDINGS + 1, &r.fragment_info.0, r.fragment_info.1);
            raw(
                FRAGMENT_BINDINGS + 2,
                &r.fragment_uniforms.buffer,
                r.fragment_uniforms.offset,
            );
            for (s, b) in &r.streams {
                raw(STREAM_BINDINGS + s, &b.buffer, b.offset);
            }
            for (unit, t, _) in &r.textures {
                device.CopyDescriptorsSimple(
                    1,
                    offset(cpu, TEXTURE_BINDINGS + unit, size),
                    Image::cpu(&t.srv),
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
        }
        let mut indices = [0u32; SAMPLER_SLOTS];
        for (unit, _, slot) in &r.textures {
            indices[(SAMPLER_BINDINGS + unit) as usize] = *slot;
        }
        let (b, at) = self.upload(&words_bytes(&indices))?;
        Ok((gpu, b.gpu + at as u64))
    }

    fn encode_pass(
        &mut self,
        target: &Image,
        depth: Option<&Image>,
        first: bool,
        batch: &[Ready],
    ) -> Result<(), String> {
        let list = self.list();
        // Everything the batch samples is read by shaders, the target is drawn to.
        let mut barriers = Vec::new();
        for r in batch {
            for (_, t, _) in &r.textures {
                want(&mut barriers, t, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
            }
        }
        want(&mut barriers, target, D3D12_RESOURCE_STATE_RENDER_TARGET);
        barrier(&list, &barriers);
        let mut tables = Vec::with_capacity(batch.len());
        for r in batch {
            tables.push(self.write_table(r)?);
        }
        let rtv = Image::cpu(&target.rtv);
        let dsv = depth.map(|d| Image::cpu(&d.dsv));
        // SAFETY: a list being recorded; everything bound is held by the arena.
        unsafe {
            if first && let Some(dsv) = dsv {
                // The background depth is 1.
                list.ClearDepthStencilView(dsv, D3D12_CLEAR_FLAG_DEPTH, 1.0, 0, None);
            }
            list.OMSetRenderTargets(1, Some(&rtv), false, dsv.as_ref().map(|d| d as *const _));
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: target.width as f32,
                Height: target.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            for (r, (table, samplers)) in batch.iter().zip(tables) {
                if self.bound.as_ref() != Some(&r.pipeline) {
                    list.SetPipelineState(&r.pipeline);
                    self.bound = Some(r.pipeline.clone());
                }
                list.RSSetScissorRects(&[r.scissor]);
                list.SetGraphicsRootDescriptorTable(0, table);
                list.SetGraphicsRootShaderResourceView(2, samplers);
                let (b, at, format, count, bytes) = &r.indices;
                if *count != 0 {
                    list.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW {
                        BufferLocation: b.gpu + *at as u64,
                        SizeInBytes: *bytes as u32,
                        Format: *format,
                    }));
                    list.DrawIndexedInstanced(*count as u32, 1, 0, 0, 0);
                }
            }
        }
        // Buffers of the batch stay alive with the arena's chunks; textures were held when bound.
        Ok(())
    }

    fn scene(
        &mut self,
        frame: &Frame,
        scene: &Scene,
        store: &dyn Store,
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
        let target = self.target(desc, frame.index)?;
        let depth = if scene.depth.is_some() {
            let key = (
                scale_dim(desc.width, self.scale_q),
                scale_dim(desc.height, self.scale_q),
            );
            let texture = match self.depths.get(&key) {
                Some(d) => {
                    let d = d.clone();
                    self.hold(d.clone());
                    d
                }
                None => {
                    let d = self.image(
                        DEPTH_FORMAT,
                        key.0,
                        key.1,
                        D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL | D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE,
                        false,
                        D3D12_RESOURCE_STATE_DEPTH_WRITE,
                    )?;
                    self.depths.insert(key, d.clone());
                    d
                }
            };
            Some(texture)
        } else {
            None
        };
        let mut copied = HashMap::new();
        let mut batch = Vec::new();
        let mut first = true;
        for draw in &scene.draws {
            // A draw that samples the surface being drawn to, after earlier draws wrote to it:
            // the pass so far goes first, so the copy in `bound` has those writes.
            if !batch.is_empty() && self.samples_surface(draw, desc.data, store) {
                if let Some(rect) = Self::reach(&batch) {
                    self.touched(desc.data, rect);
                }
                self.encode_pass(&target, depth.as_deref(), first, &batch)?;
                first = false;
                batch.clear();
                copied.clear();
            }
            let data = Data {
                draw,
                store,
            };
            match self.ready(&data, scene, &mut copied, outcome) {
                Ok(r) => {
                    outcome.draws += 1;
                    batch.extend(r);
                }
                Err(e) => note(outcome, e),
            }
            if draw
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
            self.encode_pass(&target, depth.as_deref(), first, &batch)?;
        }
        Ok(())
    }

    /// The surfaces there are.
    pub fn surfaces(&self) -> Vec<u32> {
        self.surfaces.keys().copied().collect()
    }

    /// Run `record` on a one-off list and wait for the GPU to finish it.
    fn one_off(&mut self, record: impl FnOnce(&ID3D12GraphicsCommandList)) -> Result<(), String> {
        let cx = self.cx.clone();
        // SAFETY: a one-off allocator and list, waited for before returning.
        unsafe {
            let allocator: ID3D12CommandAllocator = cx
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .map_err(err("command allocator"))?;
            let list: ID3D12GraphicsCommandList = cx
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .map_err(err("command list"))?;
            record(&list);
            list.Close().map_err(err("command list"))?;
            self.signalled += 1;
            let value = self.signalled;
            {
                let queue = cx.queue.lock().unwrap_or_else(|e| e.into_inner());
                queue.ExecuteCommandLists(&[Some(list.cast().map_err(err("command list"))?)]);
                queue.Signal(&cx.fence, value).map_err(err("fence"))?;
            }
            self.waiter.wait(&cx, value, INFINITE);
        }
        Ok(())
    }

    /// A surface's visible part as 8-bit RGB: width, height, rows. Waits for the GPU.
    pub fn read(&mut self, address: u32) -> Result<(u32, u32, Vec<u8>), String> {
        let s = self.surfaces.get(&address).ok_or("no surface")?;
        let texture = s.texture.clone();
        let half = divax_engine::stream::is_half_surface(s.desc.format);
        let (w, h) = (texture.width, texture.height);
        self.finish();
        let cx = self.cx.clone();
        // SAFETY: a plain query of a live resource.
        let desc = unsafe { texture.resource.GetDesc() };
        let mut layout = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut total = 0u64;
        // SAFETY: one subresource, one output each.
        unsafe {
            cx.device
                .GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut layout), None, None, Some(&mut total));
        }
        let out = buffer(&cx, total as usize, D3D12_HEAP_TYPE_READBACK)?;
        let before = texture.state.replace(D3D12_RESOURCE_STATE_COPY_SOURCE);
        self.one_off(|list| {
            // SAFETY: a list being recorded; both resources live until the GPU is done.
            unsafe {
                if before != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    list.ResourceBarrier(&[transition(&texture.resource, before, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                }
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&out.resource),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: layout,
                    },
                };
                let src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&texture.resource),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            }
        })?;
        let pitch = layout.Footprint.RowPitch as usize;
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h as usize {
            // SAFETY: the GPU is done writing the whole buffer; each row lies inside it.
            let row = unsafe {
                std::slice::from_raw_parts(out.data.add(y * pitch), w as usize * if half { 8 } else { 4 })
            };
            if half {
                for p in row.as_chunks::<8>().0 {
                    for c in 0..3 {
                        let v = texture::half(u16::from_le_bytes([p[2 * c], p[2 * c + 1]]));
                        rgb.push((v.clamp(0.0, 1.0) * 255.0).round() as u8);
                    }
                }
            } else {
                for p in row.as_chunks::<4>().0 {
                    rgb.extend_from_slice(&p[..3]);
                }
            }
        }
        Ok((w, h, rgb))
    }

    fn show_pipeline(&mut self, format: DXGI_FORMAT) -> Result<ID3D12PipelineState, String> {
        if let Some(p) = self.show.get(&format.0) {
            return Ok(p.clone());
        }
        let vertex = self.compile(&wgsl::show_shader(), "vshow", naga::ShaderStage::Vertex)?;
        let fragment = self.compile(&wgsl::show_shader(), "fshow", naga::ShaderStage::Fragment)?;
        let p = self.build(
            (&vertex, &fragment),
            format,
            None,
            Raster { cull: 0, depth: None },
        )?;
        self.show.insert(format.0, p.clone());
        Ok(p)
    }

    /// Record drawing surface `address` into the window's next back buffer, its shape kept.
    fn encode_present(&mut self, address: u32, layer: &mut WindowLayer) -> Result<(), String> {
        let cx = self.cx.clone();
        let s = self.surfaces.get(&address).ok_or("no surface")?;
        let (texture, w, h) = (
            s.texture.clone(),
            f64::from(s.desc.width),
            f64::from(s.desc.height),
        );
        // A new size: the back buffers are made again, once nothing uses them.
        if layer.needs_resize() {
            self.idle();
        }
        let Some(sc) = layer.ensure(&cx)? else {
            return Ok(());
        };
        let (chain, waitable, ww, wh) = (sc.chain.clone(), sc.waitable, sc.width, sc.height);
        // The swapchain takes another frame (at most one queued).
        let waited = std::time::Instant::now();
        // SAFETY: the swapchain's own waitable object.
        let free = unsafe { WaitForSingleObject(waitable, 1000) }.0 == 0;
        WAITS.1.store(waited.elapsed().as_micros() as u32, Ordering::Relaxed);
        if !free {
            return Ok(());
        }
        // SAFETY: plain queries of a live swapchain.
        let back: ID3D12Resource = unsafe {
            let index = chain.GetCurrentBackBufferIndex();
            chain.GetBuffer(index).map_err(err("back buffer"))?
        };
        let pipeline = self.show_pipeline(DXGI_FORMAT_B8G8R8A8_UNORM)?;
        self.hold(texture.clone());
        let list = self.list();
        let mut barriers = Vec::new();
        want(&mut barriers, &texture, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
        barriers.push(transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET));
        let (cpu, table) = self.table(TABLE)?;
        let indices = [0u32; 2];
        let (b, at) = self.upload(&words_bytes(&indices))?;
        // SAFETY: a list being recorded; the back buffer belongs to the swapchain, which stays
        // until the GPU is idle; the texture is held by the arena.
        unsafe {
            cx.device.CopyDescriptorsSimple(
                TABLE,
                cpu,
                self.nulls.GetCPUDescriptorHandleForHeapStart(),
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            );
            cx.device.CopyDescriptorsSimple(
                1,
                cpu,
                Image::cpu(&texture.srv),
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            );
            let rtv = self.back_rtv.GetCPUDescriptorHandleForHeapStart();
            cx.device.CreateRenderTargetView(&back, None, rtv);
            list.ResourceBarrier(&barriers);
            list.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0], None);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            let (ww, wh) = (f64::from(ww), f64::from(wh));
            // The game picture always fills the output surface.
            let (x, y, fw, fh) = (0.0, 0.0, ww, wh);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: x as f32,
                TopLeftY: y as f32,
                Width: fw as f32,
                Height: fh as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            list.RSSetScissorRects(&[RECT {
                left: 0,
                top: 0,
                right: ww as i32,
                bottom: wh as i32,
            }]);
            list.SetPipelineState(&pipeline);
            self.bound = Some(pipeline);
            list.SetGraphicsRootDescriptorTable(0, table);
            list.SetGraphicsRootShaderResourceView(2, b.gpu + at as u64);
            list.DrawInstanced(3, 1, 0, 0);
            list.ResourceBarrier(&[transition(&back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT)]);
        }
        self.pending = true;
        Ok(())
    }

    pub fn set_overlay(&mut self, _overlay: Option<std::sync::Arc<divax_engine::Overlay>>) {}

    /// Show surface `address` in a window, its shape kept (a frame of its own).
    pub fn present(&mut self, address: u32, layer: &mut WindowLayer) -> Result<(), String> {
        let frame = Frame {
            index: self.arenas[self.frame % IN_FLIGHT].index.unwrap_or(0),
            ..Frame::default()
        };
        self.begin(&frame)?;
        let shown = self.encode_present(address, layer);
        let submitted = self.submit(Some(layer));
        shown.and(submitted)
    }

    /// Wait until the GPU has done everything asked so far, releasing what frames held.
    fn idle(&mut self) {
        let cx = self.cx.clone();
        for i in 0..IN_FLIGHT {
            // The arena being recorded keeps what it holds.
            if i == self.frame % IN_FLIGHT && self.arenas[i].recording {
                if self.arenas[i].fence != 0 {
                    self.waiter.wait(&cx, self.arenas[i].fence, INFINITE);
                }
                continue;
            }
            if let Some(index) = self.arenas[i].wait(&cx, &self.waiter)
                && let Some(f) = self.completed
            {
                f(index);
            }
        }
    }

    /// Wait until the GPU has done everything asked so far.
    pub fn finish(&mut self) {
        self.idle();
    }

    /// Drop every surface, as if nothing had been drawn.
    pub fn forget_surfaces(&mut self) {
        self.surfaces.clear();
    }

    /// Texture units a fragment program may use; for tools.
    pub fn max_units() -> u32 {
        MAX_UNITS
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let cx = self.cx.clone();
        self.waiter.wait(&cx, self.signalled, 5000);
        divax_engine::shader_cache::flush_writes();
        for a in &mut self.arenas {
            a.held.clear();
        }
    }
}

/// DXBC for `entry` of the WGSL `source`: from `dxbc_dir`, else translated, compiled and saved.
fn compile_dxbc(
    dxbc_dir: Option<&std::path::Path>,
    source: &str,
    entry: &str,
    stage: naga::ShaderStage,
) -> Result<Vec<u8>, String> {
    let (hlsl, name) = crate::hlsl::translate(source, entry, stage)?;
    let profile = match stage {
        naga::ShaderStage::Vertex => "vs_5_1",
        _ => "ps_5_1",
    };
    let key = divax_engine::hash64(format!("{profile}\n{name}\n{hlsl}").as_bytes());
    if let Some(dir) = std::env::var_os("DIVAX_DUMP_HLSL") {
        let dir = std::path::PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(format!("{key:016x}.hlsl")), &hlsl);
    }
    // For debugging a shader: a hand-edited `<key>.hlsl` in DIVAX_HLSL_OVERRIDE replaces it
    // (and is not cached).
    if let Some(edited) = std::env::var_os("DIVAX_HLSL_OVERRIDE").and_then(|d| {
        std::fs::read_to_string(std::path::Path::new(&d).join(format!("{key:016x}.hlsl"))).ok()
    }) {
        return crate::compile::compile(&edited, &name, profile);
    }
    let file = dxbc_dir.map(|d| d.join(format!("{key:016x}.dxbc")));
    if let Some(code) = file.as_ref().and_then(|f| std::fs::read(f).ok()) {
        return Ok(code);
    }
    // A miss recompiles with FXC here: free on a desktop, a visible hitch on Xbox
    // One's Jaguar cores, where the cache is seeded from the package instead.
    // Report the first misses so an incomplete embedded cache is obvious in logs.
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static MISSES: AtomicU64 = AtomicU64::new(0);
        let n = MISSES.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 20 {
            let msg = format!("shader cache miss {key:016x} ({profile}): compiling at runtime");
            eprintln!("[d3d12] {msg}");
            #[cfg(target_vendor = "uwp")]
            divax_xbone::log::line(&format!("[xbone] {msg}"));
        }
    }
    let code = crate::compile::compile(&hlsl, &name, profile)?;
    if let Some(file) = file {
        let code = code.clone();
        divax_engine::shader_cache::write_later(move || {
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let partial = file.with_extension("part");
            if std::fs::write(&partial, code).is_ok() {
                let _ = std::fs::rename(partial, file);
            }
        });
    }
    Ok(code)
}
