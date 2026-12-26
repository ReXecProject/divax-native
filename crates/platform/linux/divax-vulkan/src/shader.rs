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
            divax_engine::hash64(source.as_bytes())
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
    let mut words =
        spv::write_vec(&module, &info, &options, Some(&pipeline)).map_err(|e| format!("shader: {e}"))?;
    if stage == naga::ShaderStage::Fragment && entry == "fmain" && half_math() {
        relax(&mut words, &function_names(&module, &info, entry));
    }
    if stage == naga::ShaderStage::Vertex && invariant_vertex() {
        mark_vertex_invariant(&mut words);
    }
    Ok(words)
}

/// Whether vertex shaders emit SPIR-V `Invariant` on `Position` and `NoContraction` on FP
/// arithmetic (`DIVAX_SHADER_INVARIANT=1`/`0`). Defaults to `true` on macOS (KosmicKrisp) via
/// `divax-platform-macos::kosmickrisp_invariant_vertex_default()` so multi-pass character depth
/// tests never z-fight from Metal FMA contraction.
fn invariant_vertex() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| match std::env::var("DIVAX_SHADER_INVARIANT") {
        Ok(v) => v != "0",
        #[cfg(target_os = "macos")]
        Err(_) => divax_platform::kosmickrisp_invariant_vertex_default(),
        #[cfg(not(target_os = "macos"))]
        Err(_) => false,
    })
}

/// Decorate vertex `BuiltIn Position` outputs with `Invariant` (11) and vertex floating-point
/// arithmetic with `NoContraction` (42) so distinct vertex shaders producing the same clip-space
/// vertex depth always compute bit-identical results through KosmicKrisp/Metal.
fn mark_vertex_invariant(words: &mut Vec<u32>) {
    const OP_DECORATE: u32 = 71;
    const OP_MEMBER_DECORATE: u32 = 72;
    const DECOR_INVARIANT: u32 = 1;
    const DECOR_BUILTIN: u32 = 11;
    const DECOR_NO_CONTRACTION: u32 = 42;
    const BUILTIN_POSITION: u32 = 0;

    let mut list = Vec::new();
    let mut i = 5;
    while i < words.len() {
        let n = (words[i] >> 16) as usize;
        if n == 0 || i + n > words.len() {
            return;
        }
        list.push(i..i + n);
        i += n;
    }

    let mut pos_ids = Vec::new();
    let mut pos_members = Vec::new();
    let mut fp_ops = Vec::new();
    let mut first_type = None;
    for r in &list {
        let op = words[r.start] & 0xFFFF;
        let ins = &words[r.clone()];
        if first_type.is_none() && (19..=39).contains(&op) {
            first_type = Some(r.start);
        }
        match op {
            OP_DECORATE if ins.len() >= 4 && ins[2] == DECOR_BUILTIN && ins[3] == BUILTIN_POSITION => {
                pos_ids.push(ins[1]);
            }
            OP_MEMBER_DECORATE
                if ins.len() >= 5 && ins[3] == DECOR_BUILTIN && ins[4] == BUILTIN_POSITION =>
            {
                pos_members.push((ins[1], ins[2]));
            }
            // OpFNegate, OpFAdd, OpFSub, OpFMul, OpFDiv, OpFRem, OpFMod,
            // OpVectorTimesScalar, OpMatrixTimesScalar, OpVectorTimesMatrix,
            // OpMatrixTimesVector, OpMatrixTimesMatrix, OpOuterProduct, OpDot.
            127 | 129 | 131 | 133 | 136 | 138 | 140 | 142..=148 if ins.len() >= 3 => {
                fp_ops.push(ins[2]);
            }
            _ => {}
        }
    }
    let Some(at) = first_type else { return };
    let mut decorations = Vec::with_capacity(pos_ids.len() * 3 + pos_members.len() * 4 + fp_ops.len() * 3);
    for id in pos_ids {
        decorations.extend_from_slice(&[(3 << 16) | OP_DECORATE, id, DECOR_INVARIANT]);
    }
    for (id, member) in pos_members {
        decorations.extend_from_slice(&[(4 << 16) | OP_MEMBER_DECORATE, id, member, DECOR_INVARIANT]);
    }
    for id in fp_ops {
        decorations.extend_from_slice(&[(3 << 16) | OP_DECORATE, id, DECOR_NO_CONTRACTION]);
    }
    if !decorations.is_empty() {
        words.splice(at..at, decorations);
    }
}

/// The names of the functions naga writes for `entry`, in the order it writes them (the
/// checks of its `write_logical_layout`): release builds carry no `OpName`.
fn function_names(module: &naga::Module, info: &naga::valid::ModuleInfo, entry: &str) -> Vec<String> {
    let Some(index) = module.entry_points.iter().position(|e| e.name == entry) else {
        return Vec::new();
    };
    let ep = info.get_entry_point(index);
    module
        .functions
        .iter()
        .filter(|(handle, _)| {
            let f = &info[*handle];
            ep.dominates_global_use(f) && f.available_stages.contains(ep.available_stages)
        })
        .map(|(_, f)| f.name.clone().unwrap_or_default())
        .collect()
}

static DEFAULT_HALF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set the process default for FP16 (`RelaxedPrecision`) fragment math when `DIVAX_SHADER_HALF`
/// is unset (enabled automatically on Intel Gen9+ UHD/HD/Xe GPUs).
pub(crate) fn set_default_half_math(on: bool) {
    DEFAULT_HALF.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the game's fragment shaders may do their half-precision math at 16 bits
/// (`DIVAX_SHADER_HALF=1`/`0`). Automatically enabled on Intel Gen9+ UHD/HD/Xe unless overridden.
fn half_math() -> bool {
    static ENV: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    match *ENV.get_or_init(|| std::env::var("DIVAX_SHADER_HALF").ok().map(|v| v == "1")) {
        Some(v) => v,
        None => DEFAULT_HALF.load(std::sync::atomic::Ordering::Relaxed),
    }
}

// SPIR-V opcodes the pass reads.
const OP_EXT_INST: u32 = 12;
const OP_ENTRY_POINT: u32 = 15;
const OP_TYPE_FLOAT: u32 = 22;
const OP_TYPE_VECTOR: u32 = 23;
const OP_FUNCTION: u32 = 54;
const OP_FUNCTION_END: u32 = 56;
const OP_FUNCTION_CALL: u32 = 57;
const OP_LOAD: u32 = 61;
const OP_STORE: u32 = 62;
const OP_ACCESS_CHAIN: u32 = 65;
const OP_DECORATE: u32 = 71;
const OP_VECTOR_SHUFFLE: u32 = 79;
const OP_COMPOSITE_CONSTRUCT: u32 = 80;
const OP_COMPOSITE_EXTRACT: u32 = 81;
const OP_COPY_OBJECT: u32 = 83;
const OP_CONVERT_F_TO_U: u32 = 109;
const OP_CONVERT_F_TO_S: u32 = 110;
const OP_BITCAST: u32 = 124;
const OP_SELECT: u32 = 169;
const OP_PHI: u32 = 245;
const RELAXED_PRECISION: u32 = 0;
// GLSL.std.450 instructions that pack or unpack halves: their exact bits matter.
const GLSL_PACK_UNPACK: std::ops::RangeInclusive<u32> = 54..=62;

/// Floating-point arithmetic of the entry point that produces values of the console's
/// half-precision registers gets `RelaxedPrecision`: the GPU may compute it at 16 bits, as
/// the console did. Values that become texture coordinates, integers or the bits of a
/// 32-bit register (a bitcast), and everything they are computed from, stay 32-bit.
fn relax(words: &mut Vec<u32>, functions: &[String]) {
    let at = |words: &[u32]| {
        let mut list = Vec::new();
        let mut i = 5;
        while i < words.len() {
            let n = (words[i] >> 16) as usize;
            if n == 0 || i + n > words.len() {
                return None;
            }
            list.push(i..i + n);
            i += n;
        }
        Some(list)
    };
    let Some(list) = at(words) else { return };
    let w = &words[..];
    let mut floats = std::collections::HashSet::new();
    let mut names = std::collections::HashMap::new();
    let mut entry = None;
    let mut written = 0;
    for r in &list {
        let (op, ins) = (w[r.start] & 0xFFFF, &w[r.clone()]);
        match op {
            OP_TYPE_FLOAT if ins[2] == 32 => {
                floats.insert(ins[1]);
            }
            OP_TYPE_VECTOR if floats.contains(&ins[2]) => {
                floats.insert(ins[1]);
            }
            OP_FUNCTION => {
                if let Some(name) = functions.get(written) {
                    names.insert(ins[2], name.clone());
                }
                written += 1;
            }
            OP_ENTRY_POINT => entry = Some(ins[2]),
            _ => {}
        }
    }
    let Some(entry) = entry else { return };
    // Inputs of each value (for the backward walk), stores into each variable, the roots
    // of pointers, and the values that must stay 32-bit to begin with.
    let mut inputs: std::collections::HashMap<u32, Vec<u32>> = Default::default();
    let mut stores: std::collections::HashMap<u32, Vec<u32>> = Default::default();
    let mut root: std::collections::HashMap<u32, u32> = Default::default();
    let mut exact: Vec<u32> = Vec::new();
    let mut candidates = Vec::new();
    let mut inside = false;
    for r in &list {
        let (op, ins) = (w[r.start] & 0xFFFF, &w[r.clone()]);
        match op {
            OP_FUNCTION => inside = ins[2] == entry,
            OP_FUNCTION_END => inside = false,
            _ => {}
        }
        let id = |k: usize| ins.get(k).copied();
        match op {
            OP_STORE => {
                let var = root.get(&ins[1]).copied().unwrap_or(ins[1]);
                stores.entry(var).or_default().push(ins[2]);
            }
            OP_ACCESS_CHAIN => {
                let base = root.get(&ins[3]).copied().unwrap_or(ins[3]);
                root.insert(ins[2], base);
            }
            OP_LOAD => {
                let var = root.get(&ins[3]).copied().unwrap_or(ins[3]);
                inputs.insert(ins[2], vec![var]);
            }
            // Image reads: coordinates, depth references, offsets and levels stay 32-bit;
            // color results of plain 2D/cube sample ops return 16-bit half4 on Intel Gen9+
            // (this pass is only enabled when `vendor == Intel && float16`, never on Apple
            // Silicon/KosmicKrisp) unless the backward exact walk marks them 32-bit.
            87..=98 => {
                exact.extend_from_slice(&ins[4..]);
                if matches!(op, 87 | 88) && inside && floats.contains(&ins[1]) {
                    candidates.push(ins[2]);
                }
            }
            OP_BITCAST | OP_CONVERT_F_TO_U | OP_CONVERT_F_TO_S => exact.extend(id(3)),
            // Derivatives.
            207..=215 => exact.extend(id(3)),
            OP_FUNCTION_CALL => {
                let callee = names.get(&ins[3]).map(String::as_str);
                inputs.insert(ins[2], ins[4..].to_vec());
                if !matches!(callee, Some("h16" | "pf16" | "fin" | "texp")) {
                    exact.extend_from_slice(&ins[4..]);
                }
            }
            127 | 129 | 131 | 133 | 136 | 140 | 141 | 142 | 148 | OP_SELECT
            | OP_COMPOSITE_CONSTRUCT | OP_COPY_OBJECT | OP_PHI => {
                inputs.insert(ins[2], ins[3..].to_vec());
                if inside && op != OP_COMPOSITE_CONSTRUCT && op != OP_COPY_OBJECT
                    && op != OP_PHI && op != OP_SELECT && floats.contains(&ins[1])
                {
                    candidates.push(ins[2]);
                }
            }
            OP_COMPOSITE_EXTRACT => {
                inputs.insert(ins[2], vec![ins[3]]);
            }
            OP_VECTOR_SHUFFLE => {
                inputs.insert(ins[2], vec![ins[3], ins[4]]);
            }
            OP_EXT_INST => {
                inputs.insert(ins[2], ins[5..].to_vec());
                if inside && floats.contains(&ins[1]) && !GLSL_PACK_UNPACK.contains(&ins[4]) {
                    candidates.push(ins[2]);
                }
            }
            _ => {}
        }
    }
    // Everything an exact value is computed from is exact too.
    let mut seen = std::collections::HashSet::new();
    while let Some(v) = exact.pop() {
        if !seen.insert(v) {
            continue;
        }
        if let Some(list) = inputs.get(&v) {
            exact.extend_from_slice(list);
        }
        if let Some(list) = stores.get(&v) {
            exact.extend_from_slice(list);
        }
    }
    let relaxed: Vec<u32> = candidates.into_iter().filter(|v| !seen.contains(v)).collect();
    if relaxed.is_empty() {
        return;
    }
    // Decorations go before the first type.
    let Some(first_type) = list.iter().find(|r| (19..=39).contains(&(w[r.start] & 0xFFFF)))
    else {
        return;
    };
    let at = first_type.start;
    let decorations: Vec<u32> = relaxed
        .iter()
        .flat_map(|&v| [(3 << 16) | OP_DECORATE, v, RELAXED_PRECISION])
        .collect();
    words.splice(at..at, decorations);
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
        let source = divax_engine::wgsl::SHOW;
        spirv(source, "vshow", naga::ShaderStage::Vertex).unwrap();
        spirv(source, "fshow", naga::ShaderStage::Fragment).unwrap();
    }

    #[test]
    fn half_math_leaves_coordinates_and_bits_exact() {
        let source = r#"
@group(0) @binding(0) var t: texture_2d<f32>;
@group(0) @binding(1) var s: sampler;
fn h16(v: f32) -> f32 { return v; }
@fragment fn fmain(@location(0) v: vec4<f32>) -> @location(0) vec4<f32> {
  var a: f32 = 0.0;
  var i: u32 = 0u;
  let uv = v.xy * 0.5;
  let x = textureSampleLevel(t, s, uv, 0.0);
  a = h16(x.x * v.z);
  i = bitcast<u32>(x.y + v.w);
  return vec4<f32>(a * 2.0, fb(i), 0.0, 1.0);
}
fn fb(b: u32) -> f32 { return bitcast<f32>(b); }
"#;
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let info = Validator::new(ValidationFlags::all(), Capabilities::empty())
            .validate(&module)
            .unwrap();
        let options = spv::Options { lang_version: (1, 3), ..spv::Options::default() };
        let pipeline =
            spv::PipelineOptions { shader_stage: naga::ShaderStage::Fragment, entry_point: "fmain".into() };
        let mut words = spv::write_vec(&module, &info, &options, Some(&pipeline)).unwrap();
        let before = words.len();
        relax(&mut words, &function_names(&module, &info, "fmain"));
        // x.x * v.z and a * 2.0 are relaxed; v.xy * 0.5 (coordinates) and x.y + v.w (bits)
        // are not.
        assert_eq!(words.len() - before, 2 * 3);
    }

    #[test]
    fn half_math_does_not_poison_upstream_of_texp() {
        let source = r#"
fn nan(v: f32) -> bool { return (bitcast<u32>(v) & 0x7fffffffu) > 0x7f800000u; }
fn texp(v: f32) -> f32 { return select(exp2(v), 1.0, nan(v)); }
@fragment fn fmain(@location(0) v: vec4<f32>) -> @location(0) vec4<f32> {
  let c = texp(v.x * v.y);
  return vec4<f32>(c, c, c, 1.0);
}
"#;
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let info = Validator::new(ValidationFlags::all(), Capabilities::empty())
            .validate(&module)
            .unwrap();
        let options = spv::Options { lang_version: (1, 3), ..spv::Options::default() };
        let pipeline =
            spv::PipelineOptions { shader_stage: naga::ShaderStage::Fragment, entry_point: "fmain".into() };
        let mut words = spv::write_vec(&module, &info, &options, Some(&pipeline)).unwrap();
        let before = words.len();
        relax(&mut words, &function_names(&module, &info, "fmain"));
        // v.x * v.y feeding `texp` must stay eligible for RelaxedPrecision (FP16).
        assert_eq!(words.len() - before, 3);
    }
}
