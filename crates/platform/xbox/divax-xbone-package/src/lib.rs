//! `divaxctl install --xbone`: builds the installed game for Xbox One UWP (`x86_64-uwp-windows-msvc`,
//! AMD Jaguar `btver2`, pure Direct3D 12, 1080p @ 60 FPS), stages the project's logo assets and
//! precompiled DXBC shader cache, packs and signs a `.msix` with an automatically generated
//! self-signed Xbox Dev Mode certificate. On Windows that is `makeappx` + `signtool`; anywhere
//! else the same package is cross-built with `cargo-xwin` and packed/signed open-source-style:
//! `makemsix` (microsoft/msix-packaging) packs, `osslsigncode` signs, `openssl` mints the cert.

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

/// Ensure the MSIX packaging tools exist: `(packer, signer)` — `makeappx.exe`/`signtool.exe`
/// on Windows, `makemsix`/`osslsigncode` anywhere else (downloaded and built into the
/// toolchain folder on first use). If missing on Windows, attempt automatic installation
/// via `winget`.
fn ensure_sdk_tools(paths: &Paths) -> Result<(PathBuf, PathBuf), String> {
    if !cfg!(windows) {
        return ensure_linux_msix_tools(paths);
    }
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

/// The pinned osslsigncode release (Linux/macOS prebuilt tarballs; its APPX/MSIX signing is
/// what makes a signed package possible off Windows at all).
const OSSLSIGNCODE_VERSION: &str = "2.16";

fn find_named_under(root: &Path, name: &str, mut depth: usize) -> Option<PathBuf> {
    if depth == 0 || !root.is_dir() {
        return None;
    }
    depth -= 1;
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == name) && path.is_file() {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = find_named_under(&path, name, depth)
        {
            return Some(found);
        }
    }
    None
}

fn extract_archive(archive: &Path, into: &Path, strip: usize) -> Result<(), String> {
    std::fs::create_dir_all(into).map_err(|e| format!("{}: {e}", into.display()))?;
    let mut cmd = Command::new("tar");
    cmd.args(["-xf"]).arg(archive).args(["-C"]).arg(into);
    if strip > 0 {
        cmd.arg(format!("--strip-components={strip}"));
    }
    let status = cmd
        .status()
        .map_err(|e| format!("Could not run tar: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Could not unpack {}", archive.display()))
    }
}

/// A `cmake` binary: the system's, or the portable download in the toolchain folder.
fn ensure_cmake(paths: &Paths) -> Result<PathBuf, String> {
    let on_path = std::env::split_paths(&toolchain::search_path(None))
        .map(|d| d.join("cmake"))
        .find(|p| p.is_file());
    if let Some(cmake) = on_path {
        return Ok(cmake);
    }
    let dir = paths.components.join("cmake");
    let cmake = dir.join("bin/cmake");
    if cmake.is_file() {
        return Ok(cmake);
    }
    if !cfg!(target_os = "linux") {
        return Err(
            "cmake was not found. Install it (`brew install cmake` on macOS) and try again."
                .into(),
        );
    }
    progress(0.06, "downloading cmake (for makemsix)");
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => return Err(format!("No portable cmake for this processor ({other}).")),
    };
    let archive = paths.components.join(format!("cmake-3.29.6-linux-{arch}.tar.gz"));
    toolchain::download(
        &format!("https://cmake.org/files/v3.29/cmake-3.29.6-linux-{arch}.tar.gz"),
        &archive,
    )?;
    extract_archive(&archive, &dir, 1)?;
    let _ = std::fs::remove_file(&archive);
    if cmake.is_file() {
        Ok(cmake)
    } else {
        Err("The downloaded cmake does not run (see the log above).".into())
    }
}

/// `makemsix` (microsoft/msix-packaging, built with pack support): downloaded once into the
/// toolchain folder and built there, like the Android NDK.
fn ensure_makemsix(paths: &Paths, cmake: &Path) -> Result<PathBuf, String> {
    let bin_dir = paths.components.join("bin");
    let makemsix = bin_dir.join("makemsix");
    if makemsix.is_file() {
        return Ok(makemsix);
    }
    progress(0.08, "building makemsix (MSIX packer) — first time only");
    let src = paths.components.join("msix-sdk-src");
    if src.exists() {
        std::fs::remove_dir_all(&src).map_err(|e| format!("{}: {e}", src.display()))?;
    }
    let archive = paths.components.join("msix-packaging.tar.gz");
    toolchain::download(
        "https://github.com/microsoft/msix-packaging/archive/refs/heads/master.tar.gz",
        &archive,
    )?;
    extract_archive(&archive, &src, 1)?;
    let _ = std::fs::remove_file(&archive);
    // The SDK and its bundled xerces pin C++14, but current system ICU headers (pulled in by
    // xerces) need C++17 (`std::is_same_v`, `std::u16string_view`): raise the standard in
    // both places in our toolchain copy.
    for cmake_file in [src.join("CMakeLists.txt"), src.join("lib/xerces/CMakeLists.txt")] {
        if let Ok(text) = std::fs::read_to_string(&cmake_file)
            && text.contains("set(CMAKE_CXX_STANDARD 14)")
        {
            let _ = std::fs::write(
                &cmake_file,
                text.replace("set(CMAKE_CXX_STANDARD 14)", "set(CMAKE_CXX_STANDARD 17)"),
            );
        }
    }
    let build = paths.components.join("msix-sdk-build");
    if build.exists() {
        std::fs::remove_dir_all(&build).map_err(|e| format!("{}: {e}", build.display()))?;
    }
    let jobs = std::thread::available_parallelism()
        .map_or_else(|_| "2".to_string(), |n| n.get().to_string());
    let cmake_bin = cmake.parent().unwrap_or(cmake);
    let path_env = format!(
        "{}:{}",
        cmake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let configure = Command::new(cmake)
        .args([
            "-S",
        ])
        .arg(&src)
        .args(["-B"])
        .arg(&build)
        .args([
            "-DCMAKE_BUILD_TYPE=Release",
            "-DMSIX_PACK=on",
            "-DUSE_VALIDATION_PARSER=on",
            "-DMSIX_SAMPLES=off",
            "-DMSIX_TESTS=off",
            "-DSKIP_BUNDLES=off",
            "-DLINUX=on",
        ])
        .arg(format!(
            "-DCMAKE_TOOLCHAIN_FILE={}",
            src.join("cmake/linux.cmake").display()
        ))
        .env("PATH", &path_env)
        .status()
        .map_err(|e| format!("Could not run cmake: {e}"))?;
    if !configure.success() {
        return Err("Configuring the MSIX SDK failed (a C++ compiler and make are needed).".into());
    }
    let built = Command::new(cmake)
        .args(["--build"])
        .arg(&build)
        .args(["-j", &jobs])
        .status()
        .map_err(|e| format!("Could not run cmake: {e}"))?;
    if !built.success() {
        return Err("Building makemsix failed (a C++ compiler and make are needed).".into());
    }
    let found = find_named_under(&build, "makemsix", 5)
        .ok_or("makemsix was built but not found in the build folder.")?;
    std::fs::create_dir_all(&bin_dir).map_err(|e| format!("{}: {e}", bin_dir.display()))?;
    std::fs::copy(&found, &makemsix).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&makemsix, std::fs::Permissions::from_mode(0o755));
    }
    Ok(makemsix)
}

/// `osslsigncode` (prebuilt release tarball/zip in the toolchain folder): signs the package
/// `makemsix` packed, off Windows entirely.
fn ensure_osslsigncode(paths: &Paths) -> Result<PathBuf, String> {
    let dir = paths.components.join("osslsigncode");
    let binary = dir.join("osslsigncode");
    if binary.is_file() {
        return Ok(binary);
    }
    progress(0.10, "downloading osslsigncode (MSIX signer)");
    let (asset, is_zip) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => (format!("osslsigncode-{OSSLSIGNCODE_VERSION}-linux-amd64.tar.gz"), false),
        ("linux", "aarch64") => (format!("osslsigncode-{OSSLSIGNCODE_VERSION}-linux-arm64.tar.gz"), false),
        ("macos", "x86_64") => (format!("osslsigncode-{OSSLSIGNCODE_VERSION}-macos-amd64.zip"), true),
        ("macos", "aarch64") => (format!("osslsigncode-{OSSLSIGNCODE_VERSION}-macos-arm64.zip"), true),
        (os, arch) => {
            return Err(format!(
                "No prebuilt osslsigncode for {os}/{arch}; install osslsigncode and put it on PATH."
            ));
        }
    };
    let archive = paths.components.join(&asset);
    toolchain::download(
        &format!(
            "https://github.com/mtrojnar/osslsigncode/releases/download/{OSSLSIGNCODE_VERSION}/{asset}"
        ),
        &archive,
    )?;
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    if is_zip {
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let status = Command::new("unzip")
            .args(["-o", "-q"])
            .arg(&archive)
            .arg("-d")
            .arg(&dir)
            .status()
            .map_err(|e| format!("Could not run unzip: {e}"))?;
        if !status.success() {
            return Err("Could not unpack osslsigncode.".into());
        }
    } else {
        extract_archive(&archive, &dir, 1)?;
    }
    let _ = std::fs::remove_file(&archive);
    let found = find_named_under(&dir, "osslsigncode", 4)
        .ok_or("osslsigncode was downloaded but its binary was not found.")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&found, std::fs::Permissions::from_mode(0o755));
    }
    Ok(found)
}

/// Off Windows, the packer and signer are the open-source pair, built/downloaded once into
/// the toolchain folder by the ensure calls above.
fn ensure_linux_msix_tools(paths: &Paths) -> Result<(PathBuf, PathBuf), String> {
    let cmake = ensure_cmake(paths)?;
    let makemsix = ensure_makemsix(paths, &cmake)?;
    let osslsigncode = ensure_osslsigncode(paths)?;
    Ok((makemsix, osslsigncode))
}

/// Locate `lib\x64\vcruntime.lib` inside the installed Visual Studio Build Tools so the UWP
/// binary imports `vcruntime140.dll` (matching the bundled OneCore API-set `vcruntime140.dll`)
/// rather than `VCRUNTIME140_APP.dll` (which would require an external `Microsoft.VCLibs` appx).
fn find_msvc_vcruntime_lib(paths: &Paths) -> Option<PathBuf> {
    if let Some(vs) = toolchain::msvc() {
        let msvc_root = vs.join("VC/Tools/MSVC");
        let mut versions: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&msvc_root) {
            versions = entries.flatten().map(|e| e.path()).collect();
        }
        versions.sort();
        for ver in versions.into_iter().rev() {
            let lib = ver.join("lib/x64/vcruntime.lib");
            if lib.is_file() {
                return Some(lib);
            }
        }
    }
    // The cargo-xwin download has the same layout under its cache dir.
    find_named_under(&divax_windows_package::xwin_cache_dir(paths), "vcruntime.lib", 6)
}

/// Locate the OneCore (API-set, UWP-safe) Visual C++ runtime DLLs (`vcruntime140.dll`,
/// `vcruntime140_1.dll`) inside the installed Visual Studio Build Tools.
fn find_onecore_crt_dlls(paths: &Paths) -> Vec<PathBuf> {
    // cargo-xwin's downloaded CRT carries the same OneCore redist; prefer it off Windows.
    if !cfg!(windows)
        && let Some(main) = find_named_under(
            &divax_windows_package::xwin_cache_dir(paths),
            "vcruntime140.dll",
            8,
        )
    {
        let sibling = main.parent().map(|d| d.join("vcruntime140_1.dll"));
        let onecore = main.to_string_lossy().contains("onecore")
            || sibling.as_ref().is_some_and(|p| p.is_file());
        if onecore {
            let mut found = vec![main];
            if let Some(extra) = sibling
                && extra.is_file()
            {
                found.push(extra);
            }
            return found;
        }
    }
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

/// Off Windows the same certificate is minted with `openssl`: an RSA 2048 self-signed cert
/// whose subject is exactly the manifest publisher, exported as PKCS#12 (+ DER `.cer`).
fn ensure_dev_cert_openssl(paths: &Paths, pfx: &Path, cer: &Path) -> Result<(PathBuf, PathBuf), String> {
    let dir = paths.components.join("xbone");
    let openssl = std::env::split_paths(&toolchain::search_path(None))
        .map(|d| d.join("openssl"))
        .find(|p| p.is_file())
        .ok_or("openssl was not found on this computer (needed to mint the Xbox dev certificate).")?;
    progress(0.84, "generating self-signed Xbox Dev certificate (openssl)");
    let key = dir.join("DivaX-Xbox-Dev-key.pem");
    let cert = dir.join("DivaX-Xbox-Dev-cert.pem");
    let run = |args: &[&str]| -> Result<(), String> {
        let out = Command::new(&openssl)
            .args(args)
            .output()
            .map_err(|e| format!("Could not run openssl: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "openssl failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    };
    if !cert.is_file() {
        run(&[
            "req", "-x509", "-newkey", "rsa:2048",
            "-keyout", &key.display().to_string(),
            "-out", &cert.display().to_string(),
            "-days", "1825", "-nodes",
            "-subj", "/CN=DivaX Native",
            "-addext", "keyUsage=digitalSignature",
            "-addext", "extendedKeyUsage=codeSigning",
        ])?;
    }
    run(&[
        "pkcs12", "-export",
        "-inkey", &key.display().to_string(),
        "-in", &cert.display().to_string(),
        "-out", &pfx.display().to_string(),
        "-passout", &format!("pass:{CERT_PASSWORD}"),
        "-name", "DivaX Native Xbox One Dev",
    ])?;
    run(&[
        "x509", "-in", &cert.display().to_string(),
        "-outform", "DER", "-out", &cer.display().to_string(),
    ])?;
    Ok((pfx.to_path_buf(), cer.to_path_buf()))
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
    if !cfg!(windows) {
        return ensure_dev_cert_openssl(paths, &pfx, &cer);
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
        divax_translate::recompile(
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
    if !find_onecore_crt_dlls(&paths).is_empty()
        && let Some(vcruntime_lib) = find_msvc_vcruntime_lib(&paths)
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

    let cross = !cfg!(windows);
    if cross {
        // Off Windows the UWP binary is cross-built with cargo-xwin (MSVC SDK from the
        // toolchain cache); `-Z build-std` rides along under RUSTC_BOOTSTRAP below, and the
        // UWP standard library is built from rust-src, not installed per-target.
        divax_windows_package::ensure_cargo_xwin(tc)?;
        let fetch = tc
            .cargo()
            .args(["fetch", "--target", divax_xbone::TARGET_TRIPLE, "--manifest-path"])
            .arg(&manifest)
            .stdout(Stdio::null())
            .status()
            .map_err(|e| format!("Could not start cargo fetch: {e}"))?;
        if !fetch.success() {
            return Err("Fetching crates for the UWP target failed (is the computer online?).".into());
        }
    }
    let mut command = tc.cargo();
    if cross {
        command.args(["xwin", "build"]);
        command.env("XWIN_CACHE_DIR", divax_windows_package::xwin_cache_dir(&paths));
    } else {
        command.arg("build");
    }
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
    let crt_dlls = find_onecore_crt_dlls(paths);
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

    // Pack: MakeAppx on Windows, makemsix (microsoft/msix-packaging) everywhere else.
    // (`makeappx`/`signtool` params carry the packer/signer paths from ensure_sdk_tools.)
    let (packer, signer) = (makeappx, signtool);
    if cfg!(windows) {
        progress(0.80, "packing .msix with MakeAppx");
        eprintln!("packing {}", msix_path.display());
        let pack = Command::new(packer)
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
    } else {
        progress(0.80, "packing .msix with makemsix");
        eprintln!("packing {}", msix_path.display());
        let pack = Command::new(packer)
            .args(["pack", "-d"])
            .arg(&staging)
            .args(["-p"])
            .arg(&msix_path)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Could not run makemsix: {e}"))?;
        if !pack.status.success() {
            return Err(format!(
                "makemsix pack failed:\n{}{}",
                String::from_utf8_lossy(&pack.stdout),
                String::from_utf8_lossy(&pack.stderr)
            ));
        }
    }

    let (pfx, cer) = ensure_dev_cert(paths)?;
    eprintln!("signing {}", msix_path.display());
    if cfg!(windows) {
        progress(0.92, "signing .msix with SignTool");
        let sign = Command::new(signer)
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
    } else {
        progress(0.92, "signing .msix with osslsigncode");
        let signed = msix_path.with_extension("signed.msix");
        let sign = Command::new(signer)
            .args(["sign", "-nolegacy", "-pkcs12"])
            .arg(&pfx)
            .args(["-pass", CERT_PASSWORD, "-in"])
            .arg(&msix_path)
            .args(["-out"])
            .arg(&signed)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Could not run osslsigncode: {e}"))?;
        if !sign.status.success() {
            let _ = std::fs::remove_file(&signed);
            return Err(format!(
                "osslsigncode sign failed:\n{}{}",
                String::from_utf8_lossy(&sign.stdout),
                String::from_utf8_lossy(&sign.stderr)
            ));
        }
        std::fs::rename(&signed, &msix_path).map_err(|e| format!("{e}"))?;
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
    let layout = divax_core::library::find_installed(&paths, &settings, game)
        .map(|i| i.layout)
        .unwrap_or_else(|| Layout::for_game(&paths, game));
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
        progress(0.02, "checking MSIX packaging tools");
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
