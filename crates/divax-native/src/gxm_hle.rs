//! Standard PS Vita `sceGxm*` HLE wrappers.
//!
//! Used by games resolved via [`crate::imports`] (such as Project DIVA F 2nd) so they drive the
//! same renderer frontend (`crate::gfx::fe()`) without any hardcoded addresses.

use crate::gfx::{Sampler, fe};
use crate::guest::{stack_arg, w32};
use crate::shader;
use divax_rt::{Cpu, GuestMemory};

const TEXTURE_SWIZZLED: u32 = 0;
const TEXTURE_CUBE: u32 = 0x4000_0000;
const TEXTURE_LINEAR: u32 = 0x6000_0000;
const TEXTURE_TILED: u32 = 0x8000_0000;
const TEXTURE_LINEAR_STRIDED: u32 = 0xc000_0000;

// ── Scenes, draws & state ────────────────────────────────────────────────────────────────────────

pub(crate) unsafe fn begin_scene(c: &mut Cpu, m: &mut GuestMemory) {
    // sceGxmBeginScene(ctx, flags, rt, validRegion, vsync, fsync, colorSurface, depthSurface)
    let color = stack_arg(c, m, 2);
    let depth = stack_arg(c, m, 3);
    c.r[0] = (fe().begin_scene)(m, c.r[0], color, depth);
}

pub(crate) unsafe fn end_scene(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (fe().end_scene)(c.r[0]);
}

pub(crate) unsafe fn draw(c: &mut Cpu, m: &mut GuestMemory) {
    // sceGxmDraw(ctx, primType, indexFormat, indexData, indexCount)
    let count = stack_arg(c, m, 0);
    c.r[0] = (fe().draw)(m, c.r[0], c.r[1], c.r[2], c.r[3], count);
}

pub(crate) unsafe fn set_vertex_program(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (fe().set_program)(c.r[0], false, c.r[1]);
}

pub(crate) unsafe fn set_fragment_program(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (fe().set_program)(c.r[0], true, c.r[1]);
}

pub(crate) unsafe fn set_vertex_stream(c: &mut Cpu, _: &mut GuestMemory) {
    (fe().set_vertex_stream)(c.r[0], c.r[1], c.r[2]);
    c.r[0] = 0;
}

pub(crate) unsafe fn set_fragment_texture(c: &mut Cpu, m: &mut GuestMemory) {
    (fe().set_texture)(m, c.r[0], c.r[1], c.r[2]);
    c.r[0] = 0;
}

pub(crate) unsafe fn reserve_vertex_uniforms(c: &mut Cpu, m: &mut GuestMemory) {
    match (fe().reserve_uniforms)(m, c.r[0], false) {
        Ok(buf) => {
            if c.r[1] != 0 {
                w32(m, c.r[1], buf);
            }
            c.r[0] = 0;
        }
        Err(code) => c.r[0] = code,
    }
}

pub(crate) unsafe fn reserve_fragment_uniforms(c: &mut Cpu, m: &mut GuestMemory) {
    match (fe().reserve_uniforms)(m, c.r[0], true) {
        Ok(buf) => {
            if c.r[1] != 0 {
                w32(m, c.r[1], buf);
            }
            c.r[0] = 0;
        }
        Err(code) => c.r[0] = code,
    }
}

pub(crate) unsafe fn set_uniform_data_f(c: &mut Cpu, m: &mut GuestMemory) {
    // sceGxmSetUniformDataF(buf, param, componentOffset, componentCount, sourceData)
    let data = stack_arg(c, m, 0);
    c.r[0] = (fe().write_uniforms_f)(m, c.r[0], c.r[1], c.r[2], c.r[3], data);
}

pub(crate) unsafe fn set_viewport(c: &mut Cpu, _: &mut GuestMemory) {
    // sceGxmSetViewport(ctx, xOff, xScale, yOff, yScale, zOff, zScale) — ARM hardfp: s0..s5
    let offset = [
        f32::from_bits(c.s(0)),
        f32::from_bits(c.s(2)),
        f32::from_bits(c.s(4)),
    ];
    let scale = [
        f32::from_bits(c.s(1)),
        f32::from_bits(c.s(3)),
        f32::from_bits(c.s(5)),
    ];
    (fe().set_viewport)(c.r[0], offset, scale);
    c.r[0] = 0;
}

pub(crate) unsafe fn set_region_clip(c: &mut Cpu, m: &mut GuestMemory) {
    // sceGxmSetRegionClip(ctx, mode, xMin, yMin, xMax, yMax)
    let x_max = stack_arg(c, m, 0);
    let y_max = stack_arg(c, m, 1);
    (fe().set_region_clip)(c.r[0], c.r[1], [c.r[2], c.r[3], x_max, y_max]);
    c.r[0] = 0;
}

pub(crate) unsafe fn set_cull_mode(c: &mut Cpu, _: &mut GuestMemory) {
    (fe().set_cull_mode)(c.r[0], c.r[1]);
    c.r[0] = 0;
}

pub(crate) unsafe fn set_front_depth_func(c: &mut Cpu, _: &mut GuestMemory) {
    (fe().set_depth_func)(c.r[0], c.r[1]);
    c.r[0] = 0;
}

pub(crate) unsafe fn set_front_depth_write_enable(c: &mut Cpu, _: &mut GuestMemory) {
    // In PS Vita GXM, SCE_GXM_DEPTH_WRITE_ENABLED = 0x0 and
    // SCE_GXM_DEPTH_WRITE_DISABLED = 0x0010_0000 (the SGX ISP disable bit).
    (fe().set_depth_write)(c.r[0], c.r[1] == 0);
    c.r[0] = 0;
}

pub(crate) unsafe fn set_front_polygon_mode(c: &mut Cpu, _: &mut GuestMemory) {
    (fe().set_polygon_mode)(c.r[0], c.r[1]);
    c.r[0] = 0;
}

pub(crate) unsafe fn display_queue_add_entry(c: &mut Cpu, m: &mut GuestMemory) {
    // sceGxmDisplayQueueAddEntry(oldBuffer, newBuffer, callbackData)
    c.r[0] = (fe().present)(m, c.r[0], c.r[1], c.r[2]);
}

// ── Shader patcher & GXP program queries ─────────────────────────────────────────────────────────

pub(crate) unsafe fn patcher_register(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (fe().register_program)(c, m, c.r[0], c.r[1], c.r[2]);
}

pub(crate) unsafe fn patcher_unregister(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (fe().setup.unregister_program)(c, m, c.r[0], c.r[1]);
}

pub(crate) unsafe fn patcher_get_program_from_id(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (fe().program_from_id)(c.r[0]);
}

pub(crate) unsafe fn patcher_create_vp(c: &mut Cpu, m: &mut GuestMemory) {
    // (patcher, programId, attributes, attributeCount, streams, streamCount, vertexProgram)
    let streams = stack_arg(c, m, 0);
    let stream_count = stack_arg(c, m, 1);
    let out = stack_arg(c, m, 2);
    c.r[0] = (fe().create_vertex_program)(c, m, c.r[0], c.r[1], [c.r[2], c.r[3], streams, stream_count], out);
}

pub(crate) unsafe fn patcher_create_fp(c: &mut Cpu, m: &mut GuestMemory) {
    // (patcher, programId, outputFormat, msaa, blendInfo, vertexProgram, fragmentProgram)
    let blend = stack_arg(c, m, 0);
    let vp = stack_arg(c, m, 1);
    let out = stack_arg(c, m, 2);
    c.r[0] = (fe().create_fragment_program)(c, m, c.r[0], c.r[1], [c.r[2], c.r[3], blend, vp], out);
}

pub(crate) unsafe fn patcher_add_ref_fp(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (fe().add_ref_program)(c.r[1]);
}

pub(crate) unsafe fn patcher_release_program(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (fe().setup.release_program)(c, m, c.r[0], c.r[1]);
}

pub(crate) unsafe fn program_get_parameter_count(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = shader::parameter_count(m, c.r[0]);
}

pub(crate) unsafe fn program_get_parameter(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = shader::parameter(m, c.r[0], c.r[1]);
}

pub(crate) unsafe fn program_find_parameter_by_name(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = shader::find_parameter(m, c.r[0], c.r[1]);
}

pub(crate) unsafe fn program_parameter_get_category(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = shader::category(m, c.r[0]);
}

pub(crate) unsafe fn program_parameter_get_type(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = shader::data_type(m, c.r[0]);
}

pub(crate) unsafe fn program_parameter_get_component_count(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = shader::components(m, c.r[0]);
}

pub(crate) unsafe fn program_parameter_get_array_size(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = shader::array_size(m, c.r[0]);
}

pub(crate) unsafe fn program_parameter_get_resource_index(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = shader::resource_index(m, c.r[0]);
}

// ── Textures ─────────────────────────────────────────────────────────────────────────────────────

fn init_tex(c: &mut Cpu, m: &mut GuestMemory, kind: u32) {
    // (texture, data, texFormat, width, height, mipCountOrStride)
    let height = stack_arg(c, m, 0);
    let extra = stack_arg(c, m, 1);
    c.r[0] = (fe().init_texture)(m, c.r[0], kind, c.r[1], c.r[2], c.r[3], height, extra);
}

pub(crate) unsafe fn texture_init_linear(c: &mut Cpu, m: &mut GuestMemory) {
    init_tex(c, m, TEXTURE_LINEAR);
}

pub(crate) unsafe fn texture_init_linear_strided(c: &mut Cpu, m: &mut GuestMemory) {
    init_tex(c, m, TEXTURE_LINEAR_STRIDED);
}

pub(crate) unsafe fn texture_init_swizzled(c: &mut Cpu, m: &mut GuestMemory) {
    init_tex(c, m, TEXTURE_SWIZZLED);
}

pub(crate) unsafe fn texture_init_tiled(c: &mut Cpu, m: &mut GuestMemory) {
    init_tex(c, m, TEXTURE_TILED);
}

pub(crate) unsafe fn texture_init_cube(c: &mut Cpu, m: &mut GuestMemory) {
    init_tex(c, m, TEXTURE_CUBE);
}

pub(crate) unsafe fn texture_set_min_filter(c: &mut Cpu, m: &mut GuestMemory) {
    (fe().set_texture_sampler)(m, c.r[0], Sampler::MinFilter, c.r[1]);
    c.r[0] = 0;
}

pub(crate) unsafe fn texture_set_mag_filter(c: &mut Cpu, m: &mut GuestMemory) {
    (fe().set_texture_sampler)(m, c.r[0], Sampler::MagFilter, c.r[1]);
    c.r[0] = 0;
}

pub(crate) unsafe fn texture_set_mip_filter(c: &mut Cpu, m: &mut GuestMemory) {
    (fe().set_texture_sampler)(m, c.r[0], Sampler::MipFilter, c.r[1]);
    c.r[0] = 0;
}

pub(crate) unsafe fn texture_set_u_addr(c: &mut Cpu, m: &mut GuestMemory) {
    (fe().set_texture_sampler)(m, c.r[0], Sampler::UAddress, c.r[1]);
    c.r[0] = 0;
}

pub(crate) unsafe fn texture_set_v_addr(c: &mut Cpu, m: &mut GuestMemory) {
    (fe().set_texture_sampler)(m, c.r[0], Sampler::VAddress, c.r[1]);
    c.r[0] = 0;
}

pub(crate) unsafe fn texture_set_lod_bias(c: &mut Cpu, m: &mut GuestMemory) {
    (fe().set_texture_sampler)(m, c.r[0], Sampler::LodBias, c.r[1]);
    c.r[0] = 0;
}
