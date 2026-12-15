//! Checks of the GPU renderers: `msl` (macOS) translates and compiles every shader of a corpus;
//! `compare` renders a dumped frame on the GPU (Metal or Vulkan) and with the software renderer
//! and compares the surfaces.

use crate::{Dump, Options};
#[cfg(target_os = "macos")]
use divax_engine::gxp::{Kind, Program};
#[cfg(target_os = "macos")]
use divax_engine::stream::{Attribute, StreamLayout, VertexProgram};
#[cfg(target_os = "macos")]
use divax_engine::{msl, usse::exec::Code};
use divax_engine::raster;
#[cfg(target_os = "macos")]
use std::collections::BTreeMap;
use std::process::ExitCode;

#[cfg(target_os = "macos")]
/// `msl --root <dir of .gxp>`: translate and compile each; report what fails and why.
pub fn translate(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(root) = options.out else {
        eprintln!("--root is required");
        return ExitCode::from(2);
    };
    let gpu = match divax_metal::Renderer::new() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let Ok(dir) = std::fs::read_dir(&root) else {
        eprintln!("cannot read {}", root.display());
        return ExitCode::FAILURE;
    };
    let mut files: Vec<_> = dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "gxp"))
        .collect();
    files.sort();
    let mut errors: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let (mut good, started) = (0, std::time::Instant::now());
    for path in &files {
        let result = std::fs::read(path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| {
                let program = Program::parse(&bytes).map_err(|e| e.to_string())?;
                let code = Code::decode(&program.primary, false).map_err(|e| e.to_string())?;
                let (function, name) = match program.kind {
                    Kind::Vertex => (msl::vertex(&program, &code, &layout(&program))?, "vmain"),
                    Kind::Fragment => (msl::fragment(&program, &code, 0)?, "fmain"),
                };
                if let Some(dir) = &options.json {
                    let name = path.with_extension("metal");
                    if let Some(name) = name.file_name() {
                        let _ = std::fs::write(dir.join(name), &function.source);
                    }
                }
                gpu.compile(&function.source, name).map(|_| ())
            });
        match result {
            Ok(()) => good += 1,
            Err(e) => {
                let entry = errors.entry(e).or_insert((0, path.display().to_string()));
                entry.0 += 1;
            }
        }
    }
    println!(
        "{} programs · {good} translated and compiled · {:.1} s ({})",
        files.len(),
        started.elapsed().as_secs_f32(),
        gpu.device_name()
    );
    for (what, (n, example)) in &errors {
        println!("  {n:5} {what}\n        {example}");
    }
    ExitCode::SUCCESS
}

/// A layout for a vertex program on its own: each attribute four floats, one after another.
#[cfg(target_os = "macos")]
fn layout(program: &Program) -> VertexProgram {
    let mut attributes = Vec::new();
    for p in &program.parameters {
        if p.category == divax_engine::gxp::Category::Attribute {
            attributes.push(Attribute {
                stream: 0,
                offset: 16 * attributes.len() as u16,
                format: 9,
                components: 4,
                register: p.resource_index as u16,
            });
        }
    }
    VertexProgram {
        gxp: 0,
        hash: program.hash,
        streams: vec![StreamLayout {
            stride: 16 * attributes.len() as u16,
            index_source: 0,
        }]
        .into(),
        attributes: attributes.into(),
    }
}

/// `compare --file frame_N.json [--out <dir>]`: both renderers on one frame, and how far apart the
/// surfaces are (8-bit steps; the second number counts pixels more than 2 steps apart).
pub fn compare(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file is required");
        return ExitCode::from(2);
    };
    let frame: divax_engine::stream::Frame = match std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{}: {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    // DIVAX_COMPARE_DRAWS=n: only the frame's first n draws, to find the first that differs.
    let mut frame = frame;
    if let Some(mut left) = std::env::var("DIVAX_COMPARE_DRAWS").ok().and_then(|v| v.parse::<usize>().ok()) {
        for scene in &mut frame.scenes {
            scene.draws.truncate(left);
            left -= scene.draws.len();
        }
        frame.scenes.retain(|s| !s.draws.is_empty());
    }
    // DIVAX_COMPARE_ONLY=i,j,…: only those draws (counted over the whole frame).
    if let Ok(only) = std::env::var("DIVAX_COMPARE_ONLY") {
        let keep: Vec<usize> = only.split(',').filter_map(|s| s.trim().parse().ok()).collect();
        let mut i = 0;
        for scene in &mut frame.scenes {
            scene.draws.retain(|_| {
                i += 1;
                keep.contains(&(i - 1))
            });
        }
        frame.scenes.retain(|s| !s.draws.is_empty());
    }
    // DIVAX_COMPARE_VERBOSE: each draw's textures and state.
    if std::env::var_os("DIVAX_COMPARE_VERBOSE").is_some() {
        for (i, d) in frame.scenes.iter().flat_map(|s| &s.draws).enumerate() {
            println!(
                "draw {i}: textures {:?}\n  state {:?}\n  blend {:?}",
                d.textures,
                d.state,
                d.fragment.as_ref().map(|f| f.blend)
            );
        }
    }
    let dump = Dump(path.parent().map(Into::into).unwrap_or_default());
    let scale = options
        .scale
        .as_deref()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1)
        .clamp(1, 6);
    let mut gpu = match divax_gpu::Renderer::new() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    gpu.set_scale(scale);
    let mut software = raster::Renderer::default();
    let reference = software.render(&frame, &dump);
    // Pipelines compile asynchronously: a draw whose program is not ready is skipped this
    // pass and lands in a later one (in the live game the next frames cover for it; here
    // there is no next frame). Warm up by rendering until a pass draws everything it can
    // and compiles nothing new, then forget the surfaces and render once for real — so
    // blending draws (the multiply light pools among them) execute exactly once.
    let total = frame.draw_count();
    let mut warmed = divax_gpu::Outcome::default();
    // `compiled == 0` alone does not mean the workers are done (jobs in flight report
    // nothing), so stop only when passes stop making progress for a while.
    let mut last_draws = 0usize;
    let mut last_progress = std::time::Instant::now();
    for _ in 0..600 {
        warmed = gpu.render(&frame, &dump);
        gpu.finish();
        if warmed.draws > last_draws || warmed.compiled > 0 {
            last_draws = warmed.draws;
            last_progress = std::time::Instant::now();
        }
        if warmed.draws >= total
            || (warmed.compiled == 0 && last_progress.elapsed() > std::time::Duration::from_millis(500))
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    gpu.forget_surfaces();
    let started = std::time::Instant::now();
    let first = gpu.render(&frame, &dump);
    gpu.finish();
    let cold = started.elapsed().as_secs_f32() * 1000.0;
    // Again from nothing, shaders and textures now in place.
    gpu.forget_surfaces();
    let started = std::time::Instant::now();
    gpu.render(&frame, &dump);
    gpu.finish();
    let warm = started.elapsed().as_secs_f32() * 1000.0;
    println!(
        "frame {} · software {}/{} draws · GPU {}/{} · {cold:.0} ms first, {warm:.1} ms after",
        frame.index,
        reference.draws,
        frame.draw_count(),
        first.draws,
        frame.draw_count(),
    );
    for (what, n) in &first.notes {
        println!("  GPU note ({n}): {what}");
    }
    let mut worst = 0;
    for address in gpu.surfaces() {
        let Some(reference) = software.surfaces.get(&address) else {
            println!("  {address:08x}: not in the software render");
            continue;
        };
        let (w, h, a) = reference.rgb8();
        let b = match gpu.read(address) {
            Ok((_gw, _gh, b)) if b.len() == a.len() => b,
            Ok((gw, gh, b)) => {
                println!("  {address:08x}: GPU {gw}x{gh} ({scale}x), software {w}x{h}");
                if let Some(out) = &options.out {
                    let _ = std::fs::create_dir_all(out);
                    let file = out.join(format!("{}_{address:08x}_gpu.png", frame.index));
                    if let Err(e) =
                        divax_engine::png::encode(gw, gh, &b).and_then(|d| std::fs::write(file, d))
                    {
                        eprintln!("{e}");
                    }
                }
                continue;
            }
            Err(e) => {
                println!("  {address:08x}: {e}");
                continue;
            }
        };
        let (mut max, mut far, mut sum) = (0u8, 0usize, 0u64);
        for (x, y) in a.as_chunks::<3>().0.iter().zip(b.as_chunks::<3>().0) {
            let d = (0..3).map(|i| x[i].abs_diff(y[i])).max().unwrap_or(0);
            max = max.max(d);
            far += usize::from(d > 2);
            sum += u64::from(d);
        }
        worst = worst.max(far);
        println!(
            "  {address:08x} {w}x{h}: max {max}, {far} pixels > 2 ({:.2} %), mean {:.3}",
            far as f32 * 100.0 / (w * h) as f32,
            sum as f32 / (w * h) as f32
        );
        if let Some(out) = &options.out {
            let _ = std::fs::create_dir_all(out);
            for (name, data) in [("software", &a), ("gpu", &b)] {
                let file = out.join(format!("{}_{address:08x}_{name}.png", frame.index));
                if let Err(e) =
                    divax_engine::png::encode(w, h, data).and_then(|b| std::fs::write(file, b))
                {
                    eprintln!("{e}");
                }
            }
        }
    }
    println!("  worst surface: {worst} pixels");
    println!("  software notes: {}", reference.notes.len());
    for (what, n) in &reference.notes {
        println!("  software note ({n}): {what}");
    }
    ExitCode::SUCCESS
}

/// `gpu-check [--dir <shader cache>]`: the Direct3D 12 path's shaders. Every shader variant the
/// game's cache knows (and the seed list) goes from the console's program through the shared
/// WGSL to HLSL, and on Windows through `d3dcompiler_47.dll`, with the adapter Direct3D 12 would
/// use. The first check to run on a new Windows machine.
#[cfg(any(windows, target_os = "linux"))]
pub fn gpu_check(args: &[String]) -> ExitCode {
    use divax_engine::gxp::Program;
    use divax_engine::raster::Store;
    use divax_engine::shader_cache::ShaderCache;
    use divax_engine::usse::exec::Code;
    use std::collections::HashSet;
    let dir = args
        .windows(2)
        .find(|w| w[0] == "--dir")
        .map(|w| std::path::PathBuf::from(&w[1]))
        .or_else(crate::shader_cache_dir);
    #[cfg(windows)]
    {
        match divax_d3d12::adapter_info() {
            Ok(info) => println!("Direct3D 12: {info}"),
            Err(e) => println!("Direct3D 12: {e}"),
        }
        #[cfg(not(target_vendor = "uwp"))]
        match divax_d3d12::adapter_info_d3d11() {
            Ok(info) => println!("Direct3D 11: {info}"),
            Err(e) => println!("Direct3D 11: {e}"),
        }
    }
    let Some(dir) = dir else {
        eprintln!("no shader cache (install the game, or pass --dir)");
        return ExitCode::from(2);
    };
    let cache = ShaderCache::open(&dir);
    let store = cache.store();
    let parse = |hash: u64| -> Result<(Program, Code), String> {
        let bytes = store.program(hash).ok_or("program not in the cache")?;
        let program = Program::parse(&bytes).map_err(|e| e.to_string())?;
        let code = Code::decode(&program.primary, false).map_err(|e| e.to_string())?;
        Ok((program, code))
    };
    let check = |wgsl: Result<divax_engine::wgsl::Function, String>,
                 entry: &str,
                 stage: naga::ShaderStage|
     -> Result<(), String> {
        let wgsl = wgsl?;
        // `DIVAX_DUMP_WGSL=<dir>`: every shared WGSL shader, to read or to measure.
        if let Some(out) = std::env::var_os("DIVAX_DUMP_WGSL") {
            let out = std::path::PathBuf::from(out);
            let _ = std::fs::create_dir_all(&out);
            let name = format!("{entry}-{:016x}.wgsl", divax_engine::hash64(wgsl.source.as_bytes()));
            let _ = std::fs::write(out.join(name), &wgsl.source);
        }
        let (hlsl, _name) = divax_d3d12::hlsl::translate(&wgsl.source, entry, stage)?;
        let (hlsl50, _name50) = divax_d3d12::hlsl::translate_sm50(&wgsl.source, entry, stage)?;
        // `DIVAX_DUMP_HLSL=<dir>`: every translated shader, to read or to compile by hand.
        if let Some(out) = std::env::var_os("DIVAX_DUMP_HLSL") {
            let out = std::path::PathBuf::from(out);
            let _ = std::fs::create_dir_all(&out);
            let name = format!("{entry}-{:016x}.hlsl", divax_engine::hash64(hlsl.as_bytes()));
            let _ = std::fs::write(out.join(name), &hlsl);
        }
        #[cfg(windows)]
        {
            let (profile51, profile50) = match stage {
                naga::ShaderStage::Vertex => ("vs_5_1", "vs_5_0"),
                _ => ("ps_5_1", "ps_5_0"),
            };
            divax_d3d12::compile(&hlsl, &_name, profile51)?;
            divax_d3d12::compile(&hlsl50, &_name50, profile50)?;
        }
        #[cfg(not(windows))]
        let _ = (hlsl, hlsl50);
        Ok(())
    };
    let (mut done, mut missing) = (0usize, 0usize);
    let mut failed: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let started = std::time::Instant::now();
    for v in cache.variants(crate::shader_seed()) {
        let vertex_key = format!("v{:016x}{:?}", v.vertex.hash, v.vertex.attributes);
        if seen.insert(vertex_key) {
            match parse(v.vertex.hash) {
                Err(_) => missing += 1,
                Ok((program, code)) => {
                    match check(
                        divax_engine::wgsl::vertex(&program, &code, &v.vertex),
                        "vmain",
                        naga::ShaderStage::Vertex,
                    ) {
                        Ok(()) => done += 1,
                        Err(e) => failed.push(format!("vertex {:016x}: {e}", v.vertex.hash)),
                    }
                }
            }
        }
        if seen.insert(format!("f{:016x}/{}", v.fragment, v.natural)) {
            match parse(v.fragment) {
                Err(_) => missing += 1,
                Ok((program, code)) => {
                    match check(
                        divax_engine::wgsl::fragment(&program, &code, v.natural),
                        "fmain",
                        naga::ShaderStage::Fragment,
                    ) {
                        Ok(()) => done += 1,
                        Err(e) => failed.push(format!("fragment {:016x}: {e}", v.fragment)),
                    }
                }
            }
        }
    }
    let show = ["vshow", "fshow"].iter().map(|entry| {
        let stage = if entry.starts_with('v') {
            naga::ShaderStage::Vertex
        } else {
            naga::ShaderStage::Fragment
        };
        divax_d3d12::hlsl::translate(divax_engine::wgsl::SHOW, entry, stage).map(|_| ())
    });
    for (entry, r) in ["vshow", "fshow"].iter().zip(show) {
        if let Err(e) = r {
            failed.push(format!("{entry}: {e}"));
        }
    }
    println!(
        "{done} shaders {} in {:.1} s, {} failed, {missing} not in the cache yet",
        if cfg!(windows) {
            "translated to HLSL and compiled"
        } else {
            "translated to HLSL"
        },
        started.elapsed().as_secs_f32(),
        failed.len()
    );
    for f in failed.iter().take(10) {
        println!("  {f}");
    }
    if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
