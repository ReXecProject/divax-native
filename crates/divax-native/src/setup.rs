//! GXM set-up: the engine's links to the system's driver, context, memory-mapping, render
//! target, surface, sync-object and shader-patcher calls, answered by the renderer's frontend
//! (`gfx::Setup`) instead of the import table.
//!
//! The engine makes these calls a handful of times per run (start-up, render-target changes,
//! the movie player), so each is a thin unpacking of its arguments.

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

use crate::gfx::{Object, Setup, fe};
use crate::guest::stack_arg;

fn setup() -> &'static Setup {
    &fe().setup
}

/// `sceGxmInitialize(params)`.
pub fn initialize(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (setup().initialize)(m, c.r[0]);
}

/// `sceGxmCreateContext(params, out)`.
pub fn create_context(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (setup().create_context)(m, c.r[0], c.r[1]);
}

/// `sceGxmMapMemory(base, size, attributes)`.
pub fn map_memory(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (setup().map_memory)(c.r[0], c.r[1]);
}

/// `sceGxmUnmapMemory(base)`.
pub fn unmap_memory(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (setup().unmap_memory)(c.r[0]);
}

/// `sceGxmMapVertexUsseMemory(base, size, offset)`.
pub fn map_vertex_usse(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (setup().map_usse)(m, false, c.r[0], c.r[1], c.r[2]);
}

/// `sceGxmMapFragmentUsseMemory(base, size, offset)`.
pub fn map_fragment_usse(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (setup().map_usse)(m, true, c.r[0], c.r[1], c.r[2]);
}

/// `sceGxmGetRenderTargetMemSize(params, out)`.
pub fn render_target_mem_size(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (setup().render_target_mem_size)(m, c.r[0], c.r[1]);
}

/// `sceGxmCreateRenderTarget(params, out)`.
pub fn create_render_target(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (setup().create_render_target)(m, c.r[0], c.r[1]);
}

/// `sceGxmColorSurfaceInit(surface, format, type, scale, output register size, width, height,
/// stride, data)`.
pub fn color_surface_init(c: &mut Cpu, m: &mut GuestMemory) {
    let args = [
        c.r[1],
        c.r[2],
        c.r[3],
        stack_arg(c, m, 0),
        stack_arg(c, m, 1),
        stack_arg(c, m, 2),
        stack_arg(c, m, 3),
        stack_arg(c, m, 4),
    ];
    c.r[0] = (setup().color_surface_init)(m, c.r[0], args);
}

/// `sceGxmDepthStencilSurfaceInit(surface, format, type, stride, depth data, stencil data)`.
pub fn depth_stencil_surface_init(c: &mut Cpu, m: &mut GuestMemory) {
    let args = [
        c.r[1],
        c.r[2],
        c.r[3],
        stack_arg(c, m, 0),
        stack_arg(c, m, 1),
    ];
    c.r[0] = (setup().depth_stencil_surface_init)(m, c.r[0], args);
}

/// `sceGxmSyncObjectCreate(out)`.
pub fn sync_object_create(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (setup().sync_object_create)(m, c.r[0]);
}

/// `sceGxmShaderPatcherCreate(params, out)`.
pub fn shader_patcher_create(c: &mut Cpu, m: &mut GuestMemory) {
    let (params, out) = (c.r[0], c.r[1]);
    c.r[0] = (setup().shader_patcher_create)(c, m, params, out);
}

/// `sceGxmSetTwoSidedEnable(context, mode)`.
pub fn set_two_sided_enable(c: &mut Cpu, _: &mut GuestMemory) {
    (setup().set_two_sided)(c.r[0], c.r[1] != 0);
    c.r[0] = 0;
}

fn destroy(c: &mut Cpu, kind: Object) {
    c.r[0] = (setup().destroy)(kind, c.r[0]);
}

/// `sceGxmDestroyContext(context)`.
pub fn destroy_context(c: &mut Cpu, _: &mut GuestMemory) {
    destroy(c, Object::Context)
}

/// `sceGxmDestroyRenderTarget(target)`.
pub fn destroy_render_target(c: &mut Cpu, _: &mut GuestMemory) {
    destroy(c, Object::RenderTarget)
}

/// `sceGxmSyncObjectDestroy(object)`.
pub fn sync_object_destroy(c: &mut Cpu, _: &mut GuestMemory) {
    destroy(c, Object::SyncObject)
}

/// `sceGxmUnmapVertexUsseMemory(base)`.
pub fn unmap_vertex_usse(c: &mut Cpu, _: &mut GuestMemory) {
    destroy(c, Object::VertexUsse)
}

/// `sceGxmUnmapFragmentUsseMemory(base)`.
pub fn unmap_fragment_usse(c: &mut Cpu, _: &mut GuestMemory) {
    destroy(c, Object::FragmentUsse)
}

/// `sceGxmTerminate()`.
pub fn terminate(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (setup().terminate)();
}

/// `sceGxmRenderTargetGetDriverMemBlock(target, out)`.
pub fn render_target_driver_block(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (setup().render_target_driver_block)(m, c.r[0], c.r[1]);
}

/// `sceGxmShaderPatcherDestroy(patcher)`.
pub fn shader_patcher_destroy(c: &mut Cpu, m: &mut GuestMemory) {
    let patcher = c.r[0];
    c.r[0] = (setup().shader_patcher_destroy)(c, m, patcher);
}

/// `sceGxmShaderPatcherRelease{Vertex,Fragment}Program(patcher, program)`.
pub fn release_program(c: &mut Cpu, m: &mut GuestMemory) {
    let (patcher, program) = (c.r[0], c.r[1]);
    c.r[0] = (setup().release_program)(c, m, patcher, program);
}

/// `sceGxmShaderPatcherUnregisterProgram(patcher, id)`.
pub fn unregister_program(c: &mut Cpu, m: &mut GuestMemory) {
    let (patcher, id) = (c.r[0], c.r[1]);
    c.r[0] = (setup().unregister_program)(c, m, patcher, id);
}

/// `sceGxmDisplayQueueFinish()`.
pub fn display_finish(c: &mut Cpu, _: &mut GuestMemory) {
    (setup().display_finish)();
    c.r[0] = 0;
}

/// `sceGxmDepthStencilSurfaceSetForceStoreMode` and `sceGxmSetVisibilityBuffer`: the renderer
/// always stores depth and counts no visibility samples, so both only succeed.
pub fn accepted(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

/// The engine's import stubs for these calls.
pub static ENGINE: &[(u32, GuestFn)] = &[
    (0x8144_85e0, initialize),
    (0x8144_86f0, create_context),
    (0x8144_7520, map_memory),
    (0x8144_7510, unmap_memory),
    (0x8144_8760, map_vertex_usse),
    (0x8144_8320, map_fragment_usse),
    (0x8144_85f0, render_target_mem_size),
    (0x8144_8400, create_render_target),
    (0x8144_8720, color_surface_init),
    (0x8144_8680, depth_stencil_surface_init),
    (0x8144_8510, sync_object_create),
    (0x8144_8330, shader_patcher_create),
    (0x8144_8380, set_two_sided_enable),
    (0x8144_8730, destroy_context),
    (0x8144_8370, destroy_render_target),
    (0x8144_8580, sync_object_destroy),
    (0x8144_8360, unmap_vertex_usse),
    (0x8144_8560, unmap_fragment_usse),
    (0x8144_8600, terminate),
    (0x8144_84b0, render_target_driver_block),
    (0x8144_8700, shader_patcher_destroy),
    (0x8144_83c0, accepted),
    (0x8144_8530, accepted),
];
