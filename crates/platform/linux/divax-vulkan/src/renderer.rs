//! The renderer: the Metal renderer's rules (`divax-metal`), on Vulkan 1.3.
//!
//! - One command buffer per frame, up to three frames in flight; each frame has an [`Arena`]
//!   (host-visible buffer chunks, descriptor pools, a fence) reused once the GPU is done.
//! - Draws read every buffer as storage (see [`divax_gfx::wgsl`]), so there is no vertex
//!   input state, and render with dynamic rendering: no render passes or framebuffers.
//! - Images stay in the `GENERAL` layout; a full memory barrier separates passes, copies and
//!   clears. Simple, and correct on every driver.
//! - Resources a frame's commands use are held by its arena until its fence signals, so caches
//!   may drop them at any time.

use crate::context::{self, Context};
use crate::layer::{WindowLayer, color_range, monotonic_ns};
use crate::shader;
use ash::vk;
use divax_gfx::gxp::{Category, Kind, Program};
use divax_gfx::raster::{SURFACE_LIFE, Store, secondary_attributes};
use divax_gfx::shader_cache::{ShaderCache, Variant};
use divax_gfx::stream::{Blend, ColorSurface, Draw, Frame, Scene, Texture, VertexProgram};
use divax_gfx::texture;
use divax_gfx::usse::exec::Code;
use divax_gfx::wgsl::{
    self, FRAGMENT_BINDINGS, Function, MAX_UNITS, SAMPLER_BINDINGS, STREAM_BINDINGS,
    TEXTURE_BINDINGS, fragment_info, vertex_info,
};
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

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
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    format: vk::Format,
    width: u32,
    height: u32,
}

impl Drop for Image {
    fn drop(&mut self) {
        if let Ok(cx) = context::get() {
            // SAFETY: no command that uses it is pending (arenas hold images until their fence).
            unsafe {
                cx.device.destroy_image_view(self.view, None);
                cx.device.destroy_image(self.image, None);
                cx.device.free_memory(self.memory, None);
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
        let Some(kind) = cx
            .memory_type(needs.memory_type_bits, host | vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| cx.memory_type(needs.memory_type_bits, host))
        else {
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

#[derive(Clone, PartialEq, Eq, Hash)]
struct VertexKey {
    hash: u64,
    layout: Vec<u32>,
}

impl VertexKey {
    fn new(v: &VertexProgram) -> Self {
        let mut layout = Vec::new();
        for a in &v.attributes {
            layout.extend([
                u32::from(a.stream),
                u32::from(a.offset),
                u32::from(a.format) << 8 | u32::from(a.components),
                u32::from(a.register),
            ]);
        }
        layout.push(u32::MAX);
        for s in &v.streams {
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
const CACHED_TEXTURES: usize = 1024;
const DEFAULT_MAX_TEXTURE_BYTES: usize = 256 << 20;
const LOW_END_MAX_TEXTURE_BYTES: usize = 128 << 20;
/// Descriptor sets per pool; a frame takes another pool when one runs out.
const SETS_PER_POOL: u32 = 2048;

const DEPTH_FORMAT: vk::Format = vk::Format::D32_SFLOAT;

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
    /// What the frame's commands use, until the GPU is done with them.
    held: Vec<Rc<dyn Any>>,
    /// The game's frame index, told to `completed` once done.
    index: Option<u64>,
    submitted: bool,
    recording: bool,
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
                blobs: HashMap::new(),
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
                held: Vec::new(),
                index: None,
                submitted: false,
                recording: false,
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
            // SAFETY: the renderer's timeline semaphore; its value was submitted.
            unsafe {
                let _ = cx.device.wait_semaphores(
                    &vk::SemaphoreWaitInfo::default()
                        .semaphores(&semaphores)
                        .values(&values),
                    u64::MAX,
                );
            }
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
        (done, begun.map_err(vkerr("command buffer")))
    }

    fn alloc(&mut self, cx: &Context, data: &[u8]) -> Result<(Buf, usize), String> {
        // Reads are whole words; leave room after the last one.
        let size = data.len().next_multiple_of(4).max(16);
        while let Some((buffer, used)) = self.chunks.get_mut(self.current) {
            let at = used.next_multiple_of(256);
            if at + size <= buffer.size {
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
        self.chunks.push((buffer(cx, size.max(CHUNK))?, 0));
        self.current = self.chunks.len() - 1;
        self.alloc(cx, data)
    }

    fn set(&mut self, cx: &Context, layout: vk::DescriptorSetLayout) -> Result<vk::DescriptorSet, String> {
        loop {
            if self.descriptor == self.descriptors.len() {
                let sizes = [
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::STORAGE_BUFFER,
                        descriptor_count: SETS_PER_POOL * 8,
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
                (at.checked_add(size)? <= b.size).then_some((b.size - at, b.hash, at as usize))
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
    vertex_sa: (Buf, usize),
    fragment_sa: (Buf, usize),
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
    pipelines_made: usize,
    completed: Option<Completed>,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    show_set_layout: vk::DescriptorSetLayout,
    show_layout: vk::PipelineLayout,
    show: HashMap<vk::Format, vk::Pipeline>,
    show_sampler: vk::Sampler,
    programs: HashMap<u64, Result<Rc<Parsed>, String>>,
    vertex: HashMap<VertexKey, Result<Rc<Compiled>, String>>,
    fragment: HashMap<(u64, u32), Result<Rc<Compiled>, String>>,
    pipelines: HashMap<PipelineKey, Result<vk::Pipeline, String>>,
    samplers: HashMap<(bool, u32, u32), vk::Sampler>,
    textures: HashMap<(u64, Texture), (Tex, u64, usize)>,
    texture_bytes: usize,
    max_texture_bytes: usize,
    copies: HashMap<(u32, u32, u32, u32), Tex>,
    stale: HashMap<(u32, u32, u32, u32), Option<Rect>>,
    depths: HashMap<(u32, u32), Tex>,
    surfaces: BTreeMap<u32, Target>,
    arenas: Vec<Arena>,
    frame: usize,
    scale: u32,
    /// Front face of the console's back-face rule. The shaders flip y (Metal's clip space to
    /// Vulkan's), which mirrors the winding: Metal's clockwise is counter-clockwise here.
    /// `DIVAX_FRONT_FACE=cw` flips it back.
    front: vk::FrontFace,
    pending: Option<Pending>,
    /// The game's memory, in direct mode.
    guest: Option<Rc<GuestView>>,
    /// With a completion callback: the timeline semaphore submits signal, the last value, and
    /// the thread that waits for it.
    done: Option<(vk::Semaphore, u64, std::sync::mpsc::Sender<(u64, u64)>)>,
    /// Viewport and depth dynamic state are set per draw; the last bound pipeline is skipped.
    bound: vk::Pipeline,
}

/// The Vulkan format a colour surface is kept in.
fn surface_format(format: u32) -> Option<vk::Format> {
    match format {
        0 => Some(vk::Format::R8G8B8A8_UNORM),
        0x0100_0000 => Some(vk::Format::R16G16B16A16_SFLOAT),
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
fn barrier(cx: &Context, commands: vk::CommandBuffer) {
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

/// Move a new image to the `GENERAL` layout.
fn to_general(cx: &Context, commands: vk::CommandBuffer, image: vk::Image, aspect: vk::ImageAspectFlags, layers: u32) {
    let b = vk::ImageMemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::empty())
        .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
        .old_layout(vk::ImageLayout::UNDEFINED)
        .new_layout(vk::ImageLayout::GENERAL)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: aspect,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: layers,
        });
    // SAFETY: a command buffer being recorded; the image is new.
    unsafe {
        cx.device.cmd_pipeline_barrier(
            commands,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[b],
        );
    }
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        let cx = context::get()?;
        let mut bindings = Vec::new();
        let storage = |binding: u32, stage: vk::ShaderStageFlags| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(stage)
        };
        for b in 0..STREAM_BINDINGS + wgsl::MAX_STREAMS {
            bindings.push(storage(b, vk::ShaderStageFlags::VERTEX));
        }
        for b in FRAGMENT_BINDINGS..FRAGMENT_BINDINGS + 3 {
            bindings.push(storage(b, vk::ShaderStageFlags::FRAGMENT));
        }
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
        let (set_layout, layout, show_set_layout, show_layout, show_sampler) = unsafe {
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
            (set_layout, layout, show_set_layout, show_layout, show_sampler)
        };
        let mut arenas = Vec::new();
        for _ in 0..IN_FLIGHT {
            arenas.push(Arena::new(cx)?);
        }
        let front = if std::env::var("DIVAX_FRONT_FACE").is_ok_and(|v| v == "cw") {
            vk::FrontFace::CLOCKWISE
        } else {
            vk::FrontFace::COUNTER_CLOCKWISE
        };
        Ok(Self {
            cx,
            shader_cache: None,
            cache_dir: None,
            pipeline_cache: vk::PipelineCache::null(),
            pipelines_made: 0,
            completed: None,
            set_layout,
            layout,
            show_set_layout,
            show_layout,
            show: HashMap::new(),
            show_sampler,
            programs: HashMap::new(),
            vertex: HashMap::new(),
            fragment: HashMap::new(),
            pipelines: HashMap::new(),
            samplers: HashMap::new(),
            textures: HashMap::new(),
            texture_bytes: 0,
            max_texture_bytes: DEFAULT_MAX_TEXTURE_BYTES,
            copies: HashMap::new(),
            stale: HashMap::new(),
            depths: HashMap::new(),
            surfaces: BTreeMap::new(),
            arenas,
            frame: 0,
            scale: 1,
            front,
            pending: None,
            guest: None,
            done: None,
            bound: vk::Pipeline::null(),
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
            GUEST_STEP as u64 % align == 0 && GUEST_ALIGN as u64 % align == 0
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
        if base.is_null() || (base as usize) % GUEST_ALIGN != 0 {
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

    /// GPU time per frame is not measured yet; the caller then judges by the frame's own time.
    pub fn gpu_seconds(&self) -> Option<f32> {
        None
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
                        match unsafe { cx.device.wait_semaphores(&info, 200_000_000) } {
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

    /// Smaller caches for weak machines.
    pub fn set_low_end(&mut self, low_end: bool) {
        self.max_texture_bytes = if low_end {
            LOW_END_MAX_TEXTURE_BYTES
        } else {
            DEFAULT_MAX_TEXTURE_BYTES
        };
    }

    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// Set the internal render scale (`1..=6`), reallocating render targets on change.
    pub fn set_scale(&mut self, scale: u32) {
        let scale = scale.clamp(1, 6);
        if self.scale != scale {
            self.scale = scale;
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

    fn commands(&self) -> vk::CommandBuffer {
        self.arenas[self.frame % IN_FLIGHT].commands
    }

    fn hold(&mut self, what: Rc<dyn Any>) {
        self.arena().held.push(what);
    }

    fn parsed(&mut self, hash: u64, store: &dyn Store) -> Result<Rc<Parsed>, String> {
        if let Some(p) = self.programs.get(&hash) {
            return p.clone();
        }
        let bytes = store.program(hash).ok_or("program missing")?;
        let parse = || -> Result<Rc<Parsed>, String> {
            let program = Program::parse(&bytes).map_err(|e| e.to_string())?;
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
            Ok(Rc::new(Parsed {
                program,
                primary,
                secondary,
                sampler_units,
                cubes,
            }))
        };
        let p = parse();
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
                        .mip_levels(1)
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
            let memory = kind.and_then(|k| {
                cx.device
                    .allocate_memory(
                        &vk::MemoryAllocateInfo::default()
                            .allocation_size(needs.size)
                            .memory_type_index(k),
                        None,
                    )
                    .ok()
            });
            let Some(memory) = memory else {
                cx.device.destroy_image(image, None);
                return Err("cannot allocate a GPU texture".into());
            };
            let view = cx.device.bind_image_memory(image, memory, 0).and_then(|()| {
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
                            level_count: 1,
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
                }),
                Err(e) => {
                    cx.device.destroy_image(image, None);
                    cx.device.free_memory(memory, None);
                    return Err(format!("cannot allocate a GPU texture: {e}"));
                }
            }
        };
        to_general(cx, self.commands(), made.image, aspect, layers);
        self.hold(made.clone());
        Ok(made)
    }

    /// Fill a colour image with zeros.
    fn black(&mut self, image: &Image) {
        let cx = self.cx;
        let commands = self.commands();
        barrier(cx, commands);
        // SAFETY: a colour image in the GENERAL layout, made with TRANSFER_DST.
        unsafe {
            cx.device.cmd_clear_color_image(
                commands,
                image.image,
                vk::ImageLayout::GENERAL,
                &vk::ClearColorValue { float32: [0.0; 4] },
                &[color_range()],
            );
        }
    }

    fn sampler(&mut self, t: &Texture) -> Result<vk::Sampler, String> {
        let key = (t.mag_filter != 0, t.u_addr, t.v_addr);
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
        // SAFETY: plain object creation.
        let s = unsafe {
            self.cx.device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(filter)
                    .min_filter(filter)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(wrap(key.1))
                    .address_mode_v(wrap(key.2))
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .max_lod(0.0),
                None,
            )
        }
        .map_err(vkerr("sampler"))?;
        self.samplers.insert(key, s);
        Ok(s)
    }

    /// A texture in memory, decoded (or raw-unswizzled for BC1/BC2/BC3) and uploaded.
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
            found.1 = now;
            let tex = found.0.clone();
            self.hold(tex.clone());
            return Ok(tex);
        }
        let bytes = data.bytes(t.data, size).ok_or("no texture data")?;
        let base = t.format >> 24;
        let swiz = (t.format >> 12) & 7;
        let cube = t.is_cube();
        let faces = if cube { 6 } else { 1 };
        let hw_bc = if self.cx.bc
            && swiz == 0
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
        let (format, raw) = if let Some(fmt) = hw_bc {
            (fmt, texture::unswizzle_bc(t, &bytes).map_err(|e| e.to_string())?)
        } else if base == texture::F16X4 {
            (
                vk::Format::R16G16B16A16_SFLOAT,
                texture::decode_f16x4(t, &bytes).map_err(|e| e.to_string())?,
            )
        } else {
            (
                vk::Format::R8G8B8A8_UNORM,
                texture::decode_rgba8(t, &bytes).map_err(|e| e.to_string())?,
            )
        };
        if cube && t.width != t.height {
            return Err("cube face is not square".into());
        }
        let made = self.image(
            format,
            t.width,
            t.height,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            cube,
        )?;
        let cx = self.cx;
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
        let commands = self.commands();
        barrier(cx, commands);
        // SAFETY: the staging range holds every face; the image is in GENERAL.
        unsafe {
            cx.device.cmd_copy_buffer_to_image(
                commands,
                staging.buffer,
                made.image,
                vk::ImageLayout::GENERAL,
                &regions,
            );
        }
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
            for (k, _, b) in order {
                if self.texture_bytes <= target_bytes && self.textures.len() < target_count {
                    break;
                }
                if self.textures.remove(&k).is_some() {
                    self.texture_bytes = self.texture_bytes.saturating_sub(b);
                }
            }
        }
        self.textures.insert((hash, *t), (made.clone(), now, tex_bytes));
        Ok(made)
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
                let c = self.image(
                    source.format,
                    t.width * self.scale,
                    t.height * self.scale,
                    vk::ImageUsageFlags::SAMPLED
                        | vk::ImageUsageFlags::TRANSFER_DST
                        | vk::ImageUsageFlags::TRANSFER_SRC
                        | vk::ImageUsageFlags::COLOR_ATTACHMENT,
                    false,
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
            (t.width.min(desc.width) * self.scale) as usize,
            (t.height.min(desc.height) * self.scale) as usize,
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
        let cx = self.cx;
        let commands = self.commands();
        barrier(cx, commands);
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
        // SAFETY: the region lies inside both images, both in GENERAL.
        unsafe {
            cx.device.cmd_copy_image(
                commands,
                source.image,
                vk::ImageLayout::GENERAL,
                copy.image,
                vk::ImageLayout::GENERAL,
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
        copied.insert(key, copy.clone());
        Ok(copy)
    }

    /// The shaders and pipeline for one shader variant, compiled on first use. A new one is
    /// recorded in the shader cache, so the next start compiles it before the first frame.
    fn prepare(
        &mut self,
        v: &Variant,
        (vs, fs): (&Parsed, &Parsed),
        store: &dyn Store,
        outcome: &mut Outcome,
    ) -> Result<(Rc<Compiled>, Rc<Compiled>, vk::Pipeline), String> {
        let vp = &v.vertex;
        let vertex_key = VertexKey::new(vp);
        let device = &self.cx.device;
        let vertex = match self.vertex.get(&vertex_key) {
            Some(f) => f.clone(),
            None => {
                outcome.compiled += 1;
                let f = wgsl::vertex(&vs.program, &vs.primary, vp).and_then(|info| {
                    let words = shader::spirv(&info.source, "vmain", naga::ShaderStage::Vertex)?;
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
                outcome.compiled += 1;
                let f = wgsl::fragment(&fs.program, &fs.primary, v.natural).and_then(|info| {
                    let words = shader::spirv(&info.source, "fmain", naga::ShaderStage::Fragment)?;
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
        };
        let fresh = !self.pipelines.contains_key(&key);
        let pipeline = self.pipeline(key, &vertex, &fragment, v.blend, outcome)?;
        if fresh && let Some(cache) = &mut self.shader_cache {
            cache.record(v, store);
        }
        Ok((vertex, fragment, pipeline))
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

    fn save_pipeline_cache(&self) {
        let Some(dir) = &self.cache_dir else { return };
        if self.pipeline_cache == vk::PipelineCache::null() {
            return;
        }
        // SAFETY: a pipeline cache of this device.
        if let Ok(data) = unsafe { self.cx.device.get_pipeline_cache_data(self.pipeline_cache) } {
            let file = dir.join("vulkan-pipelines.bin");
            let partial = dir.join("vulkan-pipelines.bin.part");
            // Several MB: written by the background writer, not on the frame's thread.
            divax_gfx::shader_cache::write_later(move || {
                if std::fs::write(&partial, data).is_ok() {
                    let _ = std::fs::rename(partial, file);
                }
            });
        }
    }

    /// Compile every variant the shader cache holds (with `seed`'s), before the game draws, so
    /// none of them is compiled in the middle of a frame. Returns how many were ready.
    pub fn warm(&mut self, seed: &str, mut progress: impl FnMut(usize, usize)) -> usize {
        let Some(cache) = self.shader_cache.take() else {
            return 0;
        };
        let variants = cache.variants(seed);
        let store = cache.store();
        let mut ready = 0;
        let mut outcome = Outcome::default();
        for (i, v) in variants.iter().enumerate() {
            let parsed = self
                .parsed(v.vertex.hash, &store)
                .and_then(|vs| Ok((vs, self.parsed(v.fragment, &store)?)));
            if let Ok((vs, fs)) = parsed
                && fs.program.kind == Kind::Fragment
                && self.prepare(v, (&vs, &fs), &store, &mut outcome).is_ok()
            {
                ready += 1;
            }
            progress(i + 1, variants.len());
        }
        self.shader_cache = Some(cache);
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

    fn build(
        &self,
        (vertex, vname): (vk::ShaderModule, &std::ffi::CStr),
        (fragment, fname): (vk::ShaderModule, &std::ffi::CStr),
        format: vk::Format,
        depth: bool,
        blend: Option<Blend>,
        layout: vk::PipelineLayout,
    ) -> Result<vk::Pipeline, String> {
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
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let depth_state = vk::PipelineDepthStencilStateCreateInfo::default();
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
        let dynamic = [
            vk::DynamicState::VIEWPORT,
            vk::DynamicState::SCISSOR,
            vk::DynamicState::CULL_MODE,
            vk::DynamicState::FRONT_FACE,
            vk::DynamicState::DEPTH_TEST_ENABLE,
            vk::DynamicState::DEPTH_WRITE_ENABLE,
            vk::DynamicState::DEPTH_COMPARE_OP,
        ];
        let dynamic_state = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic);
        let formats = [format];
        let mut rendering = vk::PipelineRenderingCreateInfo::default()
            .color_attachment_formats(&formats)
            .depth_attachment_format(if depth {
                DEPTH_FORMAT
            } else {
                vk::Format::UNDEFINED
            });
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&input)
            .input_assembly_state(&assembly)
            .viewport_state(&viewport)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .depth_stencil_state(&depth_state)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic_state)
            .layout(layout)
            .push_next(&mut rendering);
        // SAFETY: every structure referenced lives across the call.
        unsafe {
            self.cx
                .device
                .create_graphics_pipelines(self.pipeline_cache, &[info], None)
        }
        .map(|p| p[0])
        .map_err(|(_, e)| format!("pipeline: {e}"))
    }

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
        if let Some((b, offset)) = self.arena().blobs.get(&hash) {
            return Ok((b.clone(), offset + at));
        }
        let bytes = data.store.blob(hash).ok_or_else(missing)?;
        let (b, offset) = self.upload(&bytes)?;
        self.arena().blobs.insert(hash, (b.clone(), offset));
        Ok((b, offset + at))
    }

    /// A storage binding of `buffer` from `offset`, at an offset the device takes.
    fn binding(&self, buffer: Buf, offset: usize) -> Binding {
        let align = self.cx.storage_alignment() as usize;
        let aligned = offset / align * align;
        Binding {
            buffer,
            offset: aligned as u64,
            rest: (offset - aligned) as u32,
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
            (mode, _) => return Err(format!("region clip mode 0x{mode:x}")),
        }
        if left >= right || top >= bottom || draw.index_count < 3 {
            return Ok(None);
        }
        let vs = self.parsed(vp.hash, data.store)?;
        let fs = self.parsed(fp.hash, data.store)?;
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
        let (vertex, fragment, pipeline) = self.prepare(
            &Variant {
                vertex: vp.clone(),
                fragment: fp.hash,
                natural,
                blend: fp.blend,
                format: desc.format,
                depth: scene.depth.is_some(),
            },
            (&vs, &fs),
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
        if vertex_uniforms.rest % 4 != 0 || fragment_uniforms.rest % 4 != 0 {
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
        finfo[fragment_info::INV_SCALE] = (1.0 / self.scale as f32).to_bits();
        finfo[fragment_info::UB_BASE] = fragment_uniforms.rest / 4;
        let sa_len = |c: &Compiled| (c.info.sa_words.max(4) as usize).min(256);
        let vertex_sa = self.upload(&words_bytes(&vertex_sa[..sa_len(&vertex)]))?;
        let fragment_sa = self.upload(&words_bytes(&fragment_sa[..sa_len(&fragment)]))?;
        let vertex_info = self.upload(&words_bytes(&vinfo))?;
        let fragment_info = self.upload(&words_bytes(&finfo))?;
        let depth = scene
            .depth
            .is_some()
            .then_some((draw.state.depth_func, draw.state.depth_write));
        let indices = self.indices(data)?;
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
            depth,
            cull: match draw.state.cull_mode {
                1 => vk::CullModeFlags::BACK,
                2 => vk::CullModeFlags::FRONT,
                _ => vk::CullModeFlags::NONE,
            },
            scissor: vk::Rect2D {
                offset: vk::Offset2D {
                    x: (left * self.scale) as i32,
                    y: (top * self.scale) as i32,
                },
                extent: vk::Extent2D {
                    width: (right - left) * self.scale,
                    height: (bottom - top) * self.scale,
                },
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
        let texture = self.image(
            format,
            desc.width * self.scale,
            desc.height * self.scale,
            vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST,
            false,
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

    /// Start a frame: wait for its arena and begin recording.
    fn begin(&mut self, frame: &Frame) -> Result<(), String> {
        self.surfaces
            .retain(|_, s| frame.index.saturating_sub(s.drawn) <= SURFACE_LIFE);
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
        if let Err(e) = self.submit_draws() {
            note(&mut outcome, e);
        }
        let shown = self.encode_present(display_address, layer);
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
                *stale = union(*stale, rect);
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

    fn samples_surface(&mut self, draw: &Draw, surface: u32, store: &dyn Store) -> bool {
        let Some(fp) = &draw.fragment else {
            return false;
        };
        let Ok(fs) = self.parsed(fp.hash, store) else {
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
        batch: &[Ready],
    ) -> Result<(), String> {
        let cx = self.cx;
        let commands = self.commands();
        barrier(cx, commands);
        let color = [vk::RenderingAttachmentInfo::default()
            .image_view(target.view)
            .image_layout(vk::ImageLayout::GENERAL)
            // A surface keeps what was drawn to it before.
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let depth_attachment = depth.map(|d| {
            // The background depth is 1.
            vk::RenderingAttachmentInfo::default()
                .image_view(d.view)
                .image_layout(vk::ImageLayout::GENERAL)
                .load_op(if first {
                    vk::AttachmentLoadOp::CLEAR
                } else {
                    vk::AttachmentLoadOp::LOAD
                })
                .store_op(if last {
                    vk::AttachmentStoreOp::DONT_CARE
                } else {
                    vk::AttachmentStoreOp::STORE
                })
                .clear_value(vk::ClearValue {
                    depth_stencil: vk::ClearDepthStencilValue {
                        depth: 1.0,
                        stencil: 0,
                    },
                })
        });
        let area = vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: vk::Extent2D {
                width: target.width,
                height: target.height,
            },
        };
        let mut info = vk::RenderingInfo::default()
            .render_area(area)
            .layer_count(1)
            .color_attachments(&color);
        if let Some(d) = &depth_attachment {
            info = info.depth_attachment(d);
        }
        let mut sets = Vec::with_capacity(batch.len());
        for r in batch {
            let layout = self.set_layout;
            let set = self.arena().set(cx, layout)?;
            self.write_set(set, r);
            sets.push(set);
        }
        // SAFETY: a command buffer being recorded; everything bound is held by the arena.
        unsafe {
            cx.device.cmd_begin_rendering(commands, &info);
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
            cx.device.cmd_set_front_face(commands, self.front);
            for (r, set) in batch.iter().zip(sets) {
                if self.bound != r.pipeline {
                    cx.device
                        .cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, r.pipeline);
                    self.bound = r.pipeline;
                }
                let (test, write, op) = match r.depth {
                    Some((func, write)) => (true, write, compare(func)),
                    None => (false, false, vk::CompareOp::ALWAYS),
                };
                cx.device.cmd_set_depth_test_enable(commands, test);
                cx.device.cmd_set_depth_write_enable(commands, write);
                cx.device.cmd_set_depth_compare_op(commands, op);
                cx.device.cmd_set_cull_mode(commands, r.cull);
                cx.device.cmd_set_scissor(commands, 0, &[r.scissor]);
                cx.device.cmd_bind_descriptor_sets(
                    commands,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.layout,
                    0,
                    &[set],
                    &[],
                );
                let (b, at, ty, count) = &r.indices;
                if *count != 0 {
                    cx.device.cmd_bind_index_buffer(commands, b.buffer, *at as u64, *ty);
                    cx.device.cmd_draw_indexed(commands, *count as u32, 1, 0, 0, 0);
                }
            }
            cx.device.cmd_end_rendering(commands);
        }
        // Buffers of the batch stay alive with the arena's chunks; textures were held when bound.
        Ok(())
    }

    fn write_set(&self, set: vk::DescriptorSet, r: &Ready) {
        let whole = |b: &Buf, offset: u64| vk::DescriptorBufferInfo {
            buffer: b.buffer,
            offset,
            range: vk::WHOLE_SIZE,
        };
        let mut buffers: Vec<(u32, [vk::DescriptorBufferInfo; 1])> = vec![
            (0, [whole(&r.vertex_sa.0, r.vertex_sa.1 as u64)]),
            (1, [whole(&r.vertex_info.0, r.vertex_info.1 as u64)]),
            (
                2,
                [whole(&r.vertex_uniforms.buffer, r.vertex_uniforms.offset)],
            ),
            (
                FRAGMENT_BINDINGS,
                [whole(&r.fragment_sa.0, r.fragment_sa.1 as u64)],
            ),
            (
                FRAGMENT_BINDINGS + 1,
                [whole(&r.fragment_info.0, r.fragment_info.1 as u64)],
            ),
            (
                FRAGMENT_BINDINGS + 2,
                [whole(&r.fragment_uniforms.buffer, r.fragment_uniforms.offset)],
            ),
        ];
        for (s, b) in &r.streams {
            buffers.push((STREAM_BINDINGS + s, [whole(&b.buffer, b.offset)]));
        }
        let images: Vec<(u32, [vk::DescriptorImageInfo; 1], [vk::DescriptorImageInfo; 1])> = r
            .textures
            .iter()
            .map(|(unit, t, s)| {
                (
                    *unit,
                    [vk::DescriptorImageInfo {
                        sampler: vk::Sampler::null(),
                        image_view: t.view,
                        image_layout: vk::ImageLayout::GENERAL,
                    }],
                    [vk::DescriptorImageInfo {
                        sampler: *s,
                        image_view: vk::ImageView::null(),
                        image_layout: vk::ImageLayout::UNDEFINED,
                    }],
                )
            })
            .collect();
        let mut writes = Vec::with_capacity(buffers.len() + images.len() * 2);
        for (binding, info) in &buffers {
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(*binding)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(info),
            );
        }
        for (unit, image, sampler) in &images {
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(TEXTURE_BINDINGS + unit)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(image),
            );
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(SAMPLER_BINDINGS + unit)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .image_info(sampler),
            );
        }
        // SAFETY: a set of this frame's pool, not yet used by any command.
        unsafe { self.cx.device.update_descriptor_sets(&writes, &[]) };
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
            let key = (desc.width * self.scale, desc.height * self.scale);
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
                        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
                        false,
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
        // Held apart from `self`, which the draws below change.
        let guest = self.guest.clone();
        for draw in &scene.draws {
            // A draw that samples the surface being drawn to, after earlier draws wrote to it:
            // the pass so far goes first, so the copy in `bound` has those writes.
            if !batch.is_empty() && self.samples_surface(draw, desc.data, store) {
                if let Some(rect) = Self::reach(&batch) {
                    self.touched(desc.data, rect);
                }
                self.encode_pass(&target, depth.as_deref(), first, false, &batch)?;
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
            self.encode_pass(&target, depth.as_deref(), first, true, &batch)?;
        }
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
        let half = s.desc.format != 0;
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
            barrier(cx, commands);
            cx.device.cmd_copy_image_to_buffer(
                commands,
                texture.image,
                vk::ImageLayout::GENERAL,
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
            barrier(cx, commands);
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

    fn show_pipeline(&mut self, format: vk::Format) -> Result<vk::Pipeline, String> {
        if let Some(p) = self.show.get(&format) {
            return Ok(*p);
        }
        let device = &self.cx.device;
        let vertex = shader::module(
            device,
            &shader::spirv(wgsl::SHOW, "vshow", naga::ShaderStage::Vertex)?,
        )?;
        let fragment = shader::module(
            device,
            &shader::spirv(wgsl::SHOW, "fshow", naga::ShaderStage::Fragment)?,
        )?;
        let p = self.build(
            (vertex, c"vshow"),
            (fragment, c"fshow"),
            format,
            false,
            None,
            self.show_layout,
        );
        // SAFETY: the pipeline keeps what it needs of the modules.
        unsafe {
            device.destroy_shader_module(vertex, None);
            device.destroy_shader_module(fragment, None);
        }
        let p = p?;
        self.show.insert(format, p);
        Ok(p)
    }

    /// Record drawing surface `address` into the window's next image, its shape kept.
    fn encode_present(&mut self, address: u32, layer: &mut WindowLayer) -> Result<(), String> {
        let cx = self.cx;
        let s = self.surfaces.get(&address).ok_or("no surface")?;
        let (texture, w, h) = (
            s.texture.clone(),
            f64::from(s.desc.width),
            f64::from(s.desc.height),
        );
        let Some(sc) = layer.ensure(cx)? else {
            return Ok(());
        };
        let (handle, format, extent) = (sc.handle, sc.format, sc.extent);
        let acquired = self.arenas[self.frame % IN_FLIGHT].acquired;
        // SAFETY: a swapchain of this device; the semaphore is unsignalled (its last wait was
        // in this arena's previous frame, which has completed).
        let waited = std::time::Instant::now();
        let next = unsafe {
            cx.swapchain
                .acquire_next_image(handle, 1_000_000_000, acquired, vk::Fence::null())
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
        self.hold(texture.clone());
        let image_info = [vk::DescriptorImageInfo {
            sampler: vk::Sampler::null(),
            image_view: texture.view,
            image_layout: vk::ImageLayout::GENERAL,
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
        let commands = self.commands();
        let (ww, wh) = (f64::from(extent.width), f64::from(extent.height));
        let scale = (ww / w).min(wh / h);
        let (fw, fh) = ((w * scale).floor(), (h * scale).floor());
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
        let color = [vk::RenderingAttachmentInfo::default()
            .image_view(view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 1.0],
                },
            })];
        // SAFETY: a command buffer being recorded; the swapchain image was acquired for it.
        unsafe {
            cx.device.update_descriptor_sets(&writes, &[]);
            barrier(cx, commands);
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
            cx.device.cmd_begin_rendering(
                commands,
                &vk::RenderingInfo::default()
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D::default(),
                        extent,
                    })
                    .layer_count(1)
                    .color_attachments(&color),
            );
            cx.device
                .cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
            self.bound = pipeline;
            cx.device.cmd_set_viewport(
                commands,
                0,
                &[vk::Viewport {
                    x: ((ww - fw) / 2.0).floor() as f32,
                    y: ((wh - fh) / 2.0).floor() as f32,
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
            cx.device
                .cmd_set_cull_mode(commands, vk::CullModeFlags::NONE);
            cx.device.cmd_set_front_face(commands, self.front);
            cx.device.cmd_set_depth_test_enable(commands, false);
            cx.device.cmd_set_depth_write_enable(commands, false);
            cx.device
                .cmd_set_depth_compare_op(commands, vk::CompareOp::ALWAYS);
            cx.device.cmd_bind_descriptor_sets(
                commands,
                vk::PipelineBindPoint::GRAPHICS,
                self.show_layout,
                0,
                &[set],
                &[],
            );
            cx.device.cmd_draw(commands, 3, 1, 0, 0);
            cx.device.cmd_end_rendering(commands);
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
            .then(|| layer.swapchain.as_mut())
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
        // SAFETY: the GPU is idle before anything of the renderer goes.
        unsafe {
            let _ = cx.device.device_wait_idle();
        }
        self.save_pipeline_cache();
        divax_gfx::shader_cache::flush_writes();
        for a in &mut self.arenas {
            a.destroy(cx);
        }
        self.surfaces.clear();
        self.textures.clear();
        self.copies.clear();
        self.depths.clear();
        // SAFETY: nothing uses these any more.
        unsafe {
            for p in self.pipelines.values().flatten() {
                cx.device.destroy_pipeline(*p, None);
            }
            for p in self.show.values() {
                cx.device.destroy_pipeline(*p, None);
            }
            for c in self.vertex.values().chain(self.fragment.values()).flatten() {
                cx.device.destroy_shader_module(c.module, None);
            }
            for s in self.samplers.values() {
                cx.device.destroy_sampler(*s, None);
            }
            cx.device.destroy_sampler(self.show_sampler, None);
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
