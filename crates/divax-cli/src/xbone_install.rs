//! `divaxctl install --xbone`: builds the installed game for Xbox One UWP (`x86_64-uwp-windows-msvc`,
//! AMD Jaguar `btver2`, pure Direct3D 12, 1080p @ 60 FPS), stages the project's logo assets and
//! precompiled DXBC shader cache, packs a `.msix` with `makeappx.exe`, and signs it with
//! `signtool.exe` using an automatically generated self-signed Xbox Dev Mode certificate.

use divax_core::Paths;
use divax_core::game::{GameId, Layout};
use divax_core::toolchain::{self, Toolchain};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

const CERT_PASSWORD: &str = "divax-xbone-dev";

fn progress(fraction: f32, text: &str) {
    println!("@progress 5 {:.3} {text}", fraction.clamp(0.0, 1.0));
}

/// Ensure Rust's `rust-src` component is installed (required by `-Z build-std` for the Tier-3
/// `x86_64-uwp-windows-msvc` target).
fn ensure_rust_src(tc: &Toolchain) -> Result<(), String> {
    let sysroot_out = tc
        .rustc()
        .args(["--print", "sysroot"])
        .output()
        .map_err(|e| format!("Could not run rustc: {e}"))?;
    let sysroot = PathBuf::from(String::from_utf8_lossy(&sysroot_out.stdout).trim());
    let src_marker = sysroot.join("lib/rustlib/src/rust/library/std/Cargo.toml");
    if src_marker.is_file() {
        return Ok(());
    }
    progress(0.05, "installing rust-src for UWP");
    eprintln!("installing Rust `rust-src` component for {}", divax_xbone::TARGET_TRIPLE);
    let rustup = tc
        .cargo
        .with_file_name(if cfg!(windows) { "rustup.exe" } else { "rustup" });
    if !rustup.is_file() {
        return Err(
            "rust-src is missing and rustup was not found. Install rust-src (`rustup component add rust-src`)."
                .into(),
        );
    }
    let mut cmd = Command::new(&rustup);
    for (k, v) in &tc.env {
        cmd.env(k, v);
    }
    let status = cmd
        .args(["component", "add", "rust-src"])
        .status()
        .map_err(|e| format!("Could not run rustup: {e}"))?;
    if status.success() && src_marker.is_file() {
        Ok(())
    } else {
        Err("Failed to install `rust-src` (`rustup component add rust-src`).".into())
    }
}

/// Locate a Windows 10/11 SDK tool (`makeappx.exe`, `signtool.exe`) in Windows Kits, `Toolchain`,
/// or `PATH`.
fn find_sdk_tool(paths: &Paths, name: &str) -> Option<PathBuf> {
    let own = paths.components.join("winsdk").join(name);
    if own.is_file() {
        return Some(own);
    }
    for env_root in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(pf) = std::env::var_os(env_root) {
            let bin_root = PathBuf::from(pf).join("Windows Kits/10/bin");
            if let Ok(entries) = std::fs::read_dir(&bin_root) {
                let mut versions: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.join("x64").join(name).is_file())
                    .collect();
                versions.sort();
                if let Some(newest) = versions.pop() {
                    return Some(newest.join("x64").join(name));
                }
            }
            let flat = bin_root.join("x64").join(name);
            if flat.is_file() {
                return Some(flat);
            }
        }
    }
    std::env::split_paths(&toolchain::search_path(None))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Ensure Windows SDK packaging tools (`makeappx.exe`, `signtool.exe`) exist; if missing on
/// Windows, attempt automatic installation via `winget`.
fn ensure_sdk_tools(paths: &Paths) -> Result<(PathBuf, PathBuf), String> {
    if let (Some(makeappx), Some(signtool)) = (
        find_sdk_tool(paths, "makeappx.exe"),
        find_sdk_tool(paths, "signtool.exe"),
    ) {
        return Ok((makeappx, signtool));
    }
    if cfg!(windows) {
        progress(0.08, "installing Windows SDK packaging tools");
        eprintln!("makeappx.exe / signtool.exe not found; attempting automatic Windows SDK install via winget");
        let _ = Command::new("winget")
            .args([
                "install",
                "--id",
                "Microsoft.WindowsSDK.10.0.22621",
                "--accept-package-agreements",
                "--accept-source-agreements",
                "--silent",
            ])
            .status();
        if let (Some(makeappx), Some(signtool)) = (
            find_sdk_tool(paths, "makeappx.exe"),
            find_sdk_tool(paths, "signtool.exe"),
        ) {
            return Ok((makeappx, signtool));
        }
    }
    Err(
        "Windows 10/11 SDK packaging tools (`makeappx.exe` and `signtool.exe`) were not found. \
         Install the Windows 10/11 SDK (or run `winget install Microsoft.WindowsSDK.10.0.22621`)."
            .into(),
    )
}

/// Locate `lib\x64\vcruntime.lib` inside the installed Visual Studio Build Tools so the UWP
/// binary imports `vcruntime140.dll` (matching the bundled OneCore API-set `vcruntime140.dll`)
/// rather than `VCRUNTIME140_APP.dll` (which would require an external `Microsoft.VCLibs` appx).
fn find_msvc_vcruntime_lib() -> Option<PathBuf> {
    let vs = toolchain::msvc()?;
    let msvc_root = vs.join("VC/Tools/MSVC");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(&msvc_root)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    versions.sort();
    for ver in versions.into_iter().rev() {
        let lib = ver.join("lib/x64/vcruntime.lib");
        if lib.is_file() {
            return Some(lib);
        }
    }
    None
}

/// Locate the OneCore (API-set, UWP-safe) Visual C++ runtime DLLs (`vcruntime140.dll`,
/// `vcruntime140_1.dll`) inside the installed Visual Studio Build Tools.
fn find_onecore_crt_dlls() -> Vec<PathBuf> {
    let Some(vs) = toolchain::msvc() else {
        return Vec::new();
    };
    let redist_root = vs.join("VC/Redist/MSVC");
    let Ok(entries) = std::fs::read_dir(&redist_root) else {
        return Vec::new();
    };
    let mut versions: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    versions.sort();
    for ver in versions.into_iter().rev() {
        let onecore_x64 = ver.join("onecore/x64");
        let Ok(crt_dirs) = std::fs::read_dir(&onecore_x64) else {
            continue;
        };
        for crt in crt_dirs.flatten().map(|e| e.path()) {
            let main = crt.join("vcruntime140.dll");
            if main.is_file() {
                let mut found = vec![main];
                let extra = crt.join("vcruntime140_1.dll");
                if extra.is_file() {
                    found.push(extra);
                }
                return found;
            }
        }
    }
    Vec::new()
}

/// Ensure a persistent self-signed code-signing certificate (`DivaX-Xbox-Dev.pfx` + `.cer`) exists
/// in `DivaX/Toolchain/xbone/` whose Subject matches `divax_xbone::DEFAULT_PUBLISHER`.
fn ensure_dev_cert(paths: &Paths) -> Result<(PathBuf, PathBuf), String> {
    let dir = paths.components.join("xbone");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let pfx = dir.join("DivaX-Xbox-Dev.pfx");
    let cer = dir.join("DivaX-Xbox-Dev.cer");
    if pfx.is_file() && cer.is_file() {
        return Ok((pfx, cer));
    }
    progress(0.84, "generating self-signed Xbox Dev certificate");
    let pfx_esc = pfx.display().to_string().replace('\'', "''");
    let cer_esc = cer.display().to_string().replace('\'', "''");
    let subject = divax_xbone::DEFAULT_PUBLISHER;
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         $cert = New-SelfSignedCertificate -Type Custom -Subject '{subject}' \
           -KeyUsage DigitalSignature -FriendlyName 'DivaX Native Xbox One Dev' \
           -CertStoreLocation 'Cert:\\CurrentUser\\My' \
           -TextExtension @('2.5.29.37={{text}}1.3.6.1.5.5.7.3.3','2.5.29.19={{text}}') \
           -NotAfter (Get-Date).AddYears(5); \
         $pw = ConvertTo-SecureString -String '{CERT_PASSWORD}' -Force -AsPlainText; \
         Export-PfxCertificate -Cert $cert -FilePath '{pfx_esc}' -Password $pw | Out-Null; \
         Export-Certificate -Cert $cert -FilePath '{cer_esc}' | Out-Null"
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|e| format!("Could not run powershell to create dev certificate: {e}"))?;
    if !out.status.success() || !pfx.is_file() {
        return Err(format!(
            "Failed to generate self-signed certificate: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok((pfx, cer))
}

/// Compile the generated workspace's `divax-xbone` binary for pure Xbox One UWP
/// (`x86_64-uwp-windows-msvc`, AMD Jaguar `btver2`, pure Direct3D 12, `/APPCONTAINER`).
fn build_uwp(tc: &Toolchain, layout: &Layout, jobs: u32) -> Result<PathBuf, String> {
    let manifest = layout.workspace.join("Cargo.toml");
    let xbone_toml = layout.workspace.join("divax-xbone/Cargo.toml");
    if !std::fs::read_to_string(&xbone_toml)
        .is_ok_and(|t| t.contains("name = \"divax-xbone-app\""))
    {
        progress(0.12, "updating generated workspace for xbone");
        crate::recompile::recompile(
            &layout.eboot(),
            Some(&layout.modules()),
            &layout.workspace,
            layout.game,
        )?;
    }
    ensure_rust_src(tc)?;

    let paths = Paths::resolve();
    let settings =
        toolchain::BuildSettings::new(&paths, tc, toolchain::runtime_source(&paths).as_deref());

    let mut flag_vec: Vec<String> = vec![
        "-C".into(),
        format!("target-cpu={}", divax_xbone::TARGET_CPU),
        "-C".into(),
        format!("target-feature={}", divax_xbone::TARGET_FEATURES),
        "-C".into(),
        "opt-level=3".into(),
        "-C".into(),
        "link-arg=/SUBSYSTEM:WINDOWS".into(),
        "-C".into(),
        "link-arg=/NODEFAULTLIB:kernel32.lib".into(),
        "-C".into(),
        "link-arg=/NODEFAULTLIB:advapi32.lib".into(),
        "-C".into(),
        "link-arg=/NODEFAULTLIB:user32.lib".into(),
        "-C".into(),
        "link-arg=/NODEFAULTLIB:gdi32.lib".into(),
        "-C".into(),
        "link-arg=/NODEFAULTLIB:shell32.lib".into(),
        "-C".into(),
        "link-arg=/NODEFAULTLIB:ole32.lib".into(),
        "-C".into(),
        "link-arg=/NODEFAULTLIB:oleaut32.lib".into(),
        "-C".into(),
        "link-arg=/NODEFAULTLIB:avrt.lib".into(),
        "-C".into(),
        "link-arg=/NODEFAULTLIB:xinput.lib".into(),
        "-C".into(),
        "link-arg=/NODEFAULTLIB:xinput1_4.lib".into(),
        "-C".into(),
        "link-arg=/NODEFAULTLIB:d3d11.lib".into(),
        "-C".into(),
        "link-arg=windowsapp.lib".into(),
    ];
    // When bundling the OneCore API-set `vcruntime140.dll`, link against `lib\x64\vcruntime.lib`
    // so the exe imports `vcruntime140.dll` instead of `VCRUNTIME140_APP.dll`.
    if !find_onecore_crt_dlls().is_empty()
        && let Some(vcruntime_lib) = find_msvc_vcruntime_lib()
    {
        flag_vec.extend([
            "-C".into(),
            "link-arg=/NODEFAULTLIB:vcruntime.lib".into(),
            "-C".into(),
            format!("link-arg={}", vcruntime_lib.display()),
        ]);
    }
    let rustflags = flag_vec.join("\u{1f}");

    let lto = std::env::var("DIVAX_LTO")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "thin".to_string());

    let mut command = tc.cargo();
    command.arg("build");
    command.args(&settings.args);
    command
        .args([
            "--release",
            "-Z",
            "build-std=std,panic_unwind",
            "-p",
            "divax-xbone-app",
            "--bin",
            "divax-xbone",
            "--target",
            divax_xbone::TARGET_TRIPLE,
            "-j",
        ])
        .arg(jobs.max(1).to_string())
        .arg("--manifest-path")
        .arg(&manifest)
        .env("RUSTC_BOOTSTRAP", "1")
        .env("CARGO_ENCODED_RUSTFLAGS", &rustflags)
        // `divax-rt` uses `panic_any(Stop)` + `catch_unwind` for Vita guest thread exits.
        .env("CARGO_PROFILE_RELEASE_PANIC", "unwind")
        .env("CARGO_PROFILE_RELEASE_STRIP", "debuginfo")
        .env("CARGO_PROFILE_RELEASE_LTO", &lto)
        .env_remove("RUSTFLAGS");

    progress(0.18, "compiling for Xbox One (btver2, pure D3D12)");
    eprintln!(
        "compiling {} for Xbox One UWP ({}, cpu={}, pure Direct3D 12, LTO {lto})",
        layout.game.spec().title,
        divax_xbone::TARGET_TRIPLE,
        divax_xbone::TARGET_CPU
    );

    let status = command
        .status()
        .map_err(|e| format!("Could not start cargo: {e}"))?;
    if !status.success() {
        return Err("The Xbox One UWP build failed.".into());
    }
    let exe = layout
        .workspace
        .join("target")
        .join(divax_xbone::TARGET_TRIPLE)
        .join("release/divax-xbone.exe");
    if exe.is_file() {
        Ok(exe)
    } else {
        Err(format!("{} was not built", exe.display()))
    }
}

/// Copy or hard-link a directory tree into `dst` (hard links make staging 2.5 GiB of game assets
/// nearly instantaneous on the same NTFS volume).
fn stage_tree(src: &Path, dst: &Path) -> Result<u64, String> {
    let mut bytes = 0u64;
    std::fs::create_dir_all(dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    for entry in std::fs::read_dir(src).map_err(|e| format!("{}: {e}", src.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            bytes += stage_tree(&sp, &dp)?;
        } else {
            let meta = entry.metadata().map_err(|e| e.to_string())?;
            if std::fs::hard_link(&sp, &dp).is_err() {
                std::fs::copy(&sp, &dp).map_err(|e| format!("{}: {e}", sp.display()))?;
            }
            bytes += meta.len();
        }
    }
    Ok(bytes)
}

/// Stage the MSIX layout, pack with `makeappx.exe`, and sign with `signtool.exe`.
fn package_msix(
    paths: &Paths,
    layout: &Layout,
    exe: &Path,
    makeappx: &Path,
    signtool: &Path,
    include_data: bool,
    include_shaders: bool,
) -> Result<(PathBuf, PathBuf), String> {
    let xbone_dir = layout.workspace.join("xbone");
    let staging = xbone_dir.join("staging");
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
    }
    std::fs::create_dir_all(staging.join("Assets"))
        .map_err(|e| format!("{}: {e}", staging.display()))?;

    progress(0.68, "staging executable and project logo assets");
    std::fs::copy(exe, staging.join(divax_xbone::EXECUTABLE_NAME))
        .map_err(|e| format!("copy {}: {e}", exe.display()))?;

    // Bundle OneCore API-set VC runtime DLLs so Xbox Dev Mode installs a single self-contained MSIX
    // without requiring a separate Microsoft.VCLibs framework upload.
    let crt_dlls = find_onecore_crt_dlls();
    if crt_dlls.is_empty() {
        eprintln!("warning: OneCore vcruntime140.dll was not found in MSVC redist; Xbox may need Microsoft.VCLibs");
    } else {
        for dll in &crt_dlls {
            if let Some(name) = dll.file_name() {
                std::fs::copy(dll, staging.join(name))
                    .map_err(|e| format!("copy {}: {e}", dll.display()))?;
            }
        }
        eprintln!("bundled {} OneCore CRT runtime DLL(s)", crt_dlls.len());
    }

    // Generate AppxManifest.xml and project logo visual assets.
    let spec = divax_xbone::manifest::ManifestSpec::for_game(
        layout.game.spec().title_id,
        layout.game.spec().title,
        env!("CARGO_PKG_VERSION"),
    );
    std::fs::write(staging.join("AppxManifest.xml"), spec.render_xml())
        .map_err(|e| format!("write AppxManifest.xml: {e}"))?;

    for asset in divax_xbone::icons::generate_all()? {
        std::fs::write(staging.join("Assets").join(asset.file_name), &asset.png)
            .map_err(|e| format!("write Assets/{}: {e}", asset.file_name))?;
    }

    if include_data {
        progress(0.74, "staging game files and precompiled DXBC shaders");
        let game_dst = staging.join("Game").join(layout.game.spec().title_id);
        let mut total_bytes = 0u64;
        total_bytes += stage_tree(&layout.exec, &game_dst.join("exec"))?;
        total_bytes += stage_tree(&layout.app0, &game_dst.join("app0"))?;
        if include_shaders && layout.shaders.is_dir() {
            total_bytes += stage_tree(&layout.shaders, &game_dst.join("shaders"))?;
        }
        eprintln!(
            "staged {:.2} GiB of game assets into MSIX layout",
            total_bytes as f64 / (1u64 << 30) as f64
        );
    }

    let msix_name = format!(
        "DivaX-{}-XboxOne-UWP.msix",
        layout.game.spec().title_id
    );
    let msix_path = xbone_dir.join(&msix_name);
    let _ = std::fs::remove_file(&msix_path);

    progress(0.80, "packing .msix with MakeAppx");
    eprintln!("packing {}", msix_path.display());
    let pack = Command::new(makeappx)
        .args(["pack", "/o", "/nc", "/h", "SHA256", "/d"])
        .arg(&staging)
        .arg("/p")
        .arg(&msix_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Could not run makeappx.exe: {e}"))?;
    if !pack.status.success() {
        return Err(format!(
            "makeappx pack failed:\n{}{}",
            String::from_utf8_lossy(&pack.stdout),
            String::from_utf8_lossy(&pack.stderr)
        ));
    }

    let (pfx, cer) = ensure_dev_cert(paths)?;
    progress(0.92, "signing .msix with SignTool");
    eprintln!("signing {}", msix_path.display());
    let sign = Command::new(signtool)
        .args(["sign", "/fd", "SHA256", "/f"])
        .arg(&pfx)
        .args(["/p", CERT_PASSWORD])
        .arg(&msix_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Could not run signtool.exe: {e}"))?;
    if !sign.status.success() {
        return Err(format!(
            "signtool sign failed:\n{}{}",
            String::from_utf8_lossy(&sign.stdout),
            String::from_utf8_lossy(&sign.stderr)
        ));
    }

    // Place the matching .cer next to the .msix for convenience.
    let cer_copy = xbone_dir.join("DivaX-Xbox-Dev.cer");
    let _ = std::fs::copy(&cer, &cer_copy);
    // Clean up staging hardlinks once the MSIX is built and signed.
    let _ = std::fs::remove_dir_all(&staging);

    Ok((msix_path, cer_copy))
}

/// `divaxctl install --xbone [--game <slug>] [--jobs <n>] [--no-build] [--no-data] [--no-shaders]`.
pub fn command(args: &[String]) -> ExitCode {
    if !cfg!(windows) {
        println!("@error Building Xbox One UWP MSIX packages requires Windows (MSVC + Windows SDK).");
        return ExitCode::FAILURE;
    }
    let started = Instant::now();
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
        Some(raw) => match GameId::parse(&raw) {
            Some(g) => g,
            None => {
                println!("@error unknown game '{raw}' (expected divax, divaf2nd, or divaf)");
                return ExitCode::from(2);
            }
        },
        None => settings.library.selected_game,
    };
    let layout = Layout::for_game(&paths, game);
    if !layout.eboot().is_file() || !layout.app0.is_dir() {
        println!(
            "@error {} is not installed on this PC yet; install it first before building for Xbox One.",
            game.spec().title
        );
        return ExitCode::FAILURE;
    }
    let Some(tc) = toolchain::find(&paths) else {
        println!("@error No Rust toolchain (1.88 or later) was found.");
        return ExitCode::FAILURE;
    };
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
    let jobs = value("--jobs")
        .and_then(|v| v.parse().ok())
        .unwrap_or((cores / 2).max(1));

    let no_build = has("--no-build");
    let include_data = !has("--no-data");
    let include_shaders = !has("--no-shaders");

    let result = (|| -> Result<PathBuf, String> {
        progress(0.02, "checking Windows SDK & UWP tools");
        let (makeappx, signtool) = ensure_sdk_tools(&paths)?;
        let exe = if no_build {
            let existing = layout
                .workspace
                .join("target")
                .join(divax_xbone::TARGET_TRIPLE)
                .join("release/divax-xbone.exe");
            if !existing.is_file() {
                return Err(format!("{} not found (run without --no-build first)", existing.display()));
            }
            existing
        } else {
            build_uwp(&tc, &layout, jobs)?
        };
        let (msix, cer) = package_msix(
            &paths,
            &layout,
            &exe,
            &makeappx,
            &signtool,
            include_data,
            include_shaders,
        )?;
        let size_mib = std::fs::metadata(&msix).map_or(0.0, |m| m.len() as f64 / (1024.0 * 1024.0));
        eprintln!(
            "Xbox One UWP MSIX ready: {} ({size_mib:.1} MiB, cert {}, {:.1} s)",
            msix.display(),
            cer.display(),
            started.elapsed().as_secs_f32()
        );
        progress(1.0, &format!("signed MSIX ready ({size_mib:.0} MiB)"));
        Ok(msix)
    })();

    match result {
        Ok(msix) => {
            println!("@msix {}", msix.display());
            println!("@done");
            ExitCode::SUCCESS
        }
        Err(e) => {
            for line in e.lines() {
                eprintln!("{line}");
            }
            println!("@error {}", e.lines().next().unwrap_or("Xbox One build failed"));
            ExitCode::FAILURE
        }
    }
}
