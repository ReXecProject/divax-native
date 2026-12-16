//! SceGxm's state, kept on the host.
//!
//! This layer keeps the state the GXM API defines — initialisation, mapped memory, contexts, the
//! shader patcher and its programs, render targets, the display queue — and answers queries about
//! programs from the GXP binaries themselves. The engine's graphics device (`divax_native::gfx`)
//! draws through the renderer's frontend, which this module installs, matching SceGxm ABI semantics and error codes.

use crate::runtime::guest_call;
pub use divax_native::gfx::Object;
use divax_native::guest::abi::{read_u32, write_u32};

fn rd(mem: &GuestMemory, addr: u32) -> u32 {
    mem.read_u32(addr).unwrap_or(0)
}

fn wr(mem: &mut GuestMemory, addr: u32, value: u32) {
    let _ = mem.write_u32(addr, value);
}
use divax_rt::{Cpu, GuestMemory};
use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

pub(crate) const SCE_GXM_ERROR_UNINITIALIZED: u32 = 0x805B_0000;
pub(crate) const SCE_GXM_ERROR_ALREADY_INITIALIZED: u32 = 0x805B_0001;
pub(crate) const SCE_GXM_ERROR_INVALID_VALUE: u32 = 0x805B_0003;
pub(crate) const SCE_GXM_ERROR_INVALID_POINTER: u32 = 0x805B_0004;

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
    /// Reverse index: (program header, cache key) → handle, for O(1) patcher cache hits.
    pub programs_by_key: std::collections::HashMap<(u32, u64), u32>,
    /// The display queue, once started.
    pub display: Option<std::sync::mpsc::Sender<u32>>,
    pub display_pending: u32,
    /// Pre-allocated ring of callback payload buffers so `present` never leaks driver RAM.
    pub display_slots: Vec<u32>,
    pub display_slot_size: u32,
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

pub(crate) fn gxm() -> MutexGuard<'static, Gxm> {
    static GXM: OnceLock<Mutex<Gxm>> = OnceLock::new();
    GXM.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Signalled each time the display queue shows an entry. Waiters block on it instead of polling:
/// a short `sleep` can run milliseconds long on macOS, which made the game's frames (and the movie
/// player's clock, read right after) come at uneven times.
fn display_shown() -> &'static Condvar {
    static SHOWN: Condvar = Condvar::new();
    &SHOWN
}

/// Block until `done` holds for the GXM state.
fn wait_display(what: &str, done: impl Fn(&Gxm) -> bool) {
    let mut g = gxm();
    let started = std::time::Instant::now();
    let mut reported = false;
    while !done(&g) {
        g = display_shown()
            .wait_timeout(g, std::time::Duration::from_millis(50))
            .unwrap_or_else(|e| e.into_inner())
            .0;
        if !reported && started.elapsed() >= std::time::Duration::from_secs(3) {
            reported = true;
            eprintln!(
                "[native] {} has waited 3 s: {}",
                std::thread::current().name().unwrap_or("?"),
                what
            );
        }
    }
}

pub(crate) fn initialize_with(mem: &mut GuestMemory, p: u32) -> u32 {
    if p == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    let params = InitParams {
        flags: rd(mem, p),
        display_queue_max_pending: rd(mem, p + 4),
        display_queue_callback: rd(mem, p + 8),
        display_queue_callback_data_size: rd(mem, p + 12),
        parameter_buffer_size: rd(mem, p + 16),
    };
    let flags_ok = matches!(params.flags, 0 | 0x1_0000 | 0x2_0000);
    let queue_ok = params.display_queue_max_pending * params.display_queue_callback_data_size
        <= 0x200
        && (params.display_queue_callback == 0
            || (1..=16).contains(&params.display_queue_max_pending)
                && params.display_queue_callback_data_size != 0);
    if !flags_ok || params.parameter_buffer_size & 0x3FFFF != 0 || !queue_ok {
        return SCE_GXM_ERROR_INVALID_VALUE;
    }
    let mut g = gxm();
    if g.params.is_some() {
        return SCE_GXM_ERROR_ALREADY_INITIALIZED;
    }
    g.params = Some(params);
    0
}

pub(crate) fn create_context_with(mem: &mut GuestMemory, p: u32, out: u32) -> u32 {
    if p == 0 || out == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    let field = |i: u32| rd(mem, p + 4 * i);
    let host = field(0);
    if host == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    if field(1) < MINIMUM_CONTEXT_HOST_MEM_SIZE {
        return SCE_GXM_ERROR_INVALID_VALUE;
    }
    let context = Context {
        vdm_ring: (field(2), field(3)),
        vertex_ring: (field(4), field(5)),
        fragment_ring: (field(6), field(7)),
        fragment_usse_ring: (field(8), field(9), field(10)),
        ..Context::default()
    };
    let handle = (host + 7) & !7;
    gxm().contexts.insert(handle, context);
    wr(mem, out, handle);
    0
}

pub(crate) fn terminate_driver() -> u32 {
    if gxm().params.take().is_some() {
        0
    } else {
        SCE_GXM_ERROR_UNINITIALIZED
    }
}

/// Release a GXM object by handle (contexts, render targets and sync objects by address, USSE
/// maps by base).
pub(crate) fn destroy_object(kind: Object, handle: u32) -> u32 {
    let mut g = gxm();
    let (found, missing) = match kind {
        Object::Context => (
            g.contexts.remove(&handle).is_some(),
            SCE_GXM_ERROR_INVALID_POINTER,
        ),
        Object::RenderTarget => (
            g.render_targets.remove(&handle).is_some(),
            SCE_GXM_ERROR_INVALID_POINTER,
        ),
        Object::SyncObject => (
            g.sync_objects.remove(&handle),
            SCE_GXM_ERROR_INVALID_POINTER,
        ),
        Object::VertexUsse => (
            g.vertex_usse.remove(&handle).is_some(),
            SCE_GXM_ERROR_INVALID_VALUE,
        ),
        Object::FragmentUsse => (
            g.fragment_usse.remove(&handle).is_some(),
            SCE_GXM_ERROR_INVALID_VALUE,
        ),
    };
    if found { 0 } else { missing }
}

pub(crate) fn map_memory_at(base: u32, size: u32) -> u32 {
    if base == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    // 4 KiB page granularity: round the range out to whole pages.
    let start = base & !0xFFF;
    let end = (base + size + 0xFFF) & !0xFFF;
    gxm().mapped.insert(start, end - start);
    0
}

pub(crate) fn unmap_memory_at(base: u32) -> u32 {
    if gxm().mapped.remove(&(base & !0xFFF)).is_some() {
        0
    } else {
        SCE_GXM_ERROR_INVALID_VALUE
    }
}

pub(crate) fn map_usse_at(
    mem: &mut GuestMemory,
    fragment: bool,
    base: u32,
    size: u32,
    offset: u32,
) -> u32 {
    if base == 0 || offset == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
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
    wr(mem, offset, base);
    0
}

// ---- driver-side allocations -----------------------------------------------------------------

/// Guest memory for an object the GXM library owns (render targets, sync objects, ...).
fn driver_alloc(size: u32) -> u32 {
    crate::runtime::driver_alloc(size)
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

pub(crate) fn render_target_mem_size(mem: &mut GuestMemory, p: u32, out: u32) -> u32 {
    if p == 0 || out == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    wr(mem, out, 64 * 1024);
    0
}

pub(crate) fn create_render_target_with(mem: &mut GuestMemory, p: u32, out: u32) -> u32 {
    if p == 0 || out == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    let flags = rd(mem, p);
    if flags & 0xFFFF_00EC != 0 {
        return SCE_GXM_ERROR_INVALID_VALUE;
    }
    let size = rd(mem, p + 4);
    let block = rd(mem, p + 16);
    let handle = driver_alloc(32);
    gxm()
        .render_targets
        .insert(handle, (size & 0xFFFF, size >> 16, block));
    wr(mem, out, handle);
    0
}

pub(crate) fn render_target_driver_block(mem: &mut GuestMemory, rt: u32, out: u32) -> u32 {
    match gxm().render_targets.get(&rt).map(|t| t.2) {
        Some(block) if out != 0 => {
            wr(mem, out, block);
            0
        }
        _ => SCE_GXM_ERROR_INVALID_POINTER,
    }
}

pub(crate) fn color_surface_init_with(mem: &mut GuestMemory, surface: u32, args: [u32; 8]) -> u32 {
    let [
        format,
        kind,
        scale,
        register_size,
        width,
        height,
        stride,
        data,
    ] = args;
    if surface == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    if width == 0 || width > 4096 || height == 0 || height > 4096 || stride < width || data & 3 != 0
    {
        return SCE_GXM_ERROR_INVALID_VALUE;
    }
    if stride & 1 != 0 {
        return 0x805B_0005; // SCE_GXM_ERROR_INVALID_ALIGNMENT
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
        wr(mem, surface + 4 * i as u32, word);
    }
    0
}

pub(crate) fn depth_stencil_surface_init_with(
    mem: &mut GuestMemory,
    surface: u32,
    args: [u32; 5],
) -> u32 {
    let [format, kind, stride, depth, stencil] = args;
    if surface == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    // SCE_GXM_TILE_SIZEX = 32
    if stride == 0 || stride % 32 != 0 {
        return SCE_GXM_ERROR_INVALID_VALUE;
    }
    // zlsControl (format and type in disjoint bits), depth, stencil, background depth 1.0, stride.
    for (i, word) in [
        format | kind,
        depth,
        stencil,
        1.0f32.to_bits(),
        stride,
    ]
    .into_iter()
    .enumerate()
    {
        wr(mem, surface + 4 * i as u32, word);
    }
    0
}

pub(crate) fn sync_object_create_at(mem: &mut GuestMemory, out: u32) -> u32 {
    if out == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    let handle = driver_alloc(16);
    gxm().sync_objects.insert(handle);
    wr(mem, out, handle);
    0
}

// ---- GXP programs ------------------------------------------------------------------------

const PROGRAM_DEFAULT_UNIFORM_BUFFER_COUNT: u32 = 0x64;

// ---- shader patcher -----------------------------------------------------------------------

pub(crate) fn shader_patcher_create_with(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    p: u32,
    out: u32,
) -> u32 {
    if p == 0 || out == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    let patcher = Patcher {
        user_data: rd(mem, p),
        host_alloc: rd(mem, p + 4),
        host_free: rd(mem, p + 8),
    };
    let handle = patcher_alloc(cpu, mem, &patcher, 64);
    if handle == 0 {
        return 0x805B_0002; // SCE_GXM_ERROR_OUT_OF_MEMORY
    }
    gxm().patchers.insert(handle, patcher);
    wr(mem, out, handle);
    0
}

pub(crate) fn shader_patcher_destroy_with(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    handle: u32,
) -> u32 {
    let patcher = gxm().patchers.remove(&handle);
    match patcher {
        Some(patcher) => {
            patcher_free(cpu, mem, &patcher, handle);
            0
        }
        None => SCE_GXM_ERROR_INVALID_POINTER,
    }
}

fn patcher_of(handle: u32) -> Option<Patcher> {
    gxm().patchers.get(&handle).copied()
}

/// The renderer frontend: register a program with a patcher; its id goes to `out`.
pub(crate) fn register_program(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    handle: u32,
    header: u32,
    out: u32,
) -> u32 {
    let Some(patcher) = patcher_of(handle).filter(|_| header != 0 && out != 0) else {
        return SCE_GXM_ERROR_INVALID_POINTER;
    };
    let id = patcher_alloc(cpu, mem, &patcher, 16);
    write_u32(cpu, mem, id, header);
    gxm().registered.insert(id, header);
    crate::capture::registered(mem, header);
    write_u32(cpu, mem, out, id);
    0
}

pub(crate) fn unregister_program_with(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    handle: u32,
    id: u32,
) -> u32 {
    let found = gxm().registered.remove(&id).is_some();
    if let (true, Some(patcher)) = (found, patcher_of(handle)) {
        patcher_free(cpu, mem, &patcher, id);
    }
    if found {
        0
    } else {
        SCE_GXM_ERROR_INVALID_POINTER
    }
}

/// The renderer frontend: the program a patcher id stands for (0: none).
pub(crate) fn program_from_id(id: u32) -> u32 {
    gxm().registered.get(&id).copied().unwrap_or(0)
}

/// A patched program: the cache returns the same handle for the same inputs, with a reference
/// counted per creation. Returns `true` when a new handle was allocated.
fn create_program(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    handle: u32,
    id: u32,
    key: u64,
    out: u32,
) -> bool {
    let Some(patcher) = patcher_of(handle) else {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return false;
    };
    let Some(header) = gxm().registered.get(&id).copied() else {
        cpu.r[0] = SCE_GXM_ERROR_INVALID_POINTER;
        return false;
    };
    let cached = {
        let mut g = gxm();
        g.programs_by_key
            .get(&(header, key))
            .copied()
            .and_then(|program| {
                let (_, refs, _) = g.programs.get_mut(&program)?;
                *refs += 1;
                Some(program)
            })
    };
    let (program, created) = match cached {
        Some(program) => (program, false),
        None => {
            let program = patcher_alloc(cpu, mem, &patcher, 32);
            write_u32(cpu, mem, program, header);
            let mut g = gxm();
            g.programs.insert(program, (header, 1, key));
            g.programs_by_key.insert((header, key), program);
            (program, true)
        }
    };
    write_u32(cpu, mem, out, program);
    cpu.r[0] = 0;
    created
}

fn hash_bytes(bytes: &[u8], seed: u64) -> u64 {
    bytes.iter().fold(seed ^ 0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01B3)
    })
}

/// The renderer frontend: a vertex program for `[attributes, attribute count, streams, stream
/// count]`, to `out`.
pub(crate) fn create_vertex_program(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    handle: u32,
    id: u32,
    [attributes, attribute_count, streams, stream_count]: [u32; 4],
    out: u32,
) -> u32 {
    if out == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    let a = mem
        .read_bytes(attributes, attribute_count * 8)
        .unwrap_or_default();
    let s = mem
        .read_bytes(streams, stream_count * 4)
        .unwrap_or_default();
    let key = hash_bytes(&s, hash_bytes(&a, 1));
    if create_program(cpu, mem, handle, id, key, out)
        && cpu.r[0] == 0
        && let Some(header) = program_header(read_u32(cpu, mem, out))
    {
        let program = read_u32(cpu, mem, out);
        crate::capture::patched_vertex(mem, program, header, &a, &s);
    }
    cpu.r[0]
}

/// The renderer frontend: a fragment program for `[output format, multisample mode, blend info,
/// vertex program]`, to `out`.
pub(crate) fn create_fragment_program(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    handle: u32,
    id: u32,
    [format, msaa, blend, vertex]: [u32; 4],
    out: u32,
) -> u32 {
    if out == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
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
        blend_word | (u64::from(blend != 0) << 32) | (1 << 40),
    );
    if create_program(cpu, mem, handle, id, key, out) && cpu.r[0] == 0 {
        let program = read_u32(cpu, mem, out);
        if let Some(header) = program_header(program) {
            let blend = (blend != 0).then_some(blend_word as u32);
            crate::capture::patched_fragment(mem, program, header, format, msaa, blend);
        }
    }
    cpu.r[0]
}

/// The renderer frontend: one more reference to a patched program.
pub(crate) fn add_ref_program(program: u32) -> u32 {
    let mut g = gxm();
    match g.programs.get_mut(&program) {
        Some((_, refs, _)) => {
            *refs += 1;
            0
        }
        None => SCE_GXM_ERROR_INVALID_POINTER,
    }
}

pub(crate) fn release_program_with(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    handle: u32,
    program: u32,
) -> u32 {
    let freed = {
        let mut g = gxm();
        match g.programs.get_mut(&program) {
            Some((_, refs, _)) => {
                *refs -= 1;
                if *refs == 0 {
                    if let Some((h, _, k)) = g.programs.remove(&program) {
                        g.programs_by_key.remove(&(h, k));
                    }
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
    if freed.is_some() {
        0
    } else {
        SCE_GXM_ERROR_INVALID_POINTER
    }
}

// ---- context state, scenes and draws -----------------------------------------------------------

/// The renderer frontend: the program a context's next draws use.
pub(crate) fn set_program(ctx: u32, fragment: bool, program: u32) -> u32 {
    match gxm().contexts.get_mut(&ctx) {
        Some(c) if fragment => {
            if c.fragment_program != program {
                c.fragment_program = program;
                c.fragment_uniforms = (0, 0);
                c.fragment_reserved = 0;
            }
            0
        }
        Some(c) => {
            if c.vertex_program != program {
                c.vertex_program = program;
                c.vertex_uniforms = (0, 0);
                c.vertex_reserved = 0;
            }
            0
        }
        None => SCE_GXM_ERROR_INVALID_POINTER,
    }
}

fn program_header(program: u32) -> Option<u32> {
    gxm().programs.get(&program).map(|p| p.0)
}

/// The renderer frontend: space in the context's ring buffer for the current program's default
/// uniforms, consumed by the next draw (0 if the program has none).
pub(crate) fn reserve_uniforms(mem: &GuestMemory, handle: u32, fragment: bool) -> Result<u32, u32> {
    let Some(context) = gxm().contexts.get(&handle).cloned() else {
        return Err(SCE_GXM_ERROR_INVALID_POINTER);
    };
    let program = if fragment {
        context.fragment_program
    } else {
        context.vertex_program
    };
    let Some(header) = program_header(program) else {
        return Err(0x805B_0008); // SCE_GXM_ERROR_NULL_PROGRAM
    };
    let size = mem
        .read_u32(header + PROGRAM_DEFAULT_UNIFORM_BUFFER_COUNT)
        .unwrap_or(0)
        * 4;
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
    Ok(address)
}

/// The renderer frontend: `count` floats from `data` into a uniform buffer, as the parameter's
/// type and layout say.
pub(crate) fn write_uniforms_f(
    mem: &mut GuestMemory,
    buffer: u32,
    parameter: u32,
    offset: u32,
    count: u32,
    data: u32,
) -> u32 {
    if buffer == 0 || parameter == 0 || data == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    if count == 0 {
        return 0;
    }
    let word = |mem: &GuestMemory, a: u32| mem.read_u32(a).unwrap_or(0);
    let bits = word(mem, parameter + 4);
    let (category, kind, components) = (bits & 0xF, (bits >> 4) & 0xF, (bits >> 8) & 0xF);
    if category != 1 || components == 0 {
        // SCE_GXM_PARAMETER_CATEGORY_UNIFORM
        return SCE_GXM_ERROR_INVALID_VALUE;
    }
    let array_size = word(mem, parameter + 8);
    let resource = word(mem, parameter + 12);
    let base = buffer.wrapping_add(resource.wrapping_mul(4));
    // Fast path for F32 where destination layout is tightly packed 4 bytes per scalar:
    // either scalar/non-array OR 2/4-component vectors aligned to 8 bytes (`stride == components * 4`).
    if kind == 0
        && (array_size == 1 || components == 1 || matches!(components, 2 | 4))
        && let Some(len) = count.checked_mul(4)
        && mem
            .copy_within(data, base.wrapping_add(offset.wrapping_mul(4)), len)
            .is_some()
    {
        return 0;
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
            let v = f32::from_bits(word(mem, data + 4 * i));
            let n = encode(v, &mut tmp);
            let at = base + (offset + i) * step;
            let _ = mem.write_bytes(at, &tmp[..n]);
        }
    } else {
        let element = components * comp_size;
        let align = if is_float { 8 } else { 4 };
        let stride = element.next_multiple_of(align);
        for i in 0..count {
            let v = f32::from_bits(word(mem, data + 4 * i));
            let n = encode(v, &mut tmp);
            let c = offset + i;
            let at = base + (c / components) * stride + (c % components) * comp_size;
            let _ = mem.write_bytes(at, &tmp[..n]);
        }
    }
    0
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

fn surfaces(
    mem: &GuestMemory,
    color_ptr: u32,
    depth_ptr: u32,
) -> (
    divax_engine::stream::ColorSurface,
    Option<divax_engine::stream::DepthSurface>,
) {
    let word = |p: u32, i: u32| mem.read_u32(p + 4 * i).unwrap_or(0);
    let color = if color_ptr != 0 {
        divax_engine::stream::ColorSurface {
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
        divax_engine::stream::ColorSurface::default()
    };
    let depth = (depth_ptr != 0).then(|| {
        let zls = word(depth_ptr, 0);
        divax_engine::stream::DepthSurface {
            format: zls & !0x0001_1000,
            surface_type: zls & 0x0001_1000,
            depth_data: word(depth_ptr, 1),
            stencil_data: word(depth_ptr, 2),
            stride_samples: word(depth_ptr, 4),
        }
    });
    (color, depth)
}

/// The renderer frontend: a scene on a color surface (and depth/stencil), both as the game's
/// `SceGxmColorSurface` / `SceGxmDepthStencilSurface` at these addresses.
pub(crate) fn begin_scene_at(
    mem: &GuestMemory,
    handle: u32,
    color_ptr: u32,
    depth_ptr: u32,
) -> u32 {
    let (color, depth) = surfaces(mem, color_ptr, depth_ptr);
    begin_scene_on(handle, color, depth)
}

fn begin_scene_on(
    handle: u32,
    color: divax_engine::stream::ColorSurface,
    depth: Option<divax_engine::stream::DepthSurface>,
) -> u32 {
    if gxm().contexts.get(&handle).is_some_and(|c| !c.in_scene) {
        crate::capture::begin_scene(color, depth);
    }
    let mut g = gxm();
    match g.contexts.get_mut(&handle) {
        None => SCE_GXM_ERROR_INVALID_POINTER,
        Some(c) if c.in_scene => 0x805B_0007, // SCE_GXM_ERROR_WITHIN_SCENE
        Some(c) => {
            c.in_scene = true;
            c.scenes += 1;
            0
        }
    }
}

/// The renderer frontend: the end of the context's scene.
pub(crate) fn end_scene_on(handle: u32) -> u32 {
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
    }
    code
}

/// The renderer frontend: a draw with the context's current state.
pub(crate) fn draw_with(
    mem: &GuestMemory,
    handle: u32,
    primitive: u32,
    index_format: u32,
    indices: u32,
    index_count: u32,
) -> u32 {
    let mut code = 0;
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
                Some(call)
            }
            None => {
                code = SCE_GXM_ERROR_INVALID_POINTER;
                None
            }
        }
    };
    if let Some(call) = call {
        crate::capture::draw(mem, call);
    }
    code
}

/// The renderer frontend for the native engine layer (`divax_native::gfx`).
pub(crate) static FRONTEND: divax_native::gfx::Frontend = divax_native::gfx::Frontend {
    set_program,
    present,
    register_program,
    program_from_id,
    create_vertex_program,
    create_fragment_program,
    add_ref_program,
    set_texture_sampler,
    init_texture,
    reserve_uniforms,
    write_uniforms_f,
    set_vertex_stream: |ctx, index, data| {
        crate::capture::with_state(ctx, |s| {
            s.set_vertex_stream(index, data);
        })
    },
    set_texture: |mem, ctx, index, texture| {
        let t = read_texture(mem, texture);
        crate::capture::with_state(ctx, |s| {
            s.set_texture(index, t);
        })
    },
    set_polygon_mode: |ctx, mode| crate::capture::with_state(ctx, |s| s.state.polygon_mode = mode),
    set_cull_mode: |ctx, mode| crate::capture::with_state(ctx, |s| s.state.cull_mode = mode),
    set_depth_func: |ctx, func| crate::capture::with_state(ctx, |s| s.state.depth_func = func),
    set_depth_write: |ctx, on| crate::capture::with_state(ctx, |s| s.state.depth_write = on),
    set_viewport: |ctx, offset, scale| {
        crate::capture::with_state(ctx, |s| {
            s.state.viewport = divax_engine::stream::Viewport {
                enabled: true,
                offset,
                scale,
            };
        })
    },
    set_region_clip: |ctx, mode, rect| {
        crate::capture::with_state(ctx, |s| s.state.region_clip = (mode, rect))
    },
    draw: draw_with,
    begin_scene: begin_scene_at,
    end_scene: end_scene_on,
    invalidate_range: crate::capture::invalidate_range,
    setup: divax_native::gfx::Setup {
        initialize: initialize_with,
        create_context: create_context_with,
        map_memory: map_memory_at,
        unmap_memory: unmap_memory_at,
        map_usse: map_usse_at,
        render_target_mem_size,
        create_render_target: create_render_target_with,
        color_surface_init: color_surface_init_with,
        depth_stencil_surface_init: depth_stencil_surface_init_with,
        sync_object_create: sync_object_create_at,
        shader_patcher_create: shader_patcher_create_with,
        destroy: destroy_object,
        terminate: terminate_driver,
        render_target_driver_block,
        shader_patcher_destroy: shader_patcher_destroy_with,
        release_program: release_program_with,
        unregister_program: unregister_program_with,
        display_finish,
        set_two_sided: |ctx, on| crate::capture::with_state(ctx, |s| s.state.two_sided = on),
    },
};

// ---- textures ------------------------------------------------------------------------------

/// The 16-byte `SceGxmTexture` is opaque to the game; this layer keeps: format, data address,
/// width | height << 16, and a word of type (bits 0..3, `SceGxmTextureType >> 29`), min (4..5),
/// mag (6..7) and mip (8) filters, U (9..11) and V (12..14) address modes, mip count (15..18),
/// and for linear strided textures the stride / 4 (19..31).
pub(crate) const TEX_FORMAT: u32 = 0;
pub(crate) const TEX_DATA: u32 = 4;
pub(crate) const TEX_SIZE: u32 = 8;
pub(crate) const TEX_BITS: u32 = 12;

/// The renderer frontend: describe a texture object. `kind` is the `SceGxmTextureType`; `extra`
/// is the mip count, or the byte stride for linear strided textures. Returns GXM's result code.
#[allow(clippy::too_many_arguments)]
pub(crate) fn init_texture(
    mem: &mut GuestMemory,
    texture: u32,
    kind: u32,
    data: u32,
    format: u32,
    width: u32,
    height: u32,
    extra: u32,
) -> u32 {
    let kind = kind >> 29;
    if texture == 0 {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return SCE_GXM_ERROR_INVALID_VALUE;
    }
    let mut bits = kind & 0xF;
    if kind == TEXTURE_LINEAR_STRIDED {
        bits |= (extra / 4) << 15;
    } else {
        bits |= (extra.min(15)) << 15;
    }
    for (i, word) in [format, data, width | (height << 16), bits]
        .into_iter()
        .enumerate()
    {
        if mem.write_u32(texture + 4 * i as u32, word).is_none() {
            return SCE_GXM_ERROR_INVALID_POINTER;
        }
    }
    0
}

pub(crate) const TEXTURE_LINEAR_STRIDED: u32 = 6;

fn put_texture_bits(mem: &mut GuestMemory, texture: u32, shift: u32, width: u32, value: u32) {
    let mask = ((1 << width) - 1) << shift;
    let bits = mem.read_u32(texture + TEX_BITS).unwrap_or(0);
    let _ = mem.write_u32(
        texture + TEX_BITS,
        (bits & !mask) | ((value << shift) & mask),
    );
}

/// The renderer frontend: one sampler setting of a texture object. The LOD bias is not modelled
/// (as `sceGxmTextureSetLodBias` here).
pub(crate) fn set_texture_sampler(
    mem: &mut GuestMemory,
    texture: u32,
    sampler: divax_native::gfx::Sampler,
    value: u32,
) {
    use divax_native::gfx::Sampler;
    let (shift, width) = match sampler {
        Sampler::MinFilter => (4, 2),
        Sampler::MagFilter => (6, 2),
        Sampler::MipFilter => (8, 1),
        Sampler::UAddress => (9, 3),
        Sampler::VAddress => (12, 3),
        Sampler::LodBias => return,
    };
    if texture != 0 {
        let value = if matches!(sampler, Sampler::MipFilter) {
            u32::from(value != 0)
        } else {
            value
        };
        put_texture_bits(mem, texture, shift, width, value);
    }
}

/// A texture object as the draw stream describes it.
pub(crate) fn read_texture(mem: &GuestMemory, texture: u32) -> divax_engine::stream::Texture {
    let w = |o: u32| mem.read_u32(texture + o).unwrap_or(0);
    let (size, bits) = (w(TEX_SIZE), w(TEX_BITS));
    let kind = bits & 0xF;
    divax_engine::stream::Texture {
        format: w(TEX_FORMAT),
        texture_type: kind,
        data: w(TEX_DATA),
        width: size & 0xFFFF,
        height: size >> 16,
        stride: if kind == TEXTURE_LINEAR_STRIDED {
            (bits >> 15) * 4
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

// ---- display queue ---------------------------------------------------------------------------

/// The renderer frontend: queue the frame for display (see [`display_queue_add_entry`]).
pub(crate) fn present(mem: &mut GuestMemory, old: u32, new: u32, data: u32) -> u32 {
    let Some(params) = gxm().params else {
        return SCE_GXM_ERROR_UNINITIALIZED;
    };
    if params.display_queue_callback == 0 {
        return SCE_GXM_ERROR_UNINITIALIZED;
    }
    if old == 0 || new == 0 || (data == 0 && params.display_queue_callback_data_size != 0) {
        return SCE_GXM_ERROR_INVALID_POINTER;
    }
    // Wait for a free slot, as the firmware does.
    let max_pending = params.display_queue_max_pending.max(1);
    wait_display("GXM display queue slot", |g| g.display_pending < max_pending);
    let size = params.display_queue_callback_data_size;
    {
        let index = {
            let g = gxm();
            g.frames_queued + u64::from(g.display_pending)
        };
        let shown = if data != 0 {
            mem.read_u32(data).unwrap_or(0)
        } else {
            0
        };
        crate::capture::end_frame(index, shown);
    }
    let slot_count = (max_pending as usize + 1).max(2);
    let need_bytes = size.max(4);
    let slot_index = {
        let mut g = gxm();
        if g.display_slots.len() < slot_count || g.display_slot_size < need_bytes {
            let new_size = g.display_slot_size.max(need_bytes);
            g.display_slots = (0..slot_count).map(|_| driver_alloc(new_size)).collect();
            g.display_slot_size = new_size;
        }
        let idx = ((g.frames_queued + u64::from(g.display_pending)) as usize) % g.display_slots.len();
        (g.display_slots[idx], idx)
    };
    let copy = slot_index.0;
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
    drop(g);
    crate::devices::align_movie_frame();
    0
}

/// Called by the display queue thread after a callback returns.
pub(crate) fn display_entry_done() {
    let mut g = gxm();
    g.display_pending = g.display_pending.saturating_sub(1);
    g.frames_queued += 1;
    display_shown().notify_all();
    if g.frames_queued == 1 {
        eprintln!("[gxm] the first frame passed the display queue");
    }
}

/// Wait until every queued frame is on screen.
pub(crate) fn display_finish() {
    wait_display("GXM display finish", |g| g.display_pending == 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_texture_keeps_mips_or_stride() {
        let mut mem = GuestMemory::new(0x1000).unwrap();
        assert_eq!(init_texture(&mut mem, 0x100, 0, 0x8000, 7, 256, 128, 9), 0);
        let t = read_texture(&mem, 0x100);
        assert_eq!((t.format, t.data, t.width, t.height), (7, 0x8000, 256, 128));
        assert_eq!((t.texture_type, t.mip_count), (0, 9));
        assert_eq!(
            init_texture(&mut mem, 0x100, 0xc000_0000, 0x8000, 7, 100, 4, 512),
            0
        );
        let t = read_texture(&mem, 0x100);
        assert_eq!(
            (t.texture_type, t.stride, t.mip_count),
            (TEXTURE_LINEAR_STRIDED, 512, 1)
        );
        assert_eq!(
            init_texture(&mut mem, 0x100, 0, 0x8000, 7, 0, 4, 1),
            SCE_GXM_ERROR_INVALID_VALUE
        );
        assert_eq!(
            init_texture(&mut mem, 0, 0, 0x8000, 7, 4, 4, 1),
            SCE_GXM_ERROR_INVALID_POINTER
        );
        // Wide linear-strided texture (e.g. 4096px F16X4 = 32768-byte stride) does not overflow.
        assert_eq!(
            init_texture(&mut mem, 0x100, 0xc000_0000, 0x8000, 7, 4096, 4, 32768),
            0
        );
        assert_eq!(read_texture(&mem, 0x100).stride, 32768);
        // MipFilter normalizes Vita SCE_GXM_TEXTURE_MIP_FILTER_ENABLED (0x200) to 1.
        assert_eq!(init_texture(&mut mem, 0x100, 0, 0x8000, 7, 64, 64, 4), 0);
        set_texture_sampler(&mut mem, 0x100, divax_native::gfx::Sampler::MipFilter, 0x200);
        assert_eq!(read_texture(&mem, 0x100).mip_filter, 1);
    }

    #[test]
    fn depth_stencil_init_preserves_format_and_tiled_flag() {
        let mut mem = GuestMemory::new(0x1000).unwrap();
        let format = 0x0002_2000u32;
        let tiled = 0x0001_1000u32;
        assert_eq!(
            depth_stencil_surface_init_with(&mut mem, 0x200, [format, tiled, 64, 0x1000, 0x2000]),
            0
        );
        let (_, depth) = surfaces(&mem, 0, 0x200);
        let depth = depth.unwrap();
        assert_eq!(depth.format, format);
        assert_eq!(depth.surface_type, tiled);
        assert_eq!(depth.stride_samples, 64);
    }

    #[test]
    fn fragment_program_key_distinguishes_null_blend_from_zero_word_blend() {
        let common = [0u32.to_le_bytes(), 0u32.to_le_bytes(), 0x4000u32.to_le_bytes()].concat();
        let key_no_blend = hash_bytes(&common, 1u64 << 40);
        let key_zero_blend = hash_bytes(&common, (1u64 << 32) | (1u64 << 40));
        assert_ne!(key_no_blend, key_zero_blend);
    }
}
