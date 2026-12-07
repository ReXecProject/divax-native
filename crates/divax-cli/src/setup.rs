//! `setup`: get what compiling the game needs (see [`divax_core::toolchain`]), the launcher runs
//! it when it opens and something is missing.
//!
//! 0. The linker. macOS: Apple's developer tools, installed with `softwareupdate`, behind macOS's
//!    own administrator prompt (the password goes to macOS, never to DivaX); if no package is
//!    offered, Apple's installer window is opened instead. Linux: the system's `cc` if there is
//!    one, else `DivaX/Toolchain/link` for `rust-lld` ([`toolchain::prepare_linker`]). Windows:
//!    Microsoft's C++ build tools, installed with Microsoft's own installer behind the UAC prompt.
//! 1. Rust: on Linux the AppImage's own toolchain, copied to `DivaX/Toolchain/rust`. Otherwise
//!    `rustup-init` from static.rust-lang.org, checked against its published SHA-256, into
//!    `DivaX/Toolchain` (no administrator rights), unless the computer already has Rust ≥ 1.88.
//! 2. Runtime: the app's runtime source copied to `DivaX/Toolchain/runtime`.
//! 3. Crates: carried in the runtime's `vendor` folder (AppImage), else `cargo fetch` for the
//!    runtime, so installs build offline.
//!
//! Progress goes to stdout as `@progress <step> <0..1> <text>`, then `@done` or `@error <text>`.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use divax_core::Paths;
use divax_core::toolchain::{self, Toolchain};

fn progress(step: usize, fraction: f64, text: &str) {
    println!("@progress {step} {:.3} {text}", fraction.clamp(0.0, 1.0));
}

pub fn command(_args: &[String]) -> ExitCode {
    match run() {
        Ok(()) => {
            println!("@done");
            ExitCode::SUCCESS
        }
        Err(e) => {
            println!("@error {}", e.replace('\n', " "));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let paths = Paths::resolve();
    paths.ensure().map_err(|e| e.to_string())?;
    developer_tools()?;
    let rust = rust(&paths)?;
    let runtime = runtime(&paths)?;
    crates(&paths, &rust, &runtime)
}

/// 0. The linker and the SDK.
fn developer_tools() -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return linker();
    }
    if toolchain::developer_tools() {
        progress(0, 1.0, "installed");
        return Ok(());
    }
    progress(0, 0.1, "waiting for your password (macOS asks)");
    const FLAG: &str = "/tmp/.com.apple.dt.CommandLineTools.installondemand.in-progress";
    // `softwareupdate` lists the Command Line Tools only while this flag exists.
    let script = format!(
        "touch {FLAG}; \
         L=$(/usr/sbin/softwareupdate -l 2>/dev/null | /usr/bin/sed -n 's/^.*Label: \\(Command Line Tools.*\\)$/\\1/p' | /usr/bin/sort -V | /usr/bin/tail -n 1); \
         if [ -z \"$L\" ]; then rm -f {FLAG}; exit 3; fi; \
         /usr/sbin/softwareupdate -i \"$L\"; S=$?; rm -f {FLAG}; exit $S"
    );
    let apple_script = format!(
        "do shell script \"{}\" with prompt \"DivaX Native needs Apple's Command Line Tools to compile the game. macOS will download and install them.\" with administrator privileges",
        script.replace('\\', "\\\\").replace('"', "\\\"")
    );
    progress(
        0,
        0.2,
        "downloading Apple's Command Line Tools (several minutes)",
    );
    let out = Command::new("/usr/bin/osascript")
        .args(["-e", &apple_script])
        .output()
        .map_err(|e| format!("Could not ask macOS for permission: {e}"))?;
    if toolchain::developer_tools() {
        progress(0, 1.0, "installed");
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    if said.contains("-128") {
        return Err("The developer tools are needed to compile the game; setup was cancelled at the password prompt.".into());
    }
    // No package offered (or it failed): Apple's own installer window.
    let _ = Command::new("/usr/bin/xcode-select")
        .arg("--install")
        .status();
    Err(
        "Apple's installer for the Command Line Tools is open. Finish it, then press Set up again."
            .into(),
    )
}

/// 0 on Linux: the system's C compiler links, or `rust-lld` with DivaX's linker folder.
fn linker() -> Result<(), String> {
    if cfg!(windows) {
        // Rust's MSVC target links with Microsoft's linker and the Windows SDK's libraries.
        if let Some(dir) = toolchain::msvc() {
            progress(0, 1.0, &format!("MSVC ({})", dir.display()));
            return Ok(());
        }
        return install_build_tools();
    }
    if let Some(cc) = toolchain::system_cc() {
        progress(0, 1.0, &format!("system ({})", cc.display()));
        return Ok(());
    }
    progress(0, 0.3, "preparing rust-lld");
    toolchain::prepare_linker(&Paths::resolve())?;
    progress(0, 1.0, "rust-lld (DivaX)");
    Ok(())
}

/// 0 on Windows: Microsoft's C++ build tools (the linker and the Windows SDK), which Microsoft
/// does not allow to be carried. Its own installer is downloaded from Microsoft and run with only
/// the C++ tools, behind Windows' own administrator prompt (UAC); it shows its progress itself.
fn install_build_tools() -> Result<(), String> {
    const URL: &str = "https://aka.ms/vs/17/release/vs_BuildTools.exe";
    let manual = "Compiling the game needs Microsoft's C++ build tools. Install \"Build Tools for \
                  Visual Studio\" (free, from visualstudio.microsoft.com) with \"Desktop \
                  development with C++\", then press Set up again.";
    let paths = Paths::resolve();
    let installer = paths.components.join("vs_BuildTools.exe");
    progress(0, 0.05, "downloading Microsoft's C++ build tools installer");
    download(URL, &installer).map_err(|e| format!("{e} {manual}"))?;
    progress(
        0,
        0.15,
        "installing Microsoft's C++ build tools (Windows asks for permission; several minutes)",
    );
    // Elevated through PowerShell's `-Verb RunAs`, which shows the UAC prompt and waits.
    let script = format!(
        "$p = Start-Process -FilePath '{}' -Verb RunAs -Wait -PassThru -ArgumentList \
         '--passive','--wait','--norestart','--nocache',\
         '--add','Microsoft.VisualStudio.Workload.VCTools','--includeRecommended'; exit $p.ExitCode",
        installer.display().to_string().replace('\'', "''")
    );
    let status = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status();
    let _ = std::fs::remove_file(&installer);
    if let Some(dir) = toolchain::msvc() {
        progress(0, 1.0, &format!("MSVC ({})", dir.display()));
        return Ok(());
    }
    match status {
        // 3010: done, a restart is wanted.
        Ok(s) if s.code() == Some(3010) => {
            Err("Microsoft's C++ build tools are installed; restart Windows, then press Set up again.".into())
        }
        Ok(s) if s.success() => Err(manual.into()),
        _ => Err(format!(
            "The C++ build tools were not installed (cancelled at Windows' prompt?). {manual}"
        )),
    }
}

/// 1 on Linux: the AppImage's Rust, copied out of it (the AppImage's folder changes every run).
fn copy_bundled_rust(paths: &Paths) -> Result<(), String> {
    let Some(bundled) = toolchain::bundled_rust() else {
        return Ok(());
    };
    if toolchain::rust_current(paths) {
        return Ok(());
    }
    progress(1, 0.1, "copying Rust out of the AppImage");
    let to = paths.components.join("rust");
    if to.exists() {
        std::fs::remove_dir_all(&to).map_err(|e| e.to_string())?;
    }
    let staged = paths.components.join("rust.partial");
    let _ = std::fs::remove_dir_all(&staged);
    divax_core::game::copy_tree(&bundled, &staged).map_err(|e| e.to_string())?;
    std::fs::rename(&staged, &to).map_err(|e| e.to_string())
}

/// 1. A Rust toolchain.
fn rust(paths: &Paths) -> Result<Toolchain, String> {
    copy_bundled_rust(paths)?;
    if let Some(tc) = toolchain::find(paths) {
        let place = if tc.is_own() {
            "DivaX"
        } else if cfg!(target_os = "macos") {
            "this Mac"
        } else {
            "this computer"
        };
        progress(1, 1.0, &format!("Rust {} ({place})", tc.version));
        return Ok(tc);
    }
    let arch = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64" | "x86_64") | ("linux" | "windows", "x86_64") => host_target(),
        (_, other) => return Err(format!("No Rust download for this processor ({other}).")),
    };
    let exe = if cfg!(windows) { "rustup-init.exe" } else { "rustup-init" };
    let url = format!("https://static.rust-lang.org/rustup/dist/{arch}/{exe}");
    let dir = &paths.components;
    let init = dir.join(exe);
    progress(1, 0.02, "downloading rustup");
    download(&url, &init)?;
    let published = download_text(&format!("{url}.sha256"))?;
    let expected = published
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let bytes = std::fs::read(&init).map_err(|e| e.to_string())?;
    let actual: String = {
        use sha2::Digest;
        sha2::Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    if expected.len() != 64 || actual != expected {
        let _ = std::fs::remove_file(&init);
        return Err("The downloaded rustup did not match its published checksum.".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&init, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    let (rustup_home, cargo_home) = toolchain::own_homes(paths);
    progress(1, 0.1, "installing Rust");
    let mut child = Command::new(&init)
        .args([
            "-y",
            "--no-modify-path",
            "--profile",
            "minimal",
            "--default-toolchain",
            "stable",
        ])
        .env("RUSTUP_HOME", &rustup_home)
        .env("CARGO_HOME", &cargo_home)
        .env("PATH", toolchain::search_path(None))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not start rustup: {e}"))?;
    let mut tail = Vec::new();
    let mut fraction: f64 = 0.1;
    if let Some(err) = child.stderr.take() {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            eprintln!("{line}");
            if let Some(what) = line.strip_prefix("info: downloading component '") {
                fraction = (fraction + 0.2).min(0.8);
                progress(
                    1,
                    fraction,
                    &format!("downloading {}", what.trim_end_matches('\'')),
                );
            } else if let Some(what) = line.strip_prefix("info: installing component '") {
                progress(
                    1,
                    fraction,
                    &format!("installing {}", what.trim_end_matches('\'')),
                );
            }
            tail.push(line);
            if tail.len() > 8 {
                tail.remove(0);
            }
        }
    }
    let ok = child.wait().is_ok_and(|s| s.success());
    let _ = std::fs::remove_file(&init);
    if !ok {
        return Err(format!("Installing Rust failed: {}", tail.join(" ")));
    }
    let tc = toolchain::find(paths).ok_or("Rust was installed but does not run.")?;
    progress(1, 1.0, &format!("Rust {} (DivaX)", tc.version));
    Ok(tc)
}

/// 2. The runtime source the generated code builds against.
fn runtime(paths: &Paths) -> Result<std::path::PathBuf, String> {
    if let Some(bundled) = toolchain::bundled_runtime()
        && !toolchain::runtime_current(paths)
    {
        progress(2, 0.2, "copying");
        let to = paths.components.join("runtime");
        if to.exists() {
            std::fs::remove_dir_all(&to).map_err(|e| e.to_string())?;
        }
        divax_core::game::copy_tree(&bundled, &to).map_err(|e| e.to_string())?;
        // The libraries the AppImage carries, which every installed game gets a copy of.
        if let Some(libraries) = toolchain::bundled_libraries() {
            let to = paths.components.join("lib");
            let _ = std::fs::remove_dir_all(&to);
            divax_core::game::copy_tree(&libraries, &to).map_err(|e| e.to_string())?;
        }
    }
    let runtime = toolchain::runtime_source(paths).ok_or("The DivaX runtime source is missing.")?;
    progress(
        2,
        1.0,
        &toolchain::stamp(&runtime).unwrap_or_else(|| "ready".into()),
    );
    Ok(runtime)
}

/// 3. The runtime's crates, so the build runs offline.
fn crates(paths: &Paths, rust: &Toolchain, runtime: &Path) -> Result<(), String> {
    if toolchain::fetched(paths, runtime) {
        progress(3, 1.0, "downloaded");
        return Ok(());
    }
    if runtime.join("vendor").is_dir() {
        // Carried with the runtime: nothing to download.
        toolchain::mark_fetched(paths, runtime).map_err(|e| e.to_string())?;
        progress(3, 1.0, "included");
        return Ok(());
    }
    progress(3, 0.05, "downloading from crates.io");
    let mut child = rust
        .cargo()
        .args(["fetch", "--target", host_target(), "--manifest-path"])
        .arg(runtime.join("Cargo.toml"))
        .env("CARGO_TERM_COLOR", "never")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not start cargo: {e}"))?;
    let mut count = 0usize;
    let mut tail = Vec::new();
    if let Some(err) = child.stderr.take() {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            eprintln!("{line}");
            let line = line.trim().to_string();
            if let Some(what) = line.strip_prefix("Downloaded ") {
                count += 1;
                progress(3, (0.05 + count as f64 / 300.0).min(0.95), what);
            }
            tail.push(line);
            if tail.len() > 8 {
                tail.remove(0);
            }
        }
    }
    if !child.wait().is_ok_and(|s| s.success()) {
        return Err(format!(
            "Downloading Rust packages failed (is the computer online?): {}",
            tail.join(" ")
        ));
    }
    toolchain::mark_fetched(paths, runtime).map_err(|e| e.to_string())?;
    progress(3, 1.0, "downloaded");
    Ok(())
}

/// `curl`: every Mac has it at `/usr/bin/curl`; on Linux, wherever the PATH has it.
fn curl() -> Command {
    if cfg!(target_os = "macos") {
        Command::new("/usr/bin/curl")
    } else {
        let mut command = Command::new("curl");
        command.env("PATH", toolchain::search_path(None));
        command
    }
}

/// `curl` to a file.
pub(crate) fn download(url: &str, to: &Path) -> Result<(), String> {
    let status = curl()
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(to)
        .arg(url)
        .status()
        .map_err(|e| format!("Could not start curl: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Could not download {url} (is the computer online?)."))
    }
}

pub(crate) fn download_text(url: &str) -> Result<String, String> {
    let out = curl()
        .args(["-fsSL", "--retry", "3", url])
        .output()
        .map_err(|e| format!("Could not start curl: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("Could not download {url} (is the computer online?)."))
    }
}

/// This computer's target triple: only its crates are fetched.
fn host_target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", _) => "x86_64-unknown-linux-gnu",
        ("windows", _) => "x86_64-pc-windows-msvc",
        (_, "x86_64") => "x86_64-apple-darwin",
        _ => "aarch64-apple-darwin",
    }
}
