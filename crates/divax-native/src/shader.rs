//! The engine's shader setup: its vertex and fragment shader objects, made from GXP programs.
//!
//! Each object registers its program with the shader patcher, keeps a table of the uniforms the
//! engine uploads (see `gfx`'s shader binds), and creates its patched variants: two vertex
//! programs (the game's attribute layout and the engine's built-in one) and nine fragment
//! programs (opaque and eight blend modes). The GXP program queries are read from the program
//! itself here; the patcher is the renderer's frontend.

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

use crate::gfx::fe;
use crate::guest::{r32, stack_arg, w32, with_frame};

// ---- GXP programs ------------------------------------------------------------------------------

const PROGRAM_PARAMETER_COUNT: u32 = 0x24;
const PROGRAM_PARAMETERS: u32 = 0x28;
const PARAMETER_SIZE: u32 = 16;
const CATEGORY_ATTRIBUTE: u32 = 0;
const CATEGORY_UNIFORM: u32 = 1;
const TYPE_F32: u32 = 0;

pub(crate) fn parameter_count(m: &GuestMemory, program: u32) -> u32 {
    r32(m, program + PROGRAM_PARAMETER_COUNT)
}

/// Parameter `index` of a program (`sceGxmProgramGetParameter`); 0 past the end.
pub(crate) fn parameter(m: &GuestMemory, program: u32, index: u32) -> u32 {
    if index >= parameter_count(m, program) {
        return 0;
    }
    program + PROGRAM_PARAMETERS + r32(m, program + PROGRAM_PARAMETERS) + index * PARAMETER_SIZE
}

fn same_name(m: &GuestMemory, a: u32, b: u32) -> bool {
    for i in 0..256 {
        let (x, y) = (m.read_u8(a + i).unwrap_or(0), m.read_u8(b + i).unwrap_or(0));
        if x != y {
            return false;
        }
        if x == 0 {
            return true;
        }
    }
    true
}

/// The parameter called `name` (`sceGxmProgramFindParameterByName`); 0 if none.
pub(crate) fn find_parameter(m: &GuestMemory, program: u32, name: u32) -> u32 {
    if program == 0 || name == 0 {
        return 0;
    }
    (0..parameter_count(m, program))
        .map(|i| parameter(m, program, i))
        .find(|&p| same_name(m, p.wrapping_add_signed(r32(m, p) as i32), name))
        .unwrap_or(0)
}

/// Category, type and component count share a 16-bit field.
pub(crate) fn category(m: &GuestMemory, p: u32) -> u32 {
    r32(m, p + 4) & 0xf
}
pub(crate) fn data_type(m: &GuestMemory, p: u32) -> u32 {
    (r32(m, p + 4) >> 4) & 0xf
}
pub(crate) fn components(m: &GuestMemory, p: u32) -> u32 {
    (r32(m, p + 4) >> 8) & 0xf
}
pub(crate) fn array_size(m: &GuestMemory, p: u32) -> u32 {
    r32(m, p + 8)
}
pub(crate) fn resource_index(m: &GuestMemory, p: u32) -> u32 {
    r32(m, p + 12)
}

// ---- the uniform table ---------------------------------------------------------------------------

/// Fill an object's uniform table from the engine's description: `count` entries of 12 bytes
/// (name, size in floats, flags), packed one after another in the engine's uniform block.
///
/// Each found uniform gets an entry (`table + 12k`, count at `count_at`): float uniforms are
/// converted on upload (destination register byte offset, source byte offset, bytes to copy,
/// clamped to the parameter), others are copied as they are (the parameter, the source offset in
/// floats, size; bit 28 set). The top 3 bits are the flags.
fn uniform_table(
    m: &mut GuestMemory,
    program: u32,
    description: u32,
    count: u32,
    table: u32,
    count_at: u32,
) {
    let mut found = Vec::new();
    let mut offset = 0u32;
    for i in 0..count {
        let entry = description + 12 * i;
        let p = find_parameter(m, program, r32(m, entry));
        let p = if p != 0 && category(m, p) == CATEGORY_UNIFORM {
            p
        } else {
            0
        };
        let (size, flags) = (r32(m, entry + 4), r32(m, entry + 8));
        found.push((p, offset, size, flags));
        offset = offset.wrapping_add(size);
    }
    w32(m, count_at, 0);
    for (p, offset, size, flags) in found {
        if p == 0 {
            continue;
        }
        let k = r32(m, count_at);
        w32(m, count_at, k + 1);
        let e = table + 12 * k;
        if data_type(m, p) != TYPE_F32 {
            w32(m, e, p);
            w32(m, e + 4, offset);
            w32(
                m,
                e + 8,
                (size & 0x0fff_ffff) | 0x1000_0000 | ((flags & 7) << 29),
            );
        } else {
            w32(m, e, resource_index(m, p).wrapping_mul(4));
            w32(m, e + 4, offset.wrapping_mul(4));
            let limit = (components(m, p) * 4).wrapping_mul(array_size(m, p));
            let bytes = size.wrapping_mul(4).min(limit);
            w32(m, e + 8, (bytes & 0x0fff_ffff) | ((flags & 7) << 29));
        }
    }
}

// ---- fragment shaders -------------------------------------------------------------------------

/// The blend of fragment variant `i` (1..8, not 6): colour mask RGB, add, alpha ONE/ONE, and the
/// colour factors (GXM's: 1 one, 2 src colour, 3 one minus src colour, 4 src alpha, 5 one minus
/// src alpha, 6 dst colour).
fn variant_blend(i: u32) -> u32 {
    let (src, dst) = match i {
        1 => (4, 5),
        2 => (4, 3),
        3 => (4, 1),
        4 => (1, 5),
        5 => (1, 1),
        7 => (2, 1),
        8 => (6, 0),
        _ => (4, 5),
    };
    0x0e | (0x11 << 8) | ((src | (dst << 4)) << 16) | (0x11 << 24)
}

/// `FragmentShader::create(this, patcher, program, uniforms, count, format, msaa, blended,
/// vertexProgram)` (`0x813656fa`). `this`: patcher id `+0`, program `+4`, the nine variants
/// `+8`, uniform table `+0x2c` (count `+0x1ac`).
///
/// Without `blended`, every variant is the opaque program. With it, variant 6 is the opaque one
/// too, and the others blend, for the output formats that have alpha (1 and 5).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_813656fa(c: &mut Cpu, m: &mut GuestMemory) {
    let (this, patcher, header, description) = (c.r[0], c.r[1], c.r[2], c.r[3]);
    let count = stack_arg(c, m, 0);
    let format = stack_arg(c, m, 1);
    let msaa = stack_arg(c, m, 2);
    let blended = stack_arg(c, m, 3) as u8 != 0;
    let vertex = stack_arg(c, m, 4);
    let f = fe();
    (f.register_program)(c, m, patcher, header, this);
    let program = (f.program_from_id)(r32(m, this));
    w32(m, this + 4, program);
    uniform_table(m, program, description, count, this + 0x2c, this + 0x1ac);
    let id = r32(m, this);
    with_frame(c, 8, |c, blend| {
        for i in 0..9 {
            let out = this + 8 + 4 * i;
            let opaque_copy = if blended { i == 6 } else { i != 0 };
            if opaque_copy {
                let first = r32(m, this + 8);
                w32(m, out, first);
                (f.add_ref_program)(first);
                continue;
            }
            let info = if blended && i != 0 && matches!(format, 1 | 5) {
                w32(m, blend, variant_blend(i));
                blend
            } else {
                0
            };
            (f.create_fragment_program)(c, m, patcher, id, [format, msaa, info, vertex], out);
        }
    });
}

// ---- vertex shaders -------------------------------------------------------------------------------

/// The engine's built-in attribute layout: 14 entries of 24 bytes (name, format, components,
/// offset, stream, stream stride).
const BUILTIN_ATTRIBUTES: u32 = 0x814c_ad64;
const BUILTIN_COUNT: u32 = 14;
const MAX_ATTRIBUTES: u32 = 16;

/// Bytes per component of a GXM attribute format.
fn format_size(format: u32) -> u32 {
    match format {
        0 | 1 | 4 | 5 => 1,
        2 | 3 | 6 | 7 | 8 => 2,
        9 => 4,
        _ => 0,
    }
}

/// The program's attribute register for `name`, if it is an attribute it has.
fn attribute_register(m: &GuestMemory, program: u32, name: u32) -> Option<u32> {
    let p = find_parameter(m, program, name);
    if p == 0 || category(m, p) != CATEGORY_ATTRIBUTE {
        return None;
    }
    Some(resource_index(m, p)).filter(|&r| r != u32::MAX)
}

/// One `SceGxmVertexAttribute`: stream u16, offset u16, format u8, components u8, register u16.
fn put_attribute(m: &mut GuestMemory, a: u32, [stream, offset, format, comps, reg]: [u32; 5]) {
    let _ = m.write_u16(a, stream as u16);
    let _ = m.write_u16(a + 2, offset as u16);
    let _ = m.write_u8(a + 4, format as u8);
    let _ = m.write_u8(a + 5, comps as u8);
    let _ = m.write_u16(a + 6, reg as u16);
}

/// `VertexShader::create(this, patcher, program, attributes, attributeCount, uniforms, count)`
/// (`0x81365a56`). `this`: patcher id `+0`, program `+4`, two variants `+8` (the game's
/// attributes, the built-in layout), uniform table `+0x10` (count `+0x190`).
///
/// A variant is created only if it feeds every attribute the program has; else it is 0.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81365a56(c: &mut Cpu, m: &mut GuestMemory) {
    let (this, patcher, header, attributes) = (c.r[0], c.r[1], c.r[2], c.r[3]);
    let attribute_count = stack_arg(c, m, 0);
    let description = stack_arg(c, m, 1);
    let count = stack_arg(c, m, 2);
    let f = fe();
    (f.register_program)(c, m, patcher, header, this);
    let program = (f.program_from_id)(r32(m, this));
    w32(m, this + 4, program);
    uniform_table(m, program, description, count, this + 0x10, this + 0x190);
    let id = r32(m, this);
    with_frame(c, 8 * MAX_ATTRIBUTES + 16, |c, frame| {
        let (out_attributes, out_streams) = (frame, frame + 8 * MAX_ATTRIBUTES);
        for variant in 0..2 {
            let mut strides = [0u32; 4];
            let mut n = 0;
            if variant == 0 {
                for i in 0..attribute_count {
                    if n >= MAX_ATTRIBUTES {
                        break;
                    }
                    let e = attributes + 16 * i;
                    let Some(reg) = attribute_register(m, program, r32(m, e)) else {
                        continue;
                    };
                    let (format, comps, stream) = (r32(m, e + 4), r32(m, e + 8), r32(m, e + 12));
                    let s = (stream & 3) as usize;
                    put_attribute(
                        m,
                        out_attributes + 8 * n,
                        [stream, strides[s], format, comps, reg],
                    );
                    n += 1;
                    strides[s] = format_size(format)
                        .wrapping_mul(comps)
                        .wrapping_add(strides[s]);
                }
            } else {
                for i in 0..BUILTIN_COUNT {
                    if n >= MAX_ATTRIBUTES {
                        break;
                    }
                    let e = BUILTIN_ATTRIBUTES + 24 * i;
                    let Some(reg) = attribute_register(m, program, r32(m, e)) else {
                        continue;
                    };
                    let stream = r32(m, e + 16);
                    let (offset, format, comps) = (r32(m, e + 12), r32(m, e + 4), r32(m, e + 8));
                    put_attribute(
                        m,
                        out_attributes + 8 * n,
                        [stream, offset, format, comps, reg],
                    );
                    n += 1;
                    strides[(stream & 3) as usize] = r32(m, e + 20);
                }
            }
            // SceGxmVertexStream: stride u16, index source u16 (0).
            for (s, stride) in strides.iter().enumerate() {
                w32(m, out_streams + 4 * s as u32, stride & 0xffff);
            }
            let needed = (0..parameter_count(m, program))
                .map(|i| parameter(m, program, i))
                .filter(|&p| p != 0 && category(m, p) == CATEGORY_ATTRIBUTE)
                .count() as u32;
            let out = this + 8 + 4 * variant;
            if needed > n {
                w32(m, out, 0);
            } else {
                (f.create_vertex_program)(
                    c,
                    m,
                    patcher,
                    id,
                    [out_attributes, n, out_streams, 4],
                    out,
                );
            }
        }
    });
}

/// The engine functions this module replaces.
pub static ENGINE: &[(u32, GuestFn)] = &[(0x8136_56fa, g_813656fa), (0x8136_5a56, g_81365a56)];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_variants_match_the_engine() {
        assert_eq!(variant_blend(1), 0x1154_110e);
        assert_eq!(variant_blend(5), 0x1111_110e);
        assert_eq!(variant_blend(8), 0x1106_110e);
        assert_eq!(
            [0, 1, 2, 3, 8, 9, 10].map(format_size),
            [1, 1, 2, 2, 2, 4, 0]
        );
    }

    #[test]
    fn uniforms_are_found_by_name_and_tabled() {
        let mut m = GuestMemory::new(1 << 16).unwrap();
        // A program with two parameters: "a" (uniform, f32, 4 components, array 2, register 3)
        // and "b" (uniform, type 1).
        let program = 0x1000;
        w32(&mut m, program + PROGRAM_PARAMETER_COUNT, 2);
        w32(&mut m, program + PROGRAM_PARAMETERS, 8);
        let p0 = program + PROGRAM_PARAMETERS + 8;
        let names = 0x2000;
        m.write_bytes(names, b"a\0b\0x\0").unwrap();
        w32(&mut m, p0, names.wrapping_sub(p0));
        w32(&mut m, p0 + 4, 1 | (4 << 8));
        w32(&mut m, p0 + 8, 2);
        w32(&mut m, p0 + 12, 3);
        let p1 = p0 + 16;
        w32(&mut m, p1, (names + 2).wrapping_sub(p1));
        w32(&mut m, p1 + 4, 1 | (1 << 4));
        assert_eq!(find_parameter(&m, program, names + 2), p1);
        assert_eq!(find_parameter(&m, program, names + 4), 0);
        let description = 0x3000;
        for (i, (name, size, flags)) in [(names, 16, 1), (names + 4, 4, 0), (names + 2, 2, 2)]
            .into_iter()
            .enumerate()
        {
            let e = description + 12 * i as u32;
            w32(&mut m, e, name);
            w32(&mut m, e + 4, size);
            w32(&mut m, e + 8, flags);
        }
        uniform_table(&mut m, program, description, 3, 0x4000, 0x4100);
        assert_eq!(r32(&m, 0x4100), 2);
        // "a": register 3 → byte 12; source 0; 16 floats clamped to 4×2 → 32 bytes; flags 1.
        assert_eq!(
            [r32(&m, 0x4000), r32(&m, 0x4004), r32(&m, 0x4008)],
            [12, 0, 32 | (1 << 29)]
        );
        // "b": copied; source after a (16) and the missing x (4).
        assert_eq!(
            [r32(&m, 0x400c), r32(&m, 0x4010), r32(&m, 0x4014)],
            [p1, 20, 2 | 0x1000_0000 | (2 << 29)]
        );
    }
}
