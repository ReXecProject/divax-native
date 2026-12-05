//! WGSL → SPIR-V with naga, in process: no shader compiler to install.

use ash::vk;
use naga::back::spv;
use naga::valid::{Capabilities, ValidationFlags, Validator};

/// Compile `entry` of the WGSL `source` (a `stage` function) to SPIR-V words.
pub fn spirv(source: &str, entry: &str, stage: naga::ShaderStage) -> Result<Vec<u32>, String> {
    if let Some(dir) = std::env::var_os("DIVAX_DUMP_WGSL") {
        let dir = std::path::PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join(format!(
            "{entry}-{:016x}.wgsl",
            divax_gfx::hash64(source.as_bytes())
        ));
        let _ = std::fs::write(file, source);
    }
    let module = naga::front::wgsl::parse_str(source)
        .map_err(|e| format!("shader: {}", e.emit_to_string(source)))?;
    // Derivatives sit inside the program's block dispatcher, whose flow the uniformity
    // analysis cannot prove uniform; they are taken as the console takes them.
    let flags = ValidationFlags::all() - ValidationFlags::CONTROL_FLOW_UNIFORMITY;
    let info = Validator::new(flags, Capabilities::empty())
        .validate(&module)
        .map_err(|e| format!("shader: {}", e.emit_to_string(source)))?;
    let options = spv::Options {
        lang_version: (1, 3),
        ..spv::Options::default()
    };
    let pipeline = spv::PipelineOptions {
        shader_stage: stage,
        entry_point: entry.into(),
    };
    spv::write_vec(&module, &info, &options, Some(&pipeline)).map_err(|e| format!("shader: {e}"))
}

/// A shader module of `words`.
pub fn module(device: &ash::Device, words: &[u32]) -> Result<vk::ShaderModule, String> {
    // SAFETY: `words` is SPIR-V from naga, alive across the call.
    unsafe { device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(words), None) }
        .map_err(|e| format!("shader module: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_show_pass_compiles() {
        let source = divax_gfx::wgsl::SHOW;
        spirv(source, "vshow", naga::ShaderStage::Vertex).unwrap();
        spirv(source, "fshow", naga::ShaderStage::Fragment).unwrap();
    }
}
