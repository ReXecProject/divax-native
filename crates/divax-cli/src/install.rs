//! `install`: a folder the user already decrypted, turned into a native program in one command.
//!
//! DivaX does not decrypt anything. The user-supplied folder must already hold decrypted game
//! files (`sce_sys/`, `exec/eboot.elf`, optional `modules/*.elf`, and assets).
//!
//! 0. check: the folder's `param.sfo`, its `eboot.elf`, enough disk space
//! 1. recompile: the code translated to a Rust workspace
//! 2. build: that workspace compiled to a native program
//! 3. finish: the program put in place, the manifest written, intermediates removed
//! 4. shader cache: the program boots once without a window to keep the game's shader programs,
//!    and every known shader variant is compiled, so the first start does not stutter
//!
//! Progress goes to stdout as `@stage <i> <name>`, `@progress <i> <0..1> <text>`, then `@done` or
//! `@error <text>`; everything else on stdout and stderr is a log line.

use divax_core::library;
use divax_core::sfo::{self, AppInfo};
use divax_core::Paths;
use divax_core::game::{self, GameId, Installed, Layout};
use divax_core::toolchain::{self, Toolchain};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use divax_core::game::INSTALL_STAGES as STAGES;

pub struct Request {
    /// A folder holding the game's decrypted files: `sce_sys`, `eboot.elf` (or `exec/` with it)
    /// and the assets.
    pub assets: PathBuf,
    pub jobs: u32,
    /// Only stages 1–4, from the decrypted files a previous install left.
    pub rebuild: bool,
    /// Profile-guided build: instrument, profile on a precache boot of the
    /// instrumented binary, then rebuild with the merged profile.
    pub pgo: bool,
    /// Target game (`--game divax|divaf2nd`). Read from the folder's `param.sfo` when omitted.
    pub game: Option<GameId>,
    /// Folder to install into (the game goes in `<install_dir>/<TITLE_ID>`); `None` uses the
    /// configured library folder or its default.
    pub install_dir: Option<PathBuf>,
}

fn stage(i: usize) {
    println!("@stage {i} {}", STAGES[i].0);
}

fn progress(i: usize, fraction: f64, text: &str) {
    println!("@progress {i} {:.4} {text}", fraction.clamp(0.0, 1.0));
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1u64 << 30) as f64
}

/// Free bytes on the volume holding `path`, from `df`.
fn free_space(path: &Path) -> Option<u64> {
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        probe = probe.parent()?.to_path_buf();
    }
    let out = Command::new("df").arg("-k").arg(&probe).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().nth(1)?;
    let kib: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
    Some(kib * 1024)
}

/// The Rust toolchain, or what to do about it.
fn toolchain(paths: &Paths) -> Result<Toolchain, String> {
    toolchain::find(paths).ok_or_else(|| {
        "No Rust toolchain (1.88 or later) was found. Open the launcher to set it up, or run `divaxctl setup`.".into()
    })
}

pub fn install(request: &Request) -> Result<(), String> {
    let paths = Paths::resolve();
    paths.ensure().map_err(|e| e.to_string())?;
    let settings = divax_core::Settings::load(&paths.config).unwrap_or_default();
    if request.rebuild {
        let game = request.game.unwrap_or(GameId::DivaX);
        let layout = match &request.install_dir {
            Some(dir) => Layout::for_game_in(&paths, game, dir),
            None => library::find_installed(&paths, &settings, game)
                .map(|i| i.layout)
                .unwrap_or_else(|| {
                    Layout::for_game_in(
                        &paths,
                        game,
                        &library::install_root(&paths, &settings.library),
                    )
                }),
        };
        return rebuild(request, &layout);
    }
    let root = match &request.install_dir {
        Some(dir) => dir.clone(),
        None => library::install_root(&paths, &settings.library),
    };
    install_from_folder(request, &paths, &root)
}

/// Install from a folder of decrypted game files: the only source DivaX takes.
fn install_from_folder(request: &Request, paths: &Paths, install_root: &Path) -> Result<(), String> {
    let started = Instant::now();
    stage(0);
    let source = &request.assets;
    if !source.is_dir() {
        return Err(format!("{} is not a folder.", source.display()));
    }
    // Make sure the chosen location (for example on an external disk) exists and is writable.
    std::fs::create_dir_all(install_root)
        .map_err(|e| format!("{}: {e}", install_root.display()))?;
    let probe = install_root.join(".divax-write-test");
    std::fs::write(&probe, b"")
        .map_err(|e| format!("Cannot write to install location {}: {e}", install_root.display()))?;
    let _ = std::fs::remove_file(&probe);

    // The application tree is the folder itself or its `app0/`.
    let app0_src = if source.join("app0/sce_sys").is_dir() {
        source.join("app0")
    } else {
        source.clone()
    };
    let sfo_path = app0_src.join("sce_sys/param.sfo");
    if !sfo_path.is_file() {
        return Err(format!(
            "{} has no sce_sys/param.sfo: point at a decrypted game folder.",
            app0_src.display()
        ));
    }
    let info = std::fs::read(&sfo_path)
        .ok()
        .and_then(|bytes| sfo::parse(&bytes).ok())
        .map(|sfo| AppInfo::from_sfo(&sfo));
    let detected = info
        .as_ref()
        .and_then(|i| GameId::from_title_id(&i.title_id))
        .unwrap_or(GameId::DivaX);
    let game = match request.game {
        Some(expected) if expected != detected => {
            return Err(format!(
                "This folder is {} ({}), not {}.",
                detected.spec().short_title,
                detected.spec().title_id,
                expected.spec().short_title
            ));
        }
        Some(expected) => expected,
        None => detected,
    };
    let layout = Layout::for_game_in(paths, game, install_root);

    // The code: `exec/eboot.elf` beside the application, or an `eboot.elf` next to `sce_sys`.
    let elf_dir = [source.clone(), source.join("exec")]
        .into_iter()
        .find(|dir| dir.join("eboot.elf").is_file())
        .ok_or_else(|| {
            format!(
                "{} has no eboot.elf: give a folder with the decrypted program (exec/eboot.elf).",
                source.display()
            )
        })?;

    let pick = |value: Option<String>, fallback: String| {
        value.filter(|v| !v.is_empty()).unwrap_or(fallback)
    };
    let title = pick(
        info.as_ref().map(|i| i.title.clone()),
        game.spec().title.to_string(),
    );
    let title_id = pick(
        info.as_ref().map(|i| i.title_id.clone()),
        game.spec().title_id.to_string(),
    );
    let version = info.as_ref().map(|i| i.app_version.clone()).unwrap_or_default();
    let content_id = info.as_ref().map(|i| i.content_id.clone()).unwrap_or_default();
    println!("{title} {title_id} · v{version}");

    let cargo = toolchain(paths)?;
    if !toolchain::developer_tools() {
        return Err(if cfg!(target_os = "macos") {
            "Apple's developer tools are missing. Open the launcher to set them up, or run `divaxctl setup`."
        } else {
            "No linker is set up. Open the launcher to set it up, or run `divaxctl setup`."
        }
        .into());
    }
    let need = (3u64 << 30) + (1u64 << 30);
    if let Some(free) = free_space(install_root)
        && free < need
    {
        return Err(format!(
            "Not enough disk space in {}: {:.1} GiB free, {:.1} GiB needed.",
            install_root.display(),
            gib(free),
            gib(need)
        ));
    }
    println!("Installing to {}", layout.root.display());
    println!("@install-dir {}", install_root.display());
    progress(0, 1.0, &format!("{title} · v{version}"));

    for dir in [
        &layout.raw,
        &layout.app0,
        &layout.exec,
        &layout.bin,
        &layout.workspace,
    ] {
        if dir.exists() {
            std::fs::remove_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
    }
    let _ = std::fs::remove_file(&layout.manifest);
    game::copy_tree(&app0_src, &layout.app0).map_err(|e| e.to_string())?;
    patch_cross_save_menu_strings(&layout.app0);
    std::fs::create_dir_all(&layout.exec).map_err(|e| e.to_string())?;
    std::fs::copy(elf_dir.join("eboot.elf"), layout.eboot())
        .map_err(|e| format!("{}: {e}", layout.eboot().display()))?;
    // Guest modules, when the folder has them decrypted: only ELF files are copied, never the
    // console's encrypted `.suprx` wrappers.
    std::fs::create_dir_all(layout.modules()).map_err(|e| e.to_string())?;
    let module_dir = [
        elf_dir.join("modules"),
        elf_dir.join("sce_module"),
        app0_src.join("sce_module"),
    ]
    .into_iter()
    .find(|dir| dir.is_dir());
    if let Some(dir) = module_dir {
        for entry in std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "elf") && path.is_file() {
                let name = entry.file_name();
                std::fs::copy(&path, layout.modules().join(&name))
                    .map_err(|e| format!("{}: {e}", path.display()))?;
            }
        }
    }

    stage(1);
    progress(1, 0.05, "analysing code");
    let functions = crate::recompile::recompile(
        &layout.eboot(),
        Some(&layout.modules()),
        &layout.workspace,
        layout.game,
    )?;
    progress(1, 1.0, &format!("{functions} functions translated to Rust"));
    build(&cargo, &layout, request.jobs, request.pgo)?;
    finish(
        &layout,
        Installed {
            title,
            title_id,
            content_id,
            version,
            ..Installed::default()
        },
        started,
    )?;
    shader_cache(&layout)
}

/// Only the native build, from the workspace and manifest an earlier install left.
fn rebuild(request: &Request, layout: &Layout) -> Result<(), String> {
    let started = Instant::now();
    stage(2);
    patch_cross_save_menu_strings(&layout.app0);
    let previous: Installed = std::fs::read_to_string(&layout.manifest)
        .ok()
        .and_then(|t| toml::from_str(&t).ok())
        .ok_or("No installation record; run a full install.")?;
    if !layout.eboot().exists() {
        return Err("No game code to rebuild; run a full install.".into());
    }
    let cargo = toolchain(&Paths::resolve())?;
    // Translated again: which engine functions the native layer replaces may have changed.
    stage(1);
    progress(1, 0.05, "analysing code");
    let functions = crate::recompile::recompile(
        &layout.eboot(),
        Some(&layout.modules()),
        &layout.workspace,
        layout.game,
    )?;
    progress(1, 1.0, &format!("{functions} functions translated to Rust"));
    build(&cargo, layout, request.jobs, request.pgo)?;
    finish(layout, previous, started)?;
    shader_cache(layout)
}

/// Apply fixed-length Cross-Save -> Custom Songs string-table patches in `app0/rom/lang/*/str_array.bin`
/// during install/rebuild so menu entries match Custom Songs at compile time without changing offsets.
fn patch_cross_save_menu_strings(app0: &Path) {
    let lang_dir = app0.join("rom").join("lang");
    let Ok(entries) = std::fs::read_dir(&lang_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path().join("str_array.bin");
        let Ok(mut data) = std::fs::read(&p) else {
            continue;
        };
        if divax_boot::io::patch_cross_save_labels(&mut data) > 0 {
            let _ = std::fs::write(&p, &data);
        }
    }
}

/// Stage 4: fill the shader cache with the installed program (`precache`). A failure here does not undo
/// the install: the game then compiles its shaders as it meets them.
fn shader_cache(layout: &Layout) -> Result<(), String> {
    stage(4);
    progress(4, 0.02, "starting the game without a window");
    let child = Command::new(layout.program())
        .arg("precache")
        .arg("--file")
        .arg(layout.eboot())
        .arg("--app")
        .arg(&layout.app0)
        .arg("--modules")
        .arg(layout.modules())
        .env("DIVAX_SHADER_CACHE_DIR", &layout.shaders)
        .current_dir(&layout.root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            eprintln!("precache: {e}");
            progress(4, 1.0, "skipped");
            return Ok(());
        }
    };
    let mut ready = None;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some("@programs"), Some(n), _) => {
                    progress(4, 0.1, &format!("{n} shader programs found"));
                }
                (Some("@warm"), Some(done), Some(total)) => {
                    let (d, t): (f64, f64) =
                        (done.parse().unwrap_or(0.0), total.parse().unwrap_or(1.0));
                    progress(
                        4,
                        0.15 + 0.85 * d / t.max(1.0),
                        &format!("compiling shaders {done}/{total}"),
                    );
                }
                (Some("@ready"), Some(n), _) => ready = n.parse::<usize>().ok(),
                _ => {}
            }
        }
    }
    let _ = child.wait();
    progress(
        4,
        1.0,
        &match ready {
            Some(n) => format!("{n} shader variants ready"),
            None => "skipped".to_string(),
        },
    );
    Ok(())
}

/// Put the built program into `bin/divax` (Linux, Windows).
#[cfg(not(target_os = "macos"))]
fn place_app(layout: &Layout, built: &Path) -> Result<(), String> {
    let program = layout.program();
    std::fs::create_dir_all(&layout.bin).map_err(|e| e.to_string())?;
    let staged = program.with_extension("new");
    std::fs::copy(built, &staged).map_err(|e| format!("{}: {e}", built.display()))?;
    std::fs::rename(&staged, &program).map_err(|e| e.to_string())?;
    let libraries = Paths::resolve().components.join("lib");
    if libraries.is_dir() {
        let to = layout.bin.join("lib");
        let _ = std::fs::remove_dir_all(&to);
        game::copy_tree(&libraries, &to).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Put the built program into `bin/DivaX.app` and sign the app (ad hoc).
#[cfg(target_os = "macos")]
fn place_app(layout: &Layout, built: &Path) -> Result<(), String> {
    divax_platform::bundle::place_macos_app(
        &layout.app(),
        &layout.bin,
        built,
        env!("CARGO_PKG_VERSION"),
    )
}

/// 3. Put the program in place, write the manifest, remove the build tree.
fn finish(layout: &Layout, mut installed: Installed, started: Instant) -> Result<(), String> {
    stage(3);
    let built = layout
        .workspace
        .join("target/release")
        .join(divax_core::toolchain::exe("divax"));
    place_app(layout, &built)?;
    progress(3, 0.5, "program in place");
    let eboot = std::fs::read(layout.eboot()).map_err(|e| e.to_string())?;
    installed.eboot_sha256 = hex(&sha256(&eboot));
    installed.functions = std::fs::read_to_string(layout.workspace.join("functions.txt"))
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(installed.functions);
    installed.installed_at = game::now();
    installed.save(layout).map_err(|e| e.to_string())?;
    if let Some(parent) = layout.root.parent() {
        let _ = divax_core::library::write_library_marker(parent);
    }
    // The build tree is several GiB and only the program is needed; the sources stay for a rebuild.
    let _ = std::fs::remove_dir_all(layout.workspace.join("target"));
    progress(
        3,
        1.0,
        &format!("done ({:.0} min)", started.elapsed().as_secs_f32() / 60.0),
    );
    Ok(())
}

/// Packages cargo will compile for the generated program, for the progress bar.
fn crate_count(cargo: &Toolchain, settings: &toolchain::BuildSettings, manifest: &Path) -> usize {
    let mut command = cargo.cargo();
    command.arg("tree");
    settings.apply(&mut command);
    let out = command
        .args([
            "--offline",
            "--prefix",
            "none",
            "-e",
            "normal,build",
            "--manifest-path",
        ])
        .arg(manifest)
        .args(["-p", "divax"])
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else { return 200 };
    let mut lines: Vec<&str> = std::str::from_utf8(&out.stdout)
        .unwrap_or("")
        .lines()
        .map(|l| l.trim_end_matches(" (*)"))
        .collect();
    lines.sort_unstable();
    lines.dedup();
    // Build scripts compile and run as units of their own.
    lines.len().max(50) + 4
}

fn build(cargo: &Toolchain, layout: &Layout, jobs: u32, pgo: bool) -> Result<(), String> {
    stage(2);
    let manifest = layout.workspace.join("Cargo.toml");
    // The runtime's lock file pins the crates setup fetched, so the build runs offline.
    let lock = layout.workspace.join("Cargo.lock");
    if !lock.exists()
        && let Some(runtime) = toolchain::runtime_source(&Paths::resolve())
    {
        let _ = std::fs::copy(runtime.join("Cargo.lock"), &lock);
    }
    let paths = Paths::resolve();
    if cfg!(target_os = "linux") && toolchain::system_cc().is_none() {
        // Kept in step with this divaxctl: the files are small.
        toolchain::prepare_linker(&paths)?;
    }
    let settings = toolchain::BuildSettings::new(
        &paths,
        cargo,
        toolchain::runtime_source(&paths).as_deref(),
    );
    if !settings.summary.is_empty() {
        eprintln!("building for {}", settings.summary);
    }
    if !pgo {
        return cargo_build(cargo, &settings, &manifest, jobs, (0.0, 1.0));
    }
    // Profile-guided, the way optimized distributions build: an instrumented
    // binary first, profiled on the game's own precache boot (guest execution,
    // shader translation and warm-up are most of what a launch does), then the
    // real build with the merged profile. Twice the compile time, worth it on
    // the machine doing the playing.
    eprintln!("PGO: instrumented build, precache profile, optimized rebuild");
    let pgo_dir = layout.workspace.join("pgo");
    let _ = std::fs::remove_dir_all(&pgo_dir);
    std::fs::create_dir_all(&pgo_dir).map_err(|e| e.to_string())?;
    let generate = with_flag(&settings, &format!("profile-generate={}", pgo_dir.display()));
    cargo_build(cargo, &generate, &manifest, jobs, (0.0, 0.35))?;
    progress(2, 0.4, "profiling (precache boot)");
    profile_workload(layout);
    progress(2, 0.5, "merging profile");
    match merge_profile(cargo, &pgo_dir) {
        Some(merged) => {
            let optimized = with_flag(&settings, &format!("profile-use={}", merged.display()));
            cargo_build(cargo, &optimized, &manifest, jobs, (0.5, 1.0))
        }
        None => {
            eprintln!("PGO: no usable profile; rebuilding plain");
            cargo_build(cargo, &settings, &manifest, jobs, (0.5, 1.0))
        }
    }
}

/// `settings` plus one `-C <flag>` in its encoded rustflags.
fn with_flag(settings: &toolchain::BuildSettings, flag: &str) -> toolchain::BuildSettings {
    let mut out = toolchain::BuildSettings {
        args: settings.args.clone(),
        env: settings.env.clone(),
        summary: settings.summary.clone(),
    };
    match out.env.iter_mut().find(|(k, _)| k == "CARGO_ENCODED_RUSTFLAGS") {
        Some((_, v)) => v.push_str(&format!("\u{1f}-C\u{1f}{flag}")),
        None => out
            .env
            .push(("CARGO_ENCODED_RUSTFLAGS".into(), ["-C", flag].join("\u{1f}"))),
    }
    out
}

/// One `cargo build` of the game binary, with progress scaled into `span` of stage 2.
fn cargo_build(
    cargo: &Toolchain,
    settings: &toolchain::BuildSettings,
    manifest: &Path,
    jobs: u32,
    span: (f64, f64),
) -> Result<(), String> {
    progress(2, span.0, "counting dependencies");
    let total = crate_count(cargo, settings, manifest);
    let mut command = cargo.cargo();
    command.arg("build");
    settings.apply(&mut command);
    let mut child = command
        .args(["--release", "--offline", "--bin", "divax", "-j"])
        .arg(jobs.max(1).to_string())
        .arg("--manifest-path")
        .arg(manifest)
        .env("CARGO_TERM_COLOR", "never")
        .env("CARGO_TERM_PROGRESS_WHEN", "never")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not start cargo: {e}"))?;
    let mut compiled = 0usize;
    let mut tail = Vec::new();
    if let Some(stderr) = child.stderr.take() {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let line = line.trim().to_string();
            if let Some(what) = line.strip_prefix("Compiling ") {
                compiled += 1;
                let name = what.split_whitespace().next().unwrap_or(what);
                progress(
                    2,
                    span.0 + (span.1 - span.0) * (compiled as f64 / total as f64).min(0.97),
                    name,
                );
            } else if !line.is_empty() {
                eprintln!("{line}");
                tail.push(line);
                if tail.len() > 20 {
                    tail.remove(0);
                }
            }
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("The native build failed:\n{}", tail.join("\n")));
    }
    progress(2, span.1, "built");
    Ok(())
}

/// Run the instrumented binary's precache boot so its profile data covers the
/// guest code, shader translation and warm-up paths. Bounded: killed if slow.
fn profile_workload(layout: &Layout) {
    let binary = layout
        .workspace
        .join("target/release")
        .join(if cfg!(windows) { "divax.exe" } else { "divax" });
    if !binary.is_file() {
        return;
    }
    let Ok(mut child) = Command::new(&binary)
        .arg("precache")
        .arg("--file")
        .arg(layout.eboot())
        .arg("--app")
        .arg(&layout.app0)
        .arg("--modules")
        .arg(layout.modules())
        .env("DIVAX_SHADER_CACHE_DIR", &layout.shaders)
        .current_dir(&layout.root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(240);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
}

/// Merge the workload's `.profraw` samples into one profile file with the
/// toolchain's `llvm-profdata`. `None` when it (or the samples) are missing.
fn merge_profile(cargo: &Toolchain, dir: &Path) -> Option<PathBuf> {
    let profraw: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "profraw"))
        .collect();
    if profraw.is_empty() {
        return None;
    }
    let merged = dir.join("merged.profdata");
    let status = Command::new(llvm_profdata(cargo)?)
        .arg("merge")
        .arg("-o")
        .arg(&merged)
        .args(&profraw)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    (status.success() && merged.is_file()).then_some(merged)
}

/// `llvm-profdata`: the toolchain's own (in its sysroot's rustlib bin), else one on PATH.
fn llvm_profdata(cargo: &Toolchain) -> Option<PathBuf> {
    if let Ok(out) = cargo.rustc().arg("--print").arg("sysroot").output()
        && out.status.success()
    {
        let sysroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        if let Ok(entries) = std::fs::read_dir(sysroot.join("lib/rustlib")) {
            for entry in entries.flatten() {
                let candidate = entry.path().join("bin/llvm-profdata");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    ["llvm-profdata", "llvm-profdata-21", "llvm-profdata-20", "llvm-profdata-19", "llvm-profdata-18", "llvm-profdata-17"]
        .iter()
        .find_map(|name| {
            let ok = Command::new(name)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            ok.then(|| PathBuf::from(name))
        })
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Cores to build with: every core but one, capped by RAM so small machines do not swap.
fn default_jobs() -> u32 {
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
    let free = cores.saturating_sub(1).max(1);
    // One generated crate plus rustc's buffers is about 2 GiB at peak.
    let memory = divax_core::toolchain::memory_bytes().unwrap_or(8 << 30);
    let by_memory = (memory / (2 << 30)).max(1) as u32;
    free.min(by_memory).max(1)
}

/// `divaxctl install --assets <decrypted folder> [--game divax|divaf2nd] [--jobs N]
/// [--install-dir <folder>] [--rebuild]`.
pub fn command(args: &[String]) -> std::process::ExitCode {
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let paths = Paths::resolve();
    let mut settings = divax_core::Settings::load(&paths.config).unwrap_or_default();
    let game = match value("--game") {
        Some(raw) => match GameId::parse(&raw) {
            Some(g) => Some(g),
            None => {
                println!("@error unknown game '{raw}' (expected divax, divaf2nd, or divaf)");
                return std::process::ExitCode::from(2);
            }
        },
        None => None,
    };
    let fallback_game = game.unwrap_or(settings.library.selected_game);
    let rebuild = args.iter().any(|a| a == "--rebuild");
    let pgo = args.iter().any(|a| a == "--pgo")
        || std::env::var_os("DIVAX_PGO").is_some_and(|v| !v.is_empty() && v != "0");
    let assets = value("--assets").map(PathBuf::from);
    if !rebuild && assets.is_none() {
        println!("@error --assets <folder> is required (or --rebuild)");
        return std::process::ExitCode::from(2);
    }
    let install_dir = value("--install-dir")
        .or_else(|| value("--dest"))
        .filter(|v| !v.trim().is_empty())
        .map(|v| library::expand_tilde(&v));
    let install_dir = install_dir.map(|dir| {
        if dir.is_absolute() {
            dir
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&dir))
                .unwrap_or(dir)
        }
    });
    if let Some(dir) = &install_dir
        && !rebuild
    {
        // Remember the chosen location so the launcher installs there next time too.
        settings.library.install_dir = dir.display().to_string();
        let _ = settings.save(&paths.config);
    }
    let jobs = value("--jobs")
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(default_jobs);
    let request = Request {
        assets: assets.unwrap_or_default(),
        jobs,
        rebuild,
        pgo,
        game: if rebuild { Some(fallback_game) } else { game },
        install_dir,
    };
    match install(&request) {
        Ok(()) => {
            println!("@done");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            for line in error.lines() {
                eprintln!("{line}");
            }
            println!("@error {}", error.lines().next().unwrap_or("unknown error"));
            std::process::ExitCode::FAILURE
        }
    }
}
