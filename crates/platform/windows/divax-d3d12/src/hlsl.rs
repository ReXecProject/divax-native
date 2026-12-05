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

/// HLSL for `entry` (a `stage` function) of the WGSL `source`, and the entry point's name in it.
pub fn translate(source: &str, entry: &str, stage: naga::ShaderStage) -> Result<(String, String), String> {
    let module = naga::front::wgsl::parse_str(source)
        .map_err(|e| format!("shader: {}", e.emit_to_string(source)))?;
    // As for SPIR-V: derivatives sit inside the program's block dispatcher.
    let flags = ValidationFlags::all() - ValidationFlags::CONTROL_FLOW_UNIFORMITY;
    let info = Validator::new(flags, Capabilities::empty())
        .validate(&module)
        .map_err(|e| format!("shader: {}", e.emit_to_string(source)))?;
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
}
