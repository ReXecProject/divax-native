//! WGSL → HLSL (Shader Model 5.1) with naga: the same WGSL the Vulkan renderer turns into
//! SPIR-V (`divax_gfx::wgsl`), so both backends draw from one translation of the console's
//! shaders. Pure Rust, so it is checked on every platform; only compiling the HLSL
//! ([`crate::compile`]) needs Windows.
//!
//! Registers follow the WGSL bindings (group 0): vertex streams and uniform blocks are
//! `ByteAddressBuffer`s in `t0`–`t22`, textures `t24`–`t39`. Samplers go through naga's sampler
//! heap: one table of samplers, and per group a buffer of indices into it (see
//! [`SAMPLER_HEAP`], [`SAMPLER_INDICES`]); the root signature is laid out to match.

use naga::back::hlsl;
use naga::valid::{Capabilities, ValidationFlags, Validator};

/// The sampler heap's register (`s0`, space [`SAMPLER_HEAP_SPACE`]).
pub const SAMPLER_HEAP: u32 = 0;
pub const SAMPLER_HEAP_SPACE: u8 = 1;
/// The buffer of sampler indices for group 0 (`t0`, space [`SAMPLER_INDICES_SPACE`]).
pub const SAMPLER_INDICES: u32 = 0;
pub const SAMPLER_INDICES_SPACE: u8 = 2;

/// Direct3D links a vertex shader's outputs to a pixel shader's inputs register by register, so
/// the pixel shader must declare every output the vertex shader writes, in its order (Metal and
/// Vulkan match by location). Every vertex shader writes all [`divax_gfx::raster::SLOTS`]
/// locations (`VOut`); a fragment shader's `FIn` lists only those it reads, so it is given all of
/// them here. Unread inputs cost nothing.
fn full_fragment_input(source: &str) -> std::borrow::Cow<'_, str> {
    const START: &str = "struct FIn { @builtin(position) pos: vec4<f32>,";
    let Some(at) = source.find(START) else {
        return source.into();
    };
    let Some(len) = source[at..].find("};") else {
        return source.into();
    };
    let mut full = String::from(START);
    for i in 0..divax_gfx::raster::SLOTS {
        full.push_str(&format!(" @location({i}) v{i}: vec4<f32>,"));
    }
    full.push(' ');
    format!("{}{full}{}", &source[..at], &source[at + len..]).into()
}

/// HLSL (Shader Model 5.1, for Direct3D 12) for `entry` of the WGSL `source`, and its entry
/// point's name in the output.
pub fn translate(source: &str, entry: &str, stage: naga::ShaderStage) -> Result<(String, String), String> {
    let mut options = hlsl::Options {
        shader_model: hlsl::ShaderModel::V5_1,
        fake_missing_bindings: true,
        ..hlsl::Options::default()
    };
    options.sampler_heap_target = hlsl::SamplerHeapBindTargets {
        standard_samplers: hlsl::BindTarget {
            space: SAMPLER_HEAP_SPACE,
            register: SAMPLER_HEAP,
            binding_array_size: None,
            dynamic_storage_buffer_offsets_index: None,
            restrict_indexing: false,
        },
        comparison_samplers: hlsl::BindTarget {
            space: SAMPLER_HEAP_SPACE + 1,
            register: SAMPLER_HEAP,
            binding_array_size: None,
            dynamic_storage_buffer_offsets_index: None,
            restrict_indexing: false,
        },
    };
    options.sampler_buffer_binding_map.insert(
        hlsl::SamplerIndexBufferKey { group: 0 },
        hlsl::BindTarget {
            space: SAMPLER_INDICES_SPACE,
            register: SAMPLER_INDICES,
            binding_array_size: None,
            dynamic_storage_buffer_offsets_index: None,
            restrict_indexing: false,
        },
    );
    write_hlsl(source, entry, stage, options)
}

/// Rewrite naga's SM 5.1 sampler-heap boilerplate into direct SM 5.0 `register(sN)` samplers
/// (and drop any `, space0` suffixes, which `vs_5_0`/`ps_5_0` reject).
fn lower_sm50_samplers(hlsl: &str) -> String {
    use divax_gfx::wgsl::SAMPLER_BINDINGS;
    let mut out = String::with_capacity(hlsl.len());
    for line in hlsl.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("SamplerState nagaSamplerHeap[")
            || trimmed.starts_with("SamplerComparisonState nagaComparisonSamplerHeap[")
            || trimmed.starts_with("StructuredBuffer<uint> nagaGroup")
        {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("static const SamplerState ")
            && let Some((name, rhs)) = rest.split_once(" = nagaSamplerHeap[nagaGroup0SamplerIndexArray[")
            && let Some(idx_str) = rhs.split(']').next()
            && let Ok(idx) = idx_str.parse::<u32>()
        {
            let slot = if idx >= SAMPLER_BINDINGS {
                idx - SAMPLER_BINDINGS
            } else {
                idx
            };
            out.push_str(&format!("SamplerState {name} : register(s{slot});\n"));
            continue;
        }
        out.push_str(&line.replace(", space0)", ")"));
        out.push('\n');
    }
    out
}

/// HLSL (Shader Model 5.0, for Direct3D 11) for `entry` of the WGSL `source`, and its entry
/// point's name in the output.
///
/// Direct3D 11 has no register spaces or sampler heaps, and allows 16 sampler slots (`s0`–`s15`),
/// so samplers (`binding 40 + u`) are mapped to `s{u}`, while raw buffers (`t0`–`t22`) and
/// textures (`t24`–`t39`) keep their WGSL binding numbers directly in `t0`–`t39`.
pub fn translate_sm50(source: &str, entry: &str, stage: naga::ShaderStage) -> Result<(String, String), String> {
    use divax_gfx::wgsl::{MAX_UNITS, SAMPLER_BINDINGS, TEXTURE_BINDINGS};
    let mut options = hlsl::Options {
        shader_model: hlsl::ShaderModel::V5_0,
        fake_missing_bindings: true,
        ..hlsl::Options::default()
    };
    let target = |register: u32| hlsl::BindTarget {
        space: 0,
        register,
        binding_array_size: None,
        dynamic_storage_buffer_offsets_index: None,
        restrict_indexing: false,
    };
    for b in 0..(TEXTURE_BINDINGS + MAX_UNITS) {
        options
            .binding_map
            .insert(naga::ResourceBinding { group: 0, binding: b }, target(b));
    }
    for u in 0..MAX_UNITS {
        options.binding_map.insert(
            naga::ResourceBinding {
                group: 0,
                binding: SAMPLER_BINDINGS + u,
            },
            target(u),
        );
    }
    let (hlsl, name) = write_hlsl(source, entry, stage, options)?;
    Ok((lower_sm50_samplers(&hlsl), name))
}

fn write_hlsl(
    source: &str,
    entry: &str,
    stage: naga::ShaderStage,
    options: hlsl::Options,
) -> Result<(String, String), String> {
    let source = &*if stage == naga::ShaderStage::Fragment {
        full_fragment_input(source)
    } else {
        source.into()
    };
    let module = naga::front::wgsl::parse_str(source)
        .map_err(|e| format!("shader: {}", e.emit_to_string(source)))?;
    // As for SPIR-V: derivatives sit inside the program's block dispatcher.
    let flags = ValidationFlags::all() - ValidationFlags::CONTROL_FLOW_UNIFORMITY;
    let info = Validator::new(flags, Capabilities::empty())
        .validate(&module)
        .map_err(|e| format!("shader: {}", e.emit_to_string(source)))?;
    let pipeline = hlsl::PipelineOptions {
        entry_point: Some((stage, entry.to_string())),
        multisampled: false,
    };
    let mut out = String::new();
    let reflection = hlsl::Writer::new(&mut out, &options, &pipeline)
        .write(&module, &info, None)
        .map_err(|e| format!("shader: {e}"))?;
    let name = reflection
        .entry_point_names
        .into_iter()
        .next()
        .ok_or("shader: no entry point")?
        .map_err(|e| format!("shader: {e}"))?;
    Ok((out, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_show_pass_translates() {
        let source = divax_gfx::wgsl::SHOW;
        let (v, vname) = translate(source, "vshow", naga::ShaderStage::Vertex).unwrap();
        let (f, fname) = translate(source, "fshow", naga::ShaderStage::Fragment).unwrap();
        assert!(v.contains(&vname) && f.contains(&fname));
        assert!(f.contains("SamplerState"), "{f}");
    }

    #[test]
    fn sm50_translates_show_and_direct_samplers() {
        let source = divax_gfx::wgsl::SHOW;
        let (v, vname) = translate_sm50(source, "vshow", naga::ShaderStage::Vertex).unwrap();
        let (f, fname) = translate_sm50(source, "fshow", naga::ShaderStage::Fragment).unwrap();
        let (b, bname) = translate_sm50(source, "fback", naga::ShaderStage::Fragment).unwrap();
        assert!(v.contains(&vname) && f.contains(&fname) && b.contains(&bname));
        assert!(!f.contains("nagaSamplerHeap"), "{f}");
        assert!(f.contains("register(s1)"), "{f}");

        // Sampled game texture at unit 3 -> t27 and s3 (no sampler heap).
        let game_frag = "
            @group(0) @binding(20) var<storage, read> sa: array<u32>;
            @group(0) @binding(21) var<storage, read> info: array<u32>;
            @group(0) @binding(27) var x3: texture_2d<f32>;
            @group(0) @binding(43) var m3: sampler;
            struct FIn { @builtin(position) pos: vec4<f32>, @location(0) v0: vec4<f32>, };
            @fragment fn fmain(vin: FIn) -> @location(0) vec4<f32> {
                let k = f32(sa[0] + info[0]) * 0.0;
                return textureSampleLevel(x3, m3, vin.v0.xy, 0.0) + vec4<f32>(k);
            }
        ";
        let (gf, gname) = translate_sm50(game_frag, "fmain", naga::ShaderStage::Fragment).unwrap();
        assert!(gf.contains(&gname));
        assert!(!gf.contains("nagaSamplerHeap"), "{gf}");
        assert!(gf.contains("register(t27)"), "{gf}");
        assert!(gf.contains("register(s3)"), "{gf}");
    }
}
