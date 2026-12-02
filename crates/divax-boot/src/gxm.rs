//! SceGxm, reimplemented on the host (PLAN §2.3, option B).
//!
//! This layer keeps the state the GXM API defines — initialisation, mapped memory, contexts, the
//! shader patcher and its programs, render targets, the display queue — and answers queries about
//! programs from the GXP binaries themselves. Drawing is recorded, not rendered: turning scenes
//! into Vulkan work is M5/M6. Semantics and error codes follow Vita3K's `modules/SceGxm`.

use crate::hle::{guest_call, read_u32, write_u32};
use divax_rt::{Cpu, GuestMemory};
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

pub const SCE_GXM_ERROR_UNINITIALIZED: u32 = 0x805B_0000;
pub const SCE_GXM_ERROR_ALREADY_INITIALIZED: u32 = 0x805B_0001;
pub const SCE_GXM_ERROR_INVALID_VALUE: u32 = 0x805B_0003;
pub const SCE_GXM_ERROR_INVALID_POINTER: u32 = 0x805B_0004;

/// `SceGxmInitializeParams`.
#[derive(Clone, Copy, Debug, Default)]
pub struct InitParams {
    pub flags: u32,
    pub display_queue_max_pending: u32,
    pub display_queue_callback: u32,
    pub display_queue_callback_data_size: u32,
    pub parameter_buffer_size: u32,
}

#[derive(Default)]
pub struct Gxm {
    pub params: Option<InitParams>,
    /// Mapped GPU memory: base → size.
    pub mapped: BTreeMap<u32, u32>,
    pub vertex_usse: BTreeMap<u32, u32>,
    pub fragment_usse: BTreeMap<u32, u32>,
    /// Display queue entries handed to the callback so far (the frames the game asked to show).
    pub frames_queued: u64,
    /// Contexts by the guest address of their host memory.
    pub contexts: BTreeMap<u32, Context>,
    /// Render targets: handle → (width, height, driver memory block).
    pub render_targets: BTreeMap<u32, (u32, u32, u32)>,
    pub sync_objects: std::collections::BTreeSet<u32>,
    /// Shader patchers: handle → their parameters' host allocation callbacks.
    pub patchers: BTreeMap<u32, Patcher>,
    /// Registered programs: id → program header address.
    pub registered: BTreeMap<u32, u32>,
    /// Patched programs: handle → (program header, reference count, cache key).
    pub programs: BTreeMap<u32, (u32, u32, u64)>,
    /// The display queue, once started.
    pub display: Option<std::sync::mpsc::Sender<u32>>,
    pub display_pending: u32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Patcher {
    pub user_data: u32,
    pub host_alloc: u32,
    pub host_free: u32,
}

/// An immediate context: its ring buffers and the scene state.
#[derive(Debug, Default, Clone)]
pub struct Context {
    pub vdm_ring: (u32, u32),
    pub vertex_ring: (u32, u32),
    pub fragment_ring: (u32, u32),
    pub fragment_usse_ring: (u32, u32, u32),
    pub in_scene: bool,
    pub scenes: u64,
    pub draws: u64,
    /// Current programs (patched program handles) and their headers.
    pub vertex_program: u32,
    pub fragment_program: u32,
    /// Bytes of the vertex / fragment ring buffers handed out by the current scene's reserves.
    pub vertex_used: u32,
    pub fragment_used: u32,
    /// The default uniform buffer reserved for the next draw, if any.
    pub vertex_reserved: u32,
    pub fragment_reserved: u32,
    /// The last default uniform buffers reserved (address, size): what a draw reads.
    pub vertex_uniforms: (u32, u32),
    pub fragment_uniforms: (u32, u32),
}

/// `SCE_GXM_MINIMUM_CONTEXT_HOST_MEM_SIZE`.
const MINIMUM_CONTEXT_HOST_MEM_SIZE: u32 = 2048;

pub fn gxm() -> MutexGuard<'static, Gxm> {
    static GXM: OnceLock<Mutex<Gxm>> = OnceLock::new();
    GXM.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// `int sceGxmInitialize(const SceGxmInitializeParams *params)`.
pub fn initialize(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let p = cpu.r[0];
    if p == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    let params = InitParams {
        flags: read_u32(cpu, mem, p),
        display_queue_max_pending: read_u32(cpu, mem, p + 4),
        display_queue_callback: read_u32(cpu, mem, p + 8),
        display_queue_callback_data_size: read_u32(cpu, mem, p + 12),
        parameter_buffer_size: read_u32(cpu, mem, p + 16),
    };
    let flags_ok = matches!(params.flags, 0 | 0x1_0000 | 0x2_0000);
    let queue_ok = params.display_queue_max_pending * params.display_queue_callback_data_size
        <= 0x200
        && (params.display_queue_callback == 0
            || (1..=16).contains(&params.display_queue_max_pending)
                && params.display_queue_callback_data_size != 0);
    if !flags_ok || params.parameter_buffer_size & 0x3FFFF != 0 || !queue_ok {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_VALUE;
        return;
    }
    let mut g = gxm();
    if g.params.is_some() {
        cpu.r[0] = SCE_GXM_ERROR_ALREADY_INITIALIZED;
        return;
    }
    g.params = Some(params);
    cpu.r[0] = 0;
}

/// `int sceGxmCreateContext(const SceGxmContextParams *params, SceGxmContext **context)`. The
/// params are hostMem, hostMemSize, then (address, size) for the VDM, vertex, fragment and
/// fragment USSE ring buffers, and the fragment USSE ring's offset. The context handle is the
/// 8-byte aligned host memory, as on the console; its state is kept here.
pub fn create_context(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (p, out) = (cpu.r[0], cpu.r[1]);
    if p == 0 || out == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    let field = |cpu: &mut Cpu, i: u32| read_u32(cpu, mem, p + 4 * i);
    let host = field(cpu, 0);
    if host == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    if field(cpu, 1) < MINIMUM_CONTEXT_HOST_MEM_SIZE {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_VALUE;
        return;
    }
    let context = Context {
        vdm_ring: (field(cpu, 2), field(cpu, 3)),
        vertex_ring: (field(cpu, 4), field(cpu, 5)),
        fragment_ring: (field(cpu, 6), field(cpu, 7)),
        fragment_usse_ring: (field(cpu, 8), field(cpu, 9), field(cpu, 10)),
        ..Context::default()
    };
    let handle = (host + 7) & !7;
    gxm().contexts.insert(handle, context);
    crate::hle::write_u32(cpu, mem, out, handle);
    cpu.r[0] = 0;
}

pub fn destroy_context(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = gxm().contexts.remove(&cpu.r[0]).is_some();
    cpu.r[0] = if found {
        0
    } else {
        SCE_GXM_ERROR_INVALID_POINTER
    };
}

pub fn terminate(cpu: &mut Cpu, _: &mut GuestMemory) {
    let mut g = gxm();
    cpu.r[0] = if g.params.take().is_some() {
        0
    } else {
        SCE_GXM_ERROR_UNINITIALIZED
    };
}

/// `int sceGxmMapMemory(void *base, SceSize size, SceGxmMemoryAttribFlags attr)`.
pub fn map_memory(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (base, size) = (cpu.r[0], cpu.r[1]);
    if base == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    // 4 KiB granularity, as Vita3K: round the range out to whole pages.
    let start = base & !0xFFF;
    let end = (base + size + 0xFFF) & !0xFFF;
    gxm().mapped.insert(start, end - start);
    cpu.r[0] = 0;
}

pub fn unmap_memory(cpu: &mut Cpu, _: &mut GuestMemory) {
    let base = cpu.r[0] & !0xFFF;
    cpu.r[0] = if gxm().mapped.remove(&base).is_some() {
        0
    } else {
        SCE_GXM_ERROR_INVALID_VALUE
    };
}

/// `int sceGxmMap{Vertex,Fragment}UsseMemory(void *base, SceSize size, unsigned *offset)`: the
/// offset the USSE sees for the block. The real value is a GPU-side address nothing on the CPU
/// interprets; like Vita3K, the guest address itself.
fn map_usse(cpu: &mut Cpu, mem: &mut GuestMemory, fragment: bool) {
    let (base, size, offset) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    if base == 0 || offset == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    {
        let mut g = gxm();
        let table = if fragment {
            &mut g.fragment_usse
        } else {
            &mut g.vertex_usse
        };
        table.insert(base, size);
    }
    crate::hle::write_u32(cpu, mem, offset, base);
    cpu.r[0] = 0;
}

pub fn map_vertex_usse(cpu: &mut Cpu, mem: &mut GuestMemory) {
    map_usse(cpu, mem, false)
}

pub fn map_fragment_usse(cpu: &mut Cpu, mem: &mut GuestMemory) {
    map_usse(cpu, mem, true)
}

pub fn unmap_vertex_usse(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = gxm().vertex_usse.remove(&cpu.r[0]).is_some();
    cpu.r[0] = if found {
        0
    } else {
        SCE_GXM_ERROR_INVALID_VALUE
    };
}

pub fn unmap_fragment_usse(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = gxm().fragment_usse.remove(&cpu.r[0]).is_some();
    cpu.r[0] = if found {
        0
    } else {
        SCE_GXM_ERROR_INVALID_VALUE
    };
}

// ---- driver-side allocations -----------------------------------------------------------------

/// Guest memory for an object the GXM library owns (render targets, sync objects, ...).
fn driver_alloc(size: u32) -> u32 {
    crate::hle::driver_alloc(size)
}

/// Memory through a shader patcher's host allocation callback, as the library does; the driver
/// heap when the patcher has none.
fn patcher_alloc(cpu: &mut Cpu, mem: &mut GuestMemory, patcher: &Patcher, size: u32) -> u32 {
    if patcher.host_alloc != 0 {
        guest_call(cpu, mem, patcher.host_alloc, &[patcher.user_data, size])
    } else {
        driver_alloc(size)
    }
}

fn patcher_free(cpu: &mut Cpu, mem: &mut GuestMemory, patcher: &Patcher, block: u32) {
    if patcher.host_free != 0 {
        guest_call(cpu, mem, patcher.host_free, &[patcher.user_data, block]);
    }
}

// ---- render targets, surfaces, sync objects ---------------------------------------------------

/// `int sceGxmGetRenderTargetMemSize(const SceGxmRenderTargetParams *params, unsigned *size)`.
pub fn get_render_target_mem_size(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (p, out) = (cpu.r[0], cpu.r[1]);
    if p == 0 || out == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    write_u32(cpu, mem, out, 64 * 1024);
    cpu.r[0] = 0;
}

/// `int sceGxmCreateRenderTarget(const SceGxmRenderTargetParams *params, SceGxmRenderTarget **rt)`:
/// params are flags, width:u16, height:u16, scenesPerFrame:u16, multisampleMode:u16,
/// multisampleLocations, driverMemBlock.
pub fn create_render_target(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (p, out) = (cpu.r[0], cpu.r[1]);
    if p == 0 || out == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    let flags = read_u32(cpu, mem, p);
    if flags & 0xFFFF_00EC != 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_VALUE;
        return;
    }
    let size = read_u32(cpu, mem, p + 4);
    let block = read_u32(cpu, mem, p + 16);
    let handle = driver_alloc(32);
    gxm()
        .render_targets
        .insert(handle, (size & 0xFFFF, size >> 16, block));
    write_u32(cpu, mem, out, handle);
    cpu.r[0] = 0;
}

pub fn destroy_render_target(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = gxm().render_targets.remove(&cpu.r[0]).is_some();
    cpu.r[0] = if found {
        0
    } else {
        SCE_GXM_ERROR_INVALID_POINTER
    };
}

pub fn render_target_get_driver_mem_block(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (rt, out) = (cpu.r[0], cpu.r[1]);
    let block = gxm().render_targets.get(&rt).map(|t| t.2);
    match block {
        Some(block) if out != 0 => {
            write_u32(cpu, mem, out, block);
            cpu.r[0] = 0;
        }
        _ => cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER,
    }
}

/// `int sceGxmColorSurfaceInit(SceGxmColorSurface *surface, format, type, scaleMode,
/// outputRegisterSize, width, height, strideInPixels, void *data)`. The surface is opaque to the
/// game; this layer keeps format, type, size, stride and data address in its first 32 bytes.
pub fn color_surface_init(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let surface = cpu.r[0];
    let (format, kind, scale) = (cpu.r[1], cpu.r[2], cpu.r[3]);
    let register_size = crate::hle::arg(cpu, mem, 4);
    let width = crate::hle::arg(cpu, mem, 5);
    let height = crate::hle::arg(cpu, mem, 6);
    let stride = crate::hle::arg(cpu, mem, 7);
    let data = crate::hle::arg(cpu, mem, 8);
    if surface == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    if width == 0 || width > 4096 || height == 0 || height > 4096 || stride < width || data & 3 != 0
    {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_VALUE;
        return;
    }
    if stride & 1 != 0 {
        cpu.r[0] = 0x805B_0005; // SCE_GXM_ERROR_INVALID_ALIGNMENT
        return;
    }
    for (i, word) in [
        format,
        kind,
        scale,
        register_size,
        width,
        height,
        stride,
        data,
    ]
    .into_iter()
    .enumerate()
    {
        write_u32(cpu, mem, surface + 4 * i as u32, word);
    }
    cpu.r[0] = 0;
}

/// `int sceGxmDepthStencilSurfaceInit(surface, format, type, strideInSamples, depth, stencil)`.
pub fn depth_stencil_surface_init(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (surface, format, kind, stride) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let depth = crate::hle::arg(cpu, mem, 4);
    let stencil = crate::hle::arg(cpu, mem, 5);
    if surface == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    // SCE_GXM_TILE_SIZEX = 32
    if stride == 0 || stride % 32 != 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_VALUE;
        return;
    }
    // zlsControl (format and type), depth, stencil, background depth 1.0, stride.
    for (i, word) in [
        format | (kind << 16),
        depth,
        stencil,
        1.0f32.to_bits(),
        stride,
    ]
    .into_iter()
    .enumerate()
    {
        write_u32(cpu, mem, surface + 4 * i as u32, word);
    }
    cpu.r[0] = 0;
}

pub fn sync_object_create(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[0];
    if out == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    let handle = driver_alloc(16);
    gxm().sync_objects.insert(handle);
    write_u32(cpu, mem, out, handle);
    cpu.r[0] = 0;
}

pub fn sync_object_destroy(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = gxm().sync_objects.remove(&cpu.r[0]);
    cpu.r[0] = if found {
        0
    } else {
        SCE_GXM_ERROR_INVALID_POINTER
    };
}

// ---- GXP programs ------------------------------------------------------------------------

/// Offsets in a GXP program header (Vita3K's `SceGxmProgram`).
const PROGRAM_PARAMETER_COUNT: u32 = 0x24;
const PROGRAM_PARAMETERS_OFFSET: u32 = 0x28;
const PROGRAM_DEFAULT_UNIFORM_BUFFER_COUNT: u32 = 0x64;
/// A parameter entry is 16 bytes: name offset (from the entry), a 16-bit field of category:4,
/// type:4, component count:4, container index:4, then semantic, semantic index, array size,
/// resource index.
const PARAMETER_SIZE: u32 = 16;

fn parameter_address(cpu: &mut Cpu, mem: &GuestMemory, program: u32, index: u32) -> u32 {
    let offset = read_u32(cpu, mem, program + PROGRAM_PARAMETERS_OFFSET);
    program + PROGRAM_PARAMETERS_OFFSET + offset + index * PARAMETER_SIZE
}

pub fn program_get_parameter_count(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let program = cpu.r[0];
    cpu.r[0] = read_u32(cpu, mem, program + PROGRAM_PARAMETER_COUNT);
}

/// `const SceGxmProgramParameter *sceGxmProgramGetParameter(const SceGxmProgram *, unsigned i)`.
pub fn program_get_parameter(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (program, index) = (cpu.r[0], cpu.r[1]);
    let count = read_u32(cpu, mem, program + PROGRAM_PARAMETER_COUNT);
    cpu.r[0] = if index < count {
        parameter_address(cpu, mem, program, index)
    } else {
        0
    };
}

/// `const SceGxmProgramParameter *sceGxmProgramFindParameterByName(program, const char *name)`.
pub fn program_find_parameter_by_name(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (program, name_ptr) = (cpu.r[0], cpu.r[1]);
    if program == 0 || name_ptr == 0 {
        cpu.r[0] = 0;
        return;
    }
    let name = crate::hle::cstr(cpu, mem, name_ptr, 256);
    let count = read_u32(cpu, mem, program + PROGRAM_PARAMETER_COUNT);
    for i in 0..count {
        let parameter = parameter_address(cpu, mem, program, i);
        let offset = read_u32(cpu, mem, parameter) as i32;
        let own = crate::hle::cstr(cpu, mem, parameter.wrapping_add_signed(offset), 256);
        if own == name {
            cpu.r[0] = parameter;
            return;
        }
    }
    cpu.r[0] = 0;
}

fn parameter_bits(cpu: &mut Cpu, mem: &GuestMemory, parameter: u32) -> u32 {
    read_u32(cpu, mem, parameter + 4)
}

pub fn parameter_get_category(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let p = cpu.r[0];
    cpu.r[0] = parameter_bits(cpu, mem, p) & 0xF;
}

pub fn parameter_get_type(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let p = cpu.r[0];
    cpu.r[0] = (parameter_bits(cpu, mem, p) >> 4) & 0xF;
}

pub fn parameter_get_component_count(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let p = cpu.r[0];
    cpu.r[0] = (parameter_bits(cpu, mem, p) >> 8) & 0xF;
}

pub fn parameter_get_array_size(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let p = cpu.r[0];
    cpu.r[0] = read_u32(cpu, mem, p + 8);
}

pub fn parameter_get_resource_index(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let p = cpu.r[0];
    cpu.r[0] = read_u32(cpu, mem, p + 12);
}

// ---- shader patcher -----------------------------------------------------------------------

/// `int sceGxmShaderPatcherCreate(const SceGxmShaderPatcherParams *params, SceGxmShaderPatcher
/// **patcher)`: params start with userData, hostAllocCallback, hostFreeCallback.
pub fn shader_patcher_create(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (p, out) = (cpu.r[0], cpu.r[1]);
    if p == 0 || out == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    let patcher = Patcher {
        user_data: read_u32(cpu, mem, p),
        host_alloc: read_u32(cpu, mem, p + 4),
        host_free: read_u32(cpu, mem, p + 8),
    };
    let handle = patcher_alloc(cpu, mem, &patcher, 64);
    if handle == 0 {
        cpu.r[0] = 0x805B_0002; // SCE_GXM_ERROR_OUT_OF_MEMORY
        return;
    }
    gxm().patchers.insert(handle, patcher);
    write_u32(cpu, mem, out, handle);
    cpu.r[0] = 0;
}

pub fn shader_patcher_destroy(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let handle = cpu.r[0];
    let patcher = gxm().patchers.remove(&handle);
    match patcher {
        Some(patcher) => {
            patcher_free(cpu, mem, &patcher, handle);
            cpu.r[0] = 0;
        }
        None => cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER,
    }
}

fn patcher_of(handle: u32) -> Option<Patcher> {
    gxm().patchers.get(&handle).copied()
}

/// `int sceGxmShaderPatcherRegisterProgram(patcher, const SceGxmProgram *header, SceGxmShaderPatcherId *id)`.
pub fn shader_patcher_register_program(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (handle, header, out) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let Some(patcher) = patcher_of(handle).filter(|_| header != 0 && out != 0) else {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    };
    let id = patcher_alloc(cpu, mem, &patcher, 16);
    write_u32(cpu, mem, id, header);
    gxm().registered.insert(id, header);
    write_u32(cpu, mem, out, id);
    cpu.r[0] = 0;
}

pub fn shader_patcher_unregister_program(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (handle, id) = (cpu.r[0], cpu.r[1]);
    let found = gxm().registered.remove(&id).is_some();
    if let (true, Some(patcher)) = (found, patcher_of(handle)) {
        patcher_free(cpu, mem, &patcher, id);
    }
    cpu.r[0] = if found {
        0
    } else {
        SCE_GXM_ERROR_INVALID_POINTER
    };
}

/// `const SceGxmProgram *sceGxmShaderPatcherGetProgramFromId(SceGxmShaderPatcherId id)`.
pub fn shader_patcher_get_program_from_id(cpu: &mut Cpu, _: &mut GuestMemory) {
    let id = cpu.r[0];
    cpu.r[0] = gxm().registered.get(&id).copied().unwrap_or(0);
}

/// A patched program: the cache returns the same handle for the same inputs, with a reference
/// counted per creation.
fn create_program(cpu: &mut Cpu, mem: &mut GuestMemory, handle: u32, id: u32, key: u64, out: u32) {
    let Some(patcher) = patcher_of(handle) else {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    };
    let Some(header) = gxm().registered.get(&id).copied() else {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    };
    let cached = {
        let mut g = gxm();
        g.programs
            .iter_mut()
            .find(|(_, (h, _, k))| *h == header && *k == key)
            .map(|(program, (_, refs, _))| {
                *refs += 1;
                *program
            })
    };
    let program = match cached {
        Some(program) => program,
        None => {
            let program = patcher_alloc(cpu, mem, &patcher, 32);
            write_u32(cpu, mem, program, header);
            gxm().programs.insert(program, (header, 1, key));
            program
        }
    };
    write_u32(cpu, mem, out, program);
    cpu.r[0] = 0;
}

fn hash_bytes(bytes: &[u8], seed: u64) -> u64 {
    bytes.iter().fold(seed ^ 0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01B3)
    })
}

/// `sceGxmShaderPatcherCreateVertexProgram(patcher, id, attributes, attributeCount, streams,
/// streamCount, SceGxmVertexProgram **out)`: attributes are 8 bytes, streams 4 bytes each.
pub fn shader_patcher_create_vertex_program(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (handle, id, attributes, attribute_count) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let streams = crate::hle::arg(cpu, mem, 4);
    let stream_count = crate::hle::arg(cpu, mem, 5);
    let out = crate::hle::arg(cpu, mem, 6);
    if out == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    let a = mem
        .read_bytes(attributes, attribute_count * 8)
        .unwrap_or_default();
    let s = mem
        .read_bytes(streams, stream_count * 4)
        .unwrap_or_default();
    let key = hash_bytes(&s, hash_bytes(&a, 1));
    create_program(cpu, mem, handle, id, key, out);
    if cpu.r[0] == 0 {
        let program = read_u32(cpu, mem, out);
        if let Some(header) = program_header(program) {
            crate::capture::patched_vertex(mem, program, header, &a, &s);
        }
    }
}

/// `sceGxmShaderPatcherCreateFragmentProgram(patcher, id, outputFormat, multisampleMode,
/// const SceGxmBlendInfo *blend, const SceGxmProgram *vertexProgram, SceGxmFragmentProgram **out)`.
pub fn shader_patcher_create_fragment_program(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (handle, id, format, msaa) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let blend = crate::hle::arg(cpu, mem, 4);
    let vertex = crate::hle::arg(cpu, mem, 5);
    let out = crate::hle::arg(cpu, mem, 6);
    if out == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    let blend_word = if blend != 0 {
        u64::from(read_u32(cpu, mem, blend))
    } else {
        0
    };
    let key = hash_bytes(
        &[
            format.to_le_bytes(),
            msaa.to_le_bytes(),
            vertex.to_le_bytes(),
        ]
        .concat(),
        blend_word | (1 << 40),
    );
    create_program(cpu, mem, handle, id, key, out);
    if cpu.r[0] == 0 {
        let program = read_u32(cpu, mem, out);
        if let Some(header) = program_header(program) {
            let blend = (blend != 0).then_some(blend_word as u32);
            crate::capture::patched_fragment(mem, program, header, format, msaa, blend);
        }
    }
}

pub fn shader_patcher_add_ref_program(cpu: &mut Cpu, _: &mut GuestMemory) {
    let program = cpu.r[1];
    let mut g = gxm();
    cpu.r[0] = match g.programs.get_mut(&program) {
        Some((_, refs, _)) => {
            *refs += 1;
            0
        }
        None => SCE_GXM_ERROR_INVALID_POINTER,
    };
}

pub fn shader_patcher_release_program(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (handle, program) = (cpu.r[0], cpu.r[1]);
    let freed = {
        let mut g = gxm();
        match g.programs.get_mut(&program) {
            Some((_, refs, _)) => {
                *refs -= 1;
                if *refs == 0 {
                    g.programs.remove(&program);
                    crate::capture::released(program);
                    Some(true)
                } else {
                    Some(false)
                }
            }
            None => None,
        }
    };
    if freed == Some(true)
        && let Some(patcher) = patcher_of(handle)
    {
        patcher_free(cpu, mem, &patcher, program);
    }
    cpu.r[0] = if freed.is_some() {
        0
    } else {
        SCE_GXM_ERROR_INVALID_POINTER
    };
}

// ---- context state, scenes and draws -----------------------------------------------------------

fn with_context(cpu: &mut Cpu, f: impl FnOnce(&mut Context)) {
    let handle = cpu.r[0];
    let mut g = gxm();
    match g.contexts.get_mut(&handle) {
        Some(c) => {
            f(c);
            cpu.r[0] = 0;
        }
        None => cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER,
    }
}

pub fn set_vertex_program(cpu: &mut Cpu, _: &mut GuestMemory) {
    let program = cpu.r[1];
    with_context(cpu, |c| c.vertex_program = program);
}

pub fn set_fragment_program(cpu: &mut Cpu, _: &mut GuestMemory) {
    let program = cpu.r[1];
    with_context(cpu, |c| c.fragment_program = program);
}

/// Render state this layer does not render yet: accepted and ignored until M5/M6.
pub fn set_state(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = 0;
}

fn program_header(program: u32) -> Option<u32> {
    gxm().programs.get(&program).map(|p| p.0)
}

/// `int sceGxmReserve{Vertex,Fragment}DefaultUniformBuffer(context, void **buffer)`: space in the
/// context's ring buffer for the current program's default uniforms, consumed by the next draw.
fn reserve_default_uniform(cpu: &mut Cpu, mem: &mut GuestMemory, fragment: bool) {
    let (handle, out) = (cpu.r[0], cpu.r[1]);
    let Some(context) = gxm().contexts.get(&handle).cloned() else {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    };
    if out == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    let program = if fragment {
        context.fragment_program
    } else {
        context.vertex_program
    };
    let Some(header) = program_header(program) else {
        cpu.r[0] = 0x805B_0008; // SCE_GXM_ERROR_NULL_PROGRAM
        return;
    };
    let size = read_u32(cpu, mem, header + PROGRAM_DEFAULT_UNIFORM_BUFFER_COUNT) * 4;
    let (ring, ring_size) = if fragment {
        context.fragment_ring
    } else {
        context.vertex_ring
    };
    let mut used = (if fragment {
        context.fragment_used
    } else {
        context.vertex_used
    } + 3)
        & !3;
    let address = if size == 0 {
        0
    } else {
        if used + size > ring_size {
            used = 0;
        }
        ring + used
    };
    {
        let mut g = gxm();
        if let Some(c) = g.contexts.get_mut(&handle) {
            if fragment {
                c.fragment_used = used;
                c.fragment_reserved = size;
                c.fragment_uniforms = (address, size);
            } else {
                c.vertex_used = used;
                c.vertex_reserved = size;
                c.vertex_uniforms = (address, size);
            }
        }
    }
    write_u32(cpu, mem, out, address);
    cpu.r[0] = 0;
}

pub fn reserve_vertex_default_uniform_buffer(cpu: &mut Cpu, mem: &mut GuestMemory) {
    reserve_default_uniform(cpu, mem, false)
}

pub fn reserve_fragment_default_uniform_buffer(cpu: &mut Cpu, mem: &mut GuestMemory) {
    reserve_default_uniform(cpu, mem, true)
}

/// `int sceGxmSetUniformDataF(void *buffer, const SceGxmProgramParameter *parameter,
/// unsigned componentOffset, unsigned componentCount, const float *data)`, with Vita3K's layout:
/// the parameter starts at `resource_index * 4`; a vector or scalar array is packed (scalars 4
/// bytes apart); an array of vectors aligns each element to 8 bytes (floats) or 4 (integers).
pub fn set_uniform_data_f(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (buffer, parameter, offset, count) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let data = crate::hle::arg(cpu, mem, 4);
    if buffer == 0 || parameter == 0 || data == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    if count == 0 {
        cpu.r[0] = 0;
        return;
    }
    let bits = parameter_bits(cpu, mem, parameter);
    let (category, kind, components) = (bits & 0xF, (bits >> 4) & 0xF, (bits >> 8) & 0xF);
    if category != 1 {
        // SCE_GXM_PARAMETER_CATEGORY_UNIFORM
        cpu.r[0] = SCE_GXM_ERROR_INVALID_VALUE;
        return;
    }
    let array_size = read_u32(cpu, mem, parameter + 8);
    let resource = read_u32(cpu, mem, parameter + 12);
    let base = buffer.wrapping_add(resource.wrapping_mul(4));
    // Fast path for F32 where destination layout is tightly packed 4 bytes per scalar:
    // either scalar/non-array OR 2/4-component vectors aligned to 8 bytes (`stride == components * 4`).
    if kind == 0 && (array_size == 1 || components == 1 || matches!(components, 2 | 4)) {
        if let Some(len) = count.checked_mul(4)
            && mem
                .copy_within(data, base.wrapping_add(offset.wrapping_mul(4)), len)
                .is_some()
        {
            cpu.r[0] = 0;
            return;
        }
    }
    let encode = |v: f32, out: &mut [u8; 4]| -> usize {
        match kind {
            0 => {
                *out = v.to_le_bytes();
                4
            }
            1 => {
                out[..2].copy_from_slice(&half(v).to_le_bytes());
                2
            }
            3 => {
                *out = (v as u32).to_le_bytes();
                4
            }
            4 => {
                *out = (v as i32).to_le_bytes();
                4
            }
            5 => {
                out[..2].copy_from_slice(&(v as u16).to_le_bytes());
                2
            }
            6 => {
                out[..2].copy_from_slice(&(v as i16).to_le_bytes());
                2
            }
            7 => {
                out[0] = v as u8;
                1
            }
            8 => {
                out[0] = v as i8 as u8;
                1
            }
            _ => {
                *out = v.to_le_bytes();
                4
            }
        }
    };
    let comp_size: u32 = match kind {
        1 | 5 | 6 => 2,
        7 | 8 => 1,
        _ => 4,
    };
    let is_float = matches!(kind, 0 | 1);
    let mut tmp = [0u8; 4];
    if array_size == 1 || components == 1 {
        let step = if components == 1 { 4 } else { comp_size };
        for i in 0..count {
            let v = f32::from_bits(read_u32(cpu, mem, data + 4 * i));
            let n = encode(v, &mut tmp);
            let at = base + (offset + i) * step;
            let _ = mem.write_bytes(at, &tmp[..n]);
        }
    } else {
        let element = components * comp_size;
        let align = if is_float { 8 } else { 4 };
        let stride = element.next_multiple_of(align);
        for i in 0..count {
            let v = f32::from_bits(read_u32(cpu, mem, data + 4 * i));
            let n = encode(v, &mut tmp);
            let c = offset + i;
            let at = base + (c / components) * stride + (c % components) * comp_size;
            let _ = mem.write_bytes(at, &tmp[..n]);
        }
    }
    cpu.r[0] = 0;
}

/// IEEE half precision, round to nearest even.
fn half(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let mant = bits & 0x7F_FFFF;
    if exp == 0xFF {
        return sign | 0x7C00 | if mant != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1F {
        return sign | 0x7C00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = (mant | 0x80_0000) >> (1 - e);
        let rounded = (m + 0xFFF + ((m >> 13) & 1)) >> 13;
        return sign | rounded as u16;
    }
    let rounded = mant + 0xFFF + ((mant >> 13) & 1);
    let (e, m) = if rounded & 0x80_0000 != 0 {
        (e + 1, 0)
    } else {
        (e, rounded >> 13)
    };
    if e >= 0x1F {
        return sign | 0x7C00;
    }
    sign | ((e as u16) << 10) | m as u16
}

/// `int sceGxmBeginScene(context, flags, renderTarget, validRegion, vertexSync, fragmentSync,
/// colorSurface, depthStencil)`.
pub fn begin_scene(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let handle = cpu.r[0];
    let color_ptr = crate::hle::arg(cpu, mem, 6);
    let depth_ptr = crate::hle::arg(cpu, mem, 7);
    let word = |p: u32, i: u32| mem.read_u32(p + 4 * i).unwrap_or(0);
    let color = if color_ptr != 0 {
        divax_gfx::stream::ColorSurface {
            format: word(color_ptr, 0),
            surface_type: word(color_ptr, 1),
            scale_mode: word(color_ptr, 2),
            output_register_size: word(color_ptr, 3),
            width: word(color_ptr, 4),
            height: word(color_ptr, 5),
            stride_pixels: word(color_ptr, 6),
            data: word(color_ptr, 7),
        }
    } else {
        divax_gfx::stream::ColorSurface::default()
    };
    let depth = (depth_ptr != 0).then(|| divax_gfx::stream::DepthSurface {
        format: word(depth_ptr, 0) & 0xFFFF,
        surface_type: word(depth_ptr, 0) >> 16,
        depth_data: word(depth_ptr, 1),
        stencil_data: word(depth_ptr, 2),
        stride_samples: word(depth_ptr, 4),
    });
    if gxm().contexts.get(&handle).is_some_and(|c| !c.in_scene) {
        crate::capture::begin_scene(color, depth);
    }
    let mut g = gxm();
    cpu.r[0] = match g.contexts.get_mut(&handle) {
        None => SCE_GXM_ERROR_INVALID_POINTER,
        Some(c) if c.in_scene => 0x805B_0007, // SCE_GXM_ERROR_WITHIN_SCENE
        Some(c) => {
            c.in_scene = true;
            c.scenes += 1;
            0
        }
    };
}

/// A `SceGxmNotification` { address, value }: the GPU writes the value when the work is done.
/// Nothing is rendered yet, so the work is done at once.
fn notify(cpu: &mut Cpu, mem: &mut GuestMemory, notification: u32) {
    if notification != 0 {
        let address = read_u32(cpu, mem, notification);
        let value = read_u32(cpu, mem, notification + 4);
        if address != 0 {
            write_u32(cpu, mem, address, value);
        }
    }
}

/// `int sceGxmEndScene(context, const SceGxmNotification *vertex, const SceGxmNotification *fragment)`.
pub fn end_scene(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (handle, vertex, fragment) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let code = {
        let mut g = gxm();
        match g.contexts.get_mut(&handle) {
            None => SCE_GXM_ERROR_INVALID_POINTER,
            Some(c) if !c.in_scene => 0x805B_0006, // SCE_GXM_ERROR_NOT_WITHIN_SCENE
            Some(c) => {
                c.in_scene = false;
                0
            }
        }
    };
    if code == 0 {
        crate::capture::end_scene();
        notify(cpu, mem, vertex);
        notify(cpu, mem, fragment);
    }
    cpu.r[0] = code;
}

/// `int sceGxmDraw(context, primType, indexType, const void *indexData, unsigned indexCount)`:
/// counted, and the reserved default uniforms are consumed.
pub fn draw(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (handle, primitive, index_format, indices) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let index_count = crate::hle::arg(cpu, mem, 4);
    let call = {
        let mut g = gxm();
        match g.contexts.get_mut(&handle) {
            Some(c) => {
                let call = crate::capture::DrawCall {
                    ctx: handle,
                    vertex_program: c.vertex_program,
                    fragment_program: c.fragment_program,
                    primitive,
                    index_format,
                    indices,
                    index_count,
                    vertex_uniforms: c.vertex_uniforms,
                    fragment_uniforms: c.fragment_uniforms,
                };
                c.draws += 1;
                c.vertex_used += c.vertex_reserved;
                c.fragment_used += c.fragment_reserved;
                c.vertex_reserved = 0;
                c.fragment_reserved = 0;
                cpu.r[0] = 0;
                Some(call)
            }
            None => {
                cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
                None
            }
        }
    };
    if let Some(call) = call {
        crate::capture::draw(mem, call);
    }
}

// ---- textures ------------------------------------------------------------------------------

/// The 16-byte `SceGxmTexture` is opaque to the game; this layer keeps: format, data address,
/// width | height << 16, and a word of type (bits 0..3, `SceGxmTextureType >> 29`), min (4..5),
/// mag (6..7) and mip (8) filters, U (9..11) and V (12..14) address modes, mip count (15..18),
/// and for linear strided textures the stride / 4 (19..31).
pub const TEX_FORMAT: u32 = 0;
pub const TEX_DATA: u32 = 4;
pub const TEX_SIZE: u32 = 8;
pub const TEX_BITS: u32 = 12;

fn texture_init_kind(cpu: &mut Cpu, mem: &mut GuestMemory, kind: u32) {
    let (texture, data, format, width) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let height = crate::hle::arg(cpu, mem, 4);
    // Mip count for most kinds; the byte stride for linear strided textures.
    let extra = crate::hle::arg(cpu, mem, 5);
    if texture == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_VALUE;
        return;
    }
    let mut bits = kind & 0xF;
    if kind == TEXTURE_LINEAR_STRIDED {
        bits |= (extra / 4) << 19;
    } else {
        bits |= (extra.min(15)) << 15;
    }
    for (i, word) in [format, data, width | (height << 16), bits]
        .into_iter()
        .enumerate()
    {
        write_u32(cpu, mem, texture + 4 * i as u32, word);
    }
    cpu.r[0] = 0;
}

/// `SceGxmTextureType >> 29`.
pub const TEXTURE_SWIZZLED: u32 = 0;
pub const TEXTURE_CUBE: u32 = 2;
pub const TEXTURE_LINEAR: u32 = 3;
pub const TEXTURE_TILED: u32 = 4;
pub const TEXTURE_LINEAR_STRIDED: u32 = 6;

pub fn texture_init_linear(cpu: &mut Cpu, mem: &mut GuestMemory) {
    texture_init_kind(cpu, mem, TEXTURE_LINEAR)
}
pub fn texture_init_linear_strided(cpu: &mut Cpu, mem: &mut GuestMemory) {
    texture_init_kind(cpu, mem, TEXTURE_LINEAR_STRIDED)
}
pub fn texture_init_swizzled(cpu: &mut Cpu, mem: &mut GuestMemory) {
    texture_init_kind(cpu, mem, TEXTURE_SWIZZLED)
}
pub fn texture_init_tiled(cpu: &mut Cpu, mem: &mut GuestMemory) {
    texture_init_kind(cpu, mem, TEXTURE_TILED)
}
pub fn texture_init_cube(cpu: &mut Cpu, mem: &mut GuestMemory) {
    texture_init_kind(cpu, mem, TEXTURE_CUBE)
}

/// `sceGxmTextureSet{Min,Mag,Mip}Filter / {U,V}AddrMode(SceGxmTexture *texture, value)`.
fn texture_set_bits(cpu: &mut Cpu, mem: &mut GuestMemory, shift: u32, width: u32) {
    let (texture, value) = (cpu.r[0], cpu.r[1]);
    if texture == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    let mask = ((1 << width) - 1) << shift;
    let bits = read_u32(cpu, mem, texture + TEX_BITS);
    write_u32(
        cpu,
        mem,
        texture + TEX_BITS,
        (bits & !mask) | ((value << shift) & mask),
    );
    cpu.r[0] = 0;
}

pub fn texture_set_min_filter(cpu: &mut Cpu, mem: &mut GuestMemory) {
    texture_set_bits(cpu, mem, 4, 2)
}
pub fn texture_set_mag_filter(cpu: &mut Cpu, mem: &mut GuestMemory) {
    texture_set_bits(cpu, mem, 6, 2)
}
pub fn texture_set_mip_filter(cpu: &mut Cpu, mem: &mut GuestMemory) {
    texture_set_bits(cpu, mem, 8, 1)
}
pub fn texture_set_u_addr_mode(cpu: &mut Cpu, mem: &mut GuestMemory) {
    texture_set_bits(cpu, mem, 9, 3)
}
pub fn texture_set_v_addr_mode(cpu: &mut Cpu, mem: &mut GuestMemory) {
    texture_set_bits(cpu, mem, 12, 3)
}

/// A texture object as the draw stream describes it.
pub fn read_texture(mem: &GuestMemory, texture: u32) -> divax_gfx::stream::Texture {
    let w = |o: u32| mem.read_u32(texture + o).unwrap_or(0);
    let (size, bits) = (w(TEX_SIZE), w(TEX_BITS));
    let kind = bits & 0xF;
    divax_gfx::stream::Texture {
        format: w(TEX_FORMAT),
        texture_type: kind,
        data: w(TEX_DATA),
        width: size & 0xFFFF,
        height: size >> 16,
        stride: if kind == TEXTURE_LINEAR_STRIDED {
            (bits >> 19) * 4
        } else {
            0
        },
        mip_count: if kind == TEXTURE_LINEAR_STRIDED {
            1
        } else {
            (bits >> 15) & 0xF
        },
        min_filter: (bits >> 4) & 3,
        mag_filter: (bits >> 6) & 3,
        mip_filter: (bits >> 8) & 1,
        u_addr: (bits >> 9) & 7,
        v_addr: (bits >> 12) & 7,
        palette: 0,
    }
}

// ---- draw state -------------------------------------------------------------------------------

/// `sceGxmSetVertexStream(context, unsigned index, const void *data)`.
pub fn set_vertex_stream(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (ctx, index, data) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    crate::capture::with_state(ctx, |s| {
        s.set_vertex_stream(index, data);
    });
    cpu.r[0] = 0;
}

/// `sceGxmSetFragmentTexture(context, unsigned index, const SceGxmTexture *texture)`: the
/// texture's contents at this moment.
pub fn set_fragment_texture(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (ctx, index, texture) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    if texture == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    let t = read_texture(mem, texture);
    crate::capture::with_state(ctx, |s| {
        s.set_texture(index, t);
    });
    cpu.r[0] = 0;
}

/// `sceGxmSetViewport(context, float xOffset, float xScale, float yOffset, float yScale, float
/// zOffset, float zScale)`: the floats are in s0..s5 (hard-float ABI).
pub fn set_viewport(cpu: &mut Cpu, _: &mut GuestMemory) {
    let ctx = cpu.r[0];
    let f = |n: u8| f32::from_bits(cpu.s(n));
    let (offset, scale) = ([f(0), f(2), f(4)], [f(1), f(3), f(5)]);
    crate::capture::with_state(ctx, |s| {
        s.state.viewport = divax_gfx::stream::Viewport {
            enabled: true,
            offset,
            scale,
        };
    });
    cpu.r[0] = 0;
}

/// `sceGxmSetRegionClip(context, mode, xMin, yMin, xMax, yMax)`.
pub fn set_region_clip(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (ctx, mode, x0, y0) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    let x1 = crate::hle::arg(cpu, mem, 4);
    let y1 = crate::hle::arg(cpu, mem, 5);
    crate::capture::with_state(ctx, |s| s.state.region_clip = (mode, [x0, y0, x1, y1]));
    cpu.r[0] = 0;
}

/// One-value state setters: `(context, value)`.
fn set_one(cpu: &mut Cpu, f: impl FnOnce(&mut divax_gfx::stream::State, u32)) {
    let (ctx, value) = (cpu.r[0], cpu.r[1]);
    crate::capture::with_state(ctx, |s| f(&mut s.state, value));
    cpu.r[0] = 0;
}

pub fn set_cull_mode(cpu: &mut Cpu, _: &mut GuestMemory) {
    set_one(cpu, |s, v| s.cull_mode = v)
}
pub fn set_two_sided_enable(cpu: &mut Cpu, _: &mut GuestMemory) {
    set_one(cpu, |s, v| s.two_sided = v != 0)
}
pub fn set_front_depth_func(cpu: &mut Cpu, _: &mut GuestMemory) {
    set_one(cpu, |s, v| s.depth_func = v)
}
/// `SCE_GXM_DEPTH_WRITE_ENABLED` is 0, disabled 0x0010_0000.
pub fn set_front_depth_write_enable(cpu: &mut Cpu, _: &mut GuestMemory) {
    set_one(cpu, |s, v| s.depth_write = v == 0)
}
pub fn set_front_polygon_mode(cpu: &mut Cpu, _: &mut GuestMemory) {
    set_one(cpu, |s, v| s.polygon_mode = v)
}

// ---- display queue ---------------------------------------------------------------------------

/// `int sceGxmDisplayQueueAddEntry(SceGxmSyncObject *old, SceGxmSyncObject *new, const void
/// *callbackData)`: a copy of the callback data goes to the display queue thread, which calls the
/// game's display callback with it in order — the frame the game asks to show.
pub fn display_queue_add_entry(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (old, new, data) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let Some(params) = gxm().params else {
        cpu.r[0] = SCE_GXM_ERROR_UNINITIALIZED;
        return;
    };
    if params.display_queue_callback == 0 {
        cpu.r[0] = SCE_GXM_ERROR_UNINITIALIZED;
        return;
    }
    if old == 0 || new == 0 || (data == 0 && params.display_queue_callback_data_size != 0) {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    // Wait for a free slot, as the firmware does.
    while gxm().display_pending >= params.display_queue_max_pending.max(1) {
        std::thread::sleep(std::time::Duration::from_micros(200));
    }
    let size = params.display_queue_callback_data_size;
    {
        let index = {
            let g = gxm();
            g.frames_queued + u64::from(g.display_pending)
        };
        let shown = if data != 0 {
            read_u32(cpu, mem, data)
        } else {
            0
        };
        crate::capture::end_frame(index, shown);
    }
    let copy = driver_alloc(size.max(4));
    if size != 0 {
        let bytes = mem.read_bytes(data, size).unwrap_or_default();
        let _ = mem.write_bytes(copy, &bytes);
    }
    let mut g = gxm();
    if g.display.is_none() {
        g.display = Some(crate::kernel::spawn_display_queue(
            params.display_queue_callback,
        ));
    }
    g.display_pending += 1;
    if let Some(queue) = &g.display {
        let _ = queue.send(copy);
    }
    cpu.r[0] = 0;
}

/// Called by the display queue thread after a callback returns.
pub fn display_entry_done() {
    let mut g = gxm();
    g.display_pending = g.display_pending.saturating_sub(1);
    g.frames_queued += 1;
    if g.frames_queued == 1 {
        eprintln!("[gxm] ilk kare görüntüleme kuyruğundan geçti");
    }
}

/// `int sceGxmDisplayQueueFinish(void)`: wait until every queued entry has been shown.
pub fn display_queue_finish(cpu: &mut Cpu, _: &mut GuestMemory) {
    while gxm().display_pending > 0 {
        std::thread::sleep(std::time::Duration::from_micros(200));
    }
    cpu.r[0] = 0;
}

fn transfer_pixel_bytes(format: u32) -> Option<u32> {
    Some(match format {
        0x0000_0000 => 1,                                                         // U8_R
        0x0001_0000..=0x0004_0000 | 0x0007_0000..=0x000a_0000 | 0x000f_0000 => 2, // 16-bit / YUV422 / RAW16
        0x0005_0000 => 3,                                                         // U8U8U8_BGR
        0x0006_0000 | 0x000d_0000 | 0x0011_0000 => 4,                             // 32-bit / RAW32
        0x0012_0000 => 8,                                                         // RAW64
        0x0013_0000 => 16,                                                        // RAW128
        _ => return None,
    })
}

/// `int sceGxmTransferCopy(width, height, colorKeyValue, colorKeyMask, colorKeyMode,
/// srcFormat, srcType, srcAddress, srcX, srcY, srcStride,
/// destFormat, destType, destAddress, destX, destY, destStride,
/// syncObject, syncFlags, notification)`.
pub fn transfer_copy(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let width = cpu.r[0];
    let height = cpu.r[1];
    let color_key_mode = crate::hle::arg(cpu, mem, 4);
    let src_format = crate::hle::arg(cpu, mem, 5);
    let src_type = crate::hle::arg(cpu, mem, 6);
    let src_addr = crate::hle::arg(cpu, mem, 7);
    let src_x = crate::hle::arg(cpu, mem, 8);
    let src_y = crate::hle::arg(cpu, mem, 9);
    let src_stride = crate::hle::arg(cpu, mem, 10) as i32;
    let dest_format = crate::hle::arg(cpu, mem, 11);
    let dest_type = crate::hle::arg(cpu, mem, 12);
    let dest_addr = crate::hle::arg(cpu, mem, 13);
    let dest_x = crate::hle::arg(cpu, mem, 14);
    let dest_y = crate::hle::arg(cpu, mem, 15);
    let dest_stride = crate::hle::arg(cpu, mem, 16) as i32;
    let notification = crate::hle::arg(cpu, mem, 19);

    if src_addr == 0 || dest_addr == 0 {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return;
    }
    const LINEAR: u32 = 0;
    const TILED: u32 = 0x0040_0000;
    const SWIZZLED: u32 = 0x0080_0000;
    if (src_type == TILED && dest_type == SWIZZLED)
        || (src_type == SWIZZLED && dest_type == TILED)
        || (src_type == SWIZZLED && dest_type == SWIZZLED)
    {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_VALUE;
        return;
    }
    let Some(src_bpp) = transfer_pixel_bytes(src_format) else {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_VALUE;
        return;
    };
    let Some(dst_bpp) = transfer_pixel_bytes(dest_format) else {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_VALUE;
        return;
    };

    if width > 0 && height > 0 && src_bpp == dst_bpp {
        let bpp = src_bpp;
        let row_bytes = width * bpp;
        if src_type == LINEAR && dest_type == LINEAR && color_key_mode == 0 {
            if src_stride == row_bytes as i32
                && dest_stride == row_bytes as i32
                && src_x == 0
                && dest_x == 0
                && src_y == 0
                && dest_y == 0
            {
                let _ = mem.copy_within(src_addr, dest_addr, row_bytes * height);
            } else {
                for y in 0..height {
                    let s_off =
                        i64::from(src_y + y) * i64::from(src_stride) + i64::from(src_x * bpp);
                    let d_off =
                        i64::from(dest_y + y) * i64::from(dest_stride) + i64::from(dest_x * bpp);
                    let s = src_addr.wrapping_add_signed(s_off as i32);
                    let d = dest_addr.wrapping_add_signed(d_off as i32);
                    let _ = mem.copy_within(s, d, row_bytes);
                }
            }
        } else {
            let offset_of = |dx: u32, dy: u32, kind: u32, stride: i32| -> i64 {
                match kind {
                    TILED => {
                        let stride_px = i64::from(stride) / i64::from(bpp);
                        let in_tile = i64::from((dy % 32) * 32 + (dx % 32));
                        let tile = (stride_px / 32) * i64::from(dy / 32) + i64::from(dx / 32);
                        (tile * 1024 + in_tile) * i64::from(bpp)
                    }
                    SWIZZLED => {
                        let m = divax_gfx::texture::morton(
                            dx,
                            dy,
                            width.next_power_of_two(),
                            height.next_power_of_two(),
                        );
                        i64::from(m * bpp)
                    }
                    _ => i64::from(dy) * i64::from(stride) + i64::from(dx * bpp),
                }
            };
            for y in 0..height {
                for x in 0..width {
                    let s = src_addr.wrapping_add_signed(offset_of(
                        src_x + x,
                        src_y + y,
                        src_type,
                        src_stride,
                    ) as i32);
                    let d = dest_addr.wrapping_add_signed(offset_of(
                        dest_x + x,
                        dest_y + y,
                        dest_type,
                        dest_stride,
                    ) as i32);
                    let _ = mem.copy_within(s, d, bpp);
                }
            }
        }
    }

    notify(cpu, mem, notification);
    cpu.r[0] = 0;
}
