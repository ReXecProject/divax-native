//! The engine's graphics device, native: the per-draw path of its GXM wrapper (`0x81362eca–
//! 0x813770ce`). Shader and uniform binding, mesh draws, texture binding, polygon mode and scenes
//! go straight to the renderer's frontend ([`Frontend`], installed by the boot layer), not
//! through `sceGxm*` imports, their calling convention or their error handling.
//!
//! The engine keeps one device object (`DEVICE`, GXM context at `+0x3c`). Its shaders hold
//! program variants and a table of uniforms to upload. Its meshes hold a vertex stream, a
//! primitive, indices, and optional callbacks around the draw.

use crate::guest::{call, r32, stack_arg, w32, with_frame};
use divax_rt::{Cpu, GuestMemory, exec::GuestFn};
use std::sync::OnceLock;

/// A texture's sampler settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sampler {
    MinFilter,
    MagFilter,
    MipFilter,
    UAddress,
    VAddress,
    LodBias,
}

/// The renderer's frontend: what a draw is made of.
pub struct Frontend {
    /// Register a GXP program with a shader patcher; its id goes to `out`.
    pub register_program:
        fn(&mut Cpu, &mut GuestMemory, patcher: u32, program: u32, out: u32) -> u32,
    /// The program a patcher id stands for.
    pub program_from_id: fn(id: u32) -> u32,
    /// A vertex program for `[attributes, attribute count, streams, stream count]`.
    pub create_vertex_program:
        fn(&mut Cpu, &mut GuestMemory, patcher: u32, id: u32, [u32; 4], out: u32) -> u32,
    /// A fragment program for `[output format, multisample mode, blend info, vertex program]`.
    pub create_fragment_program:
        fn(&mut Cpu, &mut GuestMemory, patcher: u32, id: u32, [u32; 4], out: u32) -> u32,
    /// One more reference to a patched program.
    pub add_ref_program: fn(program: u32) -> u32,
    /// The program a context's next draws use (`fragment` or vertex).
    pub set_program: fn(ctx: u32, fragment: bool, program: u32) -> u32,
    /// Space for the current program's default uniforms, consumed by the next draw (0: none).
    pub reserve_uniforms: fn(&GuestMemory, ctx: u32, fragment: bool) -> Result<u32, u32>,
    /// `count` floats from `data` into a uniform buffer, laid out as the parameter says.
    pub write_uniforms_f: fn(
        &mut GuestMemory,
        buffer: u32,
        parameter: u32,
        offset: u32,
        count: u32,
        data: u32,
    ) -> u32,
    pub set_vertex_stream: fn(ctx: u32, index: u32, data: u32),
    /// A `SceGxmTexture` at `texture` bound to a fragment sampler.
    pub set_texture: fn(&GuestMemory, ctx: u32, index: u32, texture: u32),
    pub set_polygon_mode: fn(ctx: u32, mode: u32),
    /// Queue a finished frame for display: the previous and new sync objects and the display
    /// callback's data. Returns the system's result code.
    pub present: fn(m: &mut GuestMemory, old: u32, new: u32, data: u32) -> u32,
    /// One sampler setting of a texture object (GXM's values).
    pub set_texture_sampler: fn(m: &mut GuestMemory, texture: u32, sampler: Sampler, value: u32),
    /// Describe a texture object: `(texture, SceGxmTextureType, data, format, width, height,
    /// mip count or byte stride)`. Returns GXM's result code.
    #[allow(clippy::type_complexity)]
    pub init_texture: fn(&mut GuestMemory, u32, u32, u32, u32, u32, u32, u32) -> u32,
    pub set_cull_mode: fn(ctx: u32, mode: u32),
    pub set_depth_func: fn(ctx: u32, func: u32),
    pub set_depth_write: fn(ctx: u32, enabled: bool),
    /// Offset and scale of x, y, z.
    pub set_viewport: fn(ctx: u32, offset: [f32; 3], scale: [f32; 3]),
    /// Mode and inclusive rectangle `[x0, y0, x1, y1]`.
    pub set_region_clip: fn(ctx: u32, mode: u32, rect: [u32; 4]),
    pub draw:
        fn(&GuestMemory, ctx: u32, primitive: u32, format: u32, indices: u32, count: u32) -> u32,
    /// A scene on the color and depth surfaces described at these addresses (0: none).
    pub begin_scene: fn(&GuestMemory, ctx: u32, color: u32, depth: u32) -> u32,
    pub end_scene: fn(ctx: u32) -> u32,
    /// Remove any cached texture/version snapshots covering `[address, address + size)`.
    pub invalidate_range: fn(address: u32, size: u32),
    /// GXM's set-up calls (driver, contexts, memory, surfaces, sync objects, patchers).
    pub setup: Setup,
}

/// GXM set-up, as the engine's links to the system call it; each returns GXM's result code.
pub struct Setup {
    /// `SceGxmInitializeParams` at the address.
    pub initialize: fn(&mut GuestMemory, params: u32) -> u32,
    /// `SceGxmContextParams` in, the context handle to `out`.
    pub create_context: fn(&mut GuestMemory, params: u32, out: u32) -> u32,
    pub map_memory: fn(base: u32, size: u32) -> u32,
    pub unmap_memory: fn(base: u32) -> u32,
    /// Vertex or `fragment` USSE memory; its USSE offset to `offset`.
    pub map_usse: fn(&mut GuestMemory, fragment: bool, base: u32, size: u32, offset: u32) -> u32,
    /// `SceGxmRenderTargetParams` in, the driver memory size to `out`.
    pub render_target_mem_size: fn(&mut GuestMemory, params: u32, out: u32) -> u32,
    pub create_render_target: fn(&mut GuestMemory, params: u32, out: u32) -> u32,
    /// `(surface, [format, type, scale, output register size, width, height, stride, data])`.
    pub color_surface_init: fn(&mut GuestMemory, surface: u32, [u32; 8]) -> u32,
    /// `(surface, [format, type, stride, depth data, stencil data])`.
    pub depth_stencil_surface_init: fn(&mut GuestMemory, surface: u32, [u32; 5]) -> u32,
    pub sync_object_create: fn(&mut GuestMemory, out: u32) -> u32,
    /// `SceGxmShaderPatcherParams` in, the patcher to `out` (its host allocator is guest code).
    pub shader_patcher_create: fn(&mut Cpu, &mut GuestMemory, params: u32, out: u32) -> u32,
    pub set_two_sided: fn(ctx: u32, enabled: bool),
    /// Release an object by handle.
    pub destroy: fn(Object, handle: u32) -> u32,
    pub terminate: fn() -> u32,
    /// A render target's driver memory block to `out`.
    pub render_target_driver_block: fn(&mut GuestMemory, target: u32, out: u32) -> u32,
    pub shader_patcher_destroy: fn(&mut Cpu, &mut GuestMemory, patcher: u32) -> u32,
    /// One reference less to a patched program; freed through the patcher at none.
    pub release_program: fn(&mut Cpu, &mut GuestMemory, patcher: u32, program: u32) -> u32,
    /// Unregister a program from a patcher by id.
    pub unregister_program: fn(&mut Cpu, &mut GuestMemory, patcher: u32, id: u32) -> u32,
    /// Wait until every queued frame is on screen.
    pub display_finish: fn(),
}

/// The GXM objects released by handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Object {
    Context,
    RenderTarget,
    SyncObject,
    VertexUsse,
    FragmentUsse,
}

static FRONTEND: OnceLock<&'static Frontend> = OnceLock::new();

/// Called once by the boot layer, before the game runs.
pub fn install(frontend: &'static Frontend) {
    let _ = FRONTEND.set(frontend);
}

pub(crate) fn fe() -> &'static Frontend {
    FRONTEND
        .get()
        .expect("divax_native::gfx: the renderer frontend is not installed")
}

pub(crate) fn try_fe() -> Option<&'static Frontend> {
    FRONTEND.get().copied()
}

/// The engine's graphics device and its fields.
const DEVICE: u32 = 0x8153_a538;
const DEVICE_DIVAF: u32 = 0x8198_56b8;
const DEVICE_DIVAF2: u32 = 0x81d1_e2a8;
const D_DIRTY_X: u32 = 0x3_047c;
const D_DIRTY_F: u32 = 0x3_05ec;
const D_DIRTY_F2: u32 = 0x3_0a94;
static ACTIVE_DEVICE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(DEVICE);
static ACTIVE_D_DIRTY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(D_DIRTY_X);

/// Select the guest `DEVICE` and `D_DIRTY` offsets for the active title.
/// Across all three titles: `DEPTH = DEVICE + D_DIRTY - 0x7c` and
/// `POLYGON = DEVICE + D_DIRTY + 0x580`.
pub fn set_title(title_id: &str) {
    let (addr, dirty) = match title_id {
        "PCSB00419" => (DEVICE_DIVAF, D_DIRTY_F),
        "PCSB00554" => (DEVICE_DIVAF2, D_DIRTY_F2),
        _ => (DEVICE, D_DIRTY_X),
    };
    ACTIVE_DEVICE.store(addr, std::sync::atomic::Ordering::Relaxed);
    ACTIVE_D_DIRTY.store(dirty, std::sync::atomic::Ordering::Relaxed);
}

#[inline]
fn device_addr() -> u32 {
    ACTIVE_DEVICE.load(std::sync::atomic::Ordering::Relaxed)
}

#[inline]
fn dirty_offset() -> u32 {
    ACTIVE_D_DIRTY.load(std::sync::atomic::Ordering::Relaxed)
}

#[inline]
fn depth_addr() -> u32 {
    device_addr() + dirty_offset() - 0x7c
}

#[inline]
fn polygon_addr() -> u32 {
    device_addr() + dirty_offset() + 0x580
}
const D_CONTEXT: u32 = 0x3c;
const D_TARGET_INDEX: u32 = 0x140;
const D_TARGET_STRIDE: u32 = 0x4c;
const D_TARGET_COLOR: u32 = 0x64;
const D_FRAGMENT_VARIANT: u32 = 0x3_0400;
const D_BONES: u32 = 0x3_046c;
const D_TEXTURES: u32 = 0x12_11ac;
const D_ATTRIBUTES: u32 = 0xc48;
const D_INDEX_BASE: u32 = 0x2_cb70;
const D_SKINNING: u32 = 0x2_cb84;
// Engine helpers the draw path still calls as guest code.
const HAS_FEATURE: u32 = 0x8136_a284;
const INDEX_FORMAT: u32 = 0x8136_be40;
const PRIMITIVE: u32 = 0x8136_be08;
const ATTRIBUTE: u32 = 0x8136_b924;
const TARGET_BEGIN: u32 = 0x8137_0070;
const TARGET_END: u32 = 0x8137_0082;

fn context(m: &GuestMemory) -> u32 {
    r32(m, device_addr() + D_CONTEXT)
}

/// The engine's polygon modes (GL's `GL_POINT`, `GL_LINE`, `GL_FILL` as 0x18c..0x18e in its own
/// numbering) as GXM's front polygon modes.
fn polygon_mode(mode: u32) -> u32 {
    match mode {
        0x18c => 0x1_8000,
        0x18d => 0x2_8000,
        _ => 0,
    }
}

/// Upload a shader's uniform table into a reserved buffer: each entry is a destination
/// (parameter or byte offset), a source offset, and flags (bit 28: convert floats for the
/// parameter; bits 29..31 = 1, vertex only: bone matrices, as many as the device has).
fn upload(m: &mut GuestMemory, entries: u32, count: u32, uniforms: u32, buffer: u32, vertex: bool) {
    // Snapshot the entry table once (one bounds check for the whole table,
    // then local reads): per draw this runs hundreds of times, and three
    // checked guest reads per entry dominated its cost. The bone limit is
    // read once, not per bone entry.
    let total = count.saturating_mul(12);
    let mut stack = [0u8; 768];
    let heap: Vec<u8>;
    let table: &[u8] = if total as usize <= stack.len() {
        match m.slice(entries, total) {
            Some(s) => {
                stack[..s.len()].copy_from_slice(s);
                &stack[..s.len()]
            }
            None => return,
        }
    } else {
        match m.slice(entries, total) {
            Some(s) => {
                heap = s.to_vec();
                &heap
            }
            None => return,
        }
    };
    let bone_limit = if vertex {
        r32(m, DEVICE + D_BONES).wrapping_mul(48).wrapping_add(0x180)
    } else {
        0
    };
    for i in 0..count as usize {
        let e = &table[i * 12..i * 12 + 12];
        let destination = u32::from_le_bytes(e[0..4].try_into().expect("entry word"));
        let source = u32::from_le_bytes(e[4..8].try_into().expect("entry word"));
        let flags = u32::from_le_bytes(e[8..12].try_into().expect("entry word"));
        let size = flags & 0x0fff_ffff;
        if vertex && flags >> 29 == 1 {
            let _ = m.copy_within(
                uniforms.wrapping_add(source),
                buffer.wrapping_add(destination),
                size.min(bone_limit),
            );
        } else if flags & 0x1000_0000 != 0 {
            (fe().write_uniforms_f)(
                m,
                buffer,
                destination,
                0,
                size,
                uniforms.wrapping_add(source.wrapping_mul(4)),
            );
        } else {
            let _ = m.copy_within(
                uniforms.wrapping_add(source),
                buffer.wrapping_add(destination),
                size,
            );
        }
    }
}

/// `Shader::bindFragment(this, context, uniforms)` (`0x8136436a`): the program variant the
/// device's blend state picks, and its uniforms.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8136436a(c: &mut Cpu, m: &mut GuestMemory) {
    let (shader, ctx, uniforms) = (c.r[0], c.r[1], c.r[2]);
    let state = DEVICE + D_FRAGMENT_VARIANT;
    let mut variant = 0;
    if m.read_u8(state + 0xa4).unwrap_or(0) != 0 {
        let (a, b) = (r32(m, state + 0xa8), r32(m, state + 0xb0));
        variant = match (a, b) {
            (0x1f, 0x20) => 1,
            (0x1f, 0x1e) => 2,
            (0x1f, 1) => 3,
            (1, 0x20) => 4,
            (1, 1) => 5,
            (0x1d, 1) => 7,
            (0x23, 0) => 8,
            _ => 0,
        };
    }
    let program = r32(m, shader + 8 + 4 * variant);
    (fe().set_program)(ctx, true, program);
    let count = r32(m, shader + 0x1ac);
    if program == 0 || count == 0 || uniforms == 0 {
        return;
    }
    let buffer = (fe().reserve_uniforms)(m, ctx, true).unwrap_or(0);
    if buffer != 0 {
        upload(m, shader + 0x2c, count, uniforms, buffer, false);
    }
}

/// `Shader::bindVertex(this, context, uniforms)` (`0x8136448c`): the skinned variant when the
/// device has skinning on, and its uniforms.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8136448c(c: &mut Cpu, m: &mut GuestMemory) {
    let (shader, ctx, uniforms) = (c.r[0], c.r[1], c.r[2]);
    let skinned = call(c, m, HAS_FEATURE, &[DEVICE + D_SKINNING, 0xf]) != 0;
    let program = r32(m, shader + 8 + 4 * u32::from(skinned));
    (fe().set_program)(ctx, false, program);
    let count = r32(m, shader + 0x190);
    if count == 0 || uniforms == 0 {
        return;
    }
    let buffer = (fe().reserve_uniforms)(m, ctx, false).unwrap_or(0);
    if buffer != 0 {
        upload(m, shader + 0x10, count, uniforms, buffer, true);
    }
}

/// `Mesh::draw(this, context, indices)` (`0x813667d6`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_813667d6(c: &mut Cpu, m: &mut GuestMemory) {
    let (mesh, ctx, indices) = (c.r[0], c.r[1], c.r[2]);
    (fe().set_vertex_stream)(ctx, 0, r32(m, mesh + 4));
    (fe().draw)(
        m,
        ctx,
        r32(m, mesh + 0x10),
        0,
        r32(m, indices + 4),
        r32(m, indices + 8),
    );
}

/// `DrawCommand::draw(this, device)` (`0x81367310`): stream, primitive, indices, and callbacks
/// before and after; points are drawn as points.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81367310(c: &mut Cpu, m: &mut GuestMemory) {
    let (command, device) = (c.r[0], c.r[1]);
    if r32(m, command) == 0 || r32(m, command + 0x10) == 0 {
        return;
    }
    let before = r32(m, command + 4);
    if before != 0 {
        call(
            c,
            m,
            before,
            &[r32(m, command + 0x10), device, r32(m, command), before],
        );
    }
    let ctx = r32(m, device + D_CONTEXT);
    let primitive = r32(m, command + 0xc);
    (fe().set_vertex_stream)(ctx, 0, r32(m, command));
    (fe().set_polygon_mode)(ctx, if primitive == 0x400_0000 { 0x8000 } else { 0 });
    (fe().draw)(
        m,
        ctx,
        primitive,
        0,
        r32(m, command + 0x10),
        r32(m, command + 0x14),
    );
    let after = r32(m, command + 8);
    if after != 0 {
        call(c, m, after, &[0, device, 0, after]);
    }
    (fe().set_polygon_mode)(ctx, 0);
}

/// `drawElements(_, mode, count, type, offset)` (`0x81369e0a`): GL-style, from the device's
/// bound position (and second) attribute and index buffers.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81369e0a(c: &mut Cpu, m: &mut GuestMemory) {
    let (mode, count, kind) = (c.r[1], c.r[2], c.r[3]);
    let offset = stack_arg(c, m, 0);
    if count as i32 <= 0 {
        return;
    }
    let (format, primitive, failed) = with_frame(c, 0x10, |c, frame| {
        call(c, m, INDEX_FORMAT, &[frame, kind]);
        let format = r32(m, frame);
        let _ = m.write_u8(frame + 8, 0);
        let primitive = call(c, m, PRIMITIVE, &[mode, frame + 8]);
        (format, primitive, m.read_u8(frame + 8).unwrap_or(0) != 0)
    });
    if failed {
        return;
    }
    let attributes = DEVICE + D_ATTRIBUTES;
    let position = call(c, m, ATTRIBUTE, &[attributes, 0x2a9]);
    let elements = call(c, m, ATTRIBUTE, &[attributes, 0x2aa]);
    let second = call(c, m, ATTRIBUTE, &[attributes, 0x9bd]);
    if position == 0 {
        return;
    }
    let ctx = context(m);
    (fe().set_vertex_stream)(ctx, 0, r32(m, position + 0xc));
    let stream = if second != 0 { second } else { position };
    (fe().set_vertex_stream)(ctx, 1, r32(m, stream + 0xc));
    if elements != 0 {
        let base = r32(m, DEVICE + D_INDEX_BASE);
        let start = if base != 0 {
            r32(m, base + 0x10)
        } else {
            u32::MAX
        };
        let indices = r32(m, elements + 0xc).wrapping_add(start.wrapping_add(offset));
        (fe().draw)(m, ctx, primitive, format, indices, count);
    }
}

/// `Device::bindTextures()` (`0x813676bc`): every bound, loaded texture of the 16 units.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_813676bc(_: &mut Cpu, m: &mut GuestMemory) {
    let ctx = context(m);
    for unit in 0..16 {
        let texture = r32(m, DEVICE + D_TEXTURES + 4 * unit);
        if texture != 0 && r32(m, texture) & 2 != 0 && r32(m, texture + 0x30) != 0 {
            (fe().set_texture)(m, ctx, unit, texture + 8);
        }
    }
}

/// `State::setPolygonMode(this, face, mode)` (`0x81362eca`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81362eca(c: &mut Cpu, m: &mut GuestMemory) {
    let (state, mode) = (c.r[0], c.r[2]);
    w32(m, state + 0x584, mode);
    let dirty = r32(m, state + 4) | 8;
    w32(m, state + 4, dirty);
    (fe().set_polygon_mode)(context(m), polygon_mode(mode));
}

/// `glPolygonMode(face, mode)` on the device's own state (`0x81362f0e`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81362f0e(c: &mut Cpu, m: &mut GuestMemory) {
    set_polygon(m, c.r[1]);
}

fn set_polygon(m: &mut GuestMemory, mode: u32) {
    w32(m, polygon_addr(), mode);
    let dirty_at = device_addr() + dirty_offset();
    let dirty = r32(m, dirty_at) | 8;
    w32(m, dirty_at, dirty);
    (fe().set_polygon_mode)(context(m), polygon_mode(mode));
}

/// `Device::beginScene(flags)` (`0x81366948`): on the current display buffer, no depth.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81366948(_: &mut Cpu, m: &mut GuestMemory) {
    let current = r32(m, DEVICE + D_TARGET_INDEX);
    let color = DEVICE + D_TARGET_STRIDE * current + D_TARGET_COLOR;
    (fe().begin_scene)(m, context(m), color, 0);
    set_polygon(m, 0x18e);
}

/// `Device::endScene()` (`0x8136698a`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8136698a(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (fe().end_scene)(context(m));
}

/// `RenderTarget::begin(this, layer)` (`0x81377078`): its color and depth surfaces, if it has
/// them; false for a layer it does not have.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81377078(c: &mut Cpu, m: &mut GuestMemory) {
    let (target, layer) = (c.r[0], c.r[1]);
    if (layer as i32) < 0 || layer as i32 > r32(m, target + 0x14) as i32 {
        c.r[0] = 0;
        return;
    }
    call(c, m, TARGET_BEGIN, &[target]);
    let color = if r32(m, target + 0xc) != 0 {
        target + 0x2c
    } else {
        0
    };
    let depth = if r32(m, target + 0x10) != 0 {
        target + 0x5c
    } else {
        0
    };
    (fe().begin_scene)(m, context(m), color, depth);
    c.r[0] = 1;
}

/// `RenderTarget::end(this)` (`0x813770ce`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_813770ce(c: &mut Cpu, m: &mut GuestMemory) {
    let target = c.r[0];
    (fe().end_scene)(context(m));
    call(c, m, TARGET_END, &[target]);
}

// ---- render state ----------------------------------------------------------------------------

/// The device's own state block (`DEVICE + 0x30478`): dirty flags at `+4`, then GL-style state.
const STATE: u32 = DEVICE + 0x3_0478;
const S_DIRTY: u32 = 0x4;
const S_CULL_ON: u32 = 0x58c;
const S_CULL_FACE: u32 = 0x590;
const S_DEPTH_WRITE: u32 = 0x79;
const S_VIEW: u32 = 0x5d4;
const S_NEAR: u32 = 0x5e4;
const S_FAR: u32 = 0x5e8;
const S_X_SCALE: u32 = 0x5ec;
const S_Y_SCALE: u32 = 0x5f0;
const S_Z_SCALE: u32 = 0x5f4;
const S_X_OFFSET: u32 = 0x5fc;
const S_Y_OFFSET: u32 = 0x600;
const S_Z_OFFSET: u32 = 0x604;
const S_FLIP: u32 = 0x60c;

fn rf(m: &GuestMemory, a: u32) -> f32 {
    f32::from_bits(r32(m, a))
}
fn wf(m: &mut GuestMemory, a: u32, v: f32) {
    w32(m, a, v.to_bits());
}
fn mark(m: &mut GuestMemory, flags: u32, bits: u32) {
    let v = r32(m, flags) | bits;
    w32(m, flags, v);
}

/// Culling as GXM has it: off when the engine's culling is off, else by the face it culls
/// (0x2a: front → 2, 0x2b: back → 1); other faces leave it as it was.
fn cull(m: &GuestMemory, enabled: bool, face: u32) {
    let mode = match (enabled, face) {
        (false, _) => 0,
        (true, 0x2a) => 2,
        (true, 0x2b) => 1,
        _ => return,
    };
    (fe().set_cull_mode)(context(m), mode);
}

/// `State::setCullFace(this, face)` (`0x81362dec`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81362dec(c: &mut Cpu, m: &mut GuestMemory) {
    let (state, face) = (c.r[0], c.r[1]);
    mark(m, state + S_DIRTY, 8);
    w32(m, state + S_CULL_FACE, face);
    cull(m, m.read_u8(state + S_CULL_ON).unwrap_or(0) != 0, face);
}

/// `glCullFace(face)` on the device's state (`0x81362e34`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81362e34(c: &mut Cpu, m: &mut GuestMemory) {
    let face = c.r[0];
    mark(m, STATE + S_DIRTY, 8);
    w32(m, STATE + S_CULL_FACE, face);
    cull(m, m.read_u8(STATE + S_CULL_ON).unwrap_or(0) != 0, face);
}

/// GXM's depth function for the engine's 0x15..0x1b (never … always, GL's order); always when
/// depth testing is off.
fn depth_func(m: &GuestMemory, testing: bool, func: u32) {
    let gxm = match func.wrapping_sub(0x15) {
        n @ 0..=6 if testing => n * 0x40_0000,
        _ => 0x1c0_0000,
    };
    (fe().set_depth_func)(context(m), gxm);
}

const S_DEPTH_FUNC: u32 = 0x68;
const S_DEPTH_TEST: u32 = 0x78;

/// `State::setDepthFunc(this, func)` (`0x81362a42`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81362a42(c: &mut Cpu, m: &mut GuestMemory) {
    let (state, func) = (c.r[0], c.r[1]);
    w32(m, state + S_DEPTH_FUNC, func);
    mark(m, state + S_DIRTY, 0x100);
    depth_func(m, m.read_u8(state + S_DEPTH_TEST).unwrap_or(0) != 0, func);
}

/// `glDepthFunc(func)` (`0x81362ab0`), on the device's state.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81362ab0(c: &mut Cpu, m: &mut GuestMemory) {
    let func = c.r[0];
    let depth = depth_addr();
    mark(m, depth + 0x7c, 0x100);
    w32(m, depth + 0xe0, func);
    depth_func(m, m.read_u8(depth + 0xf0).unwrap_or(0) != 0, func);
}

/// Where `State::setEnabled` keeps a capability's switch: the byte's offset in the state and the
/// dirty bits it sets. `None`: a capability the engine ignores.
fn capability(m: &GuestMemory, cap: u32) -> Option<(u32, u32)> {
    // The byte some capabilities share, at an offset the device keeps.
    let indirect = || (0x5bc + r32(m, device_addr() + 0x12_11f4), 0);
    Some(match cap {
        0x7a => (S_CULL_ON, 0x2008),
        0x7d => (0x524, 0x2040),
        0x84 => (0x52c, 0x2040),
        0x85 => (0x84, 0x2080),
        0x8d => (S_DEPTH_TEST, 0x2100),
        0x9c => (0x5d0, 0x3000),
        0xa6 => (0x20, 0x6000),
        0xa9 => (0x5d, 0x6000),
        0xac => (0x2c, 0x6000),
        0xaf => (0x5c, 0x6000),
        0xb4 => (0x5a4, 0x8_2000),
        0x11e | 0x202 | 0x246 | 0x39b => indirect(),
        0x127 => (0x594, 0x2008),
        // Clip planes, 0x74 bytes apart.
        0x1f0..=0x1f7 => (0xb4 + (cap - 0x1f0) * 0x74, 0x2040),
        0x318 => (0x55c, 0x2002),
        0x448 => (0x610, 0),
        0x48c => (0x611, 0),
        _ => return None,
    })
}

/// `State::setEnabled(this, cap, on)` (`0x813623be`): glEnable / glDisable. Culling and depth
/// testing reach GXM at once; the rest is picked up when the engine next flushes its state.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_813623be(c: &mut Cpu, m: &mut GuestMemory) {
    set_enabled(m, c.r[0], c.r[1], c.r[2] as u8);
}

fn set_enabled(m: &mut GuestMemory, state: u32, cap: u32, on: u8) {
    let Some((offset, dirty)) = capability(m, cap) else {
        return;
    };
    if dirty != 0 {
        mark(m, state + S_DIRTY, dirty);
    }
    let _ = m.write_u8(state.wrapping_add(offset), on);
    match cap {
        0x7a => cull(m, on != 0, r32(m, state + S_CULL_FACE)),
        0x8d => depth_func(m, on != 0, r32(m, state + S_DEPTH_FUNC)),
        _ => {}
    }
}

/// `State::setDepthMask(this, on)` (`0x81362b2e`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81362b2e(c: &mut Cpu, m: &mut GuestMemory) {
    let (state, on) = (c.r[0], c.r[1] as u8);
    let _ = m.write_u8(state + S_DEPTH_WRITE, on);
    mark(m, state + S_DIRTY, 0x100);
    (fe().set_depth_write)(context(m), on != 0);
}

/// `glDepthMask(on)` (`0x81362b6c`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81362b6c(c: &mut Cpu, m: &mut GuestMemory) {
    let on = c.r[0] as u8;
    let depth = depth_addr();
    mark(m, depth + 0x7c, 0x100);
    let _ = m.write_u8(depth + 0xf1, on);
    (fe().set_depth_write)(context(m), on != 0);
}

fn send_viewport(m: &GuestMemory, state: u32) {
    (fe().set_viewport)(
        context(m),
        [
            rf(m, state + S_X_OFFSET),
            rf(m, state + S_Y_OFFSET),
            rf(m, state + S_Z_OFFSET),
        ],
        [
            rf(m, state + S_X_SCALE),
            rf(m, state + S_Y_SCALE),
            rf(m, state + S_Z_SCALE),
        ],
    );
}

/// `State::setViewport(this, x, y, width, height)` (`0x81362fd0`): GL's window transform with the
/// state's depth range, y up unless flipped; the clip region is the same rectangle.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81362fd0(c: &mut Cpu, m: &mut GuestMemory) {
    let (state, x, y, width) = (c.r[0], c.r[1], c.r[2], c.r[3]);
    let height = stack_arg(c, m, 0);
    for (i, v) in [x, y, width, height].into_iter().enumerate() {
        w32(m, state + S_VIEW + 4 * i as u32, v);
    }
    mark(m, state + S_DIRTY, 0x800);
    let (near, far) = (rf(m, state + S_NEAR), rf(m, state + S_FAR));
    let half_height = height as i32 as f32 * 0.5;
    let y_scale = if m.read_u8(state + S_FLIP).unwrap_or(0) != 0 {
        half_height
    } else {
        -half_height
    };
    let x_scale = width as i32 as f32 * 0.5;
    wf(m, state + S_Y_SCALE, y_scale);
    wf(m, state + S_X_SCALE, x_scale);
    wf(m, state + S_Z_SCALE, (far - near) * 0.5);
    w32(m, state + 0x5f8, 0);
    wf(m, state + S_X_OFFSET, x_scale + x as i32 as f32);
    wf(m, state + S_Y_OFFSET, half_height + y as i32 as f32);
    w32(m, state + 0x608, 0);
    wf(m, state + S_Z_OFFSET, (far + near) * 0.5);
    send_viewport(m, state);
    let rect = [
        x,
        y,
        x.wrapping_add(width).wrapping_sub(1),
        y.wrapping_add(height).wrapping_sub(1),
    ];
    (fe().set_region_clip)(context(m), 0x8000_0000, rect);
}

/// `State::setDepthRange(this, apply, near, far)` (`0x81363106`, near and far in s0, s1): kept
/// clamped to 0..1; z's scale and offset from the values as given.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81363106(c: &mut Cpu, m: &mut GuestMemory) {
    let (state, apply) = (c.r[0], c.r[1] as u8 != 0);
    let (near, far) = (f32::from_bits(c.s(0)), f32::from_bits(c.s(1)));
    mark(m, state + S_DIRTY, 0x800);
    let clamp = |v: f32| v.clamp(0.0, 1.0);
    wf(m, state + S_NEAR, clamp(near));
    wf(m, state + S_FAR, clamp(far));
    wf(m, state + S_Z_SCALE, (far - near) * 0.5);
    wf(m, state + S_Z_OFFSET, (far + near) * 0.5);
    if apply {
        send_viewport(m, state);
    }
}

/// `State::setFlip(this, flip, apply)` (`0x81363c8a`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81363c8a(c: &mut Cpu, m: &mut GuestMemory) {
    let (state, flip, apply) = (c.r[0], c.r[1] as u8, c.r[2] as u8 != 0);
    mark(m, state + S_DIRTY, 0x800);
    if m.read_u8(state + S_FLIP).unwrap_or(0) == flip {
        return;
    }
    let _ = m.write_u8(state + S_FLIP, flip);
    if apply {
        send_viewport(m, state);
    }
    mark(m, state + S_DIRTY, 8);
}

// ---- full-screen pass, textures, presentation -------------------------------------------------

/// The device's full-screen quad: vertex stream `+0x1a4`, primitive `+0x1b0`, indices `+0x1b8`,
/// index count `+0x1bc`; its fragment program at `+0x1c0`; the clear colour it is given at
/// `+0x30484`, copied to `+0x528`.
const QUAD_BIND: u32 = 0x8136_66b0;

/// `Device::drawFullScreen()` (`0x81366800`): the quad with blending (0xac) and depth testing
/// (0x8d) off, filled.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81366800(c: &mut Cpu, m: &mut GuestMemory) {
    for i in 0..4 {
        w32(m, DEVICE + 0x528 + 4 * i, r32(m, DEVICE + 0x3_0484 + 4 * i));
    }
    set_enabled(m, STATE, 0xac, 0);
    set_enabled(m, STATE, 0x8d, 0);
    set_polygon(m, 0x18e);
    call(
        c,
        m,
        QUAD_BIND,
        &[DEVICE + 0x1c0, context(m), 0, DEVICE + 0x528],
    );
    let ctx = context(m);
    (fe().set_vertex_stream)(ctx, 0, r32(m, DEVICE + 0x1a4));
    let (primitive, indices, count) = (
        r32(m, DEVICE + 0x1b0),
        r32(m, DEVICE + 0x1b8),
        r32(m, DEVICE + 0x1bc),
    );
    (fe().draw)(m, ctx, primitive, 0, indices, count);
    set_enabled(m, STATE, 0x8d, 1);
    set_enabled(m, STATE, 0xac, 1);
}

/// GXM's filter for the engine's (GL's) nearest / linear; `None`: not one.
fn texture_filter(v: u32) -> Option<u32> {
    match v {
        0x1ab => Some(0),
        0x1ac => Some(1),
        _ => None,
    }
}

/// GXM's address mode for the engine's wrap modes; `None`: not one.
fn texture_wrap(v: u32) -> Option<u32> {
    match v {
        0x1b8 => Some(0),
        0x284 => Some(1),
        0x1b7 | 0x212 | 0x257 => Some(2),
        0x821 | 0x822 | 0xa13 => Some(3),
        _ => None,
    }
}

/// The LOD bias field: eighths of a level, offset by 31, clamped to 0..63.
fn lod_bias(bias: f32) -> u32 {
    ((bias * 8.0).round() + 31.0).clamp(0.0, 63.0) as i32 as u32
}

/// `Texture::setParameter(this, _, name, const void *value)` (`0x81367704`): the engine keeps
/// each setting and its GXM form, and the GXM texture at `+8` gets the sampler ones.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81367704(c: &mut Cpu, m: &mut GuestMemory) {
    let (texture, name, value) = (c.r[0], c.r[2], c.r[3]);
    let word = r32(m, value);
    let sampler = |m: &mut GuestMemory, kind: Sampler, gxm: Option<u32>, at: u32, raw_at: u32| {
        if let Some(gxm) = gxm {
            w32(m, texture + at, gxm);
            w32(m, texture + raw_at, word);
            (fe().set_texture_sampler)(m, texture + 8, kind, gxm);
        }
    };
    match name {
        0x142 => {
            for i in 0..4 {
                w32(m, texture + 0x60 + 4 * i, r32(m, value + 4 * i));
            }
        }
        0x1b1 => sampler(m, Sampler::MagFilter, texture_filter(word), 0x44, 0x84),
        0x1b2 => sampler(m, Sampler::MinFilter, texture_filter(word), 0x40, 0x80),
        0x1b3 => sampler(m, Sampler::UAddress, texture_wrap(word), 0x50, 0x8c),
        0x1b4 => sampler(m, Sampler::VAddress, texture_wrap(word), 0x54, 0x90),
        0x215 | 0x216 => {
            let at = if name == 0x215 { 0 } else { 2 };
            let _ = m.write_u16(texture + 0x3a + at, (word << 8) as u16);
            w32(m, texture + 0x78 + 2 * at, word);
        }
        0x286 => {
            w32(m, texture + 0x70, word);
            let bias = lod_bias(f32::from_bits(word));
            let _ = m.write_u8(texture + 0x38, bias as u8);
            (fe().set_texture_sampler)(m, texture + 8, Sampler::LodBias, bias);
        }
        0x28b => w32(m, texture + 0x98, word),
        0x79b => w32(m, texture + 0x74, word),
        _ => {}
    }
}

/// `Texture::initGxm(gxm, type, data, format, width, height, mips, stride)` (`0x81367290`): keeps
/// the description at `+0x10…+0x24` of the GXM texture and describes it to the renderer. An
/// unknown type is left alone.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81367290(c: &mut Cpu, m: &mut GuestMemory) {
    let (texture, kind, data, format) = (c.r[0], c.r[1], c.r[2], c.r[3]);
    let [width, height, mips, stride] = [0, 1, 2, 3].map(|i| stack_arg(c, m, i));
    for (i, word) in [data, kind, format, width, height, mips]
        .into_iter()
        .enumerate()
    {
        w32(m, texture + 0x10 + 4 * i as u32, word);
    }
    let extra = match kind {
        TEXTURE_LINEAR_STRIDED => stride,
        TEXTURE_SWIZZLED | TEXTURE_CUBE | TEXTURE_LINEAR | TEXTURE_TILED => mips,
        _ => return,
    };
    c.r[0] = (fe().init_texture)(m, texture, kind, data, format, width, height, extra);
}

/// `SceGxmTextureType`.
const TEXTURE_SWIZZLED: u32 = 0;
const TEXTURE_CUBE: u32 = 0x4000_0000;
const TEXTURE_LINEAR: u32 = 0x6000_0000;
const TEXTURE_TILED: u32 = 0x8000_0000;
const TEXTURE_LINEAR_STRIDED: u32 = 0xc000_0000;

fn texture_link(c: &mut Cpu, m: &mut GuestMemory, sampler: Sampler) {
    c.r[0] = if c.r[0] == 0 {
        SCE_GXM_ERROR_INVALID_POINTER
    } else {
        (fe().set_texture_sampler)(m, c.r[0], sampler, c.r[1]);
        0
    };
}

const SCE_GXM_ERROR_INVALID_POINTER: u32 = 0x805b_0004;

/// The engine's links to `sceGxmTextureSet{Min,Mag,Mip}Filter`, `…{U,V}AddrMode` and
/// `…LodBias` (`0x81448480`, `0x81448770`, `0x814483f0`, `0x81448490`, `0x814483b0`,
/// `0x81448610`). They are called inline from the engine's texture creation, so the links are
/// bound to the renderer's sampler setting.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81448480(c: &mut Cpu, m: &mut GuestMemory) {
    texture_link(c, m, Sampler::MinFilter);
}

/// See [`g_81448480`].
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81448770(c: &mut Cpu, m: &mut GuestMemory) {
    texture_link(c, m, Sampler::MagFilter);
}

/// See [`g_81448480`].
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814483f0(c: &mut Cpu, m: &mut GuestMemory) {
    texture_link(c, m, Sampler::MipFilter);
}

/// See [`g_81448480`].
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81448490(c: &mut Cpu, m: &mut GuestMemory) {
    texture_link(c, m, Sampler::UAddress);
}

/// See [`g_81448480`].
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814483b0(c: &mut Cpu, m: &mut GuestMemory) {
    texture_link(c, m, Sampler::VAddress);
}

/// See [`g_81448480`].
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81448610(c: &mut Cpu, m: &mut GuestMemory) {
    texture_link(c, m, Sampler::LodBias);
}

/// The display buffers: three render targets of 0x4c bytes from `DEVICE`; colour address
/// `+0x5c`, sync object `+0x94`.
const D_PREVIOUS: u32 = 0x13c;
const D_VISIBILITY: u32 = 0x12_313c;
const D_FRAME_POOL: u32 = 0x3_6b98;
const FRAME_RELEASE: u32 = 0x8136_7488;
const POOL_COLLECT: u32 = 0x813a_7e74;

/// `Device::present()` (`0x81367144`): queue the drawn buffer for display (960×544, pitch 1024),
/// move to the next of three, collect the visibility counts, release the frame's resources.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81367144(c: &mut Cpu, m: &mut GuestMemory) {
    let current = r32(m, DEVICE + D_TARGET_INDEX);
    let previous = r32(m, DEVICE + D_PREVIOUS);
    let target = DEVICE + current * D_TARGET_STRIDE;
    // sceGxmPadHeartbeat has nothing to do here: there is no capture hardware to pace.
    let (old, new) = (
        r32(m, DEVICE + previous * D_TARGET_STRIDE + 0x94),
        r32(m, target + 0x94),
    );
    let color = r32(m, target + 0x5c);
    with_frame(c, 0x18, |_, data| {
        for (i, v) in [color, 960, 544, 1024, 0].into_iter().enumerate() {
            w32(m, data + 4 * i as u32, v);
        }
        (fe().present)(m, old, new, data);
    });
    let next = (current + 1) % 3;
    w32(m, DEVICE + D_PREVIOUS, current);
    w32(m, DEVICE + D_TARGET_INDEX, next);
    let next_target = DEVICE + next * D_TARGET_STRIDE;
    w32(m, next_target + 0x9c, r32(m, next_target + 0x98));
    collect_visibility(m, DEVICE + D_VISIBILITY);
    for i in 0..8 {
        for name in [0x21d + 2 * i, 0x21e + 2 * i] {
            call(c, m, FRAME_RELEASE, &[name]);
            call(c, m, POOL_COLLECT, &[DEVICE + D_FRAME_POOL]);
        }
    }
    call(c, m, FRAME_RELEASE, &[0x21d]);
}

/// Sum the four partial counts of each of the 32 visibility slots of the current buffer into the
/// engine's results (`+0xc`, 16 bytes apart) and clear them. The renderer does not count visible
/// samples (as `sceGxmSetVisibilityBuffer` here), so the sums stay 0.
fn collect_visibility(m: &mut GuestMemory, this: u32) {
    let buffer = r32(m, this + 0x20c + 4 * r32(m, DEVICE + D_TARGET_INDEX));
    for k in 0..32 {
        let slot = buffer + 4 * k;
        let sum = (0..4).fold(0u32, |sum, part| {
            sum.wrapping_add(r32(m, slot + 0x80 * part))
        });
        for part in 0..4 {
            w32(m, slot + 0x80 * part, 0);
        }
        w32(m, this + 0xc + 16 * k, sum);
    }
}

/// `Visibility::collect(this)` (`0x8136c3d4`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8136c3d4(c: &mut Cpu, m: &mut GuestMemory) {
    collect_visibility(m, c.r[0]);
}

/// The engine entry points this module replaces.
/// `0x813723bc`: append one 36-byte record at the pool's cursor (`this+0x24`): the `a` vector
/// (xyz), the first two floats of `b`, and the whole `c` vector (xyzw); then advance the cursor
/// by 36 and bump the count at `this+0x18`. Called per scene node per frame, so it copies in
/// bulk instead of nine single-float accesses.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_813723bc(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let cursor = r32(m, this + 36);
    let mut rec = [0u8; 36];
    let take = |m: &GuestMemory, addr: u32, dst: &mut [u8]| {
        if let Some(s) = m.slice(addr, dst.len() as u32) {
            dst.copy_from_slice(s);
        }
    };
    take(m, c.r[1], &mut rec[0..12]);
    take(m, c.r[2], &mut rec[12..20]);
    take(m, c.r[3], &mut rec[20..36]);
    let _ = m.write_bytes(cursor, &rec);
    w32(m, this + 36, cursor.wrapping_add(36));
    let count = r32(m, this + 24);
    w32(m, this + 24, count.wrapping_add(1));
}

pub static ENGINE: &[(u32, GuestFn)] = &[
    (0x8136_7290, g_81367290),
    (0x8144_8480, g_81448480),
    (0x8144_8770, g_81448770),
    (0x8144_83f0, g_814483f0),
    (0x8144_8490, g_81448490),
    (0x8144_83b0, g_814483b0),
    (0x8144_8610, g_81448610),
    (0x8136_2eca, g_81362eca),
    (0x8136_2f0e, g_81362f0e),
    (0x8136_436a, g_8136436a),
    (0x8136_448c, g_8136448c),
    (0x8136_67d6, g_813667d6),
    (0x8136_6948, g_81366948),
    (0x8136_698a, g_8136698a),
    (0x8137_23bc, g_813723bc),
    (0x8136_7310, g_81367310),
    (0x8136_76bc, g_813676bc),
    (0x8136_9e0a, g_81369e0a),
    (0x8137_7078, g_81377078),
    (0x8137_70ce, g_813770ce),
    (0x8136_23be, g_813623be),
    (0x8136_6800, g_81366800),
    (0x8136_7704, g_81367704),
    (0x8136_7144, g_81367144),
    (0x8136_c3d4, g_8136c3d4),
    (0x8136_2a42, g_81362a42),
    (0x8136_2ab0, g_81362ab0),
    (0x8136_2b2e, g_81362b2e),
    (0x8136_2b6c, g_81362b6c),
    (0x8136_2dec, g_81362dec),
    (0x8136_2e34, g_81362e34),
    (0x8136_2fd0, g_81362fd0),
    (0x8136_3106, g_81363106),
    (0x8136_3c8a, g_81363c8a),
];

pub static ENGINE_DIVAF: &[(u32, GuestFn)] = &[
    (0x813d_5a54, g_81362a42),
    (0x813d_5ac2, g_81362ab0),
    (0x813d_6060, g_81362eca),
    (0x813d_60a4, g_81362f0e),
    (0x813d_73e4, g_81363c8a),
    (0x813d_a09c, g_81367310),
];

pub static ENGINE_DIVAF2: &[(u32, GuestFn)] = &[
    (0x814d_c9de, g_813623be),
    (0x814d_d078, g_81362a42),
    (0x814d_d0e6, g_81362ab0),
    (0x814d_d50c, g_81362eca),
    (0x814d_d550, g_81362f0e),
    (0x814d_d61c, g_81362fd0),
    (0x814d_e642, g_81363c8a),
    (0x814e_1190, g_81367310),
];

/// Per-title graphics state override table (shared across all three titles once `DEVICE` is set
/// via [`set_title`]).
pub fn engine_for(title_id: &str) -> &'static [(u32, GuestFn)] {
    match title_id {
        "PCSB01007" => ENGINE,
        "PCSB00419" => ENGINE_DIVAF,
        "PCSB00554" => ENGINE_DIVAF2,
        _ => &[],
    }
}

#[unsafe(no_mangle)]
pub unsafe fn g_813d5a54(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81362a42(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_813d5ac2(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81362ab0(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_813d6060(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81362eca(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_813d60a4(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81362f0e(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_813d73e4(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81363c8a(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_813da09c(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81367310(c, m) } }

#[unsafe(no_mangle)]
pub unsafe fn g_814dc9de(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_813623be(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814dd078(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81362a42(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814dd0e6(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81362ab0(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814dd50c(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81362eca(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814dd550(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81362f0e(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814dd61c(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81362fd0(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814de642(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81363c8a(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814e1190(c: &mut Cpu, m: &mut GuestMemory) { unsafe { g_81367310(c, m) } }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texture_parameters_convert_like_the_engine() {
        assert_eq!(texture_filter(0x1ab), Some(0));
        assert_eq!(texture_filter(0x1ac), Some(1));
        assert_eq!(texture_filter(0x1aa), None);
        assert_eq!(texture_filter(0x1ad), None);
        assert_eq!(
            [0x1b8, 0x284, 0x812f, 0x2901].map(texture_wrap),
            [Some(0), Some(1), None, None]
        );
        assert_eq!(
            [0x1b7, 0x212, 0x257, 0x821, 0x822, 0xa13, 0x823].map(texture_wrap),
            [Some(2), Some(2), Some(2), Some(3), Some(3), Some(3), None]
        );
        assert_eq!(lod_bias(0.0), 31);
        assert_eq!(lod_bias(-0.5), 27);
        assert_eq!(lod_bias(100.0), 63);
        assert_eq!(lod_bias(-100.0), 0);
        assert_eq!(lod_bias(f32::NAN), 0);
    }

    #[test]
    fn capabilities_match_the_engine_switch() {
        let m = GuestMemory::new(1 << 16).unwrap();
        assert_eq!(capability(&m, 0x7a), Some((0x58c, 0x2008)));
        assert_eq!(capability(&m, 0x8d), Some((0x78, 0x2100)));
        assert_eq!(capability(&m, 0x1f3), Some((0xb4 + 3 * 0x74, 0x2040)));
        assert_eq!(capability(&m, 0x1f7), Some((0xb4 + 7 * 0x74, 0x2040)));
        for ignored in [
            0x79, 0x7b, 0xb5, 0x11d, 0x128, 0x1f8, 0x201, 0x245, 0x317, 0x53c,
        ] {
            assert_eq!(capability(&m, ignored), None, "{ignored:#x}");
        }
    }

    #[test]
    fn polygon_modes_map_points_and_lines_and_fill_otherwise() {
        assert_eq!(polygon_mode(0x18c), 0x1_8000);
        assert_eq!(polygon_mode(0x18d), 0x2_8000);
        assert_eq!(polygon_mode(0x18e), 0);
        assert_eq!(polygon_mode(0x18b), 0);
    }

    #[test]
    fn pool_append_copies_the_record_and_advances_the_cursor() {
        // The pool at 0x1000: count at +0x18, cursor at +0x24 pointing at 0x2000.
        let mut m = GuestMemory::new(1 << 16).unwrap();
        let floats = |m: &mut GuestMemory, at: u32, vs: &[f32]| {
            let bytes: Vec<u8> = vs.iter().flat_map(|v| v.to_le_bytes()).collect();
            m.write_bytes(at, &bytes).unwrap();
        };
        floats(&mut m, 0x3000, &[1.0, 2.0, 3.0]);
        floats(&mut m, 0x3100, &[4.0, 5.0, 6.0]);
        floats(&mut m, 0x3200, &[7.0, 8.0, 9.0, 10.0]);
        w32(&mut m, 0x1018, 7);
        w32(&mut m, 0x1024, 0x2000);
        let mut c = Cpu::default();
        c.r[0] = 0x1000;
        c.r[1] = 0x3000;
        c.r[2] = 0x3100;
        c.r[3] = 0x3200;
        // SAFETY: plain guest memory accesses on the test fixtures above.
        unsafe { g_813723bc(&mut c, &mut m) };
        let rec: Vec<f32> = (0..9)
            .map(|i| f32::from_le_bytes(m.slice(0x2000 + 4 * i, 4).unwrap().try_into().unwrap()))
            .collect();
        assert_eq!(rec, [1.0, 2.0, 3.0, 4.0, 5.0, 7.0, 8.0, 9.0, 10.0]);
        assert_eq!(r32(&m, 0x1024), 0x2000 + 36);
        assert_eq!(r32(&m, 0x1018), 8);
    }
}
