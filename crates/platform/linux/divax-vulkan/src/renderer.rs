//! The renderer: the Metal renderer's rules (`divax-metal`), on Vulkan 1.3.
//!
//! - One command buffer per frame, up to three frames in flight; each frame has an [`Arena`]
//!   (host-visible buffer chunks, descriptor pools, a fence) reused once the GPU is done.
//! - Draws read every buffer as storage (see [`divax_engine::wgsl`]), so there is no vertex
//!   input state, and render with dynamic rendering: no render passes or framebuffers.
//! - Images stay in the `GENERAL` layout; a full memory barrier separates passes, copies and
//!   clears. Simple, and correct on every driver.
//! - Resources a frame's commands use are held by its arena until its fence signals, so caches
//!   may drop them at any time.

use crate::context::{self, Context};
use crate::layer::{WindowLayer, color_range, monotonic_ns};
use crate::shader;
use ash::vk;
use divax_engine::gxp::{Category, Kind, Program};
use divax_engine::raster::{Store, secondary_attributes, surface_life};
/// `dim` texels at render scale `scale`.
fn scaled(dim: u32, scale: f32) -> u32 {
    ((dim as f32 * scale).round() as u32).max(1)
}

/// A coordinate at render scale `scale`.
fn scaled_at(coord: u32, scale: f32) -> u32 {
    (coord as f32 * scale) as u32
}
use divax_engine::shader_cache::{ShaderCache, Variant};
use divax_engine::stream::{Blend, ColorSurface, Draw, Frame, Scene, Texture, VertexProgram};
use divax_engine::texture;
use divax_engine::usse::exec::Code;
use divax_engine::wgsl::{
    self, FRAGMENT_BINDINGS, Function, MAX_UNITS, SAMPLER_BINDINGS, STREAM_BINDINGS,
    TEXTURE_BINDINGS, fragment_info, vertex_info,
};
use std::any::Any;
use crate::fast::{HashMap, HashSet};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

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

fn vkerr(what: &str) -> impl Fn(vk::Result) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// A GPU image and its view. Destroyed when the last holder lets go.
struct Image {
    image: vk::Image,
    memory: crate::heap::Allocation,
    view: vk::ImageView,
    format: vk::Format,
    width: u32,
    height: u32,
    aspect: vk::ImageAspectFlags,
    layers: u32,
    layout: std::cell::Cell<vk::ImageLayout>,
    /// False for a decoder-owned image (Vulkan video decode): only the view is ours.
    owned: bool,
}

impl Drop for Image {
    fn drop(&mut self) {
        if let Ok(cx) = context::get() {
            // SAFETY: no command that uses it is pending (arenas hold images until their fence).
            unsafe {
                cx.device.destroy_image_view(self.view, None);
                if self.owned {
                    cx.device.destroy_image(self.image, None);
                }
            }
            if self.owned {
                crate::heap::free(cx, self.memory);
            }
        }
    }
}

type Tex = Rc<Image>;

/// A host-visible buffer, mapped for its whole life.
struct Buffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    data: *mut u8,
    size: usize,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if let Ok(cx) = context::get() {
            // SAFETY: as for `Image`.
            unsafe {
                cx.device.destroy_buffer(self.buffer, None);
                cx.device.free_memory(self.memory, None);
            }
        }
    }
}

type Buf = Rc<Buffer>;

/// The rectangles of the overlay that show.
type Rects = Arc<Vec<[u32; 4]>>;
/// The timeline semaphore frames signal when done, its last value, and who is told.
type Done = (vk::Semaphore, u64, std::sync::mpsc::Sender<(u64, u64)>);

/// `len` bytes of host memory at `pointer` (aligned as the device needs) as a GPU buffer, with
/// no copy (`VK_EXT_external_memory_host`). The memory stays the caller's.
fn imported(cx: &Context, pointer: *mut u8, len: usize) -> Result<Buf, String> {
    let (host, _) = cx.host_memory.as_ref().ok_or("no host-memory import")?;
    let kind = vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT;
    let usage = vk::BufferUsageFlags::STORAGE_BUFFER
        | vk::BufferUsageFlags::INDEX_BUFFER
        | vk::BufferUsageFlags::TRANSFER_SRC;
    // SAFETY: plain object creation over memory that outlives the buffer (the guest space lives
    // for the whole run); on failure what was made is destroyed.
    unsafe {
        let mut external = vk::ExternalMemoryBufferCreateInfo::default().handle_types(kind);
        let buffer = cx
            .device
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(len as u64)
                    .usage(usage)
                    .push_next(&mut external),
                None,
            )
            .map_err(vkerr("imported buffer"))?;
        let needs = cx.device.get_buffer_memory_requirements(buffer);
        let mut props = vk::MemoryHostPointerPropertiesEXT::default();
        let found = (host.fp().get_memory_host_pointer_properties_ext)(
            cx.device.handle(),
            kind,
            pointer.cast(),
            &mut props,
        );
        let bits = needs.memory_type_bits & props.memory_type_bits;
        let memory_type = (found == vk::Result::SUCCESS)
            .then(|| {
                cx.memory_type(bits, vk::MemoryPropertyFlags::HOST_COHERENT)
                    .or_else(|| cx.memory_type(bits, vk::MemoryPropertyFlags::empty()))
            })
            .flatten();
        let Some(memory_type) = memory_type else {
            cx.device.destroy_buffer(buffer, None);
            return Err(format!("host memory cannot be imported ({found:?})"));
        };
        let mut import = vk::ImportMemoryHostPointerInfoEXT::default()
            .handle_type(kind)
            .host_pointer(pointer.cast());
        let memory = match cx.device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(len as u64)
                .memory_type_index(memory_type)
                .push_next(&mut import),
            None,
        ) {
            Ok(m) => m,
            Err(e) => {
                cx.device.destroy_buffer(buffer, None);
                return Err(format!("host memory import: {e}"));
            }
        };
        if let Err(e) = cx.device.bind_buffer_memory(buffer, memory, 0) {
            cx.device.destroy_buffer(buffer, None);
            cx.device.free_memory(memory, None);
            return Err(format!("host memory import: {e}"));
        }
        Ok(Rc::new(Buffer {
            buffer,
            memory,
            data: pointer,
            size: len,
        }))
    }
}

/// Guest memory is imported in windows of this size, one every [`GUEST_STEP`] bytes: they
/// overlap, so whatever starts in a window has at least `GUEST_STEP` bytes after it in the same
/// buffer. Only windows draws read from are imported (and so pinned), not the 4 GiB space.
const GUEST_WINDOW: usize = 64 << 20;
const GUEST_STEP: usize = 32 << 20;
/// The guest space's base alignment (`divax_rt::memory::BASE_ALIGN`).
const GUEST_ALIGN: usize = 16384;

/// The game's memory, read by the GPU in place (direct mode): no frame data is copied.
pub struct GuestView {
    base: *mut u8,
    size: usize,
    /// A texture's contents' version at (address, size, frame): equal while unchanged.
    version: fn(u32, u32, u64) -> u64,
    /// Imported windows by index (`None`: the import failed, not tried again).
    windows: std::cell::RefCell<HashMap<usize, Option<Buf>>>,
}

impl GuestView {
    /// The buffer holding `[address, address + size)`, and the address's offset in it.
    fn window(&self, cx: &Context, address: u32, size: u32) -> Result<(Buf, usize), String> {
        let (address, size) = (address as usize, size as usize);
        if address + size > self.size || size > GUEST_STEP {
            return Err("outside the game's memory".into());
        }
        let index = address / GUEST_STEP;
        let start = index * GUEST_STEP;
        let mut windows = self.windows.borrow_mut();
        let entry = windows.entry(index).or_insert_with(|| {
            let len = GUEST_WINDOW.min(self.size - start);
            // SAFETY: inside the guest block.
            match imported(cx, unsafe { self.base.add(start) }, len) {
                Ok(b) => Some(b),
                Err(e) => {
                    eprintln!("[vulkan] guest memory at 0x{start:08x}: {e}");
                    None
                }
            }
        });
        let b = entry.clone().ok_or("guest memory not imported")?;
        if address - start + size > b.size {
            return Err("outside the imported window".into());
        }
        Ok((b, address - start))
    }

    /// `size` bytes at `address`, copied.
    fn bytes(&self, address: u32, size: u32) -> Option<Vec<u8>> {
        let end = address as usize + size as usize;
        // SAFETY: inside the guest block, which lives for the whole run.
        (end <= self.size).then(|| unsafe {
            std::slice::from_raw_parts(self.base.add(address as usize), size as usize).to_vec()
        })
    }
}

fn buffer(cx: &Context, size: usize) -> Result<Buf, String> {
    let usage = vk::BufferUsageFlags::STORAGE_BUFFER
        | vk::BufferUsageFlags::UNIFORM_BUFFER
        | vk::BufferUsageFlags::INDEX_BUFFER
        | vk::BufferUsageFlags::TRANSFER_SRC
        | vk::BufferUsageFlags::TRANSFER_DST;
    // SAFETY: plain object creation; on failure what was made is destroyed.
    unsafe {
        let buffer = cx
            .device
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size as u64)
                    .usage(usage),
                None,
            )
            .map_err(vkerr("buffer"))?;
        let needs = cx.device.get_buffer_memory_requirements(buffer);
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let kind = if cx.vendor == context::GpuVendor::Intel && cx.rebar_or_uma {
            // Intel shared L3 LLC UMA: prefer write-combined (non-cached) host-visible memory for
            // streaming staging/arena buffers so CPU linear writes bypass cache pollution/snooping.
            cx.memory_type_without(
                needs.memory_type_bits,
                host | vk::MemoryPropertyFlags::DEVICE_LOCAL,
                vk::MemoryPropertyFlags::HOST_CACHED,
            )
            .or_else(|| {
                cx.memory_type(
                    needs.memory_type_bits,
                    host | vk::MemoryPropertyFlags::DEVICE_LOCAL,
                )
            })
            .or_else(|| cx.memory_type(needs.memory_type_bits, host))
        } else if cx.rebar_or_uma {
            cx.memory_type(needs.memory_type_bits, host | vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|| cx.memory_type(needs.memory_type_bits, host))
        } else {
            cx.memory_type(needs.memory_type_bits, host | vk::MemoryPropertyFlags::HOST_CACHED)
                .or_else(|| cx.memory_type(needs.memory_type_bits, host))
        };
        let Some(kind) = kind else {
            cx.device.destroy_buffer(buffer, None);
            return Err("no host-visible GPU memory".into());
        };
        let memory = match cx.device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(kind),
            None,
        ) {
            Ok(m) => m,
            Err(e) => {
                cx.device.destroy_buffer(buffer, None);
                return Err(format!("cannot allocate GPU memory: {e}"));
            }
        };
        let mapped = cx
            .device
            .bind_buffer_memory(buffer, memory, 0)
            .and_then(|()| {
                cx.device
                    .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
            });
        match mapped {
            Ok(p) => Ok(Rc::new(Buffer {
                buffer,
                memory,
                data: p.cast(),
                size,
            })),
            Err(e) => {
                cx.device.destroy_buffer(buffer, None);
                cx.device.free_memory(memory, None);
                Err(format!("GPU memory: {e}"))
            }
        }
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
    module: vk::ShaderModule,
    info: Function,
}

/// A decoded texture chain: the top level's format and pixels, then lower mips.
type DecodedTex = (vk::Format, Vec<u8>, Vec<(Texture, Vec<u8>)>);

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

#[derive(Clone, PartialEq, Eq, Hash)]
struct PipelineKey {
    vertex: VertexKey,
    fragment: (u64, u32),
    blend: Option<[u8; 7]>,
    format: u32,
    depth: bool,
    /// Without dynamic state ([`Context::dynamic`]): the draw's state, baked in.
    fixed: Option<Fixed>,
}

/// What Vulkan 1.3 sets per draw (cull mode; depth test, compare and write) and older devices
/// bake into the pipeline.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Fixed {
    cull: u32,
    depth: Option<(u32, bool)>,
}

impl Fixed {
    /// As the shader cache keeps it ([`Variant::fixed`]).
    fn words(self) -> [u32; 3] {
        match self.depth {
            Some((func, write)) => [self.cull, func, u32::from(write)],
            None => [self.cull, u32::MAX, 0],
        }
    }

    fn from_words([cull, func, write]: [u32; 3]) -> Self {
        Fixed {
            cull,
            depth: (func != u32::MAX).then_some((func, write != 0)),
        }
    }
}

/// Where a draw's pipeline came from, to make its fixed-state twins from.
struct Source {
    key: PipelineKey,
    /// The variant, recorded with each draw state it is built for.
    variant: Variant,
    vertex: Rc<Compiled>,
    fragment: Rc<Compiled>,
    blend: Option<Blend>,
}

/// A render pass's shape: colour format, its layout and load op, and the depth attachment's
/// load and store ops (render passes are only used without dynamic rendering).
type PassKey = (vk::Format, vk::ImageLayout, vk::AttachmentLoadOp, Option<(vk::AttachmentLoadOp, vk::AttachmentStoreOp)>);

/// A framebuffer made for one frame's pass, destroyed once the GPU is done with the frame.
struct Framebuffer(vk::Framebuffer);

impl Drop for Framebuffer {
    fn drop(&mut self) {
        if let Ok(cx) = context::get() {
            // SAFETY: held by the arena until its commands completed.
            unsafe { cx.device.destroy_framebuffer(self.0, None) };
        }
    }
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

/// Add `rect` to the rectangles in `list`, merged with those it overlaps: separate places
/// drawn (a scene in one corner, a blur's step in another) stay separate, so a copy of them
/// copies those alone and not the box around all of them. Past eight, they become one.
fn add_rect(list: &mut Vec<Rect>, rect: Rect) {
    let overlaps = |a: &Rect, b: &Rect| a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3];
    let mut r = rect;
    while let Some(i) = list.iter().position(|o| overlaps(o, &r)) {
        let o = list.swap_remove(i);
        r = [r[0].min(o[0]), r[1].min(o[1]), r[2].max(o[2]), r[3].max(o[3])];
    }
    list.push(r);
    if list.len() > 8 {
        let all = list.iter().fold(None, |acc, r| union(acc, *r));
        list.clear();
        list.extend(all);
    }
}

/// A colour surface.
struct Target {
    desc: ColorSurface,
    texture: Tex,
    drawn: u64,
}

const CHUNK: usize = 8 << 20;
/// Frames the CPU may be ahead of the GPU.
const IN_FLIGHT: usize = 3;

/// The last frame's waits in µs: for the GPU to finish the frame whose resources this one
/// reuses, and for a swapchain image. See [`last_waits`].
static WAITS: (std::sync::atomic::AtomicU32, std::sync::atomic::AtomicU32) =
    (std::sync::atomic::AtomicU32::new(0), std::sync::atomic::AtomicU32::new(0));

/// The last frame's waits in ms: for the GPU (a frame in flight), and for a swapchain image.
pub fn last_waits() -> (f32, f32) {
    let ms = |a: &std::sync::atomic::AtomicU32| a.load(std::sync::atomic::Ordering::Relaxed) as f32 / 1000.0;
    (ms(&WAITS.0), ms(&WAITS.1))
}
/// The last finished frame's GPU time (ns), render passes and surface pixels copied, and the
/// counts for the frame being recorded. See [`frame_stats`].
static GPU_NS: AtomicU64 = AtomicU64::new(0);
/// The draw count `Arena::time_pass` is given for the present.
const PRESENT_PASS: usize = usize::MAX;
/// … for a copy of a surface, and for a texture's upload.
const COPY_PASS: usize = usize::MAX - 1;
const UPLOAD_PASS: usize = usize::MAX - 2;
static PASSES: (AtomicU32, AtomicU32) = (AtomicU32::new(0), AtomicU32::new(0));
static COPIED: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
/// Nanoseconds per timestamp tick, as `f32` bits; 0 when the queue has no timestamps.
static TICK: AtomicU32 = AtomicU32::new(0);

/// The last frame's GPU time in ms (when measured), its render passes, and the pixels of
/// surfaces it copied to sample them while drawing to them.
pub fn frame_stats() -> (Option<f32>, u32, u64) {
    let ns = GPU_NS.load(Ordering::Relaxed);
    (
        (ns > 0).then(|| ns as f32 / 1e6),
        PASSES.1.load(Ordering::Relaxed),
        COPIED.1.load(Ordering::Relaxed),
    )
}

/// Passes a frame times with `DIVAX_LOG_PASSES`.
const TIMED_PASSES: usize = 32;
/// Indexed draws a frame times with `DIVAX_LOG_DRAWS`.
const TIMED_DRAWS: usize = 128;

/// One timed draw: where it is (pass, position in the pass), what it draws, and its shader.
struct DrawLog {
    pass: usize,
    count: u32,
    fragment: u64,
    wgsl: u64,
    scissor: [u32; 4],
}

/// Surface copies drawn (`Renderer::blit`) rather than made with `vkCmdCopyImage`;
/// `DIVAX_BLIT_COPIES=0` copies.
fn blit_copies() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_BLIT_COPIES").is_none_or(|v| v != "0"))
}

/// Attach the depth buffer only to passes whose draws test depth (`DIVAX_SKIP_DEPTH=0` always
/// attaches it, as before).
fn depth_skip() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_SKIP_DEPTH").is_none_or(|v| v != "0"))
}

/// Time each indexed draw (`DIVAX_LOG_DRAWS=1`): every two seconds, the slowest of them.
fn log_draws() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_LOG_DRAWS").is_some_and(|v| v != "0"))
}

/// `VK_IMAGE_LAYOUT_ATTACHMENT_FEEDBACK_LOOP_OPTIMAL_EXT` (ash 0.38 does not name it).
const FEEDBACK_LAYOUT: vk::ImageLayout = vk::ImageLayout::from_raw(1_000_339_000);

/// Sample the surface a pass draws to in the pass itself, instead of ending the pass and
/// copying the surface between draws. Opt-in (`DIVAX_FEEDBACK_LOOP=1`): the copy semantics
/// ("the surface as the scene began") are what the console's engines expect, and the feedback
/// layout makes Intel give up the lossless colour compression the layouts win back.
fn feedback_loops() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_FEEDBACK_LOOP").is_some_and(|v| v != "0"))
}

/// Keep swizzled block-compressed textures compressed (`DIVAX_BC_SWIZZLED=0` expands them to
/// RGBA8, as before).
fn bc_swizzled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_BC_SWIZZLED").is_none_or(|v| v != "0"))
}

/// With `DIVAX_TEXTURE_STATS=1`: uploads by format and whether they stayed compressed, printed
/// every sixty-four uploads.
fn count_texture(base: u32, compressed: bool, bytes: u32) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("DIVAX_TEXTURE_STATS").is_some_and(|v| v != "0")) {
        return;
    }
    static STATS: std::sync::Mutex<std::collections::BTreeMap<(u32, bool), (u64, u64)>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let mut stats = STATS.lock().unwrap_or_else(|e| e.into_inner());
    let entry = stats.entry((base, compressed)).or_default();
    entry.0 += 1;
    entry.1 += u64::from(bytes);
    let total: u64 = stats.values().map(|e| e.0).sum();
    if total.is_multiple_of(64) {
        let list: Vec<String> = stats
            .iter()
            .map(|(&(b, c), &(n, at))| {
                format!("0x{b:02x}{}: {n} × {:.1} MB", if c { " bc" } else { "" }, at as f64 / 1e6)
            })
            .collect();
        eprintln!("[texture] {} uploads: {}", total, list.join(", "));
    }
}

fn log_passes() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_LOG_PASSES").is_some_and(|v| v != "0"))
}

/// Use specialized Vulkan image layouts (`COLOR_ATTACHMENT_OPTIMAL`,
/// `DEPTH_STENCIL_ATTACHMENT_OPTIMAL`, `SHADER_READ_ONLY_OPTIMAL`) so Intel Gen9.5+ enables
/// lossless CCS_E colour compression and HiZ; `DIVAX_GENERAL_LAYOUT=1` falls back to `GENERAL`.
fn optimal_layouts() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_GENERAL_LAYOUT").is_none_or(|v| v == "0"))
}

const CACHED_TEXTURES: usize = 1024;
/// Descriptor sets per pool; a frame takes another pool when one runs out.
const SETS_PER_POOL: u32 = 2048;
/// The bytes a dynamic binding of a draw's set covers: the most a draw's attribute words
/// (256) take, which also covers its `info` words.
const DYNAMIC_RANGE: u64 = 1024;
/// The draw set's bindings with dynamic offsets, in binding order: what each draw uploads anew
/// (attribute words and `info`), so draws that differ only in those share a set.
const DYNAMIC_BINDINGS: [u32; 6] = [
    0,
    1,
    wgsl::VERTEX_UNIFORM_SA,
    FRAGMENT_BINDINGS,
    FRAGMENT_BINDINGS + 1,
    wgsl::FRAGMENT_UNIFORM_SA,
];

const DEPTH_FORMAT: vk::Format = vk::Format::D32_SFLOAT;

/// Blobs that come back frame after frame (a model's vertices and indices), kept in GPU memory
/// across frames, so they are copied once and not every frame. A blob is kept the second
/// frame in a row it is drawn from; one drawn once (a frame's uniforms) stays in the frame's
/// arena. Past [`KEPT_BYTES`] everything is let go and kept anew: frames still in flight hold
/// the old chunks until the GPU is done with them.
#[derive(Default)]
struct Kept {
    chunks: Vec<(Buf, usize)>,
    blobs: HashMap<u64, (Buf, usize)>,
    /// Blobs drawn from in the frame before, and in this one.
    seen: (HashSet<u64>, HashSet<u64>),
    bytes: usize,
}

/// GPU memory for [`Kept`] blobs before they are let go.
const KEPT_BYTES: usize = 48 << 20;

impl Kept {
    fn alloc(&mut self, cx: &Context, data: &[u8]) -> Result<(Buf, usize), String> {
        let size = data.len().next_multiple_of(16).max(16);
        for (buffer, used) in &mut self.chunks {
            let at = used.next_multiple_of(256);
            if at + size <= buffer.size {
                *used = at + size;
                // SAFETY: mapped memory; the range was just checked, and no GPU work reads it
                // (it was free until now).
                unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), buffer.data.add(at), data.len()) };
                return Ok((buffer.clone(), at));
            }
        }
        let chunk = size.max(CHUNK);
        self.chunks.push((buffer(cx, chunk)?, 0));
        self.bytes += chunk;
        self.alloc(cx, data)
    }

    /// The next frame: what this one drew from becomes what the one before drew from. Past the
    /// budget, the chunks are handed to `hold` (each frame in flight keeps them) and let go.
    fn next_frame(&mut self, mut hold: impl FnMut(Buf)) {
        let (before, now) = &mut self.seen;
        std::mem::swap(before, now);
        now.clear();
        if self.bytes > KEPT_BYTES {
            for (b, _) in self.chunks.drain(..) {
                hold(b);
            }
            self.blobs.clear();
            self.bytes = 0;
        }
    }
}

/// One frame's memory, commands and descriptors, reused when the GPU is done with that frame.
struct Arena {
    chunks: Vec<(Buf, usize)>,
    current: usize,
    /// Blobs already in it, by hash.
    blobs: HashMap<u64, (Buf, usize)>,
    pool: vk::CommandPool,
    /// The command buffer being recorded, and a second one: a frame's draws and its present
    /// can go to the GPU apart ([`Renderer::submit_draws`]).
    commands: vk::CommandBuffer,
    spare: vk::CommandBuffer,
    /// Signalled by the frame's last submit.
    fence: vk::Fence,
    /// The timeline value the frame's draws signal when they went apart (0: they did not).
    draws_done: (vk::Semaphore, u64),
    /// Signalled when the swapchain image this frame draws into is free.
    acquired: vk::Semaphore,
    descriptors: Vec<vk::DescriptorPool>,
    descriptor: usize,
    /// Draw sets already written this frame, by what they hold ([`Renderer::draw_set`]).
    sets: HashMap<Box<[u64]>, vk::DescriptorSet>,
    /// What the frame's commands use, until the GPU is done with them.
    held: Vec<Rc<dyn Any>>,
    /// The game's frame index, told to `completed` once done.
    index: Option<u64>,
    submitted: bool,
    recording: bool,
    /// Two timestamps: the frame's commands start and its draws end.
    queries: vk::QueryPool,
    /// Two timestamps per indexed draw, with `DIVAX_LOG_DRAWS=1`.
    draw_queries: vk::QueryPool,
    /// The draws timed in this frame, in the order they were recorded.
    draws: Vec<DrawLog>,
    /// The end was written: the results can be read once the frame is done.
    stamped: bool,
    /// The passes timed in this frame: target size and draws.
    passes: Vec<(u32, u32, usize)>,
}

impl Arena {
    fn new(cx: &Context) -> Result<Self, String> {
        // SAFETY: plain object creation.
        unsafe {
            let pool = cx
                .device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::TRANSIENT)
                        .queue_family_index(cx.queue_family),
                    None,
                )
                .map_err(vkerr("command pool"))?;
            let commands = cx
                .device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(2),
                )
                .map_err(vkerr("command buffer"))?;
            Ok(Self {
                chunks: Vec::new(),
                current: 0,
                blobs: HashMap::default(),
                pool,
                commands: commands[0],
                spare: commands[1],
                draws_done: (vk::Semaphore::null(), 0),
                fence: cx
                    .device
                    .create_fence(&vk::FenceCreateInfo::default(), None)
                    .map_err(vkerr("fence"))?,
                acquired: cx
                    .device
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
                    .map_err(vkerr("semaphore"))?,
                descriptors: Vec::new(),
                descriptor: 0,
                sets: HashMap::default(),
                held: Vec::new(),
                index: None,
                submitted: false,
                recording: false,
                queries: cx
                    .device
                    .create_query_pool(
                        &vk::QueryPoolCreateInfo::default()
                            .query_type(vk::QueryType::TIMESTAMP)
                            .query_count(2 + 2 * TIMED_PASSES as u32),
                        None,
                    )
                    .map_err(vkerr("query pool"))?,
                draw_queries: cx
                    .device
                    .create_query_pool(
                        &vk::QueryPoolCreateInfo::default()
                            .query_type(vk::QueryType::TIMESTAMP)
                            .query_count(2 * TIMED_DRAWS as u32),
                        None,
                    )
                    .map_err(vkerr("query pool"))?,
                draws: Vec::new(),
                stamped: false,
                passes: Vec::new(),
            })
        }
    }

    /// Wait until the GPU is done with it; returns the frame it held.
    fn wait(&mut self, cx: &Context) -> Option<u64> {
        if self.submitted {
            // SAFETY: a fence of this device, submitted with the frame.
            unsafe {
                let _ = cx.device.wait_for_fences(&[self.fence], true, u64::MAX);
                let _ = cx.device.reset_fences(&[self.fence]);
            }
            self.submitted = false;
        }
        if let (timeline, value @ 1..) = self.draws_done {
            let semaphores = [timeline];
            let values = [value];
            // The renderer's timeline semaphore; its value was submitted.
            let _ = cx.wait_semaphores(
                &vk::SemaphoreWaitInfo::default()
                    .semaphores(&semaphores)
                    .values(&values),
                u64::MAX,
            );
            self.draws_done.1 = 0;
        }
        self.held.clear();
        self.index.take()
    }

    /// Wait until the GPU is done with it, start over, and begin recording.
    fn reset(&mut self, cx: &Context) -> (Option<u64>, Result<(), String>) {
        let done = self.wait(cx);
        self.blobs.clear();
        self.current = 0;
        for (_, used) in &mut self.chunks {
            *used = 0;
        }
        self.descriptor = 0;
        self.sets.clear();
        // SAFETY: nothing recorded from these pools is pending (the fence was waited for).
        let begun = unsafe {
            for &p in &self.descriptors {
                let _ = cx
                    .device
                    .reset_descriptor_pool(p, vk::DescriptorPoolResetFlags::empty());
            }
            let _ = cx
                .device
                .reset_command_pool(self.pool, vk::CommandPoolResetFlags::empty());
            cx.device.begin_command_buffer(
                self.commands,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
        };
        self.recording = begun.is_ok();
        let tick = f32::from_bits(TICK.load(Ordering::Relaxed));
        if self.recording && tick > 0.0 {
            // SAFETY: the frame that wrote them is done; the command buffer is recording.
            unsafe {
                if self.stamped {
                    let mut stamps = [0u64; 2];
                    if cx
                        .device
                        .get_query_pool_results(
                            self.queries,
                            0,
                            &mut stamps,
                            vk::QueryResultFlags::TYPE_64,
                        )
                        .is_ok()
                    {
                        let ns = (stamps[1].saturating_sub(stamps[0]) as f64 * f64::from(tick)) as u64;
                        GPU_NS.store(ns.max(1), Ordering::Relaxed);
                    }
                    self.report_passes(cx, tick);
                    self.report_draws(cx, tick);
                }
                cx.device.cmd_reset_query_pool(
                    self.commands,
                    self.queries,
                    0,
                    2 + 2 * TIMED_PASSES as u32,
                );
                cx.device.cmd_reset_query_pool(
                    self.commands,
                    self.draw_queries,
                    0,
                    2 * TIMED_DRAWS as u32,
                );
                cx.device.cmd_write_timestamp(
                    self.commands,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    self.queries,
                    0,
                );
            }
        }
        self.stamped = false;
        self.passes.clear();
        self.draws.clear();
        (done, begun.map_err(vkerr("command buffer")))
    }

    /// With `DIVAX_LOG_DRAWS=1`, every two seconds: the frame's slowest indexed draws.
    fn report_draws(&self, cx: &Context, tick: f32) {
        static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        if self.draws.is_empty() || !log_draws() {
            return;
        }
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2)) {
            return;
        }
        *last = Some(std::time::Instant::now());
        let n = self.draws.len();
        let mut stamps = vec![0u64; 2 * n];
        // SAFETY: the frame that wrote them is done.
        if unsafe {
            cx.device.get_query_pool_results(
                self.draw_queries,
                0,
                &mut stamps,
                vk::QueryResultFlags::TYPE_64,
            )
        }
        .is_err()
        {
            return;
        }
        let mut timed: Vec<(f32, usize)> = (0..n)
            .map(|i| {
                let ns = stamps[2 * i + 1].saturating_sub(stamps[2 * i]) as f64 * f64::from(tick);
                (ns as f32 / 1e6, i)
            })
            .collect();
        timed.sort_by(|a, b| b.0.total_cmp(&a.0));
        let list: Vec<String> = timed
            .iter()
            .take(8)
            .map(|&(ms, i)| {
                let d = &self.draws[i];
                format!(
                    "#{} draw {i}: {} idx 0x{:x} wgsl 0x{:x} [{}x{}] {ms:.1} ms",
                    d.pass,
                    d.count,
                    d.fragment,
                    d.wgsl,
                    d.scissor[2],
                    d.scissor[3],
                )
            })
            .collect();
        eprintln!(
            "[draws] {} timed: {}",
            n,
            list.join(", ")
        );
    }

    /// With `DIVAX_LOG_PASSES=1`, every two seconds: the frame's passes, slowest first.
    fn report_passes(&self, cx: &Context, tick: f32) {
        static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        if self.passes.is_empty() || !log_passes() {
            return;
        }
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2)) {
            return;
        }
        *last = Some(std::time::Instant::now());
        let n = self.passes.len();
        let mut stamps = vec![0u64; 2 * n];
        // SAFETY: the frame that wrote them is done.
        if unsafe {
            cx.device.get_query_pool_results(
                self.queries,
                2,
                &mut stamps,
                vk::QueryResultFlags::TYPE_64,
            )
        }
        .is_err()
        {
            return;
        }
        let mut timed: Vec<(f32, usize)> = (0..n)
            .map(|i| {
                let ns = stamps[2 * i + 1].saturating_sub(stamps[2 * i]) as f64 * f64::from(tick);
                (ns as f32 / 1e6, i)
            })
            .collect();
        let total: f32 = timed.iter().map(|t| t.0).sum();
        // `DIVAX_LOG_PASSES=all`: every pass, in order; otherwise the six slowest.
        let all = std::env::var("DIVAX_LOG_PASSES").is_ok_and(|v| v == "all");
        if !all {
            timed.sort_by(|a, b| b.0.total_cmp(&a.0));
        }
        let list: Vec<String> = timed
            .iter()
            .take(if all { n } else { 6 })
            .map(|&(ms, i)| match self.passes[i] {
                (_, _, PRESENT_PASS) => format!("present {ms:.1} ms"),
                (w, h, COPY_PASS) => format!("copy {w}x{h} {ms:.1} ms"),
                (w, h, UPLOAD_PASS) => format!("upload {w}x{h} {ms:.1} ms"),
                (w, h, draws) => format!("#{i} {w}x{h} {draws} draws {ms:.1} ms"),
            })
            .collect();
        let frame = GPU_NS.load(Ordering::Relaxed) as f32 / 1e6;
        eprintln!(
            "[vulkan] passes {total:.1} of {frame:.1} ms: {}",
            list.join(", ")
        );
    }

    /// Time the pass about to be recorded (the first [`TIMED_PASSES`] of a frame); returns its
    /// query slot.
    fn time_pass(&mut self, cx: &Context, w: u32, h: u32, draws: usize) -> Option<u32> {
        if !log_passes() || self.passes.len() >= TIMED_PASSES || TICK.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let slot = 2 + 2 * self.passes.len() as u32;
        self.passes.push((w, h, draws));
        // SAFETY: the command buffer is recording; the pool was reset in it.
        unsafe {
            cx.device.cmd_write_timestamp(
                self.commands,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                self.queries,
                slot,
            );
        }
        Some(slot)
    }

    fn pass_done(&mut self, cx: &Context, slot: Option<u32>) {
        if let Some(slot) = slot {
            // SAFETY: as in `time_pass`.
            unsafe {
                cx.device.cmd_write_timestamp(
                    self.commands,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    self.queries,
                    slot + 1,
                );
            }
        }
    }

    /// The frame's draws end here.
    fn stamp_end(&mut self, cx: &Context) {
        if self.stamped || !self.recording || TICK.load(Ordering::Relaxed) == 0 {
            return;
        }
        // SAFETY: the command buffer is recording; the pool was reset in it.
        unsafe {
            cx.device.cmd_write_timestamp(
                self.commands,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                self.queries,
                1,
            );
        }
        self.stamped = true;
    }

    fn alloc(&mut self, cx: &Context, data: &[u8]) -> Result<(Buf, usize), String> {
        // Reads are whole words, uniform ones four at a time; leave room after the last one.
        let size = data.len().next_multiple_of(16).max(16);
        while let Some((buffer, used)) = self.chunks.get_mut(self.current) {
            let at = used.next_multiple_of(256);
            // Dynamic bindings read a fixed range from wherever their data is: keep it inside.
            if at + size.max(DYNAMIC_RANGE as usize) <= buffer.size {
                *used = at + size;
                // SAFETY: mapped memory of `size` bytes; the range was just checked, and the
                // GPU is not reading it (the arena was reset after its last frame completed).
                unsafe {
                    std::ptr::copy_nonoverlapping(data.as_ptr(), buffer.data.add(at), data.len())
                };
                return Ok((buffer.clone(), at));
            }
            self.current += 1;
        }
        let want = size.max(CHUNK);
        self.chunks.push((buffer(cx, want)?, 0));
        self.current = self.chunks.len() - 1;
        self.alloc(cx, data)
    }

    /// One more descriptor pool (the sizes `set` allocates against).
    fn new_pool(&mut self, cx: &Context) -> Result<(), String> {
        let sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: SETS_PER_POOL * 8,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::UNIFORM_BUFFER,
                descriptor_count: SETS_PER_POOL * 2,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER_DYNAMIC,
                descriptor_count: SETS_PER_POOL * 4,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC,
                descriptor_count: SETS_PER_POOL * 2,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::SAMPLED_IMAGE,
                descriptor_count: SETS_PER_POOL * 2,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::SAMPLER,
                descriptor_count: SETS_PER_POOL * 2,
            },
        ];
        // SAFETY: plain object creation.
        let pool = unsafe {
            cx.device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(SETS_PER_POOL)
                    .pool_sizes(&sizes),
                None,
            )
        }
        .map_err(vkerr("descriptor pool"))?;
        self.descriptors.push(pool);
        Ok(())
    }

    /// Pre-create chunks and descriptor pools up to a heavy frame's working
    /// set, so the first busy frame does not pay allocation bursts mid-play
    /// (measured 40 ms+ spikes at song starts otherwise).
    fn grow(&mut self, cx: &Context, target_bytes: usize) {
        let mut total: usize = self.chunks.iter().map(|(b, _)| b.size).sum();
        while total < target_bytes {
            match buffer(cx, CHUNK) {
                Ok(b) => {
                    total += CHUNK;
                    self.chunks.push((b, 0));
                }
                Err(_) => break,
            }
        }
        while self.descriptors.len() < 4 {
            if self.new_pool(cx).is_err() {
                break;
            }
        }
    }

    fn set(&mut self, cx: &Context, layout: vk::DescriptorSetLayout) -> Result<vk::DescriptorSet, String> {
        loop {
            if self.descriptor == self.descriptors.len() {
                self.new_pool(cx)?;
            }
            let layouts = [layout];
            // SAFETY: a pool of this arena, not in use by the GPU.
            match unsafe {
                cx.device.allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(self.descriptors[self.descriptor])
                        .set_layouts(&layouts),
                )
            } {
                Ok(sets) => return Ok(sets[0]),
                Err(vk::Result::ERROR_OUT_OF_POOL_MEMORY | vk::Result::ERROR_FRAGMENTED_POOL) => {
                    self.descriptor += 1;
                }
                Err(e) => return Err(format!("descriptor set: {e}")),
            }
        }
    }

    fn destroy(&mut self, cx: &Context) {
        self.wait(cx);
        // SAFETY: the GPU is done with everything of this arena.
        unsafe {
            for &p in &self.descriptors {
                cx.device.destroy_descriptor_pool(p, None);
            }
            cx.device.destroy_command_pool(self.pool, None);
            cx.device.destroy_fence(self.fence, None);
            cx.device.destroy_semaphore(self.acquired, None);
            cx.device.destroy_query_pool(self.queries, None);
        }
        self.chunks.clear();
        self.blobs.clear();
    }
}

/// The data of a draw.
struct Data<'a> {
    draw: &'a Draw,
    store: &'a dyn Store,
    /// Guest memory, when the draw carries no data of its own (direct mode).
    guest: Option<&'a GuestView>,
    frame: u64,
}

impl Data<'_> {
    fn direct(&self) -> Option<&GuestView> {
        self.guest.filter(|_| self.draw.data.is_empty())
    }

    /// `size` bytes at `address`, read in place.
    fn read<R>(&self, address: u32, size: u32, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        if let Some(g) = self.direct() {
            let end = address as usize + size as usize;
            // SAFETY: inside the guest block, which lives for the whole run.
            return (end <= g.size)
                .then(|| f(unsafe { std::slice::from_raw_parts(g.base.add(address as usize), size as usize) }));
        }
        let (hash, at) = self.find(address, size)?;
        let blob = self.store.blob(hash)?;
        blob.get(at..at + size as usize).map(f)
    }

    /// `size` bytes at `address`.
    fn bytes(&self, address: u32, size: u32) -> Option<Vec<u8>> {
        if let Some(g) = self.direct() {
            return g.bytes(address, size);
        }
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
                (at.checked_add(size)? <= b.size).then(|| (b.size - at, b.hash, at as usize))
            })
            .max_by_key(|&(left, ..)| left)
            .map(|(_, hash, at)| (hash, at))
    }
}

/// A buffer binding: the buffer at an offset the device takes, and the bytes left over.
struct Binding {
    buffer: Buf,
    offset: u64,
    rest: u32,
}

/// A draw ready to encode.
struct Ready {
    pipeline: vk::Pipeline,
    /// Without dynamic state: what the pipeline is made from, for its fixed-state twin.
    source: Option<Rc<Source>>,
    /// The fragment program's hash, for `DIVAX_LOG_DRAWS` and the shader cache.
    fragment: u64,
    /// The translated WGSL's hash (the `DIVAX_DUMP_WGSL` file name), with `DIVAX_LOG_DRAWS`.
    wgsl: u64,
    vertex_sa: (Buf, usize),
    /// Words in `vertex_sa`.
    vertex_sa_len: usize,
    fragment_sa: (Buf, usize),
    /// Words in `fragment_sa`.
    fragment_sa_len: usize,
    vertex_info: (Buf, usize),
    fragment_info: (Buf, usize),
    vertex_uniforms: Binding,
    fragment_uniforms: Binding,
    streams: Vec<(u32, Binding)>,
    textures: Vec<(u32, Tex, vk::Sampler)>,
    depth: Option<(u32, bool)>,
    cull: vk::CullModeFlags,
    scissor: vk::Rect2D,
    indices: (Buf, usize, vk::IndexType, usize),
}

/// Called with a frame's index once the GPU is done with it.
pub type Completed = fn(u64);

/// A present waiting for the frame's commands: swapchain, image, and its semaphore.
struct Pending {
    swapchain: vk::SwapchainKHR,
    image: u32,
    ready: vk::Semaphore,
    encoded: u64,
    /// The present's id, when the present watcher reports when it is shown.
    id: Option<u64>,
}

pub struct Renderer {
    cx: &'static Context,
    shader_cache: Option<ShaderCache>,
    cache_dir: Option<std::path::PathBuf>,
    pipeline_cache: vk::PipelineCache,
    /// Pipeline-cache saves still running: joined before the cache is destroyed.
    cache_saves: Vec<std::thread::JoinHandle<()>>,
    pipelines_made: usize,
    completed: Option<Completed>,
    set_layout: vk::DescriptorSetLayout,
    /// [`DYNAMIC_BINDINGS`] take their offsets when bound (the device allows that many).
    dynamic_offsets: bool,
    layout: vk::PipelineLayout,
    show_set_layout: vk::DescriptorSetLayout,
    show_layout: vk::PipelineLayout,
    /// The present pipeline by output format.
    show: HashMap<(vk::Format, u8), vk::Pipeline>,
    show_sampler: vk::Sampler,
    /// Texel for texel: surface copies drawn as a triangle (see `blit`).
    nearest: vk::Sampler,
    blits: HashMap<vk::Format, vk::Pipeline>,
    /// NV12/I420 to RGBA8 on the GPU: descriptor layout, pipeline layout, and pipelines by
    /// destination format and colour conversion.
    conv_set_layout: vk::DescriptorSetLayout,
    conv_layout: vk::PipelineLayout,
    convs: HashMap<(vk::Format, u8), vk::Pipeline>,
    /// Decoder surfaces imported as planes (luma, chroma), by surface id and texture size.
    video_planes: HashMap<(u64, u32, u32), (Tex, Tex)>,
    programs: HashMap<u64, Result<Arc<Parsed>, String>>,
    vertex: HashMap<VertexKey, Result<Rc<Compiled>, String>>,
    fragment: HashMap<(u64, u32), Result<Rc<Compiled>, String>>,
    pipelines: HashMap<PipelineKey, Result<vk::Pipeline, String>>,
    /// While the shader cache is warmed: pipelines to make, built together on several cores.
    deferred: Option<HashMap<PipelineKey, Job>>,
    /// Runtime pipeline builds in flight on worker threads (see `enqueue_async`): when
    /// each was handed over. A draw needing one is skipped until it lands, instead of
    /// stalling the frame on a synchronous compile.
    compiling: HashMap<PipelineKey, std::time::Instant>,
    /// Jobs for the pipeline workers, and the pipelines they finish.
    async_tx: Option<std::sync::mpsc::Sender<(PipelineKey, Job)>>,
    async_rx: Option<std::sync::mpsc::Receiver<(PipelineKey, Result<vk::Pipeline, String>)>>,
    /// Shader translations in flight on worker threads (naga + SPIR-V for a
    /// program never drawn before takes longer than a frame budget on its own).
    pending_progs: HashMap<ProgKey, std::time::Instant>,
    prog_tx: Option<std::sync::mpsc::Sender<(ProgKey, ProgJob)>>,
    prog_rx: Option<std::sync::mpsc::Receiver<(ProgKey, ProgOutcome)>>,
    /// Texture decodes in flight, their finished pixels, and their failures.
    pending_textures: HashMap<(u64, Texture), std::time::Instant>,
    decoded_textures: HashMap<(u64, Texture), DecodedTex>,
    tex_errors: HashMap<(u64, Texture), String>,
    tex_tx: Option<std::sync::mpsc::Sender<((u64, Texture), Texture, Vec<u8>, Option<vk::Format>)>>,
    tex_rx: Option<std::sync::mpsc::Receiver<((u64, Texture), Result<DecodedTex, String>)>>,
    /// Texture-upload bytes and creations spent this frame (see `upload_budget`).
    upload_frame: u64,
    upload_bytes: u64,
    upload_count: u32,
    /// Pipelines made while encoding passes (a draw state not seen before), for the frame's
    /// [`Outcome::compiled`].
    late_compiles: usize,
    samplers: HashMap<(bool, u32, u32, bool), vk::Sampler>,
    textures: HashMap<(u64, Texture), (Tex, u64, usize)>,
    texture_bytes: usize,
    max_texture_bytes: usize,
    copies: HashMap<(u32, u32, u32, u32), Tex>,
    /// Per surface copy: the rectangles drawn since it was taken (`None`: everything).
    stale: HashMap<(u32, u32, u32, u32), Vec<Rect>>,
    depths: HashMap<(u32, u32), Tex>,
    /// Recycled GPU-only render-target, copy, and depth images keyed by `(format, w, h, usage)`
    /// so dynamic resolution changes never stall on `vkCreateImage` / `vkAllocateMemory`.
    rt_pool: HashMap<(vk::Format, u32, u32, u32), Vec<Tex>>,
    rt_pool_bytes: usize,
    /// Small LRU cache and reusable image pool for transient YUV video frames so they never churn
    /// the 64 MiB Vulkan heap or evict real 3D game textures.
    yuv_cache: Vec<((u64, Texture), Tex)>,
    yuv_pool: Vec<(vk::ImageUsageFlags, Tex)>,
    surfaces: BTreeMap<u32, Target>,
    /// Surfaces drawn at the previous render scale: each is redrawn into its new size the first
    /// time the game draws to or samples it, so a layer the game draws only when it changes
    /// (a header, a background) survives the scale change.
    rescaled: BTreeMap<u32, Target>,
    arenas: Vec<Arena>,
    kept: Kept,
    frame: usize,
    /// Render scale in quarter-steps (`4` = `1.0x`, `8` = `2.0x`, `32` = `8.0x`).
    scale_q: u32,
    /// The scale of the surface being drawn ([`Renderer::surface_scale`]).
    drawing_scale: f32,
    /// Front face of the console's back-face rule. The shaders flip y (Metal's clip space to
    /// Vulkan's), which mirrors the winding: Metal's clockwise is counter-clockwise here.
    /// `DIVAX_FRONT_FACE=cw` flips it back.
    front: vk::FrontFace,
    pending: Option<Pending>,
    /// The game's memory, in direct mode.
    guest: Option<Rc<GuestView>>,
    /// With a completion callback: the timeline semaphore submits signal, the last value, and
    /// the thread that waits for it.
    done: Option<Done>,
    /// Viewport and depth dynamic state are set per draw; the last bound pipeline is skipped.
    bound: vk::Pipeline,
    /// The surface this scene's single pass draws to and samples at once (feedback loop).
    feedback_target: Option<u32>,
    /// Render passes by shape, without dynamic rendering.
    passes: std::cell::RefCell<HashMap<PassKey, vk::RenderPass>>,
    /// Drawn over the game in the window (the on-screen controls), and its texture once made.
    overlay: Option<Arc<Overlay>>,
    /// The overlay's texture and the rectangles of it that are not transparent.
    overlay_tex: Option<(Arc<Overlay>, Tex, Rects)>,
    /// Reusable overlay textures with their last written bounding box `[x0, y0, x1, y1]`.
    overlay_pool: Vec<(Tex, Option<[u32; 4]>)>,
    over: HashMap<vk::Format, vk::Pipeline>,
}

pub use divax_engine::Overlay;

/// The side of the squares `visible_rects` looks at.
const OVERLAY_TILE: u32 = 32;

/// Rectangles `[x0, y0, x1, y1]` covering every pixel of `overlay` that is not transparent,
/// made of `OVERLAY_TILE` squares: runs along a row, joined with the same run below.
pub(crate) fn visible_rects(overlay: &Overlay) -> Vec<[u32; 4]> {
    let (w, h) = (overlay.width, overlay.height);
    let (tw, th) = (w.div_ceil(OVERLAY_TILE), h.div_ceil(OVERLAY_TILE));
    let shows = |tx: u32, ty: u32| {
        let (x0, y0) = (tx * OVERLAY_TILE, ty * OVERLAY_TILE);
        (y0..(y0 + OVERLAY_TILE).min(h)).any(|y| {
            (x0..(x0 + OVERLAY_TILE).min(w))
                .any(|x| overlay.pixels.get(((y * w + x) * 4 + 3) as usize).is_some_and(|&a| a != 0))
        })
    };
    let mut rects: Vec<[u32; 4]> = Vec::new();
    for ty in 0..th {
        let mut tx = 0;
        while tx < tw {
            if !shows(tx, ty) {
                tx += 1;
                continue;
            }
            let start = tx;
            while tx < tw && shows(tx, ty) {
                tx += 1;
            }
            let (x0, x1) = (start * OVERLAY_TILE, (tx * OVERLAY_TILE).min(w));
            let (y0, y1) = (ty * OVERLAY_TILE, ((ty + 1) * OVERLAY_TILE).min(h));
            match rects.iter_mut().find(|r| r[0] == x0 && r[2] == x1 && r[3] == y0) {
                Some(r) => r[3] = y1,
                None => rects.push([x0, y0, x1, y1]),
            }
        }
    }
    rects
}

/// Scale an overlay tile rectangle `[x0, y0, x1, y1]` (in overlay texels) to a window scissor
/// rectangle. Rounding both ends identically guarantees adjacent tile strips meet on the exact
/// same pixel edge with neither a gap nor a 1-pixel double-blended seam.
fn overlay_scissor(rect: [u32; 4], tex: (u32, u32), win: (f64, f64)) -> Option<vk::Rect2D> {
    let (sx, sy) = (win.0 / f64::from(tex.0.max(1)), win.1 / f64::from(tex.1.max(1)));
    let edge = |v: u32, s: f64, limit: f64| (f64::from(v) * s).round().clamp(0.0, limit) as u32;
    let x0 = edge(rect[0], sx, win.0);
    let y0 = edge(rect[1], sy, win.1);
    let x1 = edge(rect[2], sx, win.0);
    let y1 = edge(rect[3], sy, win.1);
    (x1 > x0 && y1 > y0).then_some(vk::Rect2D {
        offset: vk::Offset2D { x: x0 as i32, y: y0 as i32 },
        extent: vk::Extent2D {
            width: x1 - x0,
            height: y1 - y0,
        },
    })
}

/// The depth attachment's load op: cleared to 1 by a scene's first pass, kept after.
fn color_load_depth(first: bool) -> vk::AttachmentLoadOp {
    if first {
        vk::AttachmentLoadOp::CLEAR
    } else {
        vk::AttachmentLoadOp::LOAD
    }
}

/// The depth attachment's store op: not needed after a scene's last pass.
fn depth_store(last: bool) -> vk::AttachmentStoreOp {
    if last {
        vk::AttachmentStoreOp::DONT_CARE
    } else {
        vk::AttachmentStoreOp::STORE
    }
}

/// The Vulkan format a colour surface is kept in.
fn surface_format(format: u32) -> Option<vk::Format> {
    match divax_engine::stream::base_surface_format(format) {
        0x0000_0000 | 0x1000_0000 | 0x3000_0000 | 0x4000_0000 | 0x5000_0000 | 0x6080_0000
        | 0x8080_0000 | 0xB080_0000 => Some(vk::Format::R8G8B8A8_UNORM),
        0x0100_0000 | 0xF000_0000 | 0x0080_0000 | 0x2100_0000 | 0x1080_0000 => {
            Some(vk::Format::R16G16B16A16_SFLOAT)
        }
        _ => None,
    }
}

fn blend_factor(code: u8) -> Option<vk::BlendFactor> {
    Some(match code {
        0 => vk::BlendFactor::ZERO,
        1 => vk::BlendFactor::ONE,
        2 => vk::BlendFactor::SRC_COLOR,
        3 => vk::BlendFactor::ONE_MINUS_SRC_COLOR,
        4 => vk::BlendFactor::SRC_ALPHA,
        5 => vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
        6 => vk::BlendFactor::DST_COLOR,
        7 => vk::BlendFactor::ONE_MINUS_DST_COLOR,
        8 => vk::BlendFactor::DST_ALPHA,
        9 => vk::BlendFactor::ONE_MINUS_DST_ALPHA,
        10 => vk::BlendFactor::SRC_ALPHA_SATURATE,
        _ => return None,
    })
}

/// The operation and its factors; none means the source as it is.
fn blend_func(func: u8, src: u8, dst: u8) -> Option<(vk::BlendOp, vk::BlendFactor, vk::BlendFactor)> {
    let op = match func {
        1 => vk::BlendOp::ADD,
        2 => vk::BlendOp::SUBTRACT,
        3 => vk::BlendOp::REVERSE_SUBTRACT,
        4 => vk::BlendOp::MIN,
        5 => vk::BlendOp::MAX,
        _ => return Some((vk::BlendOp::ADD, vk::BlendFactor::ONE, vk::BlendFactor::ZERO)),
    };
    if matches!(func, 4 | 5) {
        return Some((op, vk::BlendFactor::ONE, vk::BlendFactor::ONE));
    }
    Some((op, blend_factor(src)?, blend_factor(dst)?))
}

fn compare(func: u32) -> vk::CompareOp {
    match func >> 22 {
        0 => vk::CompareOp::NEVER,
        1 => vk::CompareOp::LESS,
        2 => vk::CompareOp::EQUAL,
        3 => vk::CompareOp::LESS_OR_EQUAL,
        4 => vk::CompareOp::GREATER,
        5 => vk::CompareOp::NOT_EQUAL,
        6 => vk::CompareOp::GREATER_OR_EQUAL,
        _ => vk::CompareOp::ALWAYS,
    }
}

fn words_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Every write before it is seen by every command after it.
/// Draws, clears and copies before it are done with the images they wrote (and read) before
/// those after it touch them. Only the GPU writes images, and only fragment shaders, attachments
/// and copies use them: vertex work (whose buffers the CPU wrote before the submit) is not made
/// to wait. A tiling GPU (Mali, Adreno, PowerVR) then bins the next pass's geometry while it
/// still shades the last, which an all-commands barrier would stop. `DIVAX_FULL_BARRIERS=1`
/// waits for everything, as before.
fn barrier(cx: &Context, commands: vk::CommandBuffer) {
    static FULL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let full = *FULL.get_or_init(|| std::env::var_os("DIVAX_FULL_BARRIERS").is_some_and(|v| v != "0"));
    if full {
        full_barrier(cx, commands);
        return;
    }
    let image_work = vk::PipelineStageFlags::FRAGMENT_SHADER
        | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS
        | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS
        | vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
        | vk::PipelineStageFlags::TRANSFER;
    let all = vk::MemoryBarrier::default()
        .src_access_mask(
            vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE
                | vk::AccessFlags::TRANSFER_WRITE,
        )
        .dst_access_mask(
            vk::AccessFlags::SHADER_READ
                | vk::AccessFlags::COLOR_ATTACHMENT_READ
                | vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ
                | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE
                | vk::AccessFlags::TRANSFER_READ
                | vk::AccessFlags::TRANSFER_WRITE,
        );
    // SAFETY: a command buffer being recorded.
    unsafe {
        cx.device.cmd_pipeline_barrier(
            commands,
            image_work,
            image_work,
            vk::DependencyFlags::empty(),
            &[all],
            &[],
            &[],
        );
    }
}

/// Everything before it is done before anything after it starts (read-backs to the CPU).
fn full_barrier(cx: &Context, commands: vk::CommandBuffer) {
    let all = vk::MemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
        .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE);
    // SAFETY: a command buffer being recorded.
    unsafe {
        cx.device.cmd_pipeline_barrier(
            commands,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::DependencyFlags::empty(),
            &[all],
            &[],
            &[],
        );
    }
}

fn layout_sync(layout: vk::ImageLayout) -> (vk::PipelineStageFlags, vk::AccessFlags) {
    match layout {
        vk::ImageLayout::UNDEFINED => (vk::PipelineStageFlags::TOP_OF_PIPE, vk::AccessFlags::empty()),
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL => (
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
        ),
        vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL => (
            vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS
                | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
            vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ
                | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
        ),
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL => (
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::SHADER_READ,
        ),
        vk::ImageLayout::TRANSFER_DST_OPTIMAL => (
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::TRANSFER_WRITE,
        ),
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL => (
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::TRANSFER_READ,
        ),
        vk::ImageLayout::VIDEO_DECODE_DST_KHR => (
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::AccessFlags::from_raw(0x0006_0000),
        ),
        FEEDBACK_LAYOUT => (
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS
                | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS
                | vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::COLOR_ATTACHMENT_READ
                | vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                | vk::AccessFlags::SHADER_READ,
        ),
        _ => (
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE,
        ),
    }
}

fn import_plane(
    cx: &Context,
    plane: &divax_engine::video_frames::Plane,
    modifier: u64,
    format: vk::Format,
    width: u32,
    height: u32,
) -> Result<Tex, String> {
    #[cfg(unix)]
    {
        import_plane_dma(cx, plane, modifier, format, width, height)
    }
    #[cfg(not(unix))]
    {
        let _ = (plane, modifier, format, width, height);
        Err("no DMA-BUF import on this platform".into())
    }
}

/// One plane of a DMA-BUF as a sampled image of `format`, laid out by `modifier`.
#[cfg(unix)]
fn import_plane_dma(
    cx: &Context,
    plane: &divax_engine::video_frames::Plane,
    modifier: u64,
    format: vk::Format,
    width: u32,
    height: u32,
) -> Result<Tex, String> {
    use std::os::fd::IntoRawFd;
    let dma = cx.dma_buf.as_ref().ok_or("no DMA-BUF import on this GPU")?;
    let handle = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
    // SAFETY: plain queries and object creation; what was made is destroyed on failure, and
    // the file descriptor passes to Vulkan only when the import succeeds.
    unsafe {
        let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut external_info =
            vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(handle);
        let query = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .push_next(&mut external_info)
            .push_next(&mut modifier_info);
        let mut external_props = vk::ExternalImageFormatProperties::default();
        let mut props = vk::ImageFormatProperties2::default().push_next(&mut external_props);
        cx.instance
            .get_physical_device_image_format_properties2(cx.physical, &query, &mut props)
            .map_err(|e| format!("{format:?} with modifier 0x{modifier:x}: {e}"))?;
        if !external_props
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
        {
            return Err(format!("{format:?} with modifier 0x{modifier:x} is not importable"));
        }
        let layouts = [vk::SubresourceLayout {
            offset: u64::from(plane.offset),
            size: 0,
            row_pitch: u64::from(plane.pitch),
            array_pitch: 0,
            depth_pitch: 0,
        }];
        let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&layouts);
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(handle);
        let image = cx
            .device
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                    .usage(vk::ImageUsageFlags::SAMPLED)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED)
                    .push_next(&mut external)
                    .push_next(&mut explicit),
                None,
            )
            .map_err(vkerr("video plane"))?;
        let fail = |e: String| {
            cx.device.destroy_image(image, None);
            e
        };
        let fd = plane
            .fd
            .try_clone()
            .map_err(|e| fail(format!("video plane: {e}")))?
            .into_raw_fd();
        let mut fd_props = vk::MemoryFdPropertiesKHR::default();
        let needs = cx.device.get_image_memory_requirements(image);
        let kinds = match dma.get_memory_fd_properties(handle, fd, &mut fd_props) {
            Ok(()) => needs.memory_type_bits & fd_props.memory_type_bits,
            Err(_) => 0,
        };
        if kinds == 0 {
            libc::close(fd);
            return Err(fail("no memory type takes the decoder's buffer".into()));
        }
        let mut import = vk::ImportMemoryFdInfoKHR::default().handle_type(handle).fd(fd);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let memory = match cx.device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(kinds.trailing_zeros())
                .push_next(&mut import)
                .push_next(&mut dedicated),
            None,
        ) {
            Ok(m) => m,
            Err(e) => {
                libc::close(fd);
                return Err(fail(format!("importing the decoder's buffer: {e}")));
            }
        };
        let view = cx
            .device
            .bind_image_memory(image, memory, 0)
            .and_then(|()| {
                cx.device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        }),
                    None,
                )
            });
        match view {
            Ok(view) => Ok(Rc::new(Image {
                image,
                memory: crate::heap::imported(memory),
                view,
                format,
                width,
                height,
                aspect: vk::ImageAspectFlags::COLOR,
                layers: 1,
                layout: std::cell::Cell::new(vk::ImageLayout::UNDEFINED),
                owned: true,
            })),
            Err(e) => {
                cx.device.free_memory(memory, None);
                Err(fail(format!("video plane view: {e}")))
            }
        }
    }
}

/// Take imported `images` from the queue family `family` that wrote them (`acquire`), or give
/// them back to it. A decoder leaves its surfaces in `GENERAL`; they are read in the fragment
/// stage in between.
fn ownership(cx: &Context, commands: vk::CommandBuffer, images: &[&Image], family: u32, acquire: bool) {
    let ours = cx.queue_family;
    let barriers: Vec<vk::ImageMemoryBarrier> = images
        .iter()
        .map(|img| {
            let (old, new, from, to) = if acquire {
                (
                    vk::ImageLayout::GENERAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    family,
                    ours,
                )
            } else {
                (img.layout.get(), vk::ImageLayout::GENERAL, ours, family)
            };
            img.layout.set(new);
            vk::ImageMemoryBarrier::default()
                .src_access_mask(if acquire {
                    vk::AccessFlags::empty()
                } else {
                    vk::AccessFlags::SHADER_READ
                })
                .dst_access_mask(if acquire {
                    vk::AccessFlags::SHADER_READ
                } else {
                    vk::AccessFlags::empty()
                })
                .old_layout(old)
                .new_layout(new)
                .src_queue_family_index(from)
                .dst_queue_family_index(to)
                .image(img.image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
        })
        .collect();
    let (src, dst) = if acquire {
        (vk::PipelineStageFlags::TOP_OF_PIPE, vk::PipelineStageFlags::FRAGMENT_SHADER)
    } else {
        (vk::PipelineStageFlags::FRAGMENT_SHADER, vk::PipelineStageFlags::BOTTOM_OF_PIPE)
    };
    // SAFETY: a command buffer being recorded; the images are held by the arena.
    unsafe {
        cx.device.cmd_pipeline_barrier(
            commands,
            src,
            dst,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &barriers,
        );
    }
}

/// Transition `img` to `wanted` (or `GENERAL` when `DIVAX_GENERAL_LAYOUT=1`) if its layout
/// changed, returning the active layout.
fn use_layout(
    cx: &Context,
    commands: vk::CommandBuffer,
    img: &Image,
    wanted: vk::ImageLayout,
) -> vk::ImageLayout {
    let target = if optimal_layouts() {
        wanted
    } else {
        vk::ImageLayout::GENERAL
    };
    let old = img.layout.get();
    if old == target {
        return target;
    }
    let (src_stage, mut src_access) = layout_sync(old);
    if old == vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL {
        src_access = vk::AccessFlags::COLOR_ATTACHMENT_WRITE;
    } else if old == vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL {
        src_access = vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE;
    }
    let (dst_stage, dst_access) = layout_sync(target);
    let dependency = if old == FEEDBACK_LAYOUT || target == FEEDBACK_LAYOUT {
        vk::DependencyFlags::FEEDBACK_LOOP_EXT
    } else {
        vk::DependencyFlags::empty()
    };
    let b = vk::ImageMemoryBarrier::default()
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)
        .old_layout(old)
        .new_layout(target)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(img.image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: img.aspect,
            base_mip_level: 0,
            level_count: vk::REMAINING_MIP_LEVELS,
            base_array_layer: 0,
            layer_count: img.layers,
        });
    // SAFETY: a command buffer being recorded outside a render pass; `img` is live.
    unsafe {
        cx.device.cmd_pipeline_barrier(
            commands,
            src_stage,
            dst_stage,
            dependency,
            &[],
            &[],
            &[b],
        );
    }
    img.layout.set(target);
    target
}

/// Accumulate image layout transitions and flush them in one `vkCmdPipelineBarrier` instead of
/// emitting one driver flush per texture.
#[derive(Default)]
struct LayoutBatch {
    barriers: Vec<vk::ImageMemoryBarrier<'static>>,
    src_stage: vk::PipelineStageFlags,
    dst_stage: vk::PipelineStageFlags,
    dependency: vk::DependencyFlags,
}

impl LayoutBatch {
    fn push(&mut self, img: &Image, wanted: vk::ImageLayout) -> vk::ImageLayout {
        let target = if optimal_layouts() {
            wanted
        } else {
            vk::ImageLayout::GENERAL
        };
        let old = img.layout.get();
        if old == target {
            return target;
        }
        let (src_stage, mut src_access) = layout_sync(old);
        if old == vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL {
            src_access = vk::AccessFlags::COLOR_ATTACHMENT_WRITE;
        } else if old == vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL {
            src_access = vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE;
        }
        let (dst_stage, dst_access) = layout_sync(target);
        let dep = if old == FEEDBACK_LAYOUT || target == FEEDBACK_LAYOUT {
            vk::DependencyFlags::FEEDBACK_LOOP_EXT
        } else {
            vk::DependencyFlags::empty()
        };
        self.src_stage |= src_stage;
        self.dst_stage |= dst_stage;
        self.dependency |= dep;
        self.barriers.push(
            vk::ImageMemoryBarrier::default()
                .src_access_mask(src_access)
                .dst_access_mask(dst_access)
                .old_layout(old)
                .new_layout(target)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(img.image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: img.aspect,
                    base_mip_level: 0,
                    level_count: vk::REMAINING_MIP_LEVELS,
                    base_array_layer: 0,
                    layer_count: img.layers,
                }),
        );
        img.layout.set(target);
        target
    }

    fn flush(self, cx: &Context, commands: vk::CommandBuffer) {
        if self.barriers.is_empty() {
            return;
        }
        // SAFETY: a command buffer being recorded outside a render pass; every image is live.
        unsafe {
            cx.device.cmd_pipeline_barrier(
                commands,
                self.src_stage,
                self.dst_stage,
                self.dependency,
                &[],
                &[],
                &self.barriers,
            );
        }
    }
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        // Textures keep their mip chains here: fragment shaders let the GPU pick the level.
        divax_engine::wgsl::set_mipmaps(mipmaps());
        let cx = context::get()?;
        // GPU time per frame, where the queue writes timestamps.
        // SAFETY: queries about the device in use.
        unsafe {
            let limits = cx.instance.get_physical_device_properties(cx.physical).limits;
            let families = cx
                .instance
                .get_physical_device_queue_family_properties(cx.physical);
            let valid = families
                .get(cx.queue_family as usize)
                .is_some_and(|f| f.timestamp_valid_bits > 0);
            let tick = if valid { limits.timestamp_period } else { 0.0 };
            TICK.store(tick.to_bits(), Ordering::Relaxed);
        }
        let mut bindings = Vec::new();
        let storage = |binding: u32, stage: vk::ShaderStageFlags| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(stage)
        };
        let limits = &cx.properties.limits;
        let dynamic_offsets = limits.max_descriptor_set_storage_buffers_dynamic >= 4
            && limits.max_descriptor_set_uniform_buffers_dynamic >= 2
            && std::env::var_os("DIVAX_VULKAN_STATIC_SETS").is_none();
        let storage = |binding: u32, stage: vk::ShaderStageFlags| {
            let ty = if dynamic_offsets && DYNAMIC_BINDINGS.contains(&binding) {
                vk::DescriptorType::STORAGE_BUFFER_DYNAMIC
            } else {
                vk::DescriptorType::STORAGE_BUFFER
            };
            storage(binding, stage).descriptor_type(ty)
        };
        for b in 0..STREAM_BINDINGS + wgsl::MAX_STREAMS {
            bindings.push(storage(b, vk::ShaderStageFlags::VERTEX));
        }
        bindings.push(
            vk::DescriptorSetLayoutBinding::default()
                .binding(wgsl::VERTEX_UNIFORM_SA)
                .descriptor_type(if dynamic_offsets {
                    vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC
                } else {
                    vk::DescriptorType::UNIFORM_BUFFER
                })
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::VERTEX),
        );
        for b in FRAGMENT_BINDINGS..FRAGMENT_BINDINGS + 3 {
            bindings.push(storage(b, vk::ShaderStageFlags::FRAGMENT));
        }
        bindings.push(
            vk::DescriptorSetLayoutBinding::default()
                .binding(wgsl::FRAGMENT_UNIFORM_SA)
                .descriptor_type(if dynamic_offsets {
                    vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC
                } else {
                    vk::DescriptorType::UNIFORM_BUFFER
                })
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        );
        for u in 0..MAX_UNITS {
            bindings.push(
                vk::DescriptorSetLayoutBinding::default()
                    .binding(TEXTURE_BINDINGS + u)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            );
            bindings.push(
                vk::DescriptorSetLayoutBinding::default()
                    .binding(SAMPLER_BINDINGS + u)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            );
        }
        let show_bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        ];
        // SAFETY: plain object creation.
        let (
            set_layout,
            layout,
            show_set_layout,
            show_layout,
            conv_set_layout,
            conv_layout,
            show_sampler,
        ) = unsafe {
            let set_layout = cx
                .device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .map_err(vkerr("descriptor layout"))?;
            let sets = [set_layout];
            let layout = cx
                .device
                .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&sets), None)
                .map_err(vkerr("pipeline layout"))?;
            let show_set_layout = cx
                .device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&show_bindings),
                    None,
                )
                .map_err(vkerr("descriptor layout"))?;
            let sets = [show_set_layout];
            let show_layout = cx
                .device
                .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&sets), None)
                .map_err(vkerr("pipeline layout"))?;
            let show_sampler = cx
                .device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::LINEAR)
                        .min_filter(vk::Filter::LINEAR)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                    None,
                )
                .map_err(vkerr("sampler"))?;
            let nearest = cx
                .device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::NEAREST)
                        .min_filter(vk::Filter::NEAREST)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                    None,
                )
                .map_err(vkerr("sampler"))?;
            let conv_bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(2)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(3)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(4)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(5)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            ];
            let conv_set_layout = cx
                .device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&conv_bindings),
                    None,
                )
                .map_err(vkerr("descriptor layout"))?;
            let sets = [conv_set_layout];
            let conv_layout = cx
                .device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().set_layouts(&sets),
                    None,
                )
                .map_err(vkerr("pipeline layout"))?;
            (
                set_layout,
                layout,
                show_set_layout,
                show_layout,
                conv_set_layout,
                conv_layout,
                (show_sampler, nearest),
            )
        };
        let (show_sampler, nearest) = show_sampler;
        let mut arenas = Vec::new();
        for _ in 0..IN_FLIGHT {
            arenas.push(Arena::new(cx)?);
        }
        // Hardware-decoded video stays on the GPU when its surfaces can be imported here.
        if (cx.dma_buf.is_some() || cx.video_decode) && cx.dynamic {
            divax_engine::video_frames::attach();
        }
        let front = if std::env::var("DIVAX_FRONT_FACE").is_ok_and(|v| v == "cw") {
            vk::FrontFace::CLOCKWISE
        } else {
            vk::FrontFace::COUNTER_CLOCKWISE
        };
        Ok(Self {
            cx,
            conv_set_layout,
            conv_layout,
            convs: HashMap::default(),
            video_planes: HashMap::default(),
            shader_cache: None,
            cache_dir: None,
            pipeline_cache: vk::PipelineCache::null(),
            cache_saves: Vec::new(),
            pipelines_made: 0,
            completed: None,
            set_layout,
            dynamic_offsets,
            layout,
            show_set_layout,
            show_layout,
            show: HashMap::default(),
            show_sampler,
            nearest,
            blits: HashMap::default(),
            programs: HashMap::default(),
            vertex: HashMap::default(),
            fragment: HashMap::default(),
            pipelines: HashMap::default(),
            deferred: None,
            compiling: HashMap::default(),
            async_tx: None,
            async_rx: None,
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
            late_compiles: 0,
            samplers: HashMap::default(),
            textures: HashMap::default(),
            texture_bytes: 0,
            max_texture_bytes: divax_engine::texture_budget_bytes(),
            copies: HashMap::default(),
            stale: HashMap::default(),
            depths: HashMap::default(),
            rt_pool: HashMap::default(),
            rt_pool_bytes: 0,
            yuv_cache: Vec::new(),
            yuv_pool: Vec::new(),
            surfaces: BTreeMap::new(),
            rescaled: BTreeMap::new(),
            arenas,
            kept: Kept::default(),
            frame: 0,
            scale_q: 4,
            drawing_scale: 1.0,
            front,
            pending: None,
            guest: None,
            done: None,
            bound: vk::Pipeline::null(),
            feedback_target: None,
            passes: Default::default(),
            overlay: None,
            overlay_tex: None,
            overlay_pool: Vec::new(),
            over: HashMap::default(),
        })
    }

    /// Whether the GPU reads the game's memory in place ([`Renderer::set_guest`]): with
    /// `VK_EXT_external_memory_host` (Mesa, NVIDIA and AMD's drivers have it), when
    /// `DIVAX_ZERO_COPY=1` asks for it.
    ///
    /// Not the default: measured on Intel UHD 630 (Mesa 25), reading in place saved 8 % of the
    /// CPU time but showed a frame twice about three times as often as copying (43 against 12
    /// repeated refreshes in 115 s). The game's memory is cached and the GPU snoops it, where the
    /// copies go to write-combined memory it reads straight.
    pub fn can_read_guest(&self) -> bool {
        std::env::var_os("DIVAX_ZERO_COPY").is_some_and(|v| v != "0")
            && self.cx.host_memory.as_ref().is_some_and(|(_, align)| {
            (GUEST_STEP as u64).is_multiple_of(*align) && (GUEST_ALIGN as u64).is_multiple_of(*align)
        })
    }

    /// Read draws' memory straight from the guest space at `base` (`size` bytes, page aligned),
    /// imported as GPU buffers window by window, with no copy. `version` tells when a texture
    /// changed.
    pub fn set_guest(
        &mut self,
        base: *mut u8,
        size: usize,
        version: fn(u32, u32, u64) -> u64,
    ) -> Result<(), String> {
        if !self.can_read_guest() {
            return Err("this GPU cannot read the game's memory in place".into());
        }
        if base.is_null() || !(base as usize).is_multiple_of(GUEST_ALIGN) {
            return Err("the game's memory is not aligned for the GPU".into());
        }
        self.guest = Some(Rc::new(GuestView {
            base,
            size,
            version,
            windows: Default::default(),
        }));
        Ok(())
    }

    pub fn has_guest(&self) -> bool {
        self.guest.is_some()
    }

    /// The last finished frame's GPU time, where the queue has timestamps.
    pub fn gpu_seconds(&self) -> Option<f32> {
        frame_stats().0.map(|ms| ms / 1000.0)
    }

    /// Call `f` with each frame's index once the GPU has finished it.
    ///
    /// A thread waits on a timeline semaphore each frame's submit signals and reports the frame
    /// the moment the GPU is done: in direct mode the game waits for that before it writes over
    /// what the frame drew from.
    pub fn on_completed(&mut self, f: Completed) {
        self.completed = Some(f);
        if self.done.is_some() {
            return;
        }
        let cx = self.cx;
        let mut kind = vk::SemaphoreTypeCreateInfo::default()
            .semaphore_type(vk::SemaphoreType::TIMELINE)
            .initial_value(0);
        // SAFETY: plain object creation; it lives as long as the process (the waiting thread
        // holds it).
        let Ok(timeline) = (unsafe {
            cx.device
                .create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut kind), None)
        }) else {
            return;
        };
        let (send, receive) = std::sync::mpsc::channel::<(u64, u64)>();
        let started = std::thread::Builder::new()
            .name("divax-gpu-done".into())
            .spawn(move || {
                for (value, index) in receive {
                    let semaphores = [timeline];
                    let values = [value];
                    let info = vk::SemaphoreWaitInfo::default()
                        .semaphores(&semaphores)
                        .values(&values);
                    for _ in 0..10 {
                        // SAFETY: a timeline semaphore of this device.
                        match cx.wait_semaphores(&info, 200_000_000) {
                            Ok(()) => {
                                f(index);
                                break;
                            }
                            Err(vk::Result::TIMEOUT) => {}
                            Err(_) => break,
                        }
                    }
                }
            });
        if started.is_ok() {
            self.done = Some((timeline, 0, send));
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
    /// The render scale of a `width` × `height` surface. A surface the game draws its scene
    /// into below the screen's size (720 × 408 for a 960 × 544 screen, as many PS Vita games
    /// do to save the handheld's GPU) is drawn at the output's size instead, not stretched up
    /// to it: the picture has the output's pixels, as a PC game would. `DIVAX_GAME_RESOLUTION=1`
    /// keeps the game's own sizes.
    fn full_post() -> bool {
        static FULL_POST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *FULL_POST.get_or_init(|| {
            std::env::var_os("DIVAX_FULL_POST").is_some_and(|v| v != "0")
        })
    }

    fn surface_scale(&self, width: u32, height: u32) -> f32 {
        static GAME: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let base = self.scale_q as f32 / 4.0;
        let full_post = Self::full_post();
        let (sw, sh) = (960, 544);
        // Oversized post-process blur/bloom atlases (e.g. 1152×768 RGBA16F) hold low-res passes
        // smaller than the screen: keep them at 1x instead of burning 4× fillrate and bandwidth.
        if !full_post && width > sw && height > sh {
            return base.min(1.0);
        }
        let game = *GAME.get_or_init(|| {
            std::env::var_os("DIVAX_GAME_RESOLUTION").is_some_and(|v| v != "0")
        });
        if game || width >= sw || height >= sh || width * 2 < sw || height * 2 < sh {
            return base;
        }
        // The scene's aspect is the screen's: scaled so the larger share fills it.
        let fill = (sw as f32 / width as f32).min(sh as f32 / height as f32);
        if (width as f32 * fill / sw as f32 - height as f32 * fill / sh as f32).abs() > 0.02 {
            return base;
        }
        base * fill
    }

    /// Compute the effective render scale for a scene. Auxiliary 1-draw non-depth surfaces
    /// (video/LUT copies like 512×512 / 720×512 and small bloom passes) stay at 1x unless
    /// `DIVAX_FULL_POST=1`. Optional boost for sub-native 3D viewports is opt-in via
    /// `DIVAX_BOOST_3D=1` so `scale_q` / DRS stays the single deterministic resolution controller.
    fn scene_scale(&self, scene: &Scene, displayed: u32) -> f32 {
        static GAME: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static BOOST_3D: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let base = self.surface_scale(scene.color.width, scene.color.height);
        if !Self::full_post()
            && scene.color.data != displayed
            && scene.depth.is_none()
            && scene.draws.len() == 1
            && scene.color.width <= 720
            && scene.color.height <= 512
        {
            return base.min(1.0);
        }
        let boost_3d = *BOOST_3D.get_or_init(|| {
            std::env::var_os("DIVAX_BOOST_3D").is_some_and(|v| v != "0")
        });
        let game = *GAME.get_or_init(|| {
            std::env::var_os("DIVAX_GAME_RESOLUTION").is_some_and(|v| v != "0")
        });
        if !boost_3d
            || game
            || scene.color.data == displayed
            || scene.color.width < 960
            || scene.color.height < 512
            || scene.draws.len() < 2
        {
            return base;
        }
        let (mut max_w, mut max_h) = (0u32, 0u32);
        let mut saw_clip = false;
        for d in &scene.draws {
            if let (0x8000_0000, [_, _, x1, y1]) = d.state.region_clip {
                saw_clip = true;
                max_w = max_w.max(x1.saturating_add(1));
                max_h = max_h.max(y1.saturating_add(1));
            }
        }
        if !saw_clip || max_w == 0 || max_h == 0 {
            return base;
        }
        if (480..920).contains(&max_w) && (272..520).contains(&max_h) {
            let fill = (960.0 / max_w as f32).min(544.0 / max_h as f32).min(1.5);
            return base * fill;
        }
        base
    }

    fn color_rt_usage(&self) -> vk::ImageUsageFlags {
        vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST
            // A pass may sample the surface it draws to (feedback loop layout). Only set
            // this usage bit when feedback loops are enabled so drivers keep lossless color
            // compression (CCS_E / DCC / AFBC / UBWC) active on every render target.
            | if self.cx.feedback_loop && feedback_loops() {
                vk::ImageUsageFlags::ATTACHMENT_FEEDBACK_LOOP_EXT
            } else {
                vk::ImageUsageFlags::empty()
            }
    }

    fn copy_rt_usage() -> vk::ImageUsageFlags {
        vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::COLOR_ATTACHMENT
    }

    fn rt_est_bytes(tex: &Tex) -> usize {
        let bpp = if tex.format == vk::Format::R16G16B16A16_SFLOAT { 8 } else { 4 };
        (tex.width as usize).saturating_mul(tex.height as usize).saturating_mul(bpp)
    }

    fn alloc_rt(
        &mut self,
        format: vk::Format,
        width: u32,
        height: u32,
        usage: vk::ImageUsageFlags,
    ) -> Result<Tex, String> {
        let key = (format, width.max(1), height.max(1), usage.as_raw());
        if let Some(list) = self.rt_pool.get_mut(&key)
            && let Some(idx) = list.iter().position(|t| Rc::strong_count(t) == 1)
        {
            let tex = list.swap_remove(idx);
            self.rt_pool_bytes = self.rt_pool_bytes.saturating_sub(Self::rt_est_bytes(&tex));
            if list.is_empty() {
                self.rt_pool.remove(&key);
            }
            if format == DEPTH_FORMAT {
                use_layout(
                    self.cx,
                    self.commands(),
                    &tex,
                    vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                );
            } else if !optimal_layouts() {
                use_layout(self.cx, self.commands(), &tex, vk::ImageLayout::GENERAL);
            }
            self.hold(tex.clone());
            return Ok(tex);
        }
        self.image(format, width, height, usage, false)
    }

    fn recycle_rt(&mut self, tex: Tex, usage: vk::ImageUsageFlags) {
        if !tex.owned {
            return;
        }
        let key = (tex.format, tex.width, tex.height, usage.as_raw());
        let list = self.rt_pool.entry(key).or_default();
        if list.len() >= 6 {
            return;
        }
        self.rt_pool_bytes = self.rt_pool_bytes.saturating_add(Self::rt_est_bytes(&tex));
        list.push(tex);
    }

    pub fn set_scale_q(&mut self, scale_q: u32) {
        let scale_q = scale_q.clamp(2, 32);
        if self.scale_q != scale_q {
            self.scale_q = scale_q;
            let old = std::mem::take(&mut self.surfaces);
            self.rescaled.extend(old);
            let depths: Vec<_> = self.depths.drain().map(|(_, t)| t).collect();
            for d in depths {
                self.recycle_rt(d, vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT);
            }
            let copy_usage = Self::copy_rt_usage();
            let copies: Vec<_> = self.copies.drain().map(|(_, t)| t).collect();
            for c in copies {
                self.recycle_rt(c, copy_usage);
            }
            self.stale.clear();
        }
    }

    pub fn device_name(&self) -> String {
        self.cx.name.clone()
    }

    fn arena(&mut self) -> &mut Arena {
        &mut self.arenas[self.frame % IN_FLIGHT]
    }

    fn commands(&self) -> vk::CommandBuffer {
        self.arenas[self.frame % IN_FLIGHT].commands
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

    /// A new image in the `GENERAL` layout (recorded into this frame's commands).
    fn image(
        &mut self,
        format: vk::Format,
        width: u32,
        height: u32,
        usage: vk::ImageUsageFlags,
        cube: bool,
    ) -> Result<Tex, String> {
        self.image_levels(format, width, height, usage, cube, 1)
    }

    /// [`Self::image`] with `levels` mip levels.
    fn image_levels(
        &mut self,
        format: vk::Format,
        width: u32,
        height: u32,
        usage: vk::ImageUsageFlags,
        cube: bool,
        levels: u32,
    ) -> Result<Tex, String> {
        let levels = levels.max(1);
        let cx = self.cx;
        let depth = format == DEPTH_FORMAT;
        let aspect = if depth {
            vk::ImageAspectFlags::DEPTH
        } else {
            vk::ImageAspectFlags::COLOR
        };
        let layers = if cube { 6 } else { 1 };
        // SAFETY: plain object creation; on failure what was made is destroyed.
        let made = unsafe {
            let image = cx
                .device
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .flags(if cube {
                            vk::ImageCreateFlags::CUBE_COMPATIBLE
                        } else {
                            vk::ImageCreateFlags::empty()
                        })
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(format)
                        .extent(vk::Extent3D {
                            width: width.max(1),
                            height: height.max(1),
                            depth: 1,
                        })
                        .mip_levels(levels)
                        .array_layers(layers)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(usage)
                        .initial_layout(vk::ImageLayout::UNDEFINED),
                    None,
                )
                .map_err(vkerr("cannot allocate a GPU texture"))?;
            let needs = cx.device.get_image_memory_requirements(image);
            let kind = cx
                .memory_type(needs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|| cx.memory_type(needs.memory_type_bits, vk::MemoryPropertyFlags::empty()));
            let memory = kind.and_then(|k| crate::heap::alloc(cx, needs, k).ok());
            let Some(memory) = memory else {
                cx.device.destroy_image(image, None);
                return Err("cannot allocate a GPU texture".into());
            };
            let bound = cx.device.bind_image_memory(image, memory.memory, memory.offset);
            let view = bound.and_then(|()| {
                cx.device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(if cube {
                            vk::ImageViewType::CUBE
                        } else {
                            vk::ImageViewType::TYPE_2D
                        })
                        .format(format)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: aspect,
                            base_mip_level: 0,
                            level_count: levels,
                            base_array_layer: 0,
                            layer_count: layers,
                        }),
                    None,
                )
            });
            match view {
                Ok(view) => Rc::new(Image {
                    image,
                    memory,
                    view,
                    format,
                    width: width.max(1),
                    height: height.max(1),
                    aspect,
                    layers,
                    layout: std::cell::Cell::new(vk::ImageLayout::UNDEFINED),
                    owned: true,
                }),
                Err(e) => {
                    cx.device.destroy_image(image, None);
                    crate::heap::free(cx, memory);
                    return Err(format!("cannot allocate a GPU texture: {e}"));
                }
            }
        };
        if depth {
            use_layout(
                cx,
                self.commands(),
                &made,
                vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
            );
        } else if !optimal_layouts() {
            use_layout(cx, self.commands(), &made, vk::ImageLayout::GENERAL);
        }
        self.hold(made.clone());
        Ok(made)
    }

    /// Fill a colour image with zeros.
    fn black(&mut self, image: &Image) {
        let cx = self.cx;
        let commands = self.commands();
        barrier(cx, commands);
        let dst_layout = use_layout(cx, commands, image, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        // SAFETY: `image` is in `dst_layout`, made with TRANSFER_DST.
        unsafe {
            cx.device.cmd_clear_color_image(
                commands,
                image.image,
                dst_layout,
                &vk::ClearColorValue { float32: [0.0; 4] },
                &[color_range()],
            );
        }
    }

    fn sampler(&mut self, t: &Texture) -> Result<vk::Sampler, String> {
        let key = (t.mag_filter != 0, t.u_addr, t.v_addr, t.mip_filter != 0);
        if let Some(s) = self.samplers.get(&key) {
            return Ok(*s);
        }
        let filter = if key.0 {
            vk::Filter::LINEAR
        } else {
            vk::Filter::NEAREST
        };
        let wrap = |mode| match mode {
            0 => vk::SamplerAddressMode::REPEAT,
            1 => vk::SamplerAddressMode::MIRRORED_REPEAT,
            _ => vk::SamplerAddressMode::CLAMP_TO_EDGE,
        };
        let info = vk::SamplerCreateInfo::default()
            .mag_filter(filter)
            .min_filter(filter)
            .mipmap_mode(if key.3 {
                vk::SamplerMipmapMode::LINEAR
            } else {
                vk::SamplerMipmapMode::NEAREST
            })
            .address_mode_u(wrap(key.1))
            .address_mode_v(wrap(key.2))
            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            // An image's view holds the levels it has: one for most.
            .max_lod(if mipmaps() { vk::LOD_CLAMP_NONE } else { 0.0 });
        // SAFETY: plain object creation.
        let s = unsafe { self.cx.device.create_sampler(&info, None) }
            .map_err(vkerr("sampler"))?;
        self.samplers.insert(key, s);
        Ok(s)
    }

    /// A texture in memory, decoded (or raw-unswizzled for BC1/BC2/BC3) and uploaded.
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

    /// Hand a texture's decode to the worker threads: its packed bytes are owned
    /// by the job, the decode itself is pure CPU work.
    fn enqueue_texture(
        &mut self,
        hash: u64,
        t: Texture,
        hw_bc: Option<vk::Format>,
        data: &Data,
    ) -> bool {
        let Ok(size) = texture::top_level_size(&t) else {
            return false;
        };
        let end = if mipmaps() && !t.is_cube() {
            match texture::mip_chain(&t, if hw_bc.is_some() { 4 } else { 1 }) {
                Ok(chain) if chain.len() > 1 => match chain.last() {
                    Some((last, offset)) => match texture::top_level_size(last) {
                        Ok(s) => offset + s,
                        Err(_) => return false,
                    },
                    None => size,
                },
                _ => size,
            }
        } else {
            size
        };
        let Some(all) = data.bytes(t.data, end) else {
            return false;
        };
        let Some(tx) = self.tex_sender() else {
            return false;
        };
        self.pending_textures.insert((hash, t), std::time::Instant::now());
        tx.send(((hash, t), t, all, hw_bc)).is_ok()
    }

    /// The decode workers' channel, spawning them on first use.
    fn tex_sender(
        &mut self,
    ) -> Option<std::sync::mpsc::Sender<((u64, Texture), Texture, Vec<u8>, Option<vk::Format>)>> {
        if self.tex_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<((u64, Texture), Texture, Vec<u8>, Option<vk::Format>)>();
            let (done_tx, done_rx) =
                std::sync::mpsc::channel::<((u64, Texture), Result<DecodedTex, String>)>();
            self.tex_rx = Some(done_rx);
            let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx));
            let cx = self.cx;
            for _ in 0..async_threads(cx) {
                let jobs = std::sync::Arc::clone(&jobs);
                let done_tx = done_tx.clone();
                std::thread::spawn(move || loop {
                    let msg = jobs.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((key, t, all, hw_bc)) = msg else { break };
                    // A panicked worker must still answer, or the pending entry
                    // would wait out the stale timeout below.
                    let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        Self::decode_all(&t, &all, hw_bc)
                    }))
                    .unwrap_or_else(|_| Err("texture worker panicked".to_string()));
                    let _ = done_tx.send((key, made));
                });
            }
            self.tex_tx = Some(tx);
        }
        self.tex_tx.clone()
    }

    /// One level's pixels decoded: BC unswizzled in place, or expanded.
    fn decode_level(
        t: &Texture,
        bytes: &[u8],
        hw_bc: Option<vk::Format>,
    ) -> Result<(vk::Format, Vec<u8>), String> {
        Ok(if let Some(fmt) = hw_bc {
            (fmt, texture::unswizzle_bc(t, bytes).map_err(|e| e.to_string())?)
        } else if t.format >> 24 == texture::F16X4 {
            (
                vk::Format::R16G16B16A16_SFLOAT,
                texture::decode_f16x4(t, bytes).map_err(|e| e.to_string())?,
            )
        } else {
            (
                vk::Format::R8G8B8A8_UNORM,
                texture::decode_rgba8(t, bytes).map_err(|e| e.to_string())?,
            )
        })
    }

    /// A whole mip chain decoded from its packed bytes (`all` holds every level).
    fn decode_all(
        t: &Texture,
        all: &[u8],
        hw_bc: Option<vk::Format>,
    ) -> Result<DecodedTex, String> {
        let size = texture::top_level_size(t).map_err(|e| e.to_string())? as usize;
        let (format, raw) = Self::decode_level(t, &all[..size.min(all.len())], hw_bc)?;
        let mut lower = Vec::new();
        if mipmaps() && !t.is_cube() {
            let chain = texture::mip_chain(t, if hw_bc.is_some() { 4 } else { 1 })
                .map_err(|e| e.to_string())?;
            for (level, offset) in &chain[1..] {
                match Self::decode_level(level, &all[*offset as usize..], hw_bc) {
                    Ok((_, pixels)) => lower.push((*level, pixels)),
                    Err(_) => break,
                }
            }
        }
        Ok((format, raw, lower))
    }

    /// Decode on this thread (no workers, or a build stuck past its timeout).
    fn decode_sync(
        &self,
        t: &Texture,
        data: &Data,
        hw_bc: Option<vk::Format>,
    ) -> Result<DecodedTex, String> {
        if mipmaps() && !t.is_cube() {
            if let Ok(chain) = texture::mip_chain(t, if hw_bc.is_some() { 4 } else { 1 })
                && let Some((last, offset)) = chain.last().filter(|_| chain.len() > 1)
            {
                let end = offset + texture::top_level_size(last).map_err(|e| e.to_string())?;
                if let Some(all) = data.bytes(t.data, end) {
                    return Self::decode_all(t, &all, hw_bc);
                }
            }
        }
        let size = texture::top_level_size(t).map_err(|e| e.to_string())?;
        let bytes = data.bytes(t.data, size).ok_or("no texture data")?;
        let (format, raw) = Self::decode_level(t, &bytes, hw_bc)?;
        Ok((format, raw, Vec::new()))
    }

    /// Whether this frame may still take `cost` more bytes of texture uploads:
    /// a transition's worth of new textures is spread over frames (image
    /// allocation and staging copies are host work, and dozens at once stall
    /// the frame they land in) instead of stalling one of them. The first
    /// texture of a frame always goes through.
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
            Some(g) => divax_engine::video_frames::key_at(t.data)
                .unwrap_or_else(|| (g.version)(t.data, size, data.frame)),
            None => {
                data.find(t.data, size)
                    .filter(|(_, at)| *at == 0)
                    .ok_or("no texture data")?
                    .0
            }
        };
        let now = self.frame as u64;
        if let Some(found) = self.textures.get_mut(&(hash, *t)) {
            found.1 = now;
            let tex = found.0.clone();
            self.hold(tex.clone());
            return Ok(tex);
        }
        if let Some(pos) = self.yuv_cache.iter().position(|(k, _)| k == &(hash, *t)) {
            let entry = self.yuv_cache.remove(pos);
            let tex = entry.1.clone();
            self.yuv_cache.push(entry);
            self.hold(tex.clone());
            return Ok(tex);
        }
        if let Some(frame) = divax_engine::video_frames::frame(hash) {
            let s = &frame.surface;
            let picture_typed = (t.format >> 24) == texture::YUV420P2
                && !t.is_cube()
                && t.width.is_multiple_of(2)
                && t.height.is_multiple_of(2)
                && t.width <= s.width
                && t.height <= s.height;
            if picture_typed {
                return self.video_frame(t, &frame, (hash, *t), now, size);
            }
            // Another texture (e.g. BC3) now lives at the picture's address: drop the
            // stale mapping and upload it as itself, instead of turning GPU video off
            // for the whole session (which made movies copy through the CPU).
            divax_engine::video_frames::forget(t.data);
        }
        let base = t.format >> 24;
        let swiz = (t.format >> 12) & 7;
        let cube = t.is_cube();
        let faces = if cube { 6 } else { 1 };
        // Swizzled block-compressed textures stay compressed too: the blocks keep their 4×4
        // layout, only their order changes (`unswizzle_bc`), so 8×8 and up take a quarter (BC1)
        // or half (BC2/3) of what an RGBA8 expansion costs in memory and texture bandwidth.
        // Only power-of-two block grids can be kept: a smaller level's swizzle indexes past the
        // tightly sized top level otherwise.
        let pow2_blocks = |n: u32| n.div_ceil(4).is_power_of_two();
        let keep_blocks = swiz == 0 || (bc_swizzled() && pow2_blocks(t.width) && pow2_blocks(t.height));
        let hw_bc = if self.cx.bc
            && keep_blocks
            && t.width >= 4
            && t.height >= 4
            && t.width.is_multiple_of(4)
            && t.height.is_multiple_of(4)
        {
            match base {
                texture::UBC1 => Some(vk::Format::BC1_RGBA_UNORM_BLOCK),
                texture::UBC2 => Some(vk::Format::BC2_UNORM_BLOCK),
                texture::UBC3 => Some(vk::Format::BC3_UNORM_BLOCK),
                _ => None,
            }
        } else {
            None
        };
        count_texture(base, hw_bc.is_some(), size);
        // Photo and video textures (NV12/I420) sample as RGB on the GPU through a YCbCr
        // conversion: no CPU pass over every frame, and 1.5 bytes a texel uploaded rather
        // than 4.
        if !cube
            && (base == texture::YUV420P2 || base == texture::YUV420P3)
            && t.width.is_multiple_of(2)
            && t.height.is_multiple_of(2)
            && self.cx.dynamic
            && !(mipmaps() && t.mip_count > 1)
        {
            // The texture's bytes are read only here, on the paths that consume
            // them (the decode workers and the synchronous fallback read guest
            // memory themselves): copying every new texture up front cost
            // ~18 ms in one frame at song starts, most of it for draws that
            // then waited on the workers anyway.
            let bytes = data.bytes(t.data, size).ok_or("no texture data")?;
            return self.upload_yuv(t, &bytes, (hash, *t), now, size);
        }
        // Decoding (unswizzle, RGBA expansion) is the slowest CPU work a new
        // texture brings, and transitions bring many at once: workers decode,
        // and this draw waits for the pixels instead of stalling the frame.
        // The smaller levels ride along in the same job (the GPU picks one by
        // the texture's size on screen, as the console does).
        self.drain_textures();
        if let Some(e) = self.tex_errors.get(&(hash, *t)) {
            return Err(e.clone());
        }
        let pending = self.pending_textures.get(&(hash, *t)).copied();
        if let Some((_, raw, lower)) = self.decoded_textures.get(&(hash, *t)) {
            let cost = raw.len() as u64 + lower.iter().map(|l| l.1.len() as u64).sum::<u64>();
            if !self.upload_budget(cost) {
                return Err(COMPILING.into());
            }
        }
        let (format, raw, lower) = match self.decoded_textures.remove(&(hash, *t)) {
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
                Some(_) => {
                    self.pending_textures.remove(&(hash, *t));
                    if self.enqueue_texture(hash, *t, hw_bc, data) {
                        return Err(COMPILING.into());
                    }
                    self.decode_sync(t, data, hw_bc)?
                }
                None => {
                    if self.enqueue_texture(hash, *t, hw_bc, data) {
                        return Err(COMPILING.into());
                    }
                    self.decode_sync(t, data, hw_bc)?
                }
            },
        };
        self.upload_spend(raw.len() as u64 + lower.iter().map(|l| l.1.len() as u64).sum::<u64>());
        if cube && t.width != t.height {
            return Err("cube face is not square".into());
        }
        let made = self.image_levels(
            format,
            t.width,
            t.height,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            cube,
            1 + lower.len() as u32,
        )?;
        let cx = self.cx;
        let mut level_regions = Vec::with_capacity(lower.len());
        for (i, (level, pixels)) in lower.iter().enumerate() {
            let (b, at) = self.arena().alloc(cx, pixels)?;
            level_regions.push((
                b,
                vk::BufferImageCopy {
                    buffer_offset: at as u64,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: i as u32 + 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D {
                        width: level.width,
                        height: level.height,
                        depth: 1,
                    },
                },
            ));
        }
        let (staging, at) = self.arena().alloc(cx, &raw)?;
        let face = raw.len() / faces;
        let regions: Vec<vk::BufferImageCopy> = (0..faces)
            .map(|i| vk::BufferImageCopy {
                buffer_offset: (at + i * face) as u64,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: i as u32,
                    layer_count: 1,
                },
                image_offset: vk::Offset3D::default(),
                image_extent: vk::Extent3D {
                    width: t.width,
                    height: t.height,
                    depth: 1,
                },
            })
            .collect();
        let timed = self.arena().time_pass(cx, t.width, t.height, UPLOAD_PASS);
        let commands = self.commands();
        barrier(cx, commands);
        let dst_layout = use_layout(cx, commands, &made, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        // SAFETY: the staging range holds every face; `made` is in `dst_layout`.
        unsafe {
            cx.device.cmd_copy_buffer_to_image(
                commands,
                staging.buffer,
                made.image,
                dst_layout,
                &regions,
            );
            for (buffer, region) in &level_regions {
                cx.device.cmd_copy_buffer_to_image(
                    commands,
                    buffer.buffer,
                    made.image,
                    dst_layout,
                    std::slice::from_ref(region),
                );
            }
        }
        use_layout(cx, commands, &made, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        self.arena().pass_done(cx, timed);
        let tex_bytes = raw.len() + lower.iter().map(|l| l.1.len()).sum::<usize>();
        self.cache_texture((hash, *t), made.clone(), now, tex_bytes);
        Ok(made)
    }

    /// A hardware-decoded picture that stayed on the GPU: its surface's planes, imported once,
    /// go through the same conversion as uploaded NV12. A picture this cannot take turns the
    /// decoders back to writing the game's memory.
    fn video_frame(
        &mut self,
        t: &Texture,
        frame: &Arc<divax_engine::video_frames::GpuFrame>,
        key: (u64, Texture),
        now: u64,
        size: u32,
    ) -> Result<Tex, String> {
        let s = &frame.surface;
        let fits = t.format >> 24 == texture::YUV420P2
            && !t.is_cube()
            && self.cx.dynamic
            && t.width.is_multiple_of(2)
            && t.height.is_multiple_of(2)
            && t.width <= s.width
            && t.height <= s.height;
        let planes = if fits {
            match self.video_planes.get(&(s.id, t.width, t.height)) {
                Some(p) => Ok(p.clone()),
                None => self.import_planes(s, t.width, t.height),
            }
        } else {
            Err(format!(
                "a {}x{} texture of format 0x{:08x} over a {}x{} picture",
                t.width, t.height, t.format, s.width, s.height
            ))
        };
        let (luma, chroma) = match planes {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[vulkan] video stays in the game's memory: {e}");
                divax_engine::video_frames::refuse();
                return Err(e);
            }
        };
        static SAID: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if SAID.set(()).is_ok() {
            eprintln!(
                "[vulkan] video: the decoder's surfaces are sampled in place ({}x{}, modifier 0x{:x}): no copy",
                s.width, s.height, s.modifier
            );
        }
        // The decoder does not reuse the surface while this frame's commands may read it.
        self.hold(Rc::new(frame.clone()));
        self.hold(luma.clone());
        self.hold(chroma.clone());
        let family = if self.cx.foreign_queue {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else {
            vk::QUEUE_FAMILY_EXTERNAL
        };
        // DMA-BUF planes arrive from the external family; a Vulkan-decoded image is already
        // in this device (its layout transition rides `use_layout` in the conversion).
        let foreign = if s.vk_image != 0 { None } else { Some(family) };
        self.convert_yuv(t, &luma, &chroma, None, foreign, key, now, size)
    }

    /// Import the luma (R8) and chroma (RG8) planes of `s`, `width` × `height` of it.
    fn import_planes(
        &mut self,
        s: &divax_engine::video_frames::Surface,
        width: u32,
        height: u32,
    ) -> Result<(Tex, Tex), String> {
        if self.video_planes.len() >= 64 {
            self.video_planes.clear();
        }
        if s.vk_image != 0 {
            // Decoded by Vulkan video in this device: view its planes in place (the image
            // stays in VIDEO_DECODE_DST until the conversion pass samples it).
            use ash::vk::Handle as _;
            let image = vk::Image::from_raw(s.vk_image);
            let plane_view = |format: vk::Format, aspect: vk::ImageAspectFlags, w: u32, h: u32| -> Result<Tex, String> {
                let view = unsafe {
                    self.cx.device.create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .image(image)
                            .view_type(vk::ImageViewType::TYPE_2D)
                            .format(format)
                            .subresource_range(vk::ImageSubresourceRange {
                                aspect_mask: aspect,
                                base_mip_level: 0,
                                level_count: 1,
                                base_array_layer: 0,
                                layer_count: 1,
                            }),
                        None,
                    )
                }
                .map_err(|e| format!("cannot view a decoded picture: {e}"))?;
                Ok(Rc::new(Image {
                    image,
                    memory: crate::heap::Allocation::null(),
                    view,
                    format,
                    width: w,
                    height: h,
                    aspect,
                    layers: 1,
                    layout: std::cell::Cell::new(vk::ImageLayout::VIDEO_DECODE_DST_KHR),
                    owned: false,
                }))
            };
            let luma = plane_view(vk::Format::R8_UNORM, vk::ImageAspectFlags::PLANE_0, width, height)?;
            let chroma = plane_view(vk::Format::R8G8_UNORM, vk::ImageAspectFlags::PLANE_1, width / 2, height / 2)?;
            self.video_planes
                .insert((s.id, width, height), (luma.clone(), chroma.clone()));
            return Ok((luma, chroma));
        }
        let luma = import_plane(self.cx, &s.luma, s.modifier, vk::Format::R8_UNORM, width, height)?;
        let chroma = import_plane(
            self.cx,
            &s.chroma,
            s.modifier,
            vk::Format::R8G8_UNORM,
            width / 2,
            height / 2,
        )?;
        self.video_planes
            .insert((s.id, width, height), (luma.clone(), chroma.clone()));
        Ok((luma, chroma))
    }

    /// Allocate or reuse a transient video plane / YUV conversion image from `yuv_pool`
    /// without stalling on `vkCreateImage` / `vkAllocateMemory`.
    fn alloc_yuv_image(
        &mut self,
        format: vk::Format,
        width: u32,
        height: u32,
        usage: vk::ImageUsageFlags,
    ) -> Result<Tex, String> {
        if let Some((_, tex)) = self.yuv_pool.iter().find(|(u, t)| {
            *u == usage
                && t.format == format
                && t.width == width
                && t.height == height
                && Rc::strong_count(t) == 1
        }) {
            return Ok(tex.clone());
        }
        let tex = self.image(format, width, height, usage, false)?;
        if self.yuv_pool.len() >= 24 {
            if let Some(idx) = self.yuv_pool.iter().position(|(_, t)| Rc::strong_count(t) == 1) {
                self.yuv_pool.remove(idx);
            }
        }
        if self.yuv_pool.len() < 24 {
            self.yuv_pool.push((usage, tex.clone()));
        }
        Ok(tex)
    }

    /// Convert an NV12 (`YUV420P2`) or I420 (`YUV420P3`) texture to RGBA8 on the GPU: the
    /// planes go up untouched and one full-screen pass does the colour conversion, so a video
    /// frame never takes a CPU pass over its pixels.
    fn upload_yuv(
        &mut self,
        t: &Texture,
        bytes: &[u8],
        key: (u64, Texture),
        now: u64,
        size: u32,
    ) -> Result<Tex, String> {
        let cx = self.cx;
        let base = t.format >> 24;
        let two = base == texture::YUV420P2;
        let (w, h) = (t.width, t.height);
        let h_aligned = h.next_multiple_of(2);
        let stride = if t.stride != 0 {
            t.stride
        } else {
            w.next_multiple_of(8)
        } as usize;
        let luma_len = stride * h_aligned as usize;
        // NV12 keeps U and V interleaved: a chroma row is a whole luma row's stride of bytes.
        // I420's two chroma planes have half of it each.
        let chroma_len = (if two { stride } else { stride / 2 }) * (h_aligned / 2) as usize;
        let total = if two {
            luma_len + chroma_len
        } else {
            luma_len + 2 * chroma_len
        };
        if bytes.len() < total {
            return Err("YUV texture data truncated".into());
        }
        let (cw, ch) = (w / 2, h_aligned / 2);
        let usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST;
        let luma = self.alloc_yuv_image(vk::Format::R8_UNORM, w, h_aligned, usage)?;
        let first = self.alloc_yuv_image(
            if two {
                vk::Format::R8G8_UNORM
            } else {
                vk::Format::R8_UNORM
            },
            cw,
            ch,
            usage,
        )?;
        let second = if two {
            None
        } else {
            Some(self.alloc_yuv_image(vk::Format::R8_UNORM, cw, ch, usage)?)
        };
        self.hold(luma.clone());
        self.hold(first.clone());
        if let Some(s) = &second {
            self.hold(s.clone());
        }
        static SAID: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if SAID.set(()).is_ok() {
            eprintln!(
                "[vulkan] YUV texture converted on the GPU ({} {}x{}): no CPU conversion",
                if two { "NV12" } else { "I420" },
                w,
                h
            );
        }
        // With `DIVAX_YUV_DEBUG=1`: log plane means and guest address so we can tell
        // a pre-decode black frame from a bad copy or a mismatched zero-copy address.
        if std::env::var_os("DIVAX_YUV_DEBUG").is_some_and(|v| v != "0") {
            static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = COUNT.fetch_add(1, Ordering::Relaxed);
            if n < 5 || n.is_multiple_of(120) {
                let mean = |s: &[u8]| {
                    s.iter().map(|&b| u32::from(b)).sum::<u32>() as f64 / s.len().max(1) as f64
                };
                let uv = &bytes[luma_len..total];
                let half = uv.len() / 2;
                eprintln!(
                    "[yuv] #{n} data=0x{:08x} {w}x{h} aligned={h_aligned} stride={stride} guest_stride={} total={total} y_mean={:.1} uv_top_mean={:.1} uv_bottom_mean={:.1} uv_len={}",
                    t.data,
                    t.stride,
                    mean(&bytes[..luma_len]),
                    mean(&uv[..half]),
                    mean(&uv[half..]),
                    uv.len(),
                );
            }
        }
        let (staging, at) = self.arena().alloc(cx, &bytes[..total])?;
        let commands = self.commands();
        barrier(cx, commands);
        let region = |offset: usize, texels: u32, width: u32, height: u32| vk::BufferImageCopy {
            buffer_offset: (at + offset) as u64,
            buffer_row_length: texels,
            buffer_image_height: 0,
            image_subresource: vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            },
            image_offset: vk::Offset3D::default(),
            image_extent: vk::Extent3D {
                width,
                height,
                depth: 1,
            },
        };
        let copy = |image: &Tex, region: vk::BufferImageCopy| {
            let layout = use_layout(cx, self.commands(), image, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            // SAFETY: the staging range holds this plane; the image is in `layout`.
            unsafe {
                cx.device.cmd_copy_buffer_to_image(
                    self.commands(),
                    staging.buffer,
                    image.image,
                    layout,
                    std::slice::from_ref(&region),
                );
            }
        };
        copy(&luma, region(0, stride as u32, w, h_aligned));
        if two {
            copy(&first, region(luma_len, (stride / 2) as u32, cw, ch));
        } else {
            copy(&first, region(luma_len, (stride / 2) as u32, cw, ch));
            if let Some(second) = &second {
                copy(
                    second,
                    region(luma_len + chroma_len, (stride / 2) as u32, cw, ch),
                );
            }
        }
        self.convert_yuv(t, &luma, &first, second.as_ref(), None, key, now, size)
    }

    /// One pass from the YUV planes to an RGBA8 texture, cached under `key`. `foreign`: the
    /// planes are imported (a decoder's surface) and are taken from, and given back to, the
    /// queue family that wrote them around the pass.
    #[allow(clippy::too_many_arguments)]
    fn convert_yuv(
        &mut self,
        t: &Texture,
        luma: &Tex,
        first: &Tex,
        second: Option<&Tex>,
        foreign: Option<u32>,
        key: (u64, Texture),
        now: u64,
        size: u32,
    ) -> Result<Tex, String> {
        let cx = self.cx;
        let (w, h) = (t.width, t.height);
        if let Some(family) = foreign {
            ownership(cx, self.commands(), &[luma, first], family, true);
        }
        let out = self.alloc_yuv_image(
            vk::Format::R8G8B8A8_UNORM,
            w,
            h,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::COLOR_ATTACHMENT,
        )?;
        self.hold(out.clone());
        let three = second.is_some();
        let model = u8::from((t.format >> 13) & 1 != 0);
        let variant = model + if three { 2 } else { 0 };
        let timed = self.arena().time_pass(cx, w, h, UPLOAD_PASS);
        let commands = self.commands();
        barrier(cx, commands);
        let y_l = use_layout(cx, commands, luma, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let u_l = use_layout(cx, commands, first, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let v_img = second.unwrap_or(first);
        let v_l = use_layout(cx, commands, v_img, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let out_l = use_layout(cx, commands, &out, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
        let (conv_set_layout, conv_layout, sampler) =
            (self.conv_set_layout, self.conv_layout, self.show_sampler);
        let set = self.arena().set(cx, conv_set_layout)?;
        let image_info = |view, layout| {
            [vk::DescriptorImageInfo {
                sampler: vk::Sampler::null(),
                image_view: view,
                image_layout: layout,
            }]
        };
        let sampler_info = [vk::DescriptorImageInfo {
            sampler,
            image_view: vk::ImageView::null(),
            image_layout: vk::ImageLayout::UNDEFINED,
        }];
        let infos = [
            (0u32, image_info(luma.view, y_l)),
            (1, sampler_info),
            (2, image_info(first.view, u_l)),
            (3, sampler_info),
            (4, image_info(v_img.view, v_l)),
            (5, sampler_info),
        ];
        let writes: Vec<vk::WriteDescriptorSet<'_>> = infos
            .iter()
            .map(|(binding, info)| {
                let ty = if *binding % 2 == 0 {
                    vk::DescriptorType::SAMPLED_IMAGE
                } else {
                    vk::DescriptorType::SAMPLER
                };
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(*binding)
                    .descriptor_type(ty)
                    .image_info(info)
            })
            .collect();
        // SAFETY: a set of this frame's pool, not yet used by any command.
        unsafe { cx.device.update_descriptor_sets(&writes, &[]) };
        let pipeline = self.conv_pipeline(out.format, variant)?;
        let color = [vk::RenderingAttachmentInfo::default()
            .image_view(out.view)
            .image_layout(out_l)
            .load_op(vk::AttachmentLoadOp::DONT_CARE)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let area = vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: vk::Extent2D {
                width: w,
                height: h,
            },
        };
        // SAFETY: a command buffer being recorded; every image and the set are held by the arena.
        unsafe {
            if cx.dynamic {
                cx.device.cmd_begin_rendering(
                    commands,
                    &vk::RenderingInfo::default()
                        .render_area(area)
                        .layer_count(1)
                        .color_attachments(&color),
                );
            } else {
                let pass = self.render_pass((
                    out.format,
                    out_l,
                    vk::AttachmentLoadOp::DONT_CARE,
                    None,
                ))?;
                let framebuffer = self.framebuffer(pass, &[out.view], vk::Extent2D {
                    width: out.width,
                    height: out.height,
                })?;
                cx.device.cmd_begin_render_pass(
                    commands,
                    &vk::RenderPassBeginInfo::default()
                        .render_pass(pass)
                        .framebuffer(framebuffer)
                        .render_area(area),
                    vk::SubpassContents::INLINE,
                );
            }
            cx.device.cmd_set_viewport(
                commands,
                0,
                &[vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: w as f32,
                    height: h as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            cx.device.cmd_set_scissor(commands, 0, &[area]);
            cx.device.cmd_bind_pipeline(
                commands,
                vk::PipelineBindPoint::GRAPHICS,
                pipeline,
            );
            self.bound = pipeline;
            if cx.dynamic {
                cx.device
                    .cmd_set_cull_mode(commands, vk::CullModeFlags::NONE);
                cx.device.cmd_set_front_face(commands, self.front);
                cx.device.cmd_set_depth_test_enable(commands, false);
                cx.device.cmd_set_depth_write_enable(commands, false);
            }
            cx.device.cmd_bind_descriptor_sets(
                commands,
                vk::PipelineBindPoint::GRAPHICS,
                conv_layout,
                0,
                &[set],
                &[],
            );
            cx.device.cmd_draw(commands, 3, 1, 0, 0);
            if cx.dynamic {
                cx.device.cmd_end_rendering(commands);
            } else {
                cx.device.cmd_end_render_pass(commands);
            }
        }
        use_layout(cx, commands, &out, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        self.arena().pass_done(cx, timed);
        if let Some(family) = foreign {
            ownership(cx, self.commands(), &[luma, first], family, false);
        }
        if let Some(pos) = self.yuv_cache.iter().position(|(k, _)| k == &key) {
            self.yuv_cache.remove(pos);
        } else if self.yuv_cache.len() >= 8 {
            self.yuv_cache.remove(0);
        }
        self.yuv_cache.push((key, out.clone()));
        let _ = (now, size);
        Ok(out)
    }

    /// The NV12/I420 to RGBA8 pipeline for `format` and `variant` (`0`/`1`: two-plane, BT.601/
    /// BT.709; `2`/`3`: three-plane).
    fn conv_pipeline(&mut self, format: vk::Format, variant: u8) -> Result<vk::Pipeline, String> {
        let key = (format, variant);
        if let Some(p) = self.convs.get(&key) {
            return Ok(*p);
        }
        let device = &self.cx.device;
        let vertex = shader::module(
            device,
            &shader::spirv(wgsl::YUV, "vshow", naga::ShaderStage::Vertex)?,
        )?;
        let entry = match variant {
            0 => c"fyuv601",
            1 => c"fyuv709",
            2 => c"fyuv601_3p",
            _ => c"fyuv709_3p",
        };
        let fragment = shader::module(
            device,
            &shader::spirv(wgsl::YUV, entry.to_str().unwrap_or("fyuv601"), naga::ShaderStage::Fragment)?,
        )?;
        let p = self.build(
            (vertex, c"vshow"),
            (fragment, entry),
            format,
            false,
            None,
            self.conv_layout,
            Some(Fixed {
                cull: vk::CullModeFlags::NONE.as_raw(),
                depth: None,
            }),
        );
        // SAFETY: the pipeline keeps what it needs of the modules.
        unsafe {
            device.destroy_shader_module(vertex, None);
            device.destroy_shader_module(fragment, None);
        }
        let p = p?;
        self.convs.insert(key, p);
        Ok(p)
    }

    /// Record a texture in the cache, dropping the least recently used ones when it grows too
    /// large.
    fn cache_texture(&mut self, key: (u64, Texture), tex: Tex, now: u64, bytes: usize) {
        self.texture_bytes += bytes;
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
        self.textures.insert(key, (tex, now, bytes));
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
        if !self.surfaces.contains_key(&t.data)
            && let Some(old) = self.rescaled.get(&t.data)
        {
            let (desc, drawn) = (old.desc, old.drawn);
            let scale = self.surface_scale(desc.width, desc.height);
            self.target(desc, drawn, scale)?;
        }
        let Some(s) = self.surfaces.get(&t.data) else {
            return self.uploaded(t, data);
        };
        if t.data != target && (t.width, t.height) == (s.desc.width, s.desc.height) {
            let tex = s.texture.clone();
            self.hold(tex.clone());
            return Ok(tex);
        }
        // A feedback-loop pass samples the surface it draws to as it is now: no copy, and no
        // pass split.
        if Some(t.data) == self.feedback_target && (t.width, t.height) == (s.desc.width, s.desc.height)
        {
            let tex = s.texture.clone();
            self.hold(tex.clone());
            return Ok(tex);
        }
        let (source, desc) = (s.texture.clone(), s.desc);
        let scale = source.width as f32 / desc.width.max(1) as f32;
        // One copy per scene: everything it samples is as it was when the scene began.
        let key = (t.data, t.width, t.height);
        if let Some(c) = copied.get(&key) {
            return Ok(c.clone());
        }
        let full = (t.data, t.width, t.height, desc.format);
        let (cw, ch) = (scaled(t.width, scale), scaled(t.height, scale));
        let copy = match self.copies.get(&full) {
            Some(c) if c.width == cw && c.height == ch => {
                let c = c.clone();
                self.hold(c.clone());
                c
            }
            _ => {
                self.stale.insert(full, vec![EVERYWHERE]);
                let c = self.alloc_rt(source.format, cw, ch, Self::copy_rt_usage())?;
                // The copy may be larger than the surface.
                self.black(&c);
                if let Some(old) = self.copies.insert(full, c.clone()) {
                    self.recycle_rt(old, Self::copy_rt_usage());
                }
                c
            }
        };
        self.hold(source.clone());
        // Only what was drawn since the copy was last taken.
        let (width, height) = (
            scaled(t.width.min(desc.width), scale) as usize,
            scaled(t.height.min(desc.height), scale) as usize,
        );
        let rects: Vec<Rect> = self
            .stale
            .insert(full, Vec::new())
            .unwrap_or_else(|| vec![EVERYWHERE])
            .into_iter()
            .map(|[x0, y0, x1, y1]| [x0, y0, x1.min(width), y1.min(height)])
            .filter(|r| r[0] < r[2] && r[1] < r[3])
            .collect();
        if rects.is_empty() {
            copied.insert(key, copy.clone());
            return Ok(copy);
        }
        let cx = self.cx;
        let area: usize = rects.iter().map(|r| (r[2] - r[0]) * (r[3] - r[1])).sum();
        COPIED.0.fetch_add(area as u64, Ordering::Relaxed);
        let [bx0, by0, bx1, by1] = rects.iter().fold(rects[0], |a, r| {
            [a[0].min(r[0]), a[1].min(r[1]), a[2].max(r[2]), a[3].max(r[3])]
        });
        let timed = self.arena().time_pass(cx, (bx1 - bx0) as u32, (by1 - by0) as u32, COPY_PASS);
        let commands = self.commands();
        let wanted_src = if blit_copies() {
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        } else {
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL
        };
        if !optimal_layouts() || source.layout.get() == wanted_src {
            barrier(cx, commands);
        }
        for [x0, y0, x1, y1] in rects {
            let region = [x0 as u32, y0 as u32, x1 as u32, y1 as u32];
            if blit_copies() && self.blit(&source, &copy, region).is_ok() {
                continue;
            }
            let layers = vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            };
            let offset = vk::Offset3D {
                x: x0 as i32,
                y: y0 as i32,
                z: 0,
            };
            let mut transitions = LayoutBatch::default();
            let src_l = transitions.push(&source, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            let dst_l = transitions.push(&copy, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            transitions.flush(cx, commands);
            // SAFETY: the region lies inside both images in their transfer layouts.
            unsafe {
                cx.device.cmd_copy_image(
                    commands,
                    source.image,
                    src_l,
                    copy.image,
                    dst_l,
                    &[vk::ImageCopy {
                        src_subresource: layers,
                        src_offset: offset,
                        dst_subresource: layers,
                        dst_offset: offset,
                        extent: vk::Extent3D {
                            width: (x1 - x0) as u32,
                            height: (y1 - y0) as u32,
                            depth: 1,
                        },
                    }],
                );
            }
        }
        self.arena().pass_done(cx, timed);
        copied.insert(key, copy.clone());
        Ok(copy)
    }

    /// The shaders and pipeline for one shader variant, compiled on first use. A new one is
    /// recorded in the shader cache, so the next start compiles it before the first frame.
    /// Move shader translations finished on worker threads into the caches.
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

    /// The translation workers' channel, spawning them on first use. Translation
    /// (USSE to WGSL to SPIR-V) is pure CPU work; shader module creation shares
    /// the device, which is thread-safe.
    fn prog_sender(&mut self) -> Option<std::sync::mpsc::Sender<(ProgKey, ProgJob)>> {
        if self.prog_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<(ProgKey, ProgJob)>();
            let (done_tx, done_rx) = std::sync::mpsc::channel::<(ProgKey, ProgOutcome)>();
            self.prog_rx = Some(done_rx);
            let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx));
            let cx = self.cx;
            for _ in 0..async_threads(cx) {
                let jobs = std::sync::Arc::clone(&jobs);
                let done_tx = done_tx.clone();
                std::thread::spawn(move || loop {
                    let msg = jobs.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((key, job)) = msg else { break };
                    // A panicked worker must still answer, or the pending entry
                    // would wait out the stale timeout in `prepare`.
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
                                    wgsl::vertex(&program, &primary, &vp).and_then(|info| {
                                        let source = wgsl::uniform_vertex_attributes(&info.source);
                                        let words =
                                            shader::spirv(&source, "vmain", naga::ShaderStage::Vertex)?;
                                        let module = shader::module(&cx.device, &words)?;
                                        Ok(Compiled { module, info })
                                    })
                                }))
                                .unwrap_or_else(|_| Err("shader worker panicked".to_string())),
                            )
                        }
                        ProgJob::Fragment { program, primary, natural } => {
                            ProgOutcome::Translated(
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    wgsl::fragment(&program, &primary, natural).and_then(|info| {
                                        let source = wgsl::uniform_attributes(&info.source);
                                        let words = shader::spirv(
                                            &source,
                                            "fmain",
                                            naga::ShaderStage::Fragment,
                                        )?;
                                        let module = shader::module(&cx.device, &words)?;
                                        Ok(Compiled { module, info })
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

    fn prepare(
        &mut self,
        v: &Variant,
        (vs, fs): (&Parsed, &Parsed),
        store: &dyn Store,
        outcome: &mut Outcome,
    ) -> Result<(Rc<Compiled>, Rc<Compiled>, vk::Pipeline, PipelineKey), String> {
        let vp = &v.vertex;
        let vertex_key = VertexKey::new(vp);
        let device = &self.cx.device;
        if self.deferred.is_none() {
            self.drain_progs();
        }
        let vertex = match self.vertex.get(&vertex_key) {
            Some(f) => f.clone(),
            None => {
                if self.deferred.is_none() {
                    // Translating a shader never drawn before (naga, SPIR-V) takes
                    // longer than a frame: workers do it, this draw waits instead
                    // of stalling. Warm-up (deferred) translates in bulk as before.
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
                let f = wgsl::vertex(&vs.program, &vs.primary, vp).and_then(|info| {
                    let source = wgsl::uniform_vertex_attributes(&info.source);
                    let words = shader::spirv(&source, "vmain", naga::ShaderStage::Vertex)?;
                    let module = shader::module(device, &words)?;
                    Ok(Rc::new(Compiled { module, info }))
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
                if self.deferred.is_none() {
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
                let f = wgsl::fragment(&fs.program, &fs.primary, v.natural).and_then(|info| {
                    let source = wgsl::uniform_attributes(&info.source);
                    let words = shader::spirv(&source, "fmain", naga::ShaderStage::Fragment)?;
                    let module = shader::module(device, &words)?;
                    Ok(Rc::new(Compiled { module, info }))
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
            fixed: None,
        };
        // Without dynamic state no draw uses the pipeline without its state: only the
        // shaders are made here, and a variant recorded with a draw state is built with it.
        if !self.cx.dynamic {
            let mut fixed_key = key.clone();
            fixed_key.fixed = v.fixed.map(Fixed::from_words);
            let pipeline = match fixed_key.fixed {
                Some(_) => self.pipeline(fixed_key, &vertex, &fragment, v.blend, outcome)?,
                None => vk::Pipeline::null(),
            };
            // The stateless key marks the variant as recorded (a null pipeline, never drawn
            // with; destroying a null pipeline does nothing).
            if !self.pipelines.contains_key(&key) {
                self.pipelines.insert(key.clone(), Ok(vk::Pipeline::null()));
                if let Some(cache) = &mut self.shader_cache {
                    cache.record(v, store);
                }
            }
            return Ok((vertex, fragment, pipeline, key));
        }
        let fresh = !self.pipelines.contains_key(&key);
        let pipeline = self.pipeline(key.clone(), &vertex, &fragment, v.blend, outcome)?;
        if fresh && let Some(cache) = &mut self.shader_cache {
            cache.record(v, store);
        }
        Ok((vertex, fragment, pipeline, key))
    }

    /// Use the shader cache in `dir`: variants compiled from now on are recorded there, and
    /// the driver's compiled pipelines are kept there too.
    pub fn set_shader_cache(&mut self, dir: &std::path::Path) {
        self.shader_cache = Some(ShaderCache::open(dir));
        self.cache_dir = Some(dir.to_path_buf());
        let initial = std::fs::read(dir.join("vulkan-pipelines.bin")).unwrap_or_default();
        // SAFETY: the driver checks the data's header and ignores data that is not its own.
        let cache = unsafe {
            self.cx.device.create_pipeline_cache(
                &vk::PipelineCacheCreateInfo::default().initial_data(&initial),
                None,
            )
        }
        .or_else(|_| unsafe {
            // SAFETY: as above, empty.
            self.cx
                .device
                .create_pipeline_cache(&vk::PipelineCacheCreateInfo::default(), None)
        });
        if let Ok(c) = cache {
            self.pipeline_cache = c;
        }
    }

    fn save_pipeline_cache(&mut self) {
        let Some(dir) = &self.cache_dir else { return };
        if self.pipeline_cache == vk::PipelineCache::null() {
            return;
        }
        // Reap saves that already finished so the list stays short.
        let mut i = 0;
        while i < self.cache_saves.len() {
            if self.cache_saves[i].is_finished() {
                let _ = self.cache_saves.swap_remove(i).join();
            } else {
                i += 1;
            }
        }
        // Serializing the cache takes milliseconds for megabytes of pipelines: both
        // the copy out and the write happen off the frame's thread. The handle is kept
        // and joined in `Drop` before the cache object is destroyed (a save thread
        // reading a destroyed cache crashes inside the driver).
        let device = self.cx.device.clone();
        let cache = self.pipeline_cache;
        let file = dir.join("vulkan-pipelines.bin");
        let partial = dir.join("vulkan-pipelines.bin.part");
        let handle = std::thread::spawn(move || {
            // SAFETY: a pipeline cache of this device, alive until the join in `Drop`.
            if let Ok(data) = unsafe { device.get_pipeline_cache_data(cache) } {
                if std::fs::write(&partial, data).is_ok() {
                    let _ = std::fs::rename(partial, file);
                }
            }
        });
        self.cache_saves.push(handle);
    }

    /// Compile every variant the shader cache holds (with `seed`'s), before the game draws, so
    /// none of them is compiled in the middle of a frame. Returns how many were ready.
    pub fn warm(&mut self, seed: &str, mut progress: impl FnMut(usize, usize)) -> usize {
        self.warm_with(seed, |_, done, all| progress(done, all))
    }

    /// [`Self::warm`], handing the renderer to `progress` too: it may present between
    /// variants (a loading screen).
    pub fn warm_with(
        &mut self,
        seed: &str,
        mut progress: impl FnMut(&mut Self, usize, usize),
    ) -> usize {
        let Some(cache) = self.shader_cache.take() else {
            return 0;
        };
        let variants = with_likely_states(cache.variants(seed), self.cx.dynamic);
        let store = cache.store();
        let mut outcome = Outcome::default();
        // Shaders are translated in parallel across CPU cores first; pipelines (the GPU driver's
        // compiler) are then built on several cores. The bar gives the first part a seventh.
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
            type SpirvSlot = std::sync::Mutex<Option<Result<(Vec<u32>, Function), String>>>;
            let threads = warm_threads();
            let v_count = vertex_jobs.len();
            let next = std::sync::atomic::AtomicUsize::new(0);
            let done = std::sync::atomic::AtomicUsize::new(0);
            let v_results: Vec<SpirvSlot> =
                (0..vertex_jobs.len()).map(|_| std::sync::Mutex::new(None)).collect();
            let f_results: Vec<SpirvSlot> =
                (0..fragment_jobs.len()).map(|_| std::sync::Mutex::new(None)).collect();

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
                                        let source = wgsl::uniform_vertex_attributes(&info.source);
                                        let words = shader::spirv(
                                            &source,
                                            "vmain",
                                            naga::ShaderStage::Vertex,
                                        )?;
                                        Ok((words, info))
                                    },
                                );
                                *v_results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                            } else {
                                let fi = i - v_count;
                                let ((_, natural), ref fs) = fragment_jobs[fi];
                                let res =
                                    wgsl::fragment(&fs.program, &fs.primary, natural).and_then(
                                        |info| {
                                            let source = wgsl::uniform_attributes(&info.source);
                                            let words = shader::spirv(
                                                &source,
                                                "fmain",
                                                naga::ShaderStage::Fragment,
                                            )?;
                                            Ok((words, info))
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
                    progress(self, shown(finished as f64 / total_jobs as f64 / 7.0), n);
                    if finished >= total_jobs {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            });

            let device = &self.cx.device;
            for ((key, _, _), made) in vertex_jobs.into_iter().zip(v_results) {
                if let Some(res) = made.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    let compiled = res.and_then(|(words, info)| {
                        let module = shader::module(device, &words)?;
                        Ok(Rc::new(Compiled { module, info }))
                    });
                    outcome.compiled += 1;
                    self.vertex.insert(key, compiled);
                }
            }
            for ((key, _), made) in fragment_jobs.into_iter().zip(f_results) {
                if let Some(res) = made.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    let compiled = res.and_then(|(words, info)| {
                        let module = shader::module(device, &words)?;
                        Ok(Rc::new(Compiled { module, info }))
                    });
                    outcome.compiled += 1;
                    self.fragment.insert(key, compiled);
                }
            }
        } else {
            progress(self, shown(1.0 / 7.0), n);
        }

        self.deferred = Some(HashMap::default());
        let mut usable = Vec::with_capacity(parsed_variants.len());
        for (v, vs, fs) in parsed_variants {
            match self.prepare(v, (&vs, &fs), &store, &mut outcome) {
                Ok(_) => usable.push(None),
                Err(e) if e.contains(DEFERRED) => usable.push(Some((v, vs, fs))),
                Err(_) => {}
            }
        }
        self.build_deferred(|r, done, all| {
            let part = if all == 0 { 1.0 } else { done as f64 / all as f64 };
            progress(r, shown((1.0 + 6.0 * part) / 7.0), n);
        });
        // With the pipelines there, each variant is ready (or failed) for good.
        let mut ready = 0;
        for variant in usable {
            match variant {
                None => ready += 1,
                Some((v, vs, fs)) => {
                    if self.prepare(v, (&vs, &fs), &store, &mut outcome).is_ok() {
                        ready += 1;
                    }
                }
            }
        }
        progress(self, n, n);
        self.shader_cache = Some(cache);
        for arena in &mut self.arenas {
            arena.grow(self.cx, 32 << 20);
        }
        self.save_pipeline_cache();
        ready
    }

    fn pipeline(
        &mut self,
        key: PipelineKey,
        vertex: &Compiled,
        fragment: &Compiled,
        blend: Option<Blend>,
        outcome: &mut Outcome,
    ) -> Result<vk::Pipeline, String> {
        if let Some(p) = self.pipelines.get(&key) {
            return p.clone();
        }
        if self.deferred.as_ref().is_some_and(|d| d.contains_key(&key)) {
            return Err(DEFERRED.into());
        }
        if self.deferred.is_some() {
            let format = surface_format(key.format).ok_or_else(|| "surface format".to_string())?;
            let pass = self.compatible_pass(format, key.depth)?;
            let job = Job {
                vertex: vertex.module,
                fragment: fragment.module,
                format,
                depth: key.depth,
                blend,
                fixed: key.fixed,
                pass,
            };
            if let Some(d) = self.deferred.as_mut() {
                d.insert(key, job);
            }
            return Err(DEFERRED.into());
        }
        // A variant never drawn before: build it on a worker thread. The draw is
        // skipped for the few milliseconds that takes (as in warm's deferral) rather
        // than stalling this frame on the driver's shader compiler. Queued builds
        // back up for seconds at a scene change, so a queued key simply keeps the
        // draw skipped; only a build stale for half a minute (a lost worker) is
        // re-queued, and the synchronous path below remains solely for builds the
        // workers cannot take (no compatible pass).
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
        if self.enqueue_async(key.clone(), vertex, fragment, blend) {
            outcome.compiled += 1;
            return Err(COMPILING.into());
        }
        outcome.compiled += 1;
        let format = surface_format(key.format).ok_or_else(|| "surface format".to_string());
        let made = format.and_then(|format| {
            self.build(
                (vertex.module, c"vmain"),
                (fragment.module, c"fmain"),
                format,
                key.depth,
                blend,
                self.layout,
                key.fixed,
            )
        });
        if made.is_ok() {
            self.pipelines_made += 1;
            if self.pipelines_made.is_multiple_of(64) {
                self.save_pipeline_cache();
            }
        }
        self.pipelines.insert(key, made.clone());
        made
    }

    /// Move pipelines finished on worker threads into the cache.
    fn drain_pending(&mut self) {
        let Some(rx) = &self.async_rx else { return };
        let mut made_any = false;
        while let Ok((key, made)) = rx.try_recv() {
            self.compiling.remove(&key);
            if made.is_ok() {
                self.pipelines_made += 1;
                made_any = true;
            }
            self.pipelines.insert(key, made);
        }
        if made_any && self.pipelines_made.is_multiple_of(64) {
            self.save_pipeline_cache();
        }
    }

    /// Hand a pipeline build to the worker threads. False when they cannot take it
    /// (no compatible pass): the caller builds synchronously then.
    fn enqueue_async(
        &mut self,
        key: PipelineKey,
        vertex: &Compiled,
        fragment: &Compiled,
        blend: Option<Blend>,
    ) -> bool {
        let Some(tx) = self.async_sender() else {
            return false;
        };
        let Some(format) = surface_format(key.format) else {
            return false;
        };
        let Ok(pass) = self.compatible_pass(format, key.depth) else {
            return false;
        };
        let job = Job {
            vertex: vertex.module,
            fragment: fragment.module,
            format,
            depth: key.depth,
            blend,
            fixed: key.fixed,
            pass,
        };
        self.compiling.insert(key.clone(), std::time::Instant::now());
        tx.send((key, job)).is_ok()
    }

    /// The workers' job channel, spawning them on first use. They build with the same
    /// pipeline cache `build_deferred`'s threads use; Vulkan pipeline creation is
    /// thread-safe and the cache object is shared.
    fn async_sender(&mut self) -> Option<std::sync::mpsc::Sender<(PipelineKey, Job)>> {
        if self.async_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<(PipelineKey, Job)>();
            let (done_tx, done_rx) =
                std::sync::mpsc::channel::<(PipelineKey, Result<vk::Pipeline, String>)>();
            self.async_rx = Some(done_rx);
            let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx));
            let (cx, front, cache, layout) =
                (self.cx, self.front, self.pipeline_cache, self.layout);
            for _ in 0..async_threads(self.cx) {
                let jobs = std::sync::Arc::clone(&jobs);
                let done_tx = done_tx.clone();
                std::thread::spawn(move || loop {
                    let msg = jobs.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((key, job)) = msg else { break };
                    let shape = Shape {
                        format: job.format,
                        depth: job.depth,
                        blend: job.blend,
                        fixed: job.fixed,
                        pass: job.pass,
                    };
                    let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        build_pipeline(
                            cx,
                            (front, cache, layout),
                            (job.vertex, c"vmain"),
                            (job.fragment, c"fmain"),
                            shape,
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

    /// The render pass of `key`'s shape, made on first use. Attachments keep their layout
    /// through it: the renderer's own barriers move images between passes.
    fn render_pass(&self, key: PassKey) -> Result<vk::RenderPass, String> {
        if let Some(pass) = self.passes.borrow().get(&key) {
            return Ok(*pass);
        }
        let (format, layout, load, depth) = key;
        let mut attachments = vec![
            vk::AttachmentDescription::default()
                .format(format)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(load)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(layout)
                .final_layout(layout),
        ];
        if let Some((load, store)) = depth {
            let depth_layout = if optimal_layouts() {
                vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL
            } else {
                vk::ImageLayout::GENERAL
            };
            attachments.push(
                vk::AttachmentDescription::default()
                    .format(DEPTH_FORMAT)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .load_op(load)
                    .store_op(store)
                    .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                    .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                    .initial_layout(depth_layout)
                    .final_layout(depth_layout),
            );
        }
        let color = [vk::AttachmentReference {
            attachment: 0,
            layout,
        }];
        let depth_ref = vk::AttachmentReference {
            attachment: 1,
            layout: if optimal_layouts() {
                vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL
            } else {
                vk::ImageLayout::GENERAL
            },
        };
        let mut subpass = vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color);
        if depth.is_some() {
            subpass = subpass.depth_stencil_attachment(&depth_ref);
        }
        let subpasses = [subpass];
        // SAFETY: plain object creation; everything referenced lives across the call.
        let pass = unsafe {
            self.cx.device.create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&attachments)
                    .subpasses(&subpasses),
                None,
            )
        }
        .map_err(|e| format!("render pass: {e}"))?;
        self.passes.borrow_mut().insert(key, pass);
        Ok(pass)
    }

    /// A framebuffer of `views` for `pass`, kept until this frame is done on the GPU.
    fn framebuffer(
        &mut self,
        pass: vk::RenderPass,
        views: &[vk::ImageView],
        extent: vk::Extent2D,
    ) -> Result<vk::Framebuffer, String> {
        // SAFETY: plain object creation with live views.
        let fb = unsafe {
            self.cx.device.create_framebuffer(
                &vk::FramebufferCreateInfo::default()
                    .render_pass(pass)
                    .attachments(views)
                    .width(extent.width)
                    .height(extent.height)
                    .layers(1),
                None,
            )
        }
        .map_err(|e| format!("framebuffer: {e}"))?;
        self.arena().held.push(Rc::new(Framebuffer(fb)));
        Ok(fb)
    }

    /// A render pass the pipelines of `format` (and a depth buffer) are compatible with; none
    /// with dynamic rendering.
    fn compatible_pass(&self, format: vk::Format, depth: bool) -> Result<vk::RenderPass, String> {
        if self.cx.dynamic {
            return Ok(vk::RenderPass::null());
        }
        // Any render pass with the same attachment formats will do (load ops and layouts do
        // not matter for compatibility).
        let depth_ops = depth.then_some((vk::AttachmentLoadOp::LOAD, vk::AttachmentStoreOp::STORE));
        self.render_pass((format, vk::ImageLayout::GENERAL, vk::AttachmentLoadOp::LOAD, depth_ops))
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        &self,
        vertex: (vk::ShaderModule, &std::ffi::CStr),
        fragment: (vk::ShaderModule, &std::ffi::CStr),
        format: vk::Format,
        depth: bool,
        blend: Option<Blend>,
        layout: vk::PipelineLayout,
        fixed: Option<Fixed>,
    ) -> Result<vk::Pipeline, String> {
        let pass = self.compatible_pass(format, depth)?;
        let shape = Shape { format, depth, blend, fixed, pass };
        build_pipeline(self.cx, (self.front, self.pipeline_cache, layout), vertex, fragment, shape)
    }

    /// Build the pipelines `warm` deferred, on as many threads as the renderer's thread may
    /// use (its fast cores on a phone): a phone's shader compiler takes most of a second for
    /// one. `progress(self, done, all)` is called on this thread meanwhile.
    fn build_deferred(&mut self, mut progress: impl FnMut(&mut Self, usize, usize)) {
        let Some(jobs) = self.deferred.take() else { return };
        let jobs: Vec<(PipelineKey, Job)> = jobs.into_iter().collect();
        let all = jobs.len();
        let threads = warm_threads();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let done = std::sync::atomic::AtomicUsize::new(0);
        let results: Vec<std::sync::Mutex<Option<Result<vk::Pipeline, String>>>> =
            (0..all).map(|_| std::sync::Mutex::new(None)).collect();
        let (cx, front, cache, layout) = (self.cx, self.front, self.pipeline_cache, self.layout);
        std::thread::scope(|scope| {
            for _ in 0..threads.min(all) {
                scope.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some((_, job)) = jobs.get(i) else { break };
                        let shape = Shape {
                            format: job.format,
                            depth: job.depth,
                            blend: job.blend,
                            fixed: job.fixed,
                            pass: job.pass,
                        };
                        let made = build_pipeline(
                            cx,
                            (front, cache, layout),
                            (job.vertex, c"vmain"),
                            (job.fragment, c"fmain"),
                            shape,
                        );
                        *results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(made);
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            loop {
                let finished = done.load(Ordering::Relaxed);
                progress(self, finished, all);
                if finished >= all {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });
        for ((key, _), made) in jobs.into_iter().zip(results) {
            if let Some(made) = made.into_inner().unwrap_or_else(|e| e.into_inner()) {
                if made.is_ok() {
                    self.pipelines_made += 1;
                }
                self.pipelines.insert(key, made);
            }
        }
    }
}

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

/// Worker count for run-time (mid-game) pipeline builds. Fewer than warm-up's: the game
/// itself is running on other cores, and phone GPUs compile pipelines slowly enough
/// that more threads mostly contend (thermal limits besides).
fn async_threads(cx: &Context) -> usize {
    let cap = if cx.vendor.is_mobile() {
        2
    } else if cx.properties.device_type == vk::PhysicalDeviceType::INTEGRATED_GPU {
        3
    } else {
        4
    };
    // Never more workers than physical cores (SMT siblings share execution
    // units; the topology is detected, not assumed): workers also leave the
    // guest and render threads room on a small machine.
    let physical = divax_core::toolchain::physical_cores().len();
    cap.min(physical.max(1))
}

/// Worker count for parallel shader translation and pipeline compilation.
fn warm_threads() -> usize {
    let max_threads = if cfg!(target_os = "android") { 8 } else { 16 };
    std::env::var("DIVAX_WARM_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
        .clamp(1, max_threads)
}

/// The state most of the game's draws use: back faces culled and a depth test with writes
/// where there is a depth buffer, nothing culled or tested where there is not
/// ([`Variant::fixed`]'s words).
const LIKELY_STATE: [u32; 3] = [2, 0x00C0_0000, 1];
const LIKELY_FLAT_STATE: [u32; 3] = [0, u32::MAX, 0];

/// Without dynamic state, a pipeline is built with its draw state, which the shader cache keeps
/// once a draw used it. A variant with none recorded yet (the first start) gets the likeliest:
/// the right one most of the time, and the driver has its shaders compiled for the others.
fn with_likely_states(mut variants: Vec<Variant>, dynamic: bool) -> Vec<Variant> {
    if dynamic {
        return variants;
    }
    let base = |v: &Variant| {
        let mut b = v.clone();
        b.fixed = None;
        b.vertex.gxp = 0;
        b
    };
    let stated: Vec<Variant> = variants.iter().filter(|v| v.fixed.is_some()).map(base).collect();
    let guesses: Vec<Variant> = variants
        .iter()
        .filter(|v| v.fixed.is_none() && !stated.contains(&base(v)))
        .map(|v| {
            let mut g = v.clone();
            g.fixed = Some(if v.depth { LIKELY_STATE } else { LIKELY_FLAT_STATE });
            g
        })
        .collect();
    variants.extend(guesses);
    variants
}

/// Whether textures keep their mip chains (`DIVAX_MIPMAPS=0` reads only the top level).
/// `DIVAX_KEEP_BLOBS=0`: copy every blob into each frame's memory, as before [`Kept`].
fn keep_blobs() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("DIVAX_KEEP_BLOBS").map_or(true, |v| v != "0"))
}

fn mipmaps() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_MIPMAPS").is_none_or(|v| v != "0"))
}

/// What a pipeline is made for, besides its shaders and layout.
#[derive(Clone, Copy)]
struct Shape {
    format: vk::Format,
    depth: bool,
    blend: Option<Blend>,
    fixed: Option<Fixed>,
    /// A compatible render pass, or none with dynamic rendering.
    pass: vk::RenderPass,
}

/// A pipeline `warm` left for `build_deferred`.
struct Job {
    vertex: vk::ShaderModule,
    fragment: vk::ShaderModule,
    format: vk::Format,
    depth: bool,
    blend: Option<Blend>,
    fixed: Option<Fixed>,
    pass: vk::RenderPass,
}

/// What `pipeline` answers while it defers.
const DEFERRED: &str = "deferred";

/// What `pipeline` answers while a worker thread builds it at run time.
const COMPILING: &str = "compiling";

/// Make a graphics pipeline. Thread-safe: Vulkan lets pipelines be created on several threads
/// at once, sharing the pipeline cache.
fn build_pipeline(
    cx: &Context,
    (front, cache, layout): (vk::FrontFace, vk::PipelineCache, vk::PipelineLayout),
    (vertex, vname): (vk::ShaderModule, &std::ffi::CStr),
    (fragment, fname): (vk::ShaderModule, &std::ffi::CStr),
    Shape { format, depth, blend, fixed, pass }: Shape,
) -> Result<vk::Pipeline, String> {
    {
        let dynamic = cx.dynamic;
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vertex)
                .name(vname),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(fragment)
                .name(fname),
        ];
        let input = vk::PipelineVertexInputStateCreateInfo::default();
        let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let mut raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .line_width(1.0);
        let mut depth_state = vk::PipelineDepthStencilStateCreateInfo::default();
        if !dynamic {
            let fixed = fixed.unwrap_or(Fixed {
                cull: vk::CullModeFlags::NONE.as_raw(),
                depth: None,
            });
            raster = raster
                .cull_mode(vk::CullModeFlags::from_raw(fixed.cull))
                .front_face(front);
            if let Some((func, write)) = fixed.depth {
                depth_state = depth_state
                    .depth_test_enable(true)
                    .depth_write_enable(write)
                    .depth_compare_op(compare(func));
            }
        }
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let mut attachment = vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA);
        if let Some(b) = blend {
            let mut mask = vk::ColorComponentFlags::empty();
            for (bit, channel) in [
                (1, vk::ColorComponentFlags::A),
                (2, vk::ColorComponentFlags::R),
                (4, vk::ColorComponentFlags::G),
                (8, vk::ColorComponentFlags::B),
            ] {
                if b.color_mask & bit != 0 {
                    mask |= channel;
                }
            }
            let none = || "blend factor".to_string();
            let (cop, cs, cd) = blend_func(b.color_func, b.color_src, b.color_dst).ok_or_else(none)?;
            let (aop, as_, ad) = blend_func(b.alpha_func, b.alpha_src, b.alpha_dst).ok_or_else(none)?;
            attachment = attachment
                .color_write_mask(mask)
                .blend_enable(true)
                .color_blend_op(cop)
                .src_color_blend_factor(cs)
                .dst_color_blend_factor(cd)
                .alpha_blend_op(aop)
                .src_alpha_blend_factor(as_)
                .dst_alpha_blend_factor(ad);
        }
        let attachments = [attachment];
        let color_blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
        let states = [
            vk::DynamicState::VIEWPORT,
            vk::DynamicState::SCISSOR,
            vk::DynamicState::CULL_MODE,
            vk::DynamicState::FRONT_FACE,
            vk::DynamicState::DEPTH_TEST_ENABLE,
            vk::DynamicState::DEPTH_WRITE_ENABLE,
            vk::DynamicState::DEPTH_COMPARE_OP,
        ];
        let dynamic_state = vk::PipelineDynamicStateCreateInfo::default()
            .dynamic_states(if dynamic { &states } else { &states[..2] });
        let formats = [format];
        let mut rendering = vk::PipelineRenderingCreateInfo::default()
            .color_attachment_formats(&formats)
            .depth_attachment_format(if depth {
                DEPTH_FORMAT
            } else {
                vk::Format::UNDEFINED
            });
        let mut info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&input)
            .input_assembly_state(&assembly)
            .viewport_state(&viewport)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .depth_stencil_state(&depth_state)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic_state)
            // A draw may sample the surface it draws to (feedback loop layout). Only opt the
            // pipeline in when feedback loops are actually enabled; otherwise Intel (CCS_E),
            // AMD (DCC), and mobile GPUs (AFBC/UBWC) disable lossless color compression.
            .flags(if cx.feedback_loop && feedback_loops() {
                vk::PipelineCreateFlags::COLOR_ATTACHMENT_FEEDBACK_LOOP_EXT
            } else {
                vk::PipelineCreateFlags::empty()
            })
            .layout(layout);
        if dynamic {
            info = info.push_next(&mut rendering);
        } else {
            info = info.render_pass(pass).subpass(0);
        }
        // SAFETY: every structure referenced lives across the call.
        unsafe { cx.device.create_graphics_pipelines(cache, &[info], None) }
            .map(|p| p[0])
            .map_err(|(_, e)| format!("pipeline: {e}"))
    }
}

impl Renderer {

    /// Bytes for this frame's commands.
    fn upload(&mut self, data: &[u8]) -> Result<(Buf, usize), String> {
        let cx = self.cx;
        self.arena().alloc(cx, data)
    }

    /// A blob of the frame in this frame's memory: buffer and offset of `address`.
    fn blob(&mut self, data: &Data, address: u32, size: u32, what: &str) -> Result<(Buf, usize), String> {
        let missing = || format!("no {what} data");
        if let Some(g) = data.direct() {
            return g.window(self.cx, address, size.max(1));
        }
        let (hash, at) = data.find(address, size).ok_or_else(missing)?;
        if let Some((b, offset)) = self.kept.blobs.get(&hash) {
            return Ok((b.clone(), offset + at));
        }
        if let Some((b, offset)) = self.arena().blobs.get(&hash) {
            return Ok((b.clone(), offset + at));
        }
        let bytes = data.store.blob(hash).ok_or_else(missing)?;
        let (b, offset) = if keep_blobs() && self.kept.seen.0.contains(&hash) {
            let kept = self.kept.alloc(self.cx, &bytes)?;
            self.kept.blobs.insert(hash, kept.clone());
            kept
        } else {
            self.kept.seen.1.insert(hash);
            let (b, offset) = self.upload(&bytes)?;
            self.arena().blobs.insert(hash, (b.clone(), offset));
            (b, offset)
        };
        Ok((b, offset + at))
    }

    /// A storage binding of `buffer` for data at `offset`: the whole buffer, with the offset
    /// left to the shader (`info`'s bases). Draws reading different places of one buffer then
    /// share a descriptor set ([`Renderer::draw_set`]); the game rewrites its uniforms and
    /// vertices for nearly every draw, so binding at the data would make every set different.
    fn binding(&self, buffer: Buf, offset: usize) -> Binding {
        Binding {
            buffer,
            offset: 0,
            rest: offset as u32,
        }
    }

    /// A draw's indices as a triangle list.
    fn indices(&mut self, data: &Data) -> Result<(Buf, usize, vk::IndexType, usize), String> {
        let draw = data.draw;
        let wide = draw.index_format != 0;
        let unit = if wide { 4 } else { 2 };
        let size = draw.index_count * unit;
        let ty = if wide {
            vk::IndexType::UINT32
        } else {
            vk::IndexType::UINT16
        };
        if draw.primitive >> 26 == 0 {
            let (b, at) = self.blob(data, draw.indices, size, "index")?;
            let count = draw.index_count as usize / 3 * 3;
            if at.is_multiple_of(unit as usize) {
                return Ok((b, at, ty, count));
            }
            // An offset the GPU cannot take indices from: copied.
            let bytes = data.bytes(draw.indices, size).ok_or("no index data")?;
            let (b, at) = self.upload(&bytes)?;
            return Ok((b, at, ty, count));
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
        Ok((b, at, vk::IndexType::UINT32, count))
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
        let variant = Variant {
                vertex: vp.clone(),
                fragment: fp.hash,
                natural,
                blend: fp.blend,
                format: desc.format,
                depth: scene.depth.is_some(),
                fixed: None,
        };
        let (vertex, fragment, pipeline, key) =
            self.prepare(&variant, (&vs, &fs), data.store, outcome)?;
        // Secondary attributes, and the uniform buffer.
        let mut attributes = |parsed: &Parsed, (address, size): (u32, u32)| {
            let size = size & !3;
            if size == 0 {
                let (b, at) = self.upload(&[0; 16])?;
                let sa = secondary_attributes(&parsed.program, &parsed.secondary, &[])?;
                return Ok::<_, String>((sa, b, at, 0));
            }
            let sa = data
                .read(address, size, |uniforms| {
                    secondary_attributes(&parsed.program, &parsed.secondary, uniforms)
                })
                .ok_or("no uniform data")??;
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
        finfo[fragment_info::INV_SCALE] = (1.0 / self.drawing_scale).to_bits();
        finfo[fragment_info::UB_BASE] = fragment_uniforms.rest / 4;
        let sa_len = |c: &Compiled| (c.info.sa_words.max(4) as usize).min(256);
        let vertex_sa_len = sa_len(&vertex);
        let vertex_sa = self.upload(&words_bytes(&vertex_sa[..vertex_sa_len]))?;
        let fragment_sa_len = sa_len(&fragment);
        let fragment_sa = self.upload(&words_bytes(&fragment_sa[..fragment_sa_len]))?;
        let vertex_info = self.upload(&words_bytes(&vinfo))?;
        let fragment_info = self.upload(&words_bytes(&finfo))?;
        let depth = scene
            .depth
            .is_some()
            .then_some((draw.state.depth_func, draw.state.depth_write));
        let indices = self.indices(data)?;
        let source = (!self.cx.dynamic).then(|| {
            Rc::new(Source {
                key,
                variant,
                vertex: vertex.clone(),
                fragment: fragment.clone(),
                blend: fp.blend,
            })
        });
        Ok(Some(Ready {
            pipeline,
            source,
            fragment: fp.hash,
            wgsl: if log_draws() {
                divax_engine::hash64(fragment.info.source.as_bytes())
            } else {
                0
            },
            vertex_sa,
            vertex_sa_len,
            fragment_sa,
            fragment_sa_len,
            vertex_info,
            fragment_info,
            vertex_uniforms,
            fragment_uniforms,
            streams,
            textures,
            depth,
            cull: match draw.state.cull_mode {
                1 => vk::CullModeFlags::BACK,
                2 => vk::CullModeFlags::FRONT,
                _ => vk::CullModeFlags::NONE,
            },
            scissor: vk::Rect2D {
                offset: vk::Offset2D {
                    x: scaled_at(left, self.drawing_scale) as i32,
                    y: scaled_at(top, self.drawing_scale) as i32,
                },
                extent: vk::Extent2D {
                    width: scaled(right, self.drawing_scale)
                        .saturating_sub(scaled_at(left, self.drawing_scale)),
                    height: scaled(bottom, self.drawing_scale)
                        .saturating_sub(scaled_at(top, self.drawing_scale)),
                },
            },
            indices,
        }))
    }

    fn target(&mut self, desc: ColorSurface, frame: u64, scale: f32) -> Result<Tex, String> {
        let format =
            surface_format(desc.format).ok_or(format!("surface format 0x{:08x}", desc.format))?;
        let (tw, th) = (scaled(desc.width, scale), scaled(desc.height, scale));
        if let Some(s) = self.surfaces.get_mut(&desc.data)
            && (s.desc.width, s.desc.height, s.desc.format)
                == (desc.width, desc.height, desc.format)
            && s.texture.width == tw
            && s.texture.height == th
        {
            s.drawn = frame;
            s.desc = desc;
            let tex = s.texture.clone();
            self.hold(tex.clone());
            return Ok(tex);
        }
        let color_usage = self.color_rt_usage();
        let texture = self.alloc_rt(format, tw, th, color_usage)?;
        // Now, not at its first draw: the scene may sample it before. A surface drawn at the
        // previous scale keeps its picture, resized.
        match self.rescaled.remove(&desc.data) {
            Some(old) => {
                if (old.desc.width, old.desc.height, old.desc.format)
                    != (desc.width, desc.height, desc.format)
                    || self.stretch(&old.texture, &texture).is_err()
                {
                    self.black(&texture);
                }
                self.recycle_rt(old.texture, color_usage);
            }
            None => self.black(&texture),
        }
        self.touched(desc.data, EVERYWHERE);
        if let Some(old) = self.surfaces.insert(
            desc.data,
            Target {
                desc,
                texture: texture.clone(),
                drawn: frame,
            },
        ) {
            self.recycle_rt(old.texture, color_usage);
        }
        Ok(texture)
    }

    /// Start a frame: wait for its arena and begin recording.
    fn begin(&mut self, frame: &Frame) -> Result<(), String> {
        // Expired surfaces are let go gradually, oldest first: a whole scene's
        // surfaces share a last-drawn frame (the loading screen after a menu),
        // so they expire together, and dropping them all here — image and
        // memory destroys — stalls this frame (measured 39 ms at song starts).
        // Surfaces still wanted are kept a few frames longer, which only saves
        // recreating them.
        let life = surface_life();
        let color_usage = self.color_rt_usage();
        let mut recycled = Vec::new();
        for map in [&mut self.surfaces, &mut self.rescaled] {
            let mut expired: Vec<(u64, u32)> = map
                .iter()
                .filter(|(_, t)| frame.index.saturating_sub(t.drawn) > life)
                .map(|(&k, t)| (t.drawn, k))
                .collect();
            expired.sort_unstable();
            for (_, k) in expired.into_iter().take(8) {
                if let Some(t) = map.remove(&k) {
                    recycled.push(t.texture);
                }
            }
        }
        for tex in recycled {
            self.recycle_rt(tex, color_usage);
        }
        if self.rt_pool_bytes > (192 << 20) {
            let mut trimmed = 0usize;
            let keys: Vec<_> = self.rt_pool.keys().copied().collect();
            for key in keys {
                if self.rt_pool_bytes <= (192 << 20) || trimmed >= 2 {
                    break;
                }
                if let Some(list) = self.rt_pool.get_mut(&key) {
                    while trimmed < 2 && self.rt_pool_bytes > (192 << 20) {
                        let Some(idx) = list.iter().position(|t| Rc::strong_count(t) == 1) else {
                            break;
                        };
                        let tex = list.swap_remove(idx);
                        self.rt_pool_bytes =
                            self.rt_pool_bytes.saturating_sub(Self::rt_est_bytes(&tex));
                        trimmed += 1;
                    }
                    if list.is_empty() {
                        self.rt_pool.remove(&key);
                    }
                }
            }
        }
        self.frame += 1;
        self.bound = vk::Pipeline::null();
        let cx = self.cx;
        let waited = std::time::Instant::now();
        let (done, begun) = self.arena().reset(cx);
        WAITS.0.store(waited.elapsed().as_micros() as u32, std::sync::atomic::Ordering::Relaxed);
        if let (Some(i), Some(f)) = (done, self.completed) {
            f(i);
        }
        begun?;
        let arenas = &mut self.arenas;
        self.kept.next_frame(|b| {
            for a in arenas.iter_mut() {
                a.held.push(b.clone());
            }
        });
        PASSES.1.store(PASSES.0.swap(0, Ordering::Relaxed), Ordering::Relaxed);
        COPIED.1.store(COPIED.0.swap(0, Ordering::Relaxed), Ordering::Relaxed);
        self.arena().index = Some(frame.index);
        Ok(())
    }

    /// End the frame's commands and hand them to the GPU, with the present if one is pending.
    fn submit(&mut self) -> Result<(), String> {
        let cx = self.cx;
        let pending = self.pending.take();
        let arena = &mut self.arenas[self.frame % IN_FLIGHT];
        if !arena.recording {
            return Err("no command buffer".into());
        }
        arena.stamp_end(cx);
        arena.recording = false;
        // SAFETY: the command buffer was begun by `reset`.
        unsafe { cx.device.end_command_buffer(arena.commands) }.map_err(vkerr("command buffer"))?;
        let commands = [arena.commands];
        let waits = [arena.acquired];
        let stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
        // The present's semaphore, and the timeline value that tells the frame is done.
        let index = arena.index;
        let apart = arena.draws_done.1 != 0;
        let timeline = self
            .done
            .as_mut()
            .filter(|_| !apart)
            .map(|(t, serial, _)| {
                *serial += 1;
                (*t, *serial)
            });
        let mut signals = Vec::with_capacity(2);
        let mut values = Vec::with_capacity(2);
        if let Some(p) = &pending {
            signals.push(p.ready);
            values.push(0);
        }
        if let Some((t, value)) = timeline {
            signals.push(t);
            values.push(value);
        }
        let mut timeline_info = vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(&values);
        let mut info = vk::SubmitInfo::default()
            .command_buffers(&commands)
            .signal_semaphores(&signals);
        if pending.is_some() {
            info = info.wait_semaphores(&waits).wait_dst_stage_mask(&stages);
        }
        if timeline.is_some() {
            info = info.push_next(&mut timeline_info);
        }
        cx.submit(&[info], arena.fence)?;
        if let (Some((_, value)), Some(index), Some((_, _, send))) = (timeline, index, &self.done) {
            let _ = send.send((value, index));
        }
        arena.submitted = true;
        if let Some(p) = pending {
            let swapchains = [p.swapchain];
            let images = [p.image];
            let waits = [p.ready];
            let ids = [p.id.unwrap_or(0)];
            let mut present_id = vk::PresentIdKHR::default().present_ids(&ids);
            let mut present = vk::PresentInfoKHR::default()
                .wait_semaphores(&waits)
                .swapchains(&swapchains)
                .image_indices(&images);
            if p.id.is_some() {
                present = present.push_next(&mut present_id);
            }
            let queue = cx.queue.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: the queue is held; the image was acquired for this frame.
            let shown = unsafe { cx.swapchain.queue_present(*queue, &present) };
            drop(queue);
            // On Android a picture not turned with the display is "suboptimal" on every present
            // (the compositor turns it): only a swapchain out of date is made again there.
            let shown = match shown {
                Ok(true) if cfg!(target_os = "android") => Ok(false),
                other => other,
            };
            match shown {
                Ok(false) => match p.id {
                    Some(id) => crate::layer::watch_present(p.swapchain, id, p.encoded),
                    None => WindowLayer::shown(p.encoded),
                },
                Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                    return Err("stale swapchain".into());
                }
                Err(e) => return Err(format!("present: {e}")),
            }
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
        outcome.compiled += std::mem::take(&mut self.late_compiles);
        if let Err(e) = self.submit() {
            note(&mut outcome, e);
        }
        outcome
    }

    /// Hand the frame's draws to the GPU now, before its present: they signal the timeline, so
    /// the frame is reported done (and the game, in direct mode, goes on) without waiting for a
    /// swapchain image. Recording goes on in the arena's second command buffer.
    fn submit_draws(&mut self) -> Result<(), String> {
        let cx = self.cx;
        let Some((timeline, serial, send)) = &mut self.done else {
            return Ok(());
        };
        let arena = &mut self.arenas[self.frame % IN_FLIGHT];
        if !arena.recording {
            return Err("no command buffer".into());
        }
        arena.stamp_end(cx);
        arena.recording = false;
        // SAFETY: the command buffer was begun by `reset`.
        unsafe { cx.device.end_command_buffer(arena.commands) }.map_err(vkerr("command buffer"))?;
        *serial += 1;
        let value = *serial;
        let commands = [arena.commands];
        let signals = [*timeline];
        let values = [value];
        let mut timeline_info =
            vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(&values);
        let info = vk::SubmitInfo::default()
            .command_buffers(&commands)
            .signal_semaphores(&signals)
            .push_next(&mut timeline_info);
        cx.submit(&[info], vk::Fence::null())?;
        arena.draws_done = (*timeline, value);
        if let Some(index) = arena.index {
            let _ = send.send((value, index));
        }
        std::mem::swap(&mut arena.commands, &mut arena.spare);
        // SAFETY: the pool was reset with the frame; this buffer has not been recorded since.
        unsafe {
            cx.device.begin_command_buffer(
                arena.commands,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
        }
        .map_err(vkerr("command buffer"))?;
        arena.recording = true;
        Ok(())
    }

    /// Render every scene of a frame and present `display_address` on `layer`: the draws in
    /// one submission and, when frames are reported done, the present in a second one.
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
        outcome.compiled += std::mem::take(&mut self.late_compiles);
        if let Err(e) = self.submit_draws() {
            note(&mut outcome, e);
        }
        let cx = self.cx;
        let timed = self.arena().time_pass(cx, 0, 0, PRESENT_PASS);
        let shown = self.encode_present(display_address, layer);
        self.arena().pass_done(cx, timed);
        let submitted = self.submit();
        if submitted.as_ref().is_err_and(|e| e == "stale swapchain") {
            layer.invalidate();
            return (outcome, Ok(()));
        }
        (outcome, shown.and(submitted))
    }

    /// Draws went to surface `address` inside `rect`: its copies are out of date there.
    fn touched(&mut self, address: u32, rect: Rect) {
        for (key, stale) in &mut self.stale {
            if key.0 == address {
                add_rect(stale, rect);
            }
        }
    }

    /// The rectangle a batch of draws may write.
    fn reach(batch: &[Ready]) -> Option<Rect> {
        batch.iter().fold(None, |acc, r| {
            let s = r.scissor;
            let (x, y) = (s.offset.x as usize, s.offset.y as usize);
            union(
                acc,
                [x, y, x + s.extent.width as usize, y + s.extent.height as usize],
            )
        })
    }

    fn samples_surface(&mut self, draw: &Draw, surface: u32, _store: &dyn Store) -> bool {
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

    fn encode_pass(
        &mut self,
        target: &Image,
        depth: Option<&Image>,
        first: bool,
        last: bool,
        feedback: bool,
        batch: &[Ready],
    ) -> Result<(), String> {
        let cx = self.cx;
        PASSES.0.fetch_add(1, Ordering::Relaxed);
        let commands = self.commands();
        let target_wanted = if feedback {
            FEEDBACK_LAYOUT
        } else {
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL
        };
        let needs_barrier = !optimal_layouts()
            || feedback
            || target.layout.get() == target_wanted
            || depth.is_some_and(|d| {
                d.layout.get() == vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL
            });
        if needs_barrier {
            barrier(cx, commands);
        }
        // A pass whose draws never test depth leaves the buffer untouched: no load or store
        // of it at 1080p. Only the scene's first pass must clear it for the passes that do.
        // `DIVAX_SKIP_DEPTH=0` attaches depth to every pass, as before, for A/B runs.
        let skip_depth = depth_skip();
        let depth = match depth {
            Some(d) if !skip_depth || first || batch.iter().any(|r| r.depth.is_some()) => Some(d),
            _ => None,
        };
        let mut transitions = LayoutBatch::default();
        for r in batch {
            for (_, t, _) in &r.textures {
                // The target is the pass's attachment: it stays in the pass's layout.
                if t.image != target.image {
                    transitions.push(t, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                }
            }
        }
        let target_l = transitions.push(target, target_wanted);
        let depth_l = depth.map(|d| {
            transitions.push(d, vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
        });
        transitions.flush(cx, commands);
        let full = vk::Extent2D {
            width: target.width,
            height: target.height,
        };
        // Only the tiles the draws may touch: a tiling GPU loads and stores those alone (a
        // 1152 × 768 surface with one small draw costs its whole size otherwise). A depth buffer
        // shared with other passes keeps the whole surface, so its clear covers all of it.
        let area = match Self::reach(batch) {
            Some([x0, y0, x1, y1])
                if (depth.is_none() || !first || last)
                    && x0 < x1.min(full.width as usize)
                    && y0 < y1.min(full.height as usize) =>
            {
                let (x0, y0) = (x0.min(full.width as usize), y0.min(full.height as usize));
                let (x1, y1) = (x1.min(full.width as usize), y1.min(full.height as usize));
                vk::Rect2D {
                    offset: vk::Offset2D { x: x0 as i32, y: y0 as i32 },
                    extent: vk::Extent2D {
                        width: (x1.saturating_sub(x0)) as u32,
                        height: (y1.saturating_sub(y0)) as u32,
                    },
                }
            }
            _ => vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: full,
            },
        };
        let color_load = vk::AttachmentLoadOp::LOAD;
        let _ = first;
        let _ = batch;
        let color = [vk::RenderingAttachmentInfo::default()
            .image_view(target.view)
            .image_layout(target_l)
            // Skip DRAM read when the first draw is a full-area opaque clear triangle.
            .load_op(color_load)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let depth_attachment = depth.zip(depth_l).map(|(d, dl)| {
            // The background depth is 1.
            vk::RenderingAttachmentInfo::default()
                .image_view(d.view)
                .image_layout(dl)
                .load_op(color_load_depth(first))
                .store_op(depth_store(last))
                .clear_value(vk::ClearValue {
                    depth_stencil: vk::ClearDepthStencilValue {
                        depth: 1.0,
                        stencil: 0,
                    },
                })
        });
        let mut info = vk::RenderingInfo::default()
            .render_area(area)
            .layer_count(1)
            .color_attachments(&color);
        if let Some(d) = &depth_attachment {
            info = info.depth_attachment(d);
        }
        let mut sets = Vec::with_capacity(batch.len());
        let mut key = Vec::new();
        for r in batch {
            sets.push(self.draw_set(r, &mut key)?);
        }
        // Without dynamic state, each draw's pipeline has its state baked in.
        let pipelines: Vec<vk::Pipeline> = batch
            .iter()
            .map(|r| match &r.source {
                Some(src) => {
                    let mut key = src.key.clone();
                    let fixed = Fixed {
                        cull: r.cull.as_raw(),
                        depth: r.depth,
                    };
                    key.fixed = Some(fixed);
                    let fresh = !self.pipelines.contains_key(&key);
                    let mut made = Outcome::default();
                    let pipeline = self
                        .pipeline(key, &src.vertex, &src.fragment, src.blend, &mut made)
                        .unwrap_or(vk::Pipeline::null());
                    self.late_compiles += made.compiled;
                    // The next start builds it before the game draws.
                    if fresh && let Some(cache) = &mut self.shader_cache {
                        let mut variant = src.variant.clone();
                        variant.fixed = Some(fixed.words());
                        cache.record_state(&variant);
                    }
                    pipeline
                }
                None => r.pipeline,
            })
            .collect();
        let pass = if cx.dynamic {
            None
        } else {
            let depth_ops = depth.map(|_| (color_load_depth(first), depth_store(last)));
            let pass = self.render_pass((
                target.format,
                target_l,
                color_load,
                depth_ops,
            ))?;
            let views: Vec<vk::ImageView> =
                std::iter::once(target.view).chain(depth.map(|d| d.view)).collect();
            Some((pass, self.framebuffer(pass, &views, full)?))
        };
        let clears = [
            vk::ClearValue::default(),
            vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue {
                    depth: 1.0,
                    stencil: 0,
                },
            },
        ];
        let timed = {
            let draws = batch.len();
            let (w, h) = (area.extent.width, area.extent.height);
            self.arena().time_pass(cx, w, h, draws)
        };
        // SAFETY: a command buffer being recorded; everything bound is held by the arena.
        unsafe {
            match pass {
                Some((pass, framebuffer)) => cx.device.cmd_begin_render_pass(
                    commands,
                    &vk::RenderPassBeginInfo::default()
                        .render_pass(pass)
                        .framebuffer(framebuffer)
                        .render_area(area)
                        .clear_values(&clears[..if depth.is_some() { 2 } else { 1 }]),
                    vk::SubpassContents::INLINE,
                ),
                None => cx.device.cmd_begin_rendering(commands, &info),
            }
            cx.device.cmd_set_viewport(
                commands,
                0,
                &[vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: target.width as f32,
                    height: target.height as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            if cx.dynamic {
                cx.device.cmd_set_front_face(commands, self.front);
            }
            let mut last_depth: Option<(bool, bool, vk::CompareOp)> = None;
            let mut last_cull: Option<vk::CullModeFlags> = None;
            let mut last_scissor: Option<vk::Rect2D> = None;
            let mut last_index: Option<(vk::Buffer, u64, vk::IndexType)> = None;
            let mut last_set: Option<(vk::DescriptorSet, [u32; 6])> = None;
            for ((r, set), pipeline) in batch.iter().zip(sets).zip(pipelines) {
                if pipeline == vk::Pipeline::null() {
                    continue;
                }
                if self.bound != pipeline {
                    cx.device
                        .cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
                    self.bound = pipeline;
                }
                if cx.dynamic {
                    let (test, write, op) = match r.depth {
                        Some((func, write)) => (true, write, compare(func)),
                        None => (false, false, vk::CompareOp::ALWAYS),
                    };
                    if last_depth != Some((test, write, op)) {
                        cx.device.cmd_set_depth_test_enable(commands, test);
                        cx.device.cmd_set_depth_write_enable(commands, write);
                        cx.device.cmd_set_depth_compare_op(commands, op);
                        last_depth = Some((test, write, op));
                    }
                    if last_cull != Some(r.cull) {
                        cx.device.cmd_set_cull_mode(commands, r.cull);
                        last_cull = Some(r.cull);
                    }
                }
                if last_scissor != Some(r.scissor) {
                    cx.device.cmd_set_scissor(commands, 0, &[r.scissor]);
                    last_scissor = Some(r.scissor);
                }
                if last_set != Some(set) {
                    let offsets: &[u32] = if self.dynamic_offsets { &set.1 } else { &[] };
                    cx.device.cmd_bind_descriptor_sets(
                        commands,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.layout,
                        0,
                        &[set.0],
                        offsets,
                    );
                    last_set = Some(set);
                }
                let (b, at, ty, count) = &r.indices;
                if *count != 0 {
                    let key = (b.buffer, *at as u64, *ty);
                    if last_index != Some(key) {
                        cx.device.cmd_bind_index_buffer(commands, b.buffer, *at as u64, *ty);
                        last_index = Some(key);
                    }
                    // With `DIVAX_LOG_DRAWS=1`: how long this draw took, for the frame's report.
                    let slot = {
                        let arena = self.arena();
                        (log_draws() && arena.draws.len() < TIMED_DRAWS).then(|| {
                            let slot = 2 * arena.draws.len() as u32;
                            cx.device.cmd_write_timestamp(
                                commands,
                                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                                arena.draw_queries,
                                slot,
                            );
                            slot
                        })
                    };
                    cx.device.cmd_draw_indexed(commands, *count as u32, 1, 0, 0, 0);
                    if let Some(slot) = slot {
                        let arena = self.arena();
                        cx.device.cmd_write_timestamp(
                            commands,
                            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                            arena.draw_queries,
                            slot + 1,
                        );
                        let s = r.scissor;
                        arena.draws.push(DrawLog {
                            pass: arena.passes.len().saturating_sub(1),
                            count: *count as u32,
                            fragment: r.fragment,
                            wgsl: r.wgsl,
                            scissor: [
                                s.offset.x as u32,
                                s.offset.y as u32,
                                s.extent.width,
                                s.extent.height,
                            ],
                        });
                    }
                }
            }
            if pass.is_some() {
                cx.device.cmd_end_render_pass(commands);
            } else {
                cx.device.cmd_end_rendering(commands);
            }
        }
        self.arena().pass_done(cx, timed);
        // Buffers of the batch stay alive with the arena's chunks; textures were held when bound.
        Ok(())
    }

    /// The draw's descriptor set and its dynamic offsets. A set written earlier in the frame
    /// with the same contents is used again: most draws differ only in what they upload anew
    /// (attribute words, `info`), which the dynamic offsets carry, so the driver's per-draw set
    /// writes become one bind. `key` is scratch space kept between calls.
    fn draw_set(
        &mut self,
        r: &Ready,
        key: &mut Vec<u64>,
    ) -> Result<(vk::DescriptorSet, [u32; 6]), String> {
        use vk::Handle;
        let offsets = [
            r.vertex_sa.1 as u32,
            r.vertex_info.1 as u32,
            r.vertex_sa.1 as u32,
            r.fragment_sa.1 as u32,
            r.fragment_info.1 as u32,
            r.fragment_sa.1 as u32,
        ];
        key.clear();
        if self.dynamic_offsets {
            key.extend([
                r.vertex_sa.0.buffer.as_raw(),
                r.vertex_info.0.buffer.as_raw(),
                r.fragment_sa.0.buffer.as_raw(),
                r.fragment_info.0.buffer.as_raw(),
            ]);
        } else {
            key.extend([
                r.vertex_sa.0.buffer.as_raw(),
                r.vertex_sa.1 as u64,
                r.vertex_info.0.buffer.as_raw(),
                r.vertex_info.1 as u64,
                r.fragment_sa.0.buffer.as_raw(),
                r.fragment_sa.1 as u64,
                r.fragment_info.0.buffer.as_raw(),
                r.fragment_info.1 as u64,
            ]);
        }
        key.extend([
            r.vertex_sa_len as u64,
            r.fragment_sa_len as u64,
            r.vertex_uniforms.buffer.buffer.as_raw(),
            r.vertex_uniforms.offset,
            r.fragment_uniforms.buffer.buffer.as_raw(),
            r.fragment_uniforms.offset,
        ]);
        for (s, b) in &r.streams {
            key.extend([u64::from(*s), b.buffer.buffer.as_raw(), b.offset]);
        }
        key.push(u64::MAX);
        for (unit, t, sampler) in &r.textures {
            key.extend([
                u64::from(*unit) << 32 | t.layout.get().as_raw() as u32 as u64,
                t.view.as_raw(),
                sampler.as_raw(),
            ]);
        }
        if let Some(&set) = self.arena().sets.get(key.as_slice()) {
            return Ok((set, offsets));
        }
        let cx = self.cx;
        let layout = self.set_layout;
        let set = self.arena().set(cx, layout)?;
        self.write_set(set, r);
        let arena = self.arena();
        if arena.sets.len() < SETS_PER_POOL as usize * 8 {
            arena.sets.insert(key.as_slice().into(), set);
        }
        Ok((set, offsets))
    }

    fn write_set(&self, set: vk::DescriptorSet, r: &Ready) {
        let whole = |b: &Buf, offset: u64| vk::DescriptorBufferInfo {
            buffer: b.buffer,
            offset,
            range: vk::WHOLE_SIZE,
        };
        let mut buf_infos = [vk::DescriptorBufferInfo::default(); 26];
        let mut buf_slots = [(0u32, vk::DescriptorType::STORAGE_BUFFER); 26];
        let mut nb = 0usize;
        let mut push_buf = |binding: u32, ty: vk::DescriptorType, info: vk::DescriptorBufferInfo| {
            if nb < buf_infos.len() {
                buf_infos[nb] = info;
                buf_slots[nb] = (binding, ty);
                nb += 1;
            }
        };
        // A dynamic binding starts at the buffer's start and takes its offset when bound.
        let dynamic = |b: &Buf, offset: usize| {
            if self.dynamic_offsets {
                (
                    vk::DescriptorType::STORAGE_BUFFER_DYNAMIC,
                    vk::DescriptorBufferInfo {
                        buffer: b.buffer,
                        offset: 0,
                        range: DYNAMIC_RANGE,
                    },
                )
            } else {
                (vk::DescriptorType::STORAGE_BUFFER, whole(b, offset as u64))
            }
        };
        let (ty, info) = dynamic(&r.vertex_sa.0, r.vertex_sa.1);
        push_buf(0, ty, info);
        let (ty, info) = dynamic(&r.vertex_info.0, r.vertex_info.1);
        push_buf(1, ty, info);
        push_buf(
            2,
            vk::DescriptorType::STORAGE_BUFFER,
            whole(&r.vertex_uniforms.buffer, r.vertex_uniforms.offset),
        );
        let (ty, info) = dynamic(&r.fragment_sa.0, r.fragment_sa.1);
        push_buf(FRAGMENT_BINDINGS, ty, info);
        let (ty, info) = dynamic(&r.fragment_info.0, r.fragment_info.1);
        push_buf(FRAGMENT_BINDINGS + 1, ty, info);
        push_buf(
            FRAGMENT_BINDINGS + 2,
            vk::DescriptorType::STORAGE_BUFFER,
            whole(&r.fragment_uniforms.buffer, r.fragment_uniforms.offset),
        );
        for (s, b) in &r.streams {
            push_buf(
                STREAM_BINDINGS + s,
                vk::DescriptorType::STORAGE_BUFFER,
                whole(&b.buffer, b.offset),
            );
        }
        push_buf(
            wgsl::VERTEX_UNIFORM_SA,
            if self.dynamic_offsets {
                vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC
            } else {
                vk::DescriptorType::UNIFORM_BUFFER
            },
            vk::DescriptorBufferInfo {
                buffer: r.vertex_sa.0.buffer,
                offset: if self.dynamic_offsets { 0 } else { r.vertex_sa.1 as u64 },
                range: (r.vertex_sa_len as u64 * 4).next_multiple_of(16),
            },
        );
        // The fragment attributes again as a uniform buffer, all the words uploaded (a multiple
        // of four: see `Arena::alloc`).
        push_buf(
            wgsl::FRAGMENT_UNIFORM_SA,
            if self.dynamic_offsets {
                vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC
            } else {
                vk::DescriptorType::UNIFORM_BUFFER
            },
            vk::DescriptorBufferInfo {
                buffer: r.fragment_sa.0.buffer,
                offset: if self.dynamic_offsets { 0 } else { r.fragment_sa.1 as u64 },
                range: (r.fragment_sa_len as u64 * 4).next_multiple_of(16),
            },
        );

        let mut img_infos = [vk::DescriptorImageInfo::default(); 32];
        let mut tex_slots = [(0u32, 0usize); 16];
        let mut ni = 0usize;
        let mut nt = 0usize;
        for (unit, t, s) in &r.textures {
            if ni + 1 < img_infos.len() && nt < tex_slots.len() {
                let idx = ni;
                img_infos[ni] = vk::DescriptorImageInfo {
                    sampler: vk::Sampler::null(),
                    image_view: t.view,
                    image_layout: t.layout.get(),
                };
                img_infos[ni + 1] = vk::DescriptorImageInfo {
                    sampler: *s,
                    image_view: vk::ImageView::null(),
                    image_layout: vk::ImageLayout::UNDEFINED,
                };
                tex_slots[nt] = (*unit, idx);
                ni += 2;
                nt += 1;
            }
        }

        let mut writes: [vk::WriteDescriptorSet<'_>; 56] =
            std::array::from_fn(|_| vk::WriteDescriptorSet::default());
        let mut nw = 0usize;
        for (i, &(binding, ty)) in buf_slots[..nb].iter().enumerate() {
            writes[nw] = vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding)
                .descriptor_type(ty)
                .buffer_info(&buf_infos[i..=i]);
            nw += 1;
        }
        for &(unit, idx) in &tex_slots[..nt] {
            writes[nw] = vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(TEXTURE_BINDINGS + unit)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&img_infos[idx..=idx]);
            nw += 1;
            writes[nw] = vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(SAMPLER_BINDINGS + unit)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .image_info(&img_infos[idx + 1..=idx + 1]);
            nw += 1;
        }
        // SAFETY: a set of this frame's pool, not yet used by any command.
        unsafe { self.cx.device.update_descriptor_sets(&writes[..nw], &[]) };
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
        let scale = self.scene_scale(scene, frame.displayed);
        let target = self.target(desc, frame.index, scale)?;
        self.drawing_scale = scale;
        let depth = if scene.depth.is_some() {
            let key = (
                scaled(desc.width, self.drawing_scale),
                scaled(desc.height, self.drawing_scale),
            );
            let texture = match self.depths.get(&key) {
                Some(d) => {
                    let d = d.clone();
                    self.hold(d.clone());
                    d
                }
                None => {
                    let d = self.alloc_rt(
                        DEPTH_FORMAT,
                        key.0,
                        key.1,
                        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
                    )?;
                    self.depths.insert(key, d.clone());
                    d
                }
            };
            Some(texture)
        } else {
            None
        };
        let mut copied = HashMap::default();
        let mut batch = Vec::new();
        let mut first = true;
        // A pass may sample the surface it draws to (`VK_EXT_attachment_feedback_loop_layout`),
        // which GXM effects do: the pass then keeps going instead of ending and copying the
        // surface. `DIVAX_FEEDBACK_LOOP=0` keeps the copies, and so the "as the scene began"
        // picture those effects may rely on.
        let feedback = self.cx.feedback_loop
            && feedback_loops()
            && scene.draws.iter().any(|d| self.samples_surface(d, desc.data, store));
        self.feedback_target = feedback.then_some(desc.data);
        // Held apart from `self`, which the draws below change.
        let guest = self.guest.clone();
        // One bounded wait per scene for worker-built pipelines/textures (see below).
        let compile_deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(4);
        for draw in &scene.draws {
            // A draw that samples the surface being drawn to, after earlier draws wrote to it:
            // the pass so far goes first, so the copy in `bound` has those writes.
            if !feedback && !batch.is_empty() && self.samples_surface(draw, desc.data, store) {
                if let Some(rect) = Self::reach(&batch) {
                    self.touched(desc.data, rect);
                }
                self.encode_pass(&target, depth.as_deref(), first, false, feedback, &batch)?;
                first = false;
                batch.clear();
                copied.clear();
            }
            let data = Data {
                draw,
                store,
                guest: guest.as_deref(),
                frame: frame.index,
            };
            // A draw whose pipeline or texture is still being built on a worker is
            // skipped — briefly. At a transition (menu change, character select) many
            // programs arrive at once and skipping whole elements for the seconds the
            // queues take to drain reads as a graphics glitch. Wait a short bounded
            // time for the workers instead, then skip only if still not ready.
            let ready = loop {
                match self.ready(&data, scene, &mut copied, outcome) {
                    Ok(r) => break Ok(r),
                    Err(e) if e == COMPILING && std::time::Instant::now() < compile_deadline => {
                        std::thread::sleep(std::time::Duration::from_micros(200));
                    }
                    Err(e) => break Err(e),
                }
            };
            match ready {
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
            self.encode_pass(&target, depth.as_deref(), first, true, feedback, &batch)?;
        }
        self.feedback_target = None;
        Ok(())
    }

    /// The surfaces there are.
    pub fn surfaces(&self) -> Vec<u32> {
        self.surfaces.keys().copied().collect()
    }

    /// A surface's visible part as 8-bit RGB: width, height, rows. Waits for the GPU.
    pub fn read(&mut self, address: u32) -> Result<(u32, u32, Vec<u8>), String> {
        let s = self.surfaces.get(&address).ok_or("no surface")?;
        let (w, h) = (s.texture.width, s.texture.height);
        let half = divax_engine::stream::is_half_surface(s.desc.format);
        let texture = s.texture.clone();
        let row = w as usize * if half { 8 } else { 4 };
        let cx = self.cx;
        let out = buffer(cx, row * h as usize)?;
        // SAFETY: a one-off command pool, buffer and fence, all waited for before returning.
        unsafe {
            let _ = cx.device.device_wait_idle();
            let pool = cx
                .device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default().queue_family_index(cx.queue_family),
                    None,
                )
                .map_err(vkerr("command pool"))?;
            let commands = cx
                .device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                )
                .map_err(vkerr("command buffer"))?[0];
            let _ = cx.device.begin_command_buffer(
                commands,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            );
            full_barrier(cx, commands);
            let read_l = use_layout(cx, commands, &texture, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            cx.device.cmd_copy_image_to_buffer(
                commands,
                texture.image,
                read_l,
                out.buffer,
                &[vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D {
                        width: w,
                        height: h,
                        depth: 1,
                    },
                }],
            );
            full_barrier(cx, commands);
            let _ = cx.device.end_command_buffer(commands);
            let fence = cx
                .device
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .map_err(vkerr("fence"))?;
            let list = [commands];
            let submitted = cx.submit(&[vk::SubmitInfo::default().command_buffers(&list)], fence);
            if submitted.is_ok() {
                let _ = cx.device.wait_for_fences(&[fence], true, u64::MAX);
            }
            cx.device.destroy_fence(fence, None);
            cx.device.destroy_command_pool(pool, None);
            submitted?;
        }
        // SAFETY: the GPU is done writing the whole buffer.
        let bytes = unsafe { std::slice::from_raw_parts(out.data, row * h as usize) };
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

    /// Draw `overlay` over the game in the window from the next frame on; `None` for nothing.
    pub fn set_overlay(&mut self, overlay: Option<Arc<Overlay>>) {
        self.overlay = overlay;
    }

    /// The overlay's pipeline: the show shader's triangle, the picture blended over
    /// (premultiplied alpha).
    /// The pipeline that copies a surface texel for texel (no blending), for `format`.
    fn blit_pipeline(&mut self, format: vk::Format) -> Result<vk::Pipeline, String> {
        if let Some(p) = self.blits.get(&format) {
            return Ok(*p);
        }
        let device = &self.cx.device;
        let vertex = shader::module(
            device,
            &shader::spirv(&wgsl::show_shader(), "vshow", naga::ShaderStage::Vertex)?,
        )?;
        let fragment = shader::module(
            device,
            &shader::spirv(&wgsl::show_shader(), "fover", naga::ShaderStage::Fragment)?,
        )?;
        let p = self.build(
            (vertex, c"vshow"),
            (fragment, c"fover"),
            format,
            false,
            None,
            self.show_layout,
            Some(Fixed {
                cull: vk::CullModeFlags::NONE.as_raw(),
                depth: None,
            }),
        );
        // SAFETY: the pipeline keeps what it needs of the modules.
        unsafe {
            device.destroy_shader_module(vertex, None);
            device.destroy_shader_module(fragment, None);
        }
        let p = p?;
        self.blits.insert(format, p);
        Ok(p)
    }

    /// Copy `region` (x0, y0, x1, y1 in texels) of `source` into `dest` at the same place, by
    /// drawing it: tiling GPUs (Mali, PowerVR, Adreno) copy through their slow transfer path
    /// otherwise (a 1128 × 716 copy took 3–4 ms on a Mali-G72, a fraction of that drawn).
    /// Outside any render pass, as `vkCmdCopyImage` would be.
    fn blit(&mut self, source: &Tex, dest: &Tex, region: [u32; 4]) -> Result<(), String> {
        self.draw_copy(source, dest, region, false)
    }

    /// Redraw all of `source` over all of `dest`, filtered: a surface carried to a new render
    /// scale.
    fn stretch(&mut self, source: &Tex, dest: &Tex) -> Result<(), String> {
        self.draw_copy(source, dest, [0, 0, dest.width, dest.height], true)
    }

    fn draw_copy(
        &mut self,
        source: &Tex,
        dest: &Tex,
        region: [u32; 4],
        stretch: bool,
    ) -> Result<(), String> {
        let cx = self.cx;
        let sampler = if stretch {
            self.sampler(&Texture {
                mag_filter: 1,
                min_filter: 1,
                u_addr: 2,
                v_addr: 2,
                ..Texture::default()
            })?
        } else {
            self.nearest
        };
        let pipeline = self.blit_pipeline(dest.format)?;
        let show_layout = self.show_set_layout;
        let set = self.arena().set(cx, show_layout)?;
        let commands = self.commands();
        let mut transitions = LayoutBatch::default();
        let src_l = transitions.push(source, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let dst_l = transitions.push(dest, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
        transitions.flush(cx, commands);
        let image_info = [vk::DescriptorImageInfo {
            sampler: vk::Sampler::null(),
            image_view: source.view,
            image_layout: src_l,
        }];
        let sampler_info = [vk::DescriptorImageInfo {
            sampler,
            image_view: vk::ImageView::null(),
            image_layout: vk::ImageLayout::UNDEFINED,
        }];
        let full = vk::Extent2D {
            width: dest.width,
            height: dest.height,
        };
        let spans = if stretch { dest } else { source };
        let area = vk::Rect2D {
            offset: vk::Offset2D {
                x: region[0] as i32,
                y: region[1] as i32,
            },
            extent: vk::Extent2D {
                width: region[2] - region[0],
                height: region[3] - region[1],
            },
        };
        let full_cover = region == [0, 0, dest.width, dest.height];
        let load_op = if full_cover {
            vk::AttachmentLoadOp::DONT_CARE
        } else {
            vk::AttachmentLoadOp::LOAD
        };
        let color = [vk::RenderingAttachmentInfo::default()
            .image_view(dest.view)
            .image_layout(dst_l)
            .load_op(load_op)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let pass = if cx.dynamic {
            None
        } else {
            let pass = self.render_pass((dest.format, dst_l, load_op, None))?;
            Some((pass, self.framebuffer(pass, &[dest.view], full)?))
        };
        self.hold(source.clone());
        self.hold(dest.clone());
        // SAFETY: a command buffer being recorded outside a render pass; both images live in
        // GENERAL and are held by the arena; the region lies inside both.
        unsafe {
            cx.device.update_descriptor_sets(
                &[
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                        .image_info(&image_info),
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(1)
                        .descriptor_type(vk::DescriptorType::SAMPLER)
                        .image_info(&sampler_info),
                ],
                &[],
            );
            match pass {
                Some((pass, framebuffer)) => cx.device.cmd_begin_render_pass(
                    commands,
                    &vk::RenderPassBeginInfo::default()
                        .render_pass(pass)
                        .framebuffer(framebuffer)
                        .render_area(area),
                    vk::SubpassContents::INLINE,
                ),
                None => cx.device.cmd_begin_rendering(
                    commands,
                    &vk::RenderingInfo::default()
                        .render_area(area)
                        .layer_count(1)
                        .color_attachments(&color),
                ),
            }
            cx.device
                .cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
            self.bound = pipeline;
            // The source's texels land where they are: the triangle spans the source (the
            // destination, stretched).
            cx.device.cmd_set_viewport(
                commands,
                0,
                &[vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: spans.width as f32,
                    height: spans.height as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            cx.device.cmd_set_scissor(commands, 0, &[area]);
            if cx.dynamic {
                cx.device.cmd_set_cull_mode(commands, vk::CullModeFlags::NONE);
                cx.device.cmd_set_front_face(commands, self.front);
                cx.device.cmd_set_depth_test_enable(commands, false);
                cx.device.cmd_set_depth_write_enable(commands, false);
                cx.device.cmd_set_depth_compare_op(commands, vk::CompareOp::ALWAYS);
            }
            cx.device.cmd_bind_descriptor_sets(
                commands,
                vk::PipelineBindPoint::GRAPHICS,
                self.show_layout,
                0,
                &[set],
                &[],
            );
            cx.device.cmd_draw(commands, 3, 1, 0, 0);
            if cx.dynamic {
                cx.device.cmd_end_rendering(commands);
            } else {
                cx.device.cmd_end_render_pass(commands);
            }
        }
        Ok(())
    }

    fn over_pipeline(&mut self, format: vk::Format) -> Result<vk::Pipeline, String> {
        if let Some(p) = self.over.get(&format) {
            return Ok(*p);
        }
        let device = &self.cx.device;
        let vertex = shader::module(
            device,
            &shader::spirv(&wgsl::show_shader(), "vshow", naga::ShaderStage::Vertex)?,
        )?;
        let fragment = shader::module(
            device,
            &shader::spirv(&wgsl::show_shader(), "fover", naga::ShaderStage::Fragment)?,
        )?;
        // ADD (1): ONE (1), ONE_MINUS_SRC_ALPHA (5); all four channels written.
        let blend = Blend {
            color_mask: 0xf,
            color_func: 1,
            alpha_func: 1,
            color_src: 1,
            color_dst: 5,
            alpha_src: 1,
            alpha_dst: 5,
        };
        let p = self.build(
            (vertex, c"vshow"),
            (fragment, c"fover"),
            format,
            false,
            Some(blend),
            self.show_layout,
            Some(Fixed {
                cull: vk::CullModeFlags::NONE.as_raw(),
                depth: None,
            }),
        );
        // SAFETY: the pipeline keeps what it needs of the modules.
        unsafe {
            device.destroy_shader_module(vertex, None);
            device.destroy_shader_module(fragment, None);
        }
        let p = p?;
        self.over.insert(format, p);
        Ok(p)
    }

    /// The overlay's texture, reused from a small pool and updated only over the dirty
    /// bounding rectangle when the picture changes. Outside any render pass.
    fn overlay_texture(&mut self) -> Result<Option<(Tex, Rects)>, String> {
        let Some(overlay) = self.overlay.clone() else {
            self.overlay_tex = None;
            return Ok(None);
        };
        if let Some((shown, tex, rects)) = &self.overlay_tex
            && Arc::ptr_eq(shown, &overlay)
        {
            let (tex, rects) = (tex.clone(), rects.clone());
            self.hold(tex.clone());
            return Ok(Some((tex, rects)));
        }
        let (w, h) = (overlay.width.max(1), overlay.height.max(1));
        if overlay.pixels.len() < (w * h * 4) as usize {
            return Err("overlay picture too small".into());
        }
        let rects = Arc::new(visible_rects(&overlay));
        let new_bbox = rects.iter().copied().reduce(|a, b| {
            [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
        }).map(|[x0, y0, x1, y1]| [x0.min(w), y0.min(h), x1.min(w), y1.min(h)])
            .filter(|[x0, y0, x1, y1]| x0 < x1 && y0 < y1);
        // Drop the current reference before scanning the pool so non-in-flight entries are idle.
        self.overlay_tex = None;
        if self.overlay_pool.iter().any(|(t, _)| (t.width, t.height) != (w, h)) {
            self.overlay_pool.clear();
        }
        let (tex, prev_bbox, fresh) = if let Some(idx) = self
            .overlay_pool
            .iter()
            .position(|(t, _)| Rc::strong_count(t) == 1)
        {
            let (tex, prev) = self.overlay_pool.swap_remove(idx);
            (tex, prev, false)
        } else {
            let tex = self.image(
                vk::Format::R8G8B8A8_UNORM,
                w,
                h,
                vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
                false,
            )?;
            self.black(&tex);
            (tex, None, true)
        };
        let dirty = match (prev_bbox, new_bbox) {
            (Some(a), Some(b)) => {
                Some([a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])
            }
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let cx = self.cx;
        let commands = self.commands();
        if let Some([x0, y0, x1, y1]) = dirty.filter(|[x0, y0, x1, y1]| x0 < x1 && y0 < y1) {
            let (rw, rh) = (x1 - x0, y1 - y0);
            let row_bytes = (rw * 4) as usize;
            let stride = (w * 4) as usize;
            let mut patch = Vec::with_capacity(row_bytes * rh as usize);
            for row in y0..y1 {
                let start = row as usize * stride + (x0 * 4) as usize;
                patch.extend_from_slice(&overlay.pixels[start..start + row_bytes]);
            }
            let (staging, at) = self.arena().alloc(cx, &patch)?;
            if fresh {
                barrier(cx, commands);
            }
            let dst_l = use_layout(cx, commands, &tex, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            // SAFETY: the staging range holds the dirty sub-rectangle; `tex` is in `dst_l`.
            unsafe {
                cx.device.cmd_copy_buffer_to_image(
                    commands,
                    staging.buffer,
                    tex.image,
                    dst_l,
                    &[vk::BufferImageCopy {
                        buffer_offset: at as u64,
                        buffer_row_length: 0,
                        buffer_image_height: 0,
                        image_subresource: vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        },
                        image_offset: vk::Offset3D {
                            x: x0 as i32,
                            y: y0 as i32,
                            z: 0,
                        },
                        image_extent: vk::Extent3D {
                            width: rw,
                            height: rh,
                            depth: 1,
                        },
                    }],
                );
            }
        }
        use_layout(cx, commands, &tex, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        if self.overlay_pool.len() < IN_FLIGHT + 1 {
            self.overlay_pool.push((tex.clone(), new_bbox));
        }
        self.hold(tex.clone());
        self.overlay_tex = Some((overlay, tex.clone(), rects.clone()));
        Ok(Some((tex, rects)))
    }

    fn show_pipeline(&mut self, format: vk::Format) -> Result<vk::Pipeline, String> {
        if let Some(p) = self.show.get(&(format, 0)) {
            return Ok(*p);
        }
        let (entry, cname) = ("fshow", c"fshow");
        let device = &self.cx.device;
        let vertex = shader::module(
            device,
            &shader::spirv(&wgsl::show_shader(), "vshow", naga::ShaderStage::Vertex)?,
        )?;
        let fragment = shader::module(
            device,
            &shader::spirv(&wgsl::show_shader(), entry, naga::ShaderStage::Fragment)?,
        )?;
        let p = self.build(
            (vertex, c"vshow"),
            (fragment, cname),
            format,
            false,
            None,
            self.show_layout,
            Some(Fixed {
                cull: vk::CullModeFlags::NONE.as_raw(),
                depth: None,
            }),
        );
        // SAFETY: the pipeline keeps what it needs of the modules.
        unsafe {
            device.destroy_shader_module(vertex, None);
            device.destroy_shader_module(fragment, None);
        }
        let p = p?;
        self.show.insert((format, 0), p);
        Ok(p)
    }

    /// Record drawing surface `address` into the window's next image, its shape kept.
    fn encode_present(&mut self, address: u32, layer: &mut WindowLayer) -> Result<(), String> {
        let cx = self.cx;
        // No surface (a picture of the renderer's own, such as the loading screen): the
        // overlay alone.
        let game = self.surfaces.get(&address).map(|s| {
            (s.texture.clone(), f64::from(s.desc.width), f64::from(s.desc.height))
        });
        let Some(sc) = layer.ensure(cx)? else {
            return Ok(());
        };
        let (handle, format, extent) = (sc.handle, sc.format, sc.extent);
        let acquired = self.arenas[self.frame % IN_FLIGHT].acquired;
        // SAFETY: a swapchain of this device; the semaphore is unsignalled (its last wait was
        // in this arena's previous frame, which has completed).
        let waited = std::time::Instant::now();
        // Bounded acquire: a compositor that is slow to release images must not
        // freeze the render thread for whole refreshes (measured 64 ms). Past
        // ~1 refresh the frame is dropped instead (handled below as TIMEOUT).
        let next = unsafe {
            cx.swapchain
                .acquire_next_image(handle, 20_000_000, acquired, vk::Fence::null())
        };
        WAITS.1.store(waited.elapsed().as_micros() as u32, std::sync::atomic::Ordering::Relaxed);
        let index = match next {
            Ok((i, _)) => i,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR | vk::Result::SUBOPTIMAL_KHR) => {
                layer.invalidate();
                return Ok(());
            }
            Err(vk::Result::TIMEOUT | vk::Result::NOT_READY) => return Ok(()),
            Err(e) => return Err(format!("swapchain: {e}")),
        };
        let sc = layer.swapchain.as_ref().ok_or("no swapchain")?;
        let (image, view, ready) = (
            sc.images[index as usize],
            sc.views[index as usize],
            sc.ready[index as usize],
        );
        let pipeline = self.show_pipeline(format)?;
        let show_layout = self.show_set_layout;
        let set = self.arena().set(cx, show_layout)?;
        // The overlay's texture and descriptors, made before the pass begins.
        let overlay = match self.overlay_texture()? {
            Some((tex, rects)) if !rects.is_empty() => {
                let pipeline = self.over_pipeline(format)?;
                let set = self.arena().set(cx, show_layout)?;
                Some((tex, pipeline, set, rects))
            }
            _ => None,
        };
        let commands = self.commands();
        let mut transitions = LayoutBatch::default();
        let game_l = if let Some((texture, ..)) = &game {
            self.hold(texture.clone());
            transitions.push(texture, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
        } else {
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        };
        let image_info = [vk::DescriptorImageInfo {
            sampler: vk::Sampler::null(),
            image_view: game.as_ref().map_or(vk::ImageView::null(), |g| g.0.view),
            image_layout: game_l,
        }];
        let sampler_info = [vk::DescriptorImageInfo {
            sampler: self.show_sampler,
            image_view: vk::ImageView::null(),
            image_layout: vk::ImageLayout::UNDEFINED,
        }];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&image_info),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .image_info(&sampler_info),
        ];
        let overlay_info = overlay.as_ref().map(|(tex, _, _, _)| {
            let ov_l = transitions.push(tex, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            [vk::DescriptorImageInfo {
                sampler: vk::Sampler::null(),
                image_view: tex.view,
                image_layout: ov_l,
            }]
        });
        transitions.flush(cx, commands);
        let (ww, wh) = (f64::from(extent.width), f64::from(extent.height));
        // The game picture always fills the output surface.
        let (px, py, fw, fh) = (0.0, 0.0, ww, wh);
        let to = |old, new, src_access, dst_access| {
            vk::ImageMemoryBarrier::default()
                .src_access_mask(src_access)
                .dst_access_mask(dst_access)
                .old_layout(old)
                .new_layout(new)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(color_range())
        };
        let covers_screen = game.is_some();
        let load_op = if covers_screen {
            vk::AttachmentLoadOp::DONT_CARE
        } else {
            vk::AttachmentLoadOp::CLEAR
        };
        let color = [vk::RenderingAttachmentInfo::default()
            .image_view(view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(load_op)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 1.0],
                },
            })];
        let present_pass = if cx.dynamic {
            None
        } else {
            let pass = self.render_pass((
                format,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                load_op,
                None,
            ))?;
            Some((pass, self.framebuffer(pass, &[view], extent)?))
        };
        // SAFETY: a command buffer being recorded; the swapchain image was acquired for it.
        unsafe {
            if game.is_some() {
                cx.device.update_descriptor_sets(&writes, &[]);
            }
            if !optimal_layouts() {
                let src_bar = vk::MemoryBarrier::default()
                    .src_access_mask(
                        vk::AccessFlags::COLOR_ATTACHMENT_WRITE | vk::AccessFlags::TRANSFER_WRITE,
                    )
                    .dst_access_mask(vk::AccessFlags::SHADER_READ);
                cx.device.cmd_pipeline_barrier(
                    commands,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                        | vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[src_bar],
                    &[],
                    &[],
                );
            }
            cx.device.cmd_pipeline_barrier(
                commands,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to(
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                )],
            );
            match present_pass {
                Some((pass, framebuffer)) => cx.device.cmd_begin_render_pass(
                    commands,
                    &vk::RenderPassBeginInfo::default()
                        .render_pass(pass)
                        .framebuffer(framebuffer)
                        .render_area(vk::Rect2D {
                            offset: vk::Offset2D::default(),
                            extent,
                        })
                        .clear_values(&[color[0].clear_value]),
                    vk::SubpassContents::INLINE,
                ),
                None => cx.device.cmd_begin_rendering(
                    commands,
                    &vk::RenderingInfo::default()
                        .render_area(vk::Rect2D {
                            offset: vk::Offset2D::default(),
                            extent,
                        })
                        .layer_count(1)
                        .color_attachments(&color),
                ),
            }
            cx.device
                .cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
            self.bound = pipeline;
            cx.device.cmd_set_viewport(
                commands,
                0,
                &[vk::Viewport {
                    x: px as f32,
                    y: py as f32,
                    width: fw as f32,
                    height: fh as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            cx.device.cmd_set_scissor(
                commands,
                0,
                &[vk::Rect2D {
                    offset: vk::Offset2D::default(),
                    extent,
                }],
            );
            if cx.dynamic {
                cx.device
                    .cmd_set_cull_mode(commands, vk::CullModeFlags::NONE);
                cx.device.cmd_set_front_face(commands, self.front);
                cx.device.cmd_set_depth_test_enable(commands, false);
                cx.device.cmd_set_depth_write_enable(commands, false);
                cx.device
                    .cmd_set_depth_compare_op(commands, vk::CompareOp::ALWAYS);
            }
            cx.device.cmd_bind_descriptor_sets(
                commands,
                vk::PipelineBindPoint::GRAPHICS,
                self.show_layout,
                0,
                &[set],
                &[],
            );
            if game.is_some() {
                cx.device.cmd_draw(commands, 3, 1, 0, 0);
            }
            if let (Some((tex, pipeline, set, rects)), Some(info)) = (&overlay, &overlay_info) {
                cx.device.update_descriptor_sets(
                    &[
                        vk::WriteDescriptorSet::default()
                            .dst_set(*set)
                            .dst_binding(0)
                            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                            .image_info(info),
                        vk::WriteDescriptorSet::default()
                            .dst_set(*set)
                            .dst_binding(1)
                            .descriptor_type(vk::DescriptorType::SAMPLER)
                            .image_info(&sampler_info),
                    ],
                    &[],
                );
                cx.device
                    .cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, *pipeline);
                self.bound = *pipeline;
                cx.device.cmd_set_viewport(
                    commands,
                    0,
                    &[vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: ww as f32,
                        height: wh as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }],
                );
                cx.device.cmd_bind_descriptor_sets(
                    commands,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.show_layout,
                    0,
                    &[*set],
                    &[],
                );
                // Only where the picture shows something: blending the whole window costs as
                // much as drawing the game's picture again.
                for &rect in rects.iter() {
                    let Some(scissor) = overlay_scissor(rect, (tex.width, tex.height), (ww, wh)) else {
                        continue;
                    };
                    cx.device.cmd_set_scissor(commands, 0, &[scissor]);
                    cx.device.cmd_draw(commands, 3, 1, 0, 0);
                }
            }
            if present_pass.is_some() {
                cx.device.cmd_end_render_pass(commands);
            } else {
                cx.device.cmd_end_rendering(commands);
            }
            cx.device.cmd_pipeline_barrier(
                commands,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to(
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::ImageLayout::PRESENT_SRC_KHR,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    vk::AccessFlags::empty(),
                )],
            );
        }
        let id = crate::layer::present_ids()
            .then_some(layer.swapchain.as_mut())
            .flatten()
            .map(|sc| {
                sc.presented += 1;
                sc.presented
            });
        self.pending = Some(Pending {
            swapchain: handle,
            image: index,
            ready,
            encoded: monotonic_ns(),
            id,
        });
        Ok(())
    }

    /// Show surface `address` in a window, its shape kept (a frame of its own).
    pub fn present(&mut self, address: u32, layer: &mut WindowLayer) -> Result<(), String> {
        let frame = Frame {
            index: self.arenas[self.frame % IN_FLIGHT].index.unwrap_or(0),
            ..Frame::default()
        };
        self.begin(&frame)?;
        let shown = self.encode_present(address, layer);
        match self.submit() {
            Err(e) if e == "stale swapchain" => {
                layer.invalidate();
                shown
            }
            other => shown.and(other),
        }
    }

    /// Show a picture of the window's size on `layer`: `draw(width, height)` gives its RGBA
    /// pixels (a loading screen, before the game shows anything).
    pub fn present_picture(
        &mut self,
        layer: &mut WindowLayer,
        draw: impl FnOnce(u32, u32) -> Vec<u8>,
    ) -> Result<(), String> {
        let Some(sc) = layer.ensure(self.cx)? else {
            return Ok(());
        };
        let (width, height) = (sc.extent.width, sc.extent.height);
        let pixels = draw(width, height);
        let kept = self.overlay.replace(Arc::new(Overlay { width, height, pixels }));
        let shown = self.present(0, layer);
        self.overlay = kept;
        shown
    }

    /// Wait until the GPU has done everything asked so far.
    pub fn finish(&mut self) {
        let cx = self.cx;
        for a in &mut self.arenas {
            if let Some(i) = a.wait(cx)
                && let Some(f) = self.completed
            {
                f(i);
            }
        }
        self.save_pipeline_cache();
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
        let cx = self.cx;
        if (cx.dma_buf.is_some() || cx.video_decode) && cx.dynamic {
            divax_engine::video_frames::detach();
        }
        // SAFETY: the GPU is idle before anything of the renderer goes.
        unsafe {
            let _ = cx.device.device_wait_idle();
        }
        self.save_pipeline_cache();
        // Wait for every save thread before destroying pipelines or the cache itself:
        // a thread still serializing a destroyed cache crashes in the driver.
        for handle in self.cache_saves.drain(..) {
            let _ = handle.join();
        }
        divax_engine::shader_cache::flush_writes();
        for a in &mut self.arenas {
            a.destroy(cx);
        }
        self.surfaces.clear();
        self.textures.clear();
        self.yuv_cache.clear();
        self.yuv_pool.clear();
        self.copies.clear();
        self.depths.clear();
        // SAFETY: nothing uses these any more.
        unsafe {
            for pass in self.passes.borrow().values() {
                cx.device.destroy_render_pass(*pass, None);
            }
            for p in self.pipelines.values().flatten() {
                cx.device.destroy_pipeline(*p, None);
            }
            for p in self.show.values().chain(self.over.values()).chain(self.blits.values()) {
                cx.device.destroy_pipeline(*p, None);
            }
            for p in self.convs.values() {
                cx.device.destroy_pipeline(*p, None);
            }
            cx.device.destroy_pipeline_layout(self.conv_layout, None);
            cx.device.destroy_descriptor_set_layout(self.conv_set_layout, None);
            for c in self.vertex.values().chain(self.fragment.values()).flatten() {
                cx.device.destroy_shader_module(c.module, None);
            }
            for s in self.samplers.values() {
                cx.device.destroy_sampler(*s, None);
            }
            cx.device.destroy_sampler(self.show_sampler, None);
            cx.device.destroy_sampler(self.nearest, None);
            cx.device.destroy_pipeline_layout(self.layout, None);
            cx.device.destroy_pipeline_layout(self.show_layout, None);
            cx.device.destroy_descriptor_set_layout(self.set_layout, None);
            cx.device.destroy_descriptor_set_layout(self.show_set_layout, None);
            if self.pipeline_cache != vk::PipelineCache::null() {
                cx.device.destroy_pipeline_cache(self.pipeline_cache, None);
            }
        }
    }
}

#[allow(dead_code)]
fn _unused(_: BTreeSet<u32>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_visible_parts_of_the_overlay_are_drawn() {
        let (width, height) = (100, 70);
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        for (x, y) in [(5, 5), (40, 5), (5, 40), (99, 69)] {
            pixels[((y * width + x) * 4 + 3) as usize] = 255;
        }
        let rects = visible_rects(&Overlay { width, height, pixels });
        // (5, 5) and (40, 5) are one run of two squares; (5, 40) its own; the corner clipped.
        assert_eq!(rects, vec![[0, 0, 64, 32], [0, 32, 32, 64], [96, 64, 100, 70]]);
    }

    #[test]
    fn adjacent_overlay_rects_do_not_overlap_when_scaled() {
        // Non-integer scaling (e.g. half-screen overlay over fitted 544p swapchain buffers).
        let a = overlay_scissor([0, 320, 96, 352], (1170, 540), (1178.0, 544.0)).unwrap();
        let b = overlay_scissor([0, 352, 128, 384], (1170, 540), (1178.0, 544.0)).unwrap();
        assert_eq!(
            a.offset.y + a.extent.height as i32,
            b.offset.y,
            "adjacent tile strips must meet without overlapping or leaving a gap"
        );
    }

    #[test]
    fn places_drawn_apart_stay_apart() {
        let mut list = Vec::new();
        add_rect(&mut list, [0, 0, 720, 408]);
        add_rect(&mut list, [720, 0, 1080, 204]);
        assert_eq!(list.len(), 2);
        // One that overlaps both joins them.
        add_rect(&mut list, [700, 100, 800, 150]);
        assert_eq!(list, vec![[0, 0, 1080, 408]]);
        for i in 0..20 {
            add_rect(&mut list, [2000 + 10 * i, 0, 2005 + 10 * i, 5]);
        }
        assert!(list.len() <= 8);
    }
}
