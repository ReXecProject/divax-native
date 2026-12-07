//! WGSL → GLSL ES 3.00 (`#version 300 es`) with naga, for the Android OpenGL ES 3.0 fallback.
//!
//! OpenGL ES 3.0 has no shader storage buffers (SSBOs arrived in 3.1). Every storage buffer in
//! `divax_gfx::wgsl` is lowered before naga runs:
//! - `sa` (secondary attributes, ≤ 256 words) → uniform buffer (`array<vec4<u32>, 64>`, binding 0).
//! - `info` (≤ 32 words) → uniform buffer (`array<vec4<u32>, 8>`, binding 1).
//! - `ub` and all vertex streams `v0`–`v15` → one shared `GL_R32UI` 2D integer texture
//!   (`texture_2d<u32>`, width 1024, indexed by `(i & 1023, i >> 10)` via `texelFetch`), which
//!   every OpenGL ES 3.0 GPU supports in both vertex and fragment shaders.

use naga::back::glsl;
use naga::valid::{Capabilities, ValidationFlags, Validator};

/// Width of the `GL_R32UI` buffer texture in `u32` words (a power of two so indexing is a mask
/// and shift; 1024 × 2048 holds up to 8 MiB per draw batch, within GLES 3.0's minimum 2048 limit).
pub const MEM_TEX_WIDTH: u32 = 1024;
pub const SA_UBO_VEC4S: usize = 64;
pub const INFO_UBO_VEC4S: usize = 8;

/// Uniform block and texture binding indices used in lowered GLSL ES 3.00 shaders.
/// Vertex and fragment UBOs have distinct block names and binding slots so linking them into one
/// OpenGL ES program keeps both stages' `sa` and `info` buffers completely independent.
pub const UBO_VSA_BINDING: u32 = 0;
pub const UBO_VINFO_BINDING: u32 = 1;
pub const UBO_FSA_BINDING: u32 = 2;
pub const UBO_FINFO_BINDING: u32 = 3;
pub const TEX_MEM_BINDING: u32 = 15;

/// A compiled GLSL ES 3.00 stage plus the reflected uniform/sampler names that must be bound on
/// the linked `GLuint` program.
#[derive(Debug, Clone)]
pub struct GlslStage {
    pub source: String,
    /// `(glsl_sampler_name, texture_unit)` for every sampled texture (`x{u}`, `shown`, `mem_tex`).
    pub textures: Vec<(String, u32)>,
    /// Uniform block names (`sa` → binding 0, `info` → binding 1).
    pub sa_block: Option<String>,
    pub info_block: Option<String>,
}

/// Replace standalone occurrences of `name[...]` with `func(u32(...))`, respecting nested brackets.
fn rewrite_indexed(source: &str, name: &str, func: &str) -> String {
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let needle = format!("{name}[");
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len() + 256);
    let mut i = 0;
    while let Some(rel) = source[i..].find(&needle) {
        let pos = i + rel;
        let before_ok = pos == 0 || !is_ident(bytes[pos - 1]);
        if !before_ok {
            out.push_str(&source[i..pos + needle.len()]);
            i = pos + needle.len();
            continue;
        }
        let expr_start = pos + needle.len();
        let mut depth = 1usize;
        let mut end = None;
        for (off, &b) in bytes[expr_start..].iter().enumerate() {
            match b {
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(expr_start + off);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            break;
        };
        let inner = &source[expr_start..end];
        out.push_str(&source[i..pos]);
        out.push_str(func);
        out.push_str("(u32(");
        out.push_str(inner);
        out.push_str("))");
        i = end + 1;
    }
    out.push_str(&source[i..]);
    out
}

/// Lower a `divax_gfx::wgsl` game shader so it uses no `var<storage, ...>` bindings and validates
/// cleanly for OpenGL ES 3.0.
pub fn lower_wgsl(source: &str, stage: naga::ShaderStage) -> String {
    let mut lines = Vec::new();
    let mut has_storage = false;
    let mut stream_names: Vec<String> = Vec::new();
    for line in source.lines() {
        let t = line.trim();
        if t.contains("var<storage, read>") {
            has_storage = true;
            if let Some(after) = t.split("var<storage, read>").nth(1)
                && let Some(name) = after.trim().split(':').next()
            {
                let name = name.trim();
                if name.starts_with('v') && name[1..].bytes().all(|b| b.is_ascii_digit()) {
                    stream_names.push(name.to_string());
                }
            }
            continue;
        }
        lines.push(line);
    }
    if !has_storage {
        return source.to_string();
    }
    let mut body = lines.join("\n");
    body = rewrite_indexed(&body, "sa", "rd_sa");
    body = rewrite_indexed(&body, "info", "rd_info");
    body = rewrite_indexed(&body, "ub", "rd_ub");
    for s in &stream_names {
        body = rewrite_indexed(&body, s, "rd_ub");
    }
    let (sa_ty, info_ty, sa_var, info_var, sa_bind, info_bind, mem_var) =
        if stage == naga::ShaderStage::Vertex {
            ("VSaBlock", "VInfoBlock", "vsa_u", "vinfo_u", UBO_VSA_BINDING, UBO_VINFO_BINDING, "vmem_tex")
        } else {
            ("FSaBlock", "FInfoBlock", "fsa_u", "finfo_u", UBO_FSA_BINDING, UBO_FINFO_BINDING, "fmem_tex")
        };
    let header = format!(
        "struct {sa_ty} {{ words: array<vec4<u32>, {SA_UBO_VEC4S}> }};\n\
         struct {info_ty} {{ words: array<vec4<u32>, {INFO_UBO_VEC4S}> }};\n\
         @group(0) @binding({sa_bind}) var<uniform> {sa_var}: {sa_ty};\n\
         @group(0) @binding({info_bind}) var<uniform> {info_var}: {info_ty};\n\
         @group(0) @binding({TEX_MEM_BINDING}) var {mem_var}: texture_2d<u32>;\n\
         fn rd_sa(i: u32) -> u32 {{ return {sa_var}.words[i >> 2u][i & 3u]; }}\n\
         fn rd_info(i: u32) -> u32 {{ return {info_var}.words[i >> 2u][i & 3u]; }}\n\
         fn rd_ub(i: u32) -> u32 {{ return textureLoad({mem_var}, vec2<i32>(i32(i & 1023u), i32(i >> 10u)), 0).x; }}\n"
    );
    format!("{header}{body}\n")
}

/// Compile `entry` of WGSL `source` to GLSL ES 3.00 (`#version 300 es`).
///
/// `adjust_coords` should be `true` for offscreen GXM FBO draws (adjusts clip Z `[0,1] → [-1,1]`
/// and flips Y so row 0 of every FBO matches Vita top-down coordinates) and `false` for the
/// window present pass (`vshow`/`fshow`/`fback`/`fover`) where the screen is right-side-up.
pub fn translate(
    source: &str,
    entry: &str,
    stage: naga::ShaderStage,
    adjust_coords: bool,
) -> Result<GlslStage, String> {
    let lowered = lower_wgsl(source, stage);
    let module = naga::front::wgsl::parse_str(&lowered)
        .map_err(|e| format!("gles shader: {}", e.emit_to_string(&lowered)))?;
    let flags = ValidationFlags::all() - ValidationFlags::CONTROL_FLOW_UNIFORMITY;
    let info = Validator::new(flags, Capabilities::empty())
        .validate(&module)
        .map_err(|e| format!("gles shader: {}", e.emit_to_string(&lowered)))?;
    let mut writer_flags = glsl::WriterFlags::empty();
    if adjust_coords {
        writer_flags |= glsl::WriterFlags::ADJUST_COORDINATE_SPACE;
    }
    let options = glsl::Options {
        version: glsl::Version::Embedded {
            version: 300,
            is_webgl: false,
        },
        writer_flags,
        ..glsl::Options::default()
    };
    let pipeline = glsl::PipelineOptions {
        shader_stage: stage,
        entry_point: entry.to_string(),
        multiview: None,
    };
    let mut out = String::new();
    let reflection = glsl::Writer::new(&mut out, &module, &info, &options, &pipeline, Default::default())
        .map_err(|e| format!("gles shader: {e}"))?
        .write()
        .map_err(|e| format!("gles shader: {e}"))?;

    // Collect combined texture/sampler uniforms and plain `usampler2D` (`vmem_tex`/`fmem_tex`).
    let mut textures = Vec::new();
    for (name, mapping) in &reflection.texture_mapping {
        if let Some(binding) = &module.global_variables[mapping.texture].binding {
            let unit = if binding.binding == TEX_MEM_BINDING {
                TEX_MEM_BINDING
            } else if binding.binding >= divax_gfx::wgsl::TEXTURE_BINDINGS {
                binding.binding - divax_gfx::wgsl::TEXTURE_BINDINGS
            } else {
                binding.binding
            };
            textures.push((name.clone(), unit));
        }
    }
    let (sa_prefix, info_prefix) = if stage == naga::ShaderStage::Vertex {
        ("VSaBlock", "VInfoBlock")
    } else {
        ("FSaBlock", "FInfoBlock")
    };
    let mut sa_block = None;
    let mut info_block = None;
    for line in out.lines() {
        let t = line.trim();
        if let Some(rest) = t.split("uniform ").nth(1)
            && let Some(block_name) = rest.split_whitespace().next()
        {
            if block_name.starts_with(sa_prefix) {
                sa_block = Some(block_name.to_string());
            } else if block_name.starts_with(info_prefix) {
                info_block = Some(block_name.to_string());
            }
        }
    }
    Ok(GlslStage {
        source: out,
        textures,
        sa_block,
        info_block,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_pass_translates_to_gles300() {
        let vs = translate(divax_gfx::wgsl::SHOW, "vshow", naga::ShaderStage::Vertex, false).unwrap();
        let fs = translate(divax_gfx::wgsl::SHOW, "fshow", naga::ShaderStage::Fragment, false).unwrap();
        let ov = translate(divax_gfx::wgsl::SHOW, "fover", naga::ShaderStage::Fragment, false).unwrap();
        let bk = translate(divax_gfx::wgsl::SHOW, "fback", naga::ShaderStage::Fragment, false).unwrap();
        for s in [&vs, &fs, &ov, &bk] {
            assert!(s.source.starts_with("#version 300 es"), "{}", s.source);
            assert!(!s.source.contains("buffer "), "no SSBOs in ES 3.0: {}", s.source);
        }
        assert!(fs.textures.iter().any(|(_, u)| *u == 0), "{:?}", fs.textures);
    }

    #[test]
    fn storage_buffers_lower_to_ubo_and_r32ui_texture_for_gles300() {
        let wgsl_vs = "
            @group(0) @binding(0) var<storage, read> sa: array<u32>;
            @group(0) @binding(1) var<storage, read> info: array<u32>;
            @group(0) @binding(2) var<storage, read> ub: array<u32>;
            @group(0) @binding(3) var<storage, read> v0: array<u32>;
            fn b0(o: u32) -> u32 { return (v0[o >> 2u] >> ((o & 3u) * 8u)) & 0xFFu; }
            struct VOut { @builtin(position) pos: vec4<f32>, @location(0) v0: vec4<f32>, };
            @vertex fn vmain(@builtin(vertex_index) vid: u32) -> VOut {
                var o: VOut;
                let k = f32(sa[0] + info[1] + ub[2] + b0(vid * 4u));
                o.pos = vec4<f32>(k, 0.0, 0.5, 1.0);
                o.v0 = vec4<f32>(1.0);
                return o;
            }
        ";
        let vs = translate(wgsl_vs, "vmain", naga::ShaderStage::Vertex, true).unwrap();
        assert!(vs.source.starts_with("#version 300 es"), "{}", vs.source);
        assert!(!vs.source.contains("readonly buffer"), "{}", vs.source);
        assert!(vs.source.contains("usampler2D"), "{}", vs.source);
        assert!(vs.source.contains("texelFetch"), "{}", vs.source);
        assert!(vs.sa_block.is_some(), "{}", vs.source);
        assert!(vs.info_block.is_some(), "{}", vs.source);
        assert!(vs.textures.iter().any(|(_, u)| *u == TEX_MEM_BINDING), "{:?}", vs.textures);

        let wgsl_fs = "
            @group(0) @binding(20) var<storage, read> sa: array<u32>;
            @group(0) @binding(21) var<storage, read> info: array<u32>;
            @group(0) @binding(22) var<storage, read> ub: array<u32>;
            @group(0) @binding(26) var x2: texture_2d<f32>;
            @group(0) @binding(42) var m2: sampler;
            struct FIn { @builtin(position) pos: vec4<f32>, @location(0) v0: vec4<f32>, };
            @fragment fn fmain(vin: FIn) -> @location(0) vec4<f32> {
                let k = f32(sa[0] + info[0] + ub[0]) * 0.0;
                return textureSampleLevel(x2, m2, vin.v0.xy, 0.0) + vec4<f32>(k);
            }
        ";
        let fs = translate(wgsl_fs, "fmain", naga::ShaderStage::Fragment, true).unwrap();
        assert!(fs.source.starts_with("#version 300 es"), "{}", fs.source);
        assert!(!fs.source.contains("readonly buffer"), "{}", fs.source);
        assert!(fs.textures.iter().any(|(_, u)| *u == 2), "{:?}", fs.textures);
        assert!(fs.textures.iter().any(|(_, u)| *u == TEX_MEM_BINDING), "{:?}", fs.textures);
    }
}
