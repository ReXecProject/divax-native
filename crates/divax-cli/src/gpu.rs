//! Checks of the Metal renderer: `msl` translates and compiles every shader of a corpus, `compare`
//! renders a dumped frame on the GPU and with the software renderer and compares the surfaces.

use crate::{Dump, Options};
use divax_gfx::gxp::{Kind, Program};
use divax_gfx::stream::{Attribute, StreamLayout, VertexProgram};
use divax_gfx::{msl, raster, usse::exec::Code};
use std::collections::BTreeMap;
use std::process::ExitCode;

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
fn layout(program: &Program) -> VertexProgram {
    let mut attributes = Vec::new();
    for p in &program.parameters {
        if p.category == divax_gfx::gxp::Category::Attribute {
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
        }],
        attributes,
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
    let frame: divax_gfx::stream::Frame = match std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{}: {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let dump = Dump(path.parent().map(Into::into).unwrap_or_default());
    let scale = options
        .scale
        .as_deref()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1)
        .clamp(1, 6);
    let mut gpu = match divax_metal::Renderer::new() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    gpu.set_scale(scale);
    let mut software = raster::Renderer::default();
    let reference = software.render(&frame, &dump);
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
        println!("  GPU notu ({n}): {what}");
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
                        divax_gfx::png::encode(gw, gh, &b).and_then(|d| std::fs::write(file, d))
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
                    divax_gfx::png::encode(w, h, data).and_then(|b| std::fs::write(file, b))
                {
                    eprintln!("{e}");
                }
            }
        }
    }
    println!("  worst surface: {worst} pixels");
    ExitCode::SUCCESS
}
