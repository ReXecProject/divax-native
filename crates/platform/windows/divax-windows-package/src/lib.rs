//! `divaxctl install --windows`: the installed game, compiled for Windows (x86-64, MSVC
//! ABI, statically linked CRT) and staged as one folder a Windows user can run as-is —
//! `divax.exe` beside `Game/<TitleId>/` — ready for native Windows or for Proton/Wine.
//!
//! On a Windows host this is a plain cargo build. Everywhere else it cross-builds with
//! `cargo-xwin` (the MSVC CRT and Windows SDK are downloaded into the DivaX toolchain cache
//! on first use, like the Android NDK): no Windows machine or SDK install needed.
//!
//! Progress goes to stdout as `@progress 5 …`, then `@windows <bundle folder>` and
//! `@done` or `@error <text>`, like the Android and Xbox builders.

use divax_core::Paths;
use divax_core::game::{GameId, Layout};
use divax_core::toolchain::{self, Toolchain};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

pub const TARGET_TRIPLE: &str = "x86_64-pc-windows-msvc";

fn progress(fraction: f64, text: &str) {
    println!("@progress 5 {:.3} {text}", fraction.clamp(0.0, 1.0));
}

/// Where `cargo-xwin` puts the downloaded CRT/SDK, by design (not the user cache dir, so
/// finding the OneCore CRT below is deterministic).
pub fn xwin_cache_dir(paths: &Paths) -> PathBuf {
    paths.components.join("xwin-cache")
}

/// The `cargo-xwin` binary: on PATH or in the cargo home of `tc`; installed on demand.
pub fn ensure_cargo_xwin(tc: &Toolchain) -> Result<PathBuf, String> {
    let exe = toolchain::exe("cargo-xwin");
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = tc.env.iter().find(|(k, _)| *k == "CARGO_HOME").map(|(_, v)| v.clone()) {
        candidates.push(home.join("bin").join(&exe));
    }
    if let Some(home) = std::env::var_os("CARGO_HOME") {
        candidates.push(PathBuf::from(home).join("bin").join(&exe));
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".cargo/bin").join(&exe));
    }
    candidates.extend(
        std::env::split_paths(&toolchain::search_path(tc.cargo.parent()))
            .map(|d| d.join(&exe)),
    );
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Ok(found);
    }
    progress(0.06, "installing cargo-xwin (Windows cross-builds)");
    eprintln!("installing cargo-xwin into the cargo home of this toolchain");
    let status = tc
        .cargo()
        .args(["install", "--locked", "cargo-xwin"])
        .stdout(Stdio::null())
        .status()
        .map_err(|e| format!("Could not start cargo to install cargo-xwin: {e}"))?;
    if !status.success() {
        return Err(
            "Installing cargo-xwin failed. Install it manually (`cargo install --locked cargo-xwin`) \
             or run this on Windows, where cargo builds natively."
                .into(),
        );
    }
    // Re-run the search: freshly installed is in the cargo home `tc` already names.
    let exe_name = toolchain::exe("cargo-xwin");
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = tc.env.iter().find(|(k, _)| *k == "CARGO_HOME").map(|(_, v)| v.clone()) {
        candidates.push(home.join("bin").join(&exe_name));
    }
    if let Some(home) = std::env::var_os("CARGO_HOME") {
        candidates.push(PathBuf::from(home).join("bin").join(&exe_name));
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".cargo/bin").join(&exe_name));
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| "cargo-xwin was installed but does not run.".to_string())
}

/// `rustup target add` for the cross target, through the toolchain's own rustup when it has one.
pub fn ensure_windows_target(tc: &Toolchain, triple: &str) -> Result<(), String> {
    let rustup = tc.cargo.with_file_name(toolchain::exe("rustup"));
    if !rustup.is_file() {
        return Err(format!(
            "rustup was not found beside {}; install the target with `rustup target add {triple}`.",
            tc.cargo.display()
        ));
    }
    let mut cmd = Command::new(&rustup);
    for (k, v) in &tc.env {
        cmd.env(k, v);
    }
    cmd.env("PATH", toolchain::search_path(tc.cargo.parent()));
    let status = cmd
        .args(["target", "add", triple])
        .stdout(Stdio::null())
        .status()
        .map_err(|e| format!("Could not run rustup: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Installing the {triple} standard library failed (online?)."))
    }
}

/// Fetch the workspace's crates for the Windows target, so the offline build below has them
/// (host fetches alone miss the Windows-only dependencies).
fn fetch_for_target(tc: &Toolchain, layout: &Layout) -> Result<(), String> {
    progress(0.12, "fetching crates for Windows");
    let status = tc
        .cargo()
        .args([
            "fetch",
            "--target",
            TARGET_TRIPLE,
            "--manifest-path",
        ])
        .arg(layout.workspace.join("Cargo.toml"))
        .stdout(Stdio::null())
        .status()
        .map_err(|e| format!("Could not start cargo fetch: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("Fetching crates for Windows failed (is the computer online?).".into())
    }
}

/// Compile the generated workspace's `divax` binary for Windows. `cross` builds through
/// cargo-xwin; a Windows host builds natively. The CRT is linked in either way, so the
/// resulting exe needs no Visual C++ Redistributable (what `bundle-windows.ps1` ships).
fn build_windows(
    tc: &Toolchain,
    layout: &Layout,
    jobs: u32,
    cross: bool,
) -> Result<PathBuf, String> {
    let manifest = layout.workspace.join("Cargo.toml");
    let paths = Paths::resolve();
    let settings =
        toolchain::BuildSettings::new(&paths, tc, toolchain::runtime_source(&paths).as_deref());

    let cpu = toolchain::target_cpu().unwrap_or_else(|| "x86-64-v3".into());
    let rustflags = [
        "-C",
        &format!("target-cpu={cpu}"),
        "-C",
        "target-feature=+crt-static",
    ]
    .join("\u{1f}");

    let mut command = if cross {
        ensure_cargo_xwin(tc)?;
        ensure_windows_target(tc, TARGET_TRIPLE)?;
        // `cargo xwin build …`: the subcommand finds cargo-xwin on the PATH `tc.cargo()`
        // already builds (the cargo home and the usual bin dirs).
        let mut c = tc.cargo();
        c.args(["xwin", "build"]);
        c.env("XWIN_CACHE_DIR", xwin_cache_dir(&paths));
        c
    } else {
        let mut c = tc.cargo();
        c.arg("build");
        c
    };
    // Vendored-crates config and friends from the build settings (their rustflags are the
    // host's and include a GNU rpath argument the MSVC linker would reject, hence our own).
    command.args(&settings.args);
    command
        .args(["--release", "--offline", "-p", "divax", "--bin", "divax", "--target", TARGET_TRIPLE, "-j"])
        .arg(jobs.max(1).to_string())
        .arg("--manifest-path")
        .arg(&manifest)
        .env("CARGO_ENCODED_RUSTFLAGS", &rustflags)
        .env_remove("RUSTFLAGS");
    if cross {
        // cargo-xwin derives the linker/CC environment itself; keep the host's CC out of it.
        command.env_remove("CC");
        command.env_remove("CFLAGS");
    }

    progress(0.25, "compiling the game for Windows (x86-64, MSVC)");
    eprintln!(
        "compiling {} for Windows ({TARGET_TRIPLE}, cpu={cpu}, crt-static{})",
        layout.game.spec().title,
        if cross { ", via cargo-xwin" } else { "" }
    );
    let status = command
        .status()
        .map_err(|e| format!("Could not start the Windows build: {e}"))?;
    if !status.success() {
        return Err("The Windows build failed.".into());
    }
    let exe = layout
        .workspace
        .join("target")
        .join(TARGET_TRIPLE)
        .join("release")
        .join("divax.exe");
    if exe.is_file() {
        Ok(exe)
    } else {
        Err(format!("{} was not built", exe.display()))
    }
}

/// Stage `<bundle>/divax.exe` + `<bundle>/Game/<TitleId>/{app0,exec}`: the folder a player
/// runs (native Windows, or Proton/Wine with `DIVAX_DATA_DIR` pointed at the bundle).
fn stage_bundle(layout: &Layout, exe: &Path) -> Result<PathBuf, String> {
    progress(0.82, "staging the Windows bundle folder");
    let bundle = layout.workspace.join("windows");
    if bundle.exists() {
        std::fs::remove_dir_all(&bundle).map_err(|e| format!("{}: {e}", bundle.display()))?;
    }
    let game_dst = bundle.join("Game").join(layout.game.spec().title_id);
    std::fs::create_dir_all(&game_dst).map_err(|e| format!("{}: {e}", game_dst.display()))?;
    divax_core::game::copy_tree(&layout.app0, &game_dst.join("app0"))
        .map_err(|e| e.to_string())?;
    divax_core::game::copy_tree(&layout.exec, &game_dst.join("exec"))
        .map_err(|e| e.to_string())?;
    std::fs::copy(exe, bundle.join("divax.exe"))
        .map_err(|e| format!("copy {}: {e}", exe.display()))?;
    let readme = format!(
        "DivaX Native — {} for Windows ({}).\n\n\
         Native Windows: run divax.exe in this folder (data, saves and shader cache stay here).\n\
         Proton / Wine:  DIVAX_DATA_DIR=<this folder> wine divax.exe\n\
         (Steam: add divax.exe as a non-Steam game and set its launch options to\n\
          DIVAX_DATA_DIR=\"<this folder>\" %command%.)\n",
        layout.game.spec().title, TARGET_TRIPLE
    );
    std::fs::write(bundle.join("README.txt"), readme).map_err(|e| e.to_string())?;
    Ok(bundle)
}

fn install(args: &[String]) -> Result<PathBuf, String> {
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let paths = Paths::resolve();
    let settings = divax_core::Settings::load(&paths.config).unwrap_or_default();
    let game = match value("--game") {
        Some(raw) => GameId::parse(&raw)
            .ok_or_else(|| format!("Unknown game '{raw}' (expected divax, divaf2nd, or divaf)."))?,
        None => settings.library.selected_game,
    };
    let layout = divax_core::library::find_installed(&paths, &settings, game)
        .map(|i| i.layout)
        .unwrap_or_else(|| Layout::for_game(&paths, game));
    if !layout.eboot().is_file() || !layout.app0.is_dir() {
        return Err(format!(
            "Install {} on this computer first, then build it for Windows.",
            game.spec().title
        ));
    }
    let tc = toolchain::find(&paths)
        .ok_or("No Rust toolchain: run DivaX's setup (`divaxctl setup`) first.")?;
    let cross = !cfg!(windows);
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
    let jobs = value("--jobs").and_then(|v| v.parse().ok()).unwrap_or_else(|| {
        // Every core but one, capped by RAM (~2 GiB per job at peak), like the PC build.
        let by_cores = cores.saturating_sub(1).max(1);
        let by_ram = (toolchain::memory_bytes().unwrap_or(8 << 30) / (2 << 30)).max(1) as u32;
        by_cores.min(by_ram).max(1)
    });
    progress(0.04, "checking the Windows toolchain");
    let exe = if has("--no-build") {
        let existing = layout
            .workspace
            .join("target")
            .join(TARGET_TRIPLE)
            .join("release")
            .join("divax.exe");
        if !existing.is_file() {
            return Err(format!("{} not found (run without --no-build first)", existing.display()));
        }
        existing
    } else {
        if cross {
            fetch_for_target(&tc, &layout)?;
        }
        build_windows(&tc, &layout, jobs, cross)?
    };
    progress(0.80, "staging bundle");
    let bundle = stage_bundle(&layout, &exe)?;
    eprintln!("wrote {}", bundle.display());
    println!("@windows {}", bundle.display());
    progress(1.0, "Windows bundle ready");
    Ok(bundle)
}

/// `divaxctl install --windows [--jobs N] [--no-build]`: a Windows .exe of the installed
/// game in a runnable folder (native Windows or Proton).
pub fn command(args: &[String]) -> ExitCode {
    match install(args) {
        Ok(_) => {
            println!("@done");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            println!("@error {}", error.lines().next().unwrap_or("Windows build failed"));
            ExitCode::FAILURE
        }
    }
}
