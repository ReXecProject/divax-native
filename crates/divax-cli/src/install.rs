//! `install`: everything between a PKG and a native program, in one command the launcher runs.
//!
//! 0. check: identity from the plaintext header (European base game, required version), the
//!    licence matches, the user's key file has the keys, enough disk space
//! 1. extract: the package's files, still PFS-encrypted
//! 2. pfs: the application tree decrypted with the licence's klicensee
//! 3. self: `eboot.bin` and the guest modules to ELF
//! 4. recompile: the code translated to a Rust workspace
//! 5. build: that workspace compiled to a native program
//! 6. finish: the program put in place, the manifest written, intermediates removed
//! 7. shader cache: the program boots once without a window to keep the game's shader programs,
//!    and every known shader variant is compiled, so the first start does not stutter
//!
//! Progress goes to stdout as `@stage <i> <name>`, `@progress <i> <0..1> <text>`, then `@done` or
//! `@error <text>`; everything else on stdout and stderr is a log line.

use divax_container::sfo::{self, AppInfo};
use divax_container::{keys, pfs, pkg, rif};
use divax_core::Paths;
use divax_core::game::{self, GameId, Installed, Layout};
use divax_core::toolchain::{self, Toolchain};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use divax_core::game::INSTALL_STAGES as STAGES;

pub struct Request {
    pub pkg: PathBuf,
    pub license: PathBuf,
    /// A folder of an already-decrypted game, used instead of a package.
    pub assets: Option<PathBuf>,
    /// External unpacking and decryption tools (never bundled: the player brings them).
    pub pkg2zip: Option<PathBuf>,
    pub psvpfsparser: Option<PathBuf>,
    /// What `psvpfsparser -f` takes: the player's F00D cache file or endpoint.
    pub f00d: Option<String>,
    pub jobs: u32,
    /// Only stages 4–7, from the decrypted files a previous install left.
    pub rebuild: bool,
    /// Target game (`--game divax|divaf2nd`). For full installs, inferred from the PKG if omitted.
    pub game: Option<GameId>,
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
    if request.rebuild {
        let game = request.game.unwrap_or(GameId::DivaX);
        let layout = Layout::for_game(&paths, game);
        return rebuild(request, &layout);
    }
    if request.assets.is_some() || request.pkg2zip.is_some() {
        return install_from_source(request, &paths);
    }
    let started = Instant::now();

    // 0. check
    stage(0);
    let info =
        pkg::identify(&request.pkg).map_err(|e| format!("Could not read the package: {e}"))?;
    println!("{}", info.summary());
    let detected = game::check_identity(
        &info.title_id,
        &info.content_id,
        &info.app_version,
        info.kind == pkg::Kind::Patch,
    )?;
    if let Some(expected) = request.game
        && expected != detected
    {
        game::check_identity_for(
            expected,
            &info.title_id,
            &info.content_id,
            &info.app_version,
            info.kind == pkg::Kind::Patch,
        )?;
    }
    let layout = Layout::for_game(&paths, detected);
    let licence = rif::Licence::read(&request.license)
        .map_err(|e| format!("Could not read the licence (work.bin): {e}"))?;
    if licence.content_id != info.content_id {
        return Err(format!(
            "The licence is for another package: licence {}, package {}",
            licence.content_id, info.content_id
        ));
    }
    if keys::pkg_vita_key(info.key_type).is_none() {
        return Err(format!(
            "No package key for revision {}. Put your keys.txt next to the package or in the data folder, or pass it with `--keys <file>`.",
            info.key_type
        ));
    }
    if let Some(file) = std::env::var_os("DIVAX_KEYS_FILE")
        && let Ok(found) = keys::KeySet::from_path(Path::new(&file))
        && !found.decrypts_programs()
    {
        return Err("The keys open the package but not the game's programs: SELF and NPDRM keys are missing from your keys.txt.".into());
    }
    let cargo = toolchain(&paths)?;
    if !toolchain::developer_tools() {
        return Err(if cfg!(target_os = "macos") {
            "Apple's developer tools are missing. Open the launcher to set them up, or run `divaxctl setup`."
        } else {
            "No linker is set up. Open the launcher to set it up, or run `divaxctl setup`."
        }
        .into());
    }
    {
        // Peak space is either raw + app0 during unpack (~2x package size) or app0 + Cargo
        // build artefacts (~3 GiB) during compilation, plus 1 GiB of headroom.
        let need = (info.total_size * 2).max(info.total_size + (3u64 << 30)) + (1u64 << 30);
        if let Some(free) = free_space(&paths.library)
            && free < need
        {
            return Err(format!(
                "Not enough disk space: {:.1} GiB free, {:.1} GiB needed.",
                gib(free),
                gib(need)
            ));
        }
    }
    progress(0, 1.0, &format!("{} · v{}", info.title, info.app_version));

    {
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
        extract(request, &layout)?;
        decrypt_pfs(&layout, &licence)?;
        decrypt_selfs(&layout, &licence)?;
        stage(4);
        progress(4, 0.05, "analysing code");
        let functions = crate::recompile::recompile(
            &layout.eboot(),
            Some(&layout.modules()),
            &layout.workspace,
            layout.game,
        )?;
        progress(4, 1.0, &format!("{functions} functions translated to Rust"));
    }

    build(&cargo, &layout, request.jobs)?;

    finish(
        &layout,
        Installed {
            title: info.title.clone(),
            title_id: info.title_id.clone(),
            content_id: info.content_id.clone(),
            version: info.app_version.clone(),
            ..Installed::default()
        },
        started,
    )?;
    shader_cache(&layout)
}

/// A game from a decrypted folder, or from a package unpacked by `pkg2zip` and decrypted by
/// `psvpfsparser` (the player's own tools; nothing of Sony's is in DivaX).
fn install_from_source(request: &Request, paths: &Paths) -> Result<(), String> {
    let started = Instant::now();
    stage(0);
    let cargo = toolchain(paths)?;
    if !toolchain::developer_tools() {
        return Err(if cfg!(target_os = "macos") {
            "Apple's developer tools are missing. Open the launcher to set them up, or run `divaxctl setup`."
        } else {
            "No linker is set up. Open the launcher to set it up, or run `divaxctl setup`."
        }
        .into());
    }

    let mut staging: Option<PathBuf> = None;
    let source = if let Some(folder) = &request.assets {
        if !folder.is_dir() {
            return Err(format!("{} is not a folder.", folder.display()));
        }
        folder.clone()
    } else {
        let pkg2zip = request
            .pkg2zip
            .as_ref()
            .ok_or("--pkg2zip is needed to unpack a package")?;
        let parser = request
            .psvpfsparser
            .as_ref()
            .ok_or("--psvpfsparser is needed to decrypt a package")?;
        if request.pkg.as_os_str().is_empty() || request.license.as_os_str().is_empty() {
            return Err("A package needs both --pkg and --license".into());
        }
        let root = std::env::temp_dir().join(format!("divax-unpack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        progress(0, 0.10, "extracting the package (pkg2zip)");
        run_tool(pkg2zip, &["-x".into(), request.pkg.clone().into_os_string()], &root)?;
        let extracted = single_dir(&root)?;
        let package_dir = extracted.join("sce_sys/package");
        std::fs::create_dir_all(&package_dir).map_err(|e| e.to_string())?;
        std::fs::copy(&request.license, package_dir.join("work.bin"))
            .map_err(|e| format!("Could not place work.bin: {e}"))?;
        let decrypted = root.join("decrypted");
        progress(0, 0.55, "decrypting the file system (psvpfsparser)");
        let mut args: Vec<std::ffi::OsString> = vec![
            "-i".into(),
            extracted.clone().into_os_string(),
            "-o".into(),
            decrypted.clone().into_os_string(),
        ];
        if let Some(f00d) = &request.f00d
            && !f00d.is_empty()
        {
            args.push("-f".into());
            args.push(f00d.into());
        }
        run_tool(parser, &args, &root)?;
        if !decrypted.is_dir() {
            return Err(format!("psvpfsparser wrote no {} folder.", decrypted.display()));
        }
        staging = Some(root);
        decrypted
    };

    // The folder may be the application itself or hold it under `app0/`.
    let app0_src = if source.join("app0/sce_sys").is_dir() {
        source.join("app0")
    } else {
        source.clone()
    };
    if !app0_src.join("sce_sys").exists()
        && !app0_src.join("eboot.bin").exists()
        && !app0_src.join("eboot.elf").exists()
    {
        return Err(format!(
            "{} does not look like a game folder (no sce_sys, eboot.bin or eboot.elf).",
            app0_src.display()
        ));
    }
    let game = request.game.unwrap_or(GameId::DivaX);
    let layout = Layout::for_game(paths, game);
    let info = std::fs::read(app0_src.join("sce_sys/param.sfo"))
        .ok()
        .and_then(|bytes| sfo::parse(&bytes).ok())
        .map(|sfo| AppInfo::from_sfo(&sfo));
    let pick = |value: Option<String>, fallback: String| value.filter(|v| !v.is_empty()).unwrap_or(fallback);
    let title = pick(info.as_ref().map(|i| i.title.clone()), game.spec().title.to_string());
    let title_id = pick(info.as_ref().map(|i| i.title_id.clone()), game.spec().title_id.to_string());
    let version = info.as_ref().map(|i| i.app_version.clone()).unwrap_or_default();
    let content_id = info.as_ref().map(|i| i.content_id.clone()).unwrap_or_default();
    println!("{title} {title_id} · v{version}");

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
    let exec_src = source.join("exec");
    if exec_src.join("eboot.elf").is_file() {
        game::copy_tree(&exec_src, &layout.exec).map_err(|e| e.to_string())?;
    } else {
        if request.license.as_os_str().is_empty() {
            return Err("This folder still holds an encrypted eboot.bin: point at a folder with exec/eboot.elf, or give the work.bin licence and your keys.".into());
        }
        let licence = rif::Licence::read(&request.license)
            .map_err(|e| format!("Could not read the licence (work.bin): {e}"))?;
        decrypt_selfs(&layout, &licence)?;
    }
    stage(4);
    progress(4, 0.05, "analysing code");
    let functions = crate::recompile::recompile(
        &layout.eboot(),
        Some(&layout.modules()),
        &layout.workspace,
        layout.game,
    )?;
    progress(4, 1.0, &format!("{functions} functions translated to Rust"));
    build(&cargo, &layout, request.jobs)?;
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
    if let Some(root) = staging {
        let _ = std::fs::remove_dir_all(root);
    }
    shader_cache(&layout)
}

/// Run one of the player's tools in `cwd`, failing on a non-zero exit.
fn run_tool(exe: &Path, args: &[std::ffi::OsString], cwd: &Path) -> Result<(), String> {
    let out = Command::new(exe)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("Could not run {}: {e}", exe.display()))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{} failed: {}",
            exe.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// The one folder a tool wrote into `root`.
fn single_dir(root: &Path) -> Result<PathBuf, String> {
    let mut dirs = std::fs::read_dir(root)
        .map_err(|e| format!("{}: {e}", root.display()))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir());
    let first = dirs.next().ok_or("pkg2zip wrote no folder")?;
    if dirs.next().is_some() {
        return Err("pkg2zip wrote more than one folder; clear the temporary folder and retry".into());
    }
    Ok(first)
}

/// Only the native build, from the workspace and manifest an earlier install left.
fn rebuild(request: &Request, layout: &Layout) -> Result<(), String> {
    let started = Instant::now();
    stage(5);
    let previous: Installed = std::fs::read_to_string(&layout.manifest)
        .ok()
        .and_then(|t| toml::from_str(&t).ok())
        .ok_or("No installation record; run a full install.")?;
    if !layout.eboot().exists() {
        return Err("No game code to rebuild; run a full install.".into());
    }
    let cargo = toolchain(&Paths::resolve())?;
    // Translated again: which engine functions the native layer replaces may have changed.
    stage(4);
    progress(4, 0.05, "analysing code");
    let functions = crate::recompile::recompile(
        &layout.eboot(),
        Some(&layout.modules()),
        &layout.workspace,
        layout.game,
    )?;
    progress(4, 1.0, &format!("{functions} functions translated to Rust"));
    build(&cargo, layout, request.jobs)?;
    finish(layout, previous, started)?;
    shader_cache(layout)
}

/// Stage 7: fill the shader cache with the installed program (`precache`). A failure here does not undo
/// the install: the game then compiles its shaders as it meets them.
fn shader_cache(layout: &Layout) -> Result<(), String> {
    stage(7);
    progress(7, 0.02, "starting the game without a window");
    let child = Command::new(layout.program())
        .arg("precache")
        .arg("--file")
        .arg(layout.eboot())
        .arg("--app")
        .arg(&layout.app0)
        .arg("--modules")
        .arg(layout.modules())
        .current_dir(&layout.root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            eprintln!("precache: {e}");
            progress(7, 1.0, "skipped");
            return Ok(());
        }
    };
    let mut ready = None;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some("@programs"), Some(n), _) => {
                    progress(7, 0.1, &format!("{n} shader programs found"));
                }
                (Some("@warm"), Some(done), Some(total)) => {
                    let (d, t): (f64, f64) =
                        (done.parse().unwrap_or(0.0), total.parse().unwrap_or(1.0));
                    progress(
                        7,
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
        7,
        1.0,
        &match ready {
            Some(n) => format!("{n} shader variants ready"),
            None => "skipped".to_string(),
        },
    );
    Ok(())
}

/// The game's `Info.plist`. The games category is what lets macOS turn Game Mode on (full
/// screen only): the CPU and GPU go to the game first, and Bluetooth controllers and AirPods get
/// a faster polling rate.
#[cfg(target_os = "macos")]
const GAME_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>DivaX</string>
  <key>CFBundleDisplayName</key><string>DivaX</string>
  <key>CFBundleIdentifier</key><string>org.divax.game</string>
  <key>CFBundleExecutable</key><string>divax</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>VERSION</string>
  <key>CFBundleVersion</key><string>VERSION</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category-games</string>
  <key>LSSupportsGameMode</key><true/>
  <key>GCSupportsGameMode</key><true/>
  <key>GCSupportsControllerUserInteraction</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><false/>
</dict></plist>
"#;

/// Put the built program into `bin/divax` (Linux, Windows).
#[cfg(not(target_os = "macos"))]
fn place_app(layout: &Layout, built: &Path) -> Result<(), String> {
    let program = layout.program();
    std::fs::create_dir_all(&layout.bin).map_err(|e| e.to_string())?;
    // A new file renamed over the old one: a running copy keeps its own.
    let staged = program.with_extension("new");
    std::fs::copy(built, &staged).map_err(|e| format!("{}: {e}", built.display()))?;
    std::fs::rename(&staged, &program).map_err(|e| e.to_string())?;
    // The libraries DivaX carries, in `bin/lib`, where the program looks first.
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
    let app = layout.app();
    let macos = app.join("Contents/MacOS");
    std::fs::create_dir_all(&macos).map_err(|e| e.to_string())?;
    let program = macos.join("divax");
    // Copied beside it and renamed over: a new file, not new bytes in the old one. macOS keeps the
    // code signature of a file it has run, and kills a program whose bytes changed under it.
    let staged = program.with_extension("new");
    std::fs::copy(built, &staged).map_err(|e| format!("{}: {e}", built.display()))?;
    std::fs::rename(&staged, &program).map_err(|e| e.to_string())?;
    std::fs::write(
        app.join("Contents/Info.plist"),
        GAME_PLIST.replace("VERSION", env!("CARGO_PKG_VERSION")),
    )
    .map_err(|e| e.to_string())?;
    if let Some(icon) = app_icon() {
        let resources = app.join("Contents/Resources");
        let _ = std::fs::create_dir_all(&resources);
        let _ = std::fs::copy(icon, resources.join("AppIcon.icns"));
    }
    // The ad-hoc signature covers the Info.plist too; without one macOS may not read the app's
    // category.
    let _ = Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(&app)
        .stderr(Stdio::null())
        .status();
    // Registered with Launch Services at once, so macOS knows its category before its first run.
    let _ = Command::new(
        "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
    )
    .arg("-f")
    .arg(&app)
    .stderr(Stdio::null())
    .status();
    // The bare program of an older install.
    let _ = std::fs::remove_file(layout.bin.join("divax"));
    Ok(())
}

/// The launcher's icon, when this runs from inside `DivaX Native.app`.
#[cfg(target_os = "macos")]
fn app_icon() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let icon = exe.parent()?.parent()?.join("Resources/AppIcon.icns");
    icon.exists().then_some(icon)
}

/// 6. Put the program in place, write the manifest, remove the build tree.
fn finish(layout: &Layout, mut installed: Installed, started: Instant) -> Result<(), String> {
    stage(6);
    let built = layout
        .workspace
        .join("target/release")
        .join(divax_core::toolchain::exe("divax"));
    place_app(layout, &built)?;
    progress(6, 0.5, "program in place");
    let eboot = std::fs::read(layout.eboot()).map_err(|e| e.to_string())?;
    installed.eboot_sha256 = hex(&sha256(&eboot));
    installed.functions = std::fs::read_to_string(layout.workspace.join("functions.txt"))
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(installed.functions);
    installed.installed_at = game::now();
    installed.save(layout).map_err(|e| e.to_string())?;
    // The build tree is several GiB and only the program is needed; the sources stay for a rebuild.
    let _ = std::fs::remove_dir_all(layout.workspace.join("target"));
    progress(
        6,
        1.0,
        &format!("done ({:.0} min)", started.elapsed().as_secs_f32() / 60.0),
    );
    Ok(())
}

fn extract(request: &Request, layout: &Layout) -> Result<(), String> {
    stage(1);
    let mut package = pkg::Pkg::open(&request.pkg).map_err(|e| {
        format!("Could not decrypt the package; the pkg_rev key may be wrong for it ({e})")
    })?;
    let total: u64 = package.entries().iter().map(|e| e.size).sum::<u64>().max(1);
    let mut done = 0u64;
    let mut last = Instant::now();
    let licence = std::fs::read(&request.license).map_err(|e| e.to_string())?;
    let report = package
        .extract(&layout.raw, Some(&licence), None, |entry, size| {
            done += size;
            if last.elapsed() > Duration::from_millis(200) {
                last = Instant::now();
                progress(1, done as f64 / total as f64, &entry.name);
            }
        })
        .map_err(|e| format!("Could not extract the package: {e}"))?;
    progress(
        1,
        1.0,
        &format!("{} files, {:.2} GiB", report.files, gib(report.bytes)),
    );
    Ok(())
}

fn decrypt_pfs(layout: &Layout, licence: &rif::Licence) -> Result<(), String> {
    stage(2);
    let total = game::tree_size(&layout.raw).max(1);
    if !pfs::is_pfs_image(&layout.raw) {
        // Not PFS-protected: the extracted tree is the application.
        std::fs::rename(&layout.raw, &layout.app0).map_err(|e| e.to_string())?;
        progress(2, 1.0, "no PFS");
        return Ok(());
    }
    let (raw, app0, key) = (layout.raw.clone(), layout.app0.clone(), licence.klicensee);
    let worker = std::thread::spawn(move || pfs::decrypt_tree(&raw, &app0, &key));
    while !worker.is_finished() {
        std::thread::sleep(Duration::from_millis(700));
        let done = game::tree_size(&layout.app0);
        progress(
            2,
            done as f64 / total as f64,
            &format!("{:.2} GiB", gib(done)),
        );
    }
    let report = worker
        .join()
        .map_err(|_| "the PFS thread crashed".to_string())?
        .map_err(|e| format!("Could not decrypt the file system: {e}"))?;
    let _ = std::fs::remove_dir_all(&layout.raw);
    progress(
        2,
        1.0,
        &format!(
            "{} files decrypted, {} copied",
            report.decrypted, report.copied
        ),
    );
    Ok(())
}

fn decrypt_selfs(layout: &Layout, licence: &rif::Licence) -> Result<(), String> {
    stage(3);
    let mut jobs = vec![(layout.app0.join("eboot.bin"), layout.eboot())];
    for name in layout.game.spec().guest_modules {
        let src = layout.app0.join(format!("sce_module/{name}.suprx"));
        if src.is_file() {
            jobs.push((src, layout.modules().join(format!("{name}.elf"))));
        }
    }
    let count = jobs.len();
    for (i, (from, to)) in jobs.into_iter().enumerate() {
        let name = from
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        divax_container::self_decrypt::decrypt_file(&from, &to, Some(&licence.klicensee)).map_err(
            |e| format!("Could not decrypt {name}: {e} (the key file may lack SELF keys)"),
        )?;
        progress(3, (i + 1) as f64 / count as f64, &name);
    }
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

fn build(cargo: &Toolchain, layout: &Layout, jobs: u32) -> Result<(), String> {
    stage(5);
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
    progress(5, 0.0, "counting dependencies");
    let total = crate_count(cargo, &settings, &manifest);
    let mut command = cargo.cargo();
    command.arg("build");
    settings.apply(&mut command);
    let mut child = command
        .args(["--release", "--offline", "--bin", "divax", "-j"])
        .arg(jobs.max(1).to_string())
        .arg("--manifest-path")
        .arg(&manifest)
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
                progress(5, (compiled as f64 / total as f64).min(0.97), name);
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
    progress(5, 1.0, "built");
    Ok(())
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `divaxctl install [--game divax|divaf2nd] --pkg <pkg> --license <work.bin> [--keys <file>] [--jobs N] [--rebuild]`.
pub fn command(args: &[String]) -> std::process::ExitCode {
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let settings = divax_core::Settings::load(&Paths::resolve().config).unwrap_or_default();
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
    let pkg = value("--pkg")
        .or_else(|| Some(settings.library.pkg_for(fallback_game).to_string()).filter(|s| !s.is_empty()));
    let license = value("--license")
        .or_else(|| Some(settings.library.license_for(fallback_game).to_string()).filter(|s| !s.is_empty()));
    let rebuild = args.iter().any(|a| a == "--rebuild");
    let assets = value("--assets").map(PathBuf::from);
    let pkg2zip = value("--pkg2zip").map(PathBuf::from);
    let psvpfsparser = value("--psvpfsparser").map(PathBuf::from);
    let f00d = value("--f00d");
    let from_source = assets.is_some() || pkg2zip.is_some();
    let (pkg, license) = if rebuild || from_source {
        (pkg.unwrap_or_default(), license.unwrap_or_default())
    } else {
        let (Some(pkg), Some(license)) = (pkg, license) else {
            println!("@error --pkg and --license are required (or --assets <folder>)");
            return std::process::ExitCode::from(2);
        };
        (pkg, license)
    };
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
    let jobs = value("--jobs")
        .and_then(|v| v.parse().ok())
        // Generated crates take ~1.5 GiB each to optimise; half the cores keeps 8 GiB machines safe.
        .unwrap_or((cores / 2).max(1));
    let request = Request {
        pkg: pkg.into(),
        license: license.into(),
        assets,
        pkg2zip,
        psvpfsparser,
        f00d,
        jobs,
        rebuild,
        game: if rebuild { Some(fallback_game) } else { game },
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
