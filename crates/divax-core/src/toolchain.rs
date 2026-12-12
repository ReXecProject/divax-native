//! What compiling the game needs on this computer, and where it is.
//!
//! The installer translates the game to Rust and compiles it here, so it needs:
//!
//! 1. A linker. On macOS, Apple's developer tools (the linker and the macOS SDK). On Linux, the
//!    system's `cc` if there is one, else the Rust toolchain's own `rust-lld` with the few C
//!    start-up objects the AppImage carries ([`prepare_linker`]): nothing to install.
//! 2. A Rust toolchain, at least [`MIN_RUST`]: the one the AppImage carries (Linux), one already
//!    on the computer, or one `divaxctl setup` puts in `DivaX/Toolchain` (no administrator
//!    rights needed for that one).
//! 3. The DivaX runtime's source, which the generated code links against. The app carries it
//!    (`Contents/Resources/runtime` on macOS, `usr/share/divax/runtime` in the AppImage); setup
//!    copies it to `DivaX/Toolchain/runtime`.
//! 4. The runtime's crates: carried in the runtime's `vendor` folder (AppImage), or fetched once
//!    from crates.io by setup, so the build itself runs offline.
//!
//! The launcher checks [`Status`] when it opens and runs `divaxctl setup` if anything is missing.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::paths::Paths;

/// `divaxctl setup`'s steps, which it reports as `@progress <step> …`.
pub const SETUP_STEPS: &[&str] = &[
    if cfg!(target_os = "macos") {
        "Apple developer tools"
    } else {
        "Linker"
    },
    "Rust toolchain",
    "DivaX runtime",
    "Rust packages",
];

/// The oldest Rust that builds DivaX (the workspace's `rust-version`).
pub const MIN_RUST: (u32, u32) = (1, 88);

/// A usable Rust toolchain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    pub cargo: PathBuf,
    /// `RUSTUP_HOME` and `CARGO_HOME` for a toolchain in `DivaX/Toolchain`; empty otherwise.
    pub env: Vec<(&'static str, PathBuf)>,
    /// `cargo --version`'s `major.minor.patch`.
    pub version: String,
}

impl Toolchain {
    /// `cargo` with this toolchain's environment and a PATH that finds its tools and Apple's,
    /// also when the launcher was started from Finder.
    pub fn cargo(&self) -> Command {
        let mut command = Command::new(&self.cargo);
        for (key, value) in &self.env {
            command.env(key, value);
        }
        command.env("PATH", search_path(self.cargo.parent()));
        command
    }

    /// Whether this toolchain is the one in `DivaX/Toolchain`.
    pub fn is_own(&self) -> bool {
        !self.env.is_empty()
    }

    /// `rustc` of this toolchain, with its environment.
    pub fn rustc(&self) -> Command {
        let rustc = self
            .env
            .iter()
            .find(|(k, _)| *k == "RUSTC")
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| self.cargo.with_file_name(exe("rustc")));
        let mut command = Command::new(rustc);
        for (key, value) in &self.env {
            command.env(key, value);
        }
        command.env("PATH", search_path(self.cargo.parent()));
        command
    }

    /// The `rust-lld` that comes with this toolchain.
    pub fn rust_lld(&self) -> Option<PathBuf> {
        let out = self.rustc().args(["--print", "sysroot"]).output().ok()?;
        let sysroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        let host = if cfg!(target_arch = "x86_64") {
            "x86_64-unknown-linux-gnu"
        } else {
            "aarch64-unknown-linux-gnu"
        };
        let lld = sysroot.join(format!("lib/rustlib/{host}/bin/rust-lld"));
        lld.is_file().then_some(lld)
    }
}

/// `RUSTUP_HOME` and `CARGO_HOME` of the toolchain setup installs.
pub fn own_homes(paths: &Paths) -> (PathBuf, PathBuf) {
    (
        paths.components.join("rustup"),
        paths.components.join("cargo"),
    )
}

/// `name` as a program file name here (`cargo.exe` on Windows).
pub fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// The user's home folder (`HOME`; `USERPROFILE` on Windows).
fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| cfg!(windows).then(|| std::env::var_os("USERPROFILE")).flatten())
        .map(PathBuf::from)
}

/// A PATH with `first`, the usual Rust locations and the system's tools.
pub fn search_path(first: Option<&Path>) -> String {
    let mut parts: Vec<String> = first.map(|p| p.display().to_string()).into_iter().collect();
    if cfg!(windows) {
        parts.extend(home().map(|h| h.join(".cargo").join("bin").display().to_string()));
        parts.extend(std::env::var("PATH").ok());
        return parts.join(";");
    }
    let home = std::env::var("HOME").unwrap_or_default();
    parts.extend([
        format!("{home}/.cargo/bin"),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
        "/usr/bin".into(),
        "/bin".into(),
        "/usr/sbin".into(),
        "/sbin".into(),
    ]);
    if let Ok(path) = std::env::var("PATH") {
        parts.push(path);
    }
    parts.join(":")
}

/// The Rust toolchain to build with: the one in `DivaX/Toolchain` first, then one already on the
/// Mac, if it is at least [`MIN_RUST`].
pub fn find(paths: &Paths) -> Option<Toolchain> {
    let (rustup_home, cargo_home) = own_homes(paths);
    let cargo = exe("cargo");
    let own = cargo_home.join("bin").join(&cargo);
    let rust = paths.components.join("rust");
    let mut candidates = vec![
        // The toolchain the AppImage carries, copied by setup.
        (
            rust.join("bin").join(&cargo),
            vec![
                ("RUSTC", rust.join("bin").join(exe("rustc"))),
                ("CARGO_HOME", cargo_home.clone()),
            ],
        ),
        (
            own,
            vec![("RUSTUP_HOME", rustup_home), ("CARGO_HOME", cargo_home)],
        ),
    ];
    let mut system = Vec::new();
    if let Some(c) = std::env::var_os("CARGO") {
        system.push(PathBuf::from(c));
    }
    if let Some(home) = std::env::var_os("CARGO_HOME") {
        system.push(PathBuf::from(home).join("bin").join(&cargo));
    }
    if let Some(home) = home() {
        system.push(home.join(".cargo").join("bin").join(&cargo));
    }
    if let Some(path) = std::env::var_os("PATH") {
        system.extend(std::env::split_paths(&path).map(|p| p.join(&cargo)));
    }
    system.push("/opt/homebrew/bin/cargo".into());
    system.push("/usr/local/bin/cargo".into());
    candidates.extend(system.into_iter().map(|c| (c, Vec::new())));
    candidates
        .into_iter()
        .filter(|(cargo, _)| cargo.is_file())
        .find_map(|(cargo, env)| {
            let mut tc = Toolchain {
                cargo,
                env,
                version: String::new(),
            };
            let out = tc.cargo().arg("--version").output().ok()?;
            let text = String::from_utf8_lossy(&out.stdout);
            tc.version = text.split_whitespace().nth(1)?.to_string();
            (out.status.success() && new_enough(&tc.version)).then_some(tc)
        })
}

/// Whether `major.minor.patch` is at least [`MIN_RUST`].
pub fn new_enough(version: &str) -> bool {
    let mut parts = version.split(['.', '-']).map(|p| p.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= MIN_RUST,
        _ => false,
    }
}

/// Whether the game can be linked: Apple's developer tools (linker, SDK) on macOS; on Linux the
/// system's `cc`, or the linker files [`prepare_linker`] sets up. Asks `xcrun` only once a
/// developer folder is selected, so this never opens Apple's install prompt.
pub fn developer_tools() -> bool {
    if cfg!(target_os = "linux") {
        return system_cc().is_some() || own_linker_ready(&Paths::resolve());
    }
    if cfg!(windows) {
        return msvc().is_some();
    }
    if !cfg!(target_os = "macos") {
        return true;
    }
    let selected = Command::new("/usr/bin/xcode-select")
        .arg("-p")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));
    let Some(dir) = selected.filter(|d| d.is_dir()) else {
        return false;
    };
    // The linker and the SDK, from the selected folder (Command Line Tools or Xcode).
    let tool = |name: &str| {
        Command::new("/usr/bin/xcrun")
            .arg("-f")
            .arg(name)
            .env("DEVELOPER_DIR", &dir)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    tool("clang") && tool("ld")
}

/// The runtime source carried by the app (`Contents/Resources/runtime` on macOS,
/// `usr/share/divax/runtime` in the AppImage), if this is the app.
pub fn bundled_runtime() -> Option<PathBuf> {
    let dir = if cfg!(target_os = "macos") {
        let exe = std::env::current_exe().ok()?;
        exe.parent()?.parent()?.join("Resources/runtime")
    } else {
        bundle_share()?.join("runtime")
    };
    dir.join("Cargo.toml").is_file().then_some(dir)
}

/// The AppImage's `usr/share/divax`: from `APPDIR`, which the AppImage sets, or found above the
/// program (`usr/bin/<level>/divaxctl`). On Windows, the launcher's unpacked payload
/// (`DIVAX_BUNDLE`, which the launcher sets for itself and the installer; or beside `divaxctl.exe`).
pub fn bundle_share() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::var_os("DIVAX_BUNDLE") {
        candidates.push(PathBuf::from(dir).join("share/divax"));
    }
    if let Some(dir) = std::env::var_os("APPDIR") {
        candidates.push(PathBuf::from(dir).join("usr/share/divax"));
    }
    if let Ok(exe) = std::env::current_exe() {
        candidates.extend(exe.ancestors().skip(1).take(4).map(|a| a.join("share/divax")));
    }
    candidates.into_iter().find(|d| d.join("STAMP").is_file())
}

/// Windows: the Visual Studio installation with the MSVC tools (the linker Rust's MSVC target
/// uses, with the Windows SDK's libraries), as `vswhere` reports it. Build Tools are enough.
pub fn msvc() -> Option<PathBuf> {
    let program_files = std::env::var_os("ProgramFiles(x86)")
        .or_else(|| std::env::var_os("ProgramFiles"))?;
    let vswhere = Path::new(&program_files).join("Microsoft Visual Studio/Installer/vswhere.exe");
    let out = Command::new(vswhere)
        .args([
            "-latest",
            "-products",
            "*",
            "-requires",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "-property",
            "installationPath",
        ])
        .output()
        .ok()?;
    let dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    (out.status.success() && dir.is_dir()).then_some(dir)
}

/// The Rust toolchain the AppImage carries (`usr/share/divax/rust`).
pub fn bundled_rust() -> Option<PathBuf> {
    let dir = bundle_share()?.join("rust");
    dir.join("bin/cargo").is_file().then_some(dir)
}

/// The shared libraries the AppImage carries (`usr/lib`).
pub fn bundled_libraries() -> Option<PathBuf> {
    let dir = bundle_share()?.parent()?.parent()?.join("lib");
    dir.is_dir().then_some(dir)
}

/// Whether `DivaX/Toolchain/rust` is the AppImage's toolchain (true when there is none to copy).
pub fn rust_current(paths: &Paths) -> bool {
    match bundled_rust() {
        Some(bundled) => {
            let copied = paths.components.join("rust");
            copied.join("bin/cargo").is_file() && stamp(&copied) == stamp(&bundled)
        }
        None => true,
    }
}

/// The system's C compiler driver, which links as Rust expects by default. `DIVAX_LINKER=rust-lld`
/// ignores it, to link as a system without one would.
pub fn system_cc() -> Option<PathBuf> {
    if std::env::var_os("DIVAX_LINKER").is_some_and(|v| v == "rust-lld") {
        return None;
    }
    std::env::split_paths(&search_path(None))
        .map(|d| d.join("cc"))
        .find(|p| p.is_file())
}

/// The C start-up objects linking a program needs, which glibc's development package has and the
/// AppImage carries for systems without it.
pub const START_FILES: [&str; 4] = ["Scrt1.o", "crti.o", "crtn.o", "libc_nonshared.a"];

/// glibc's libraries, by the name `rustc` asks the linker for and the file every glibc system has.
const SYSTEM_LIBRARIES: [(&str, &str); 7] = [
    ("libc.so", "libc.so.6"),
    ("libm.so", "libm.so.6"),
    ("libgcc_s.so", "libgcc_s.so.1"),
    ("libpthread.so", "libpthread.so.0"),
    ("libdl.so", "libdl.so.2"),
    ("librt.so", "librt.so.1"),
    ("libutil.so", "libutil.so.1"),
];

/// Where Linux distributions keep x86-64 libraries.
const LIBRARY_DIRS: [&str; 6] = [
    "/lib/x86_64-linux-gnu",
    "/usr/lib/x86_64-linux-gnu",
    "/lib64",
    "/usr/lib64",
    "/usr/lib",
    "/lib",
];

/// `DivaX/Toolchain/link`: the start-up objects and links to the system's libraries.
pub fn linker_dir(paths: &Paths) -> PathBuf {
    paths.components.join("link")
}

fn own_linker_ready(paths: &Paths) -> bool {
    let dir = linker_dir(paths);
    START_FILES[..3]
        .iter()
        .chain(SYSTEM_LIBRARIES.iter().map(|(name, _)| name))
        .chain([&LINKER_DRIVER])
        .all(|f| dir.join(f).exists())
}

/// The linker `rustc` runs when there is no `cc`, in [`linker_dir`].
pub const LINKER_DRIVER: &str = "divax-ld";

/// [`LINKER_DRIVER`]: `rust-lld` (from `DIVAX_RUST_LLD`) as `cc` would run it for Rust. Programs
/// get glibc's start-up objects and the dynamic loader; shared objects (procedural macros) get
/// neither. With a response file (`@file`, for long command lines) `-shared` is looked for in it.
const LINKER_SCRIPT: &str = r#"#!/bin/sh
# Shell built-ins only: the linker may run with a bare PATH.
dir=${0%/*}
shared() {
  for arg in "$@"; do
    case "$arg" in
      -shared) return 0 ;;
      @*) while IFS= read -r line || [ -n "$line" ]; do
            [ "$line" = -shared ] && return 0
          done < "${arg#@}" ;;
    esac
  done
  return 1
}
if shared "$@"; then
  exec "$DIVAX_RUST_LLD" "$@"
fi
nonshared=""
[ -f "$dir/libc_nonshared.a" ] && nonshared="$dir/libc_nonshared.a"
exec "$DIVAX_RUST_LLD" "$@" --dynamic-linker=/lib64/ld-linux-x86-64.so.2 \
  "$dir/Scrt1.o" "$dir/crti.o" "$dir/crtn.o" $nonshared
"#;

/// Set up `DivaX/Toolchain/link` so `rust-lld` can link without a C compiler: the start-up
/// objects (the system's, else the AppImage's) and, under the names the linker looks for, links
/// to the system's own glibc libraries. The program then runs against the glibc it was linked
/// with.
pub fn prepare_linker(paths: &Paths) -> Result<(), String> {
    let dir = linker_dir(paths);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let bundled = bundle_share().map(|s| s.join("link"));
    for file in START_FILES {
        let from = LIBRARY_DIRS
            .iter()
            .map(|d| Path::new(d).join(file))
            .chain(bundled.iter().map(|b| b.join(file)))
            .find(|p| p.is_file());
        match from {
            Some(from) => {
                std::fs::copy(&from, dir.join(file))
                    .map_err(|e| format!("{}: {e}", from.display()))?;
            }
            // libc_nonshared.a only adds a few rarely used functions.
            None if file == "libc_nonshared.a" => {}
            None => return Err(format!("{file} was not found (is this the AppImage?)")),
        }
    }
    for (name, file) in SYSTEM_LIBRARIES {
        let Some(target) = LIBRARY_DIRS
            .iter()
            .map(|d| Path::new(d).join(file))
            .find(|p| p.exists())
        else {
            return Err(format!("{file} was not found: is this a glibc system?"));
        };
        let link = dir.join(name);
        let _ = std::fs::remove_file(&link);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).map_err(|e| format!("{name}: {e}"))?;
        #[cfg(not(unix))]
        let _ = target;
    }
    let driver = dir.join(LINKER_DRIVER);
    std::fs::write(&driver, LINKER_SCRIPT).map_err(|e| format!("{}: {e}", driver.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Detect Steam Deck (AMD VanGogh Zen 2) on Linux via environment or DMI product name.
#[cfg(target_os = "linux")]
fn is_steam_deck() -> bool {
    if std::env::var_os("SteamDeck").is_some_and(|v| v != "0") {
        return true;
    }
    std::fs::read_to_string("/sys/devices/virtual/dmi/id/product_name")
        .is_ok_and(|p| p.contains("Jupiter") || p.contains("Galileo"))
}

/// One logical CPU per physical core (the first SMT sibling of each), in order,
/// detected from the kernel topology (`/sys`, Linux/Android). An SMT sibling
/// shares its core's execution units, so placement and worker counts computed
/// from logical CPUs oversubscribe exactly when the machine is busiest.
/// Falls back to every other logical CPU when no topology is readable.
pub fn physical_cores() -> &'static [usize] {
    static CORES: std::sync::OnceLock<Vec<usize>> = std::sync::OnceLock::new();
    CORES.get_or_init(|| {
        let mut seen: std::collections::BTreeMap<(String, String), usize> =
            std::collections::BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu") {
            for entry in entries.flatten() {
                let Some(cpu) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| n.strip_prefix("cpu"))
                    .and_then(|n| n.parse::<usize>().ok())
                else {
                    continue;
                };
                let topo = entry.path().join("topology");
                let core = std::fs::read_to_string(topo.join("core_id")).unwrap_or_default();
                let pkg =
                    std::fs::read_to_string(topo.join("physical_package_id")).unwrap_or_default();
                seen.entry((pkg.trim().to_string(), core.trim().to_string()))
                    .and_modify(|cur| *cur = (*cur).min(cpu))
                    .or_insert(cpu);
            }
        }
        let mut cores: Vec<usize> = seen.into_values().collect();
        cores.sort_unstable();
        if cores.is_empty() {
            let n = std::thread::available_parallelism().map_or(1, |n| n.get());
            cores = (0..n).step_by(2).collect();
            if cores.is_empty() {
                cores.push(0);
            }
        }
        cores
    })
}

/// Whether the CPU and OS support the x86-64-v4 AVX-512 subset (F/BW/CD/DQ/VL), including
/// the XSAVE state (XCR0) those registers need. Raw CPUID rather than the detection
/// macros, whose AVX-512 names are not in every supported rustc.
#[cfg(target_arch = "x86_64")]
fn has_avx512_v4() -> bool {
    use std::arch::x86_64::{__cpuid, __cpuid_count, _xgetbv};
    // SAFETY: CPUID and XGETBV are unprivileged and side-effect free.
    unsafe {
        let leaf1 = __cpuid(1);
        if leaf1.ecx & (1 << 27) == 0 || leaf1.ecx & (1 << 28) == 0 {
            return false; // no OSXSAVE, or no AVX
        }
        // XCR0 bits 1 (SSE), 2 (YMM), 5 (opmask), 6 (ZMM_hi256), 7 (hi16_ZMM).
        if _xgetbv(0) & 0b1110_0110 != 0b1110_0110 {
            return false;
        }
        // Leaf 7 subleaf 0, EBX: AVX512F 16, AVX512DQ 17, AVX512CD 28, AVX512BW 30, AVX512VL 31.
        __cpuid_count(7, 0).ebx & 0xD003_0000 == 0xD003_0000
    }
}

/// `znver4` when this is an AMD processor of the Zen 4 family (family 0x19 with AVX-512;
/// Zen 3 is the same family without it, and the caller gates on `has_avx512_v4`). Zen 5
/// (family 0x1A) takes the generic x86-64-v4 baseline until its target is in every
/// supported rustc.
#[cfg(target_arch = "x86_64")]
fn amd_zen4() -> bool {
    use std::arch::x86_64::__cpuid;
    let vendor = __cpuid(0);
    let mut name = [0u8; 12];
    name[0..4].copy_from_slice(&vendor.ebx.to_le_bytes());
    name[4..8].copy_from_slice(&vendor.edx.to_le_bytes());
    name[8..12].copy_from_slice(&vendor.ecx.to_le_bytes());
    if &name != b"AuthenticAMD" {
        return false;
    }
    let eax = __cpuid(1).eax;
    let base_family = (eax >> 8) & 0xF;
    let family = if base_family == 0xF {
        base_family + ((eax >> 20) & 0xFF)
    } else {
        base_family
    };
    family == 0x19
}

/// The processor level the game is compiled for: `znver2` on Steam Deck, `znver4` /
/// `x86-64-v4` (AVX-512) when this processor has it, `x86-64-v3` (AVX2, FMA, BMI2) next,
/// else `x86-64-v2` (SSE4.2, POPCNT), else plain `x86-64`. `DIVAX_TARGET_CPU` overrides
/// it (`native`, for one). None on other processors: their default is used.
pub fn target_cpu() -> Option<String> {
    if let Ok(cpu) = std::env::var("DIVAX_TARGET_CPU")
        && !cpu.is_empty()
    {
        return Some(cpu);
    }
    #[cfg(target_arch = "x86_64")]
    {
        #[cfg(target_os = "linux")]
        if is_steam_deck() {
            return Some("znver2".into());
        }
        use std::arch::is_x86_feature_detected as has;
        let v2 = has!("sse4.2") && has!("popcnt") && has!("ssse3") && has!("cmpxchg16b");
        let v3 = v2
            && has!("avx2")
            && has!("fma")
            && has!("bmi1")
            && has!("bmi2")
            && has!("lzcnt")
            && has!("movbe")
            && has!("f16c");
        let v4 = v3 && has_avx512_v4();
        return Some(
            if v4 {
                if amd_zen4() { "znver4" } else { "x86-64-v4" }
            } else if v3 {
                "x86-64-v3"
            } else if v2 {
                "x86-64-v2"
            } else {
                "x86-64"
            }
            .into(),
        );
    }
    #[allow(unreachable_code)]
    None
}

/// What the user-facing label of [`target_cpu`] is.
pub fn target_cpu_label(cpu: &str) -> &str {
    match cpu {
        "znver2" => "AMD Zen 2 (AVX2)",
        "znver4" => "AMD Zen 4 (AVX-512)",
        "btver2" => "AMD Jaguar (SSE4.2/AVX)",
        "x86-64-v4" => "AVX-512",
        "x86-64-v3" => "AVX2",
        "x86-64-v2" => "SSE4.2",
        other => other,
    }
}

/// This computer's memory in bytes, when known.
pub fn memory_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        return Some(kib * 1024);
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn sysctlbyname(
                name: *const std::ffi::c_char,
                oldp: *mut std::ffi::c_void,
                oldlenp: *mut usize,
                newp: *const std::ffi::c_void,
                newlen: usize,
            ) -> i32;
        }
        let mut bytes = 0u64;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: `sysctlbyname("hw.memsize")` writes at most `len` bytes into `bytes`.
        let ok = unsafe {
            sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut bytes).cast(),
                &mut len,
                std::ptr::null(),
                0,
            )
        } == 0;
        return ok.then_some(bytes);
    }
    #[cfg(all(windows, not(target_vendor = "uwp")))]
    {
        #[repr(C)]
        struct MemoryStatusEx {
            dw_length: u32,
            dw_memory_load: u32,
            ull_total_phys: u64,
            ull_avail_phys: u64,
            ull_total_page_file: u64,
            ull_avail_page_file: u64,
            ull_total_virtual: u64,
            ull_avail_virtual: u64,
            ull_avail_extended_virtual: u64,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
        }
        let mut m = MemoryStatusEx {
            dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
            dw_memory_load: 0,
            ull_total_phys: 0,
            ull_avail_phys: 0,
            ull_total_page_file: 0,
            ull_avail_page_file: 0,
            ull_total_virtual: 0,
            ull_avail_virtual: 0,
            ull_avail_extended_virtual: 0,
        };
        // SAFETY: zeroed/initialized struct with `dw_length` set to its exact byte size.
        let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
        return ok.then_some(m.ull_total_phys);
    }
    #[allow(unreachable_code)]
    None
}

/// The link-time optimisation of the game build: `DIVAX_LTO` (`off`, `thin`, `fat`), else
/// thin LTO when the computer has the memory for it (>= 8 GiB), else none.
pub fn game_lto() -> String {
    if let Ok(lto) = std::env::var("DIVAX_LTO")
        && !lto.is_empty()
    {
        return lto;
    }
    match memory_bytes() {
        Some(m) if m >= (7 << 30) => "thin".into(),
        _ => "off".into(),
    }
}

/// How the game is compiled with a toolchain: cargo arguments and environment.
#[derive(Debug, Clone, Default)]
pub struct BuildSettings {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// For the log: the processor level and LTO chosen.
    pub summary: String,
}

impl BuildSettings {
    /// The settings for building against `runtime` with `tc`.
    pub fn new(paths: &Paths, tc: &Toolchain, runtime: Option<&Path>) -> Self {
        let mut s = Self::default();
        // The crates the runtime carries, when it carries them (the AppImage): no network.
        if let Some(vendor) = runtime.map(|r| r.join("vendor")).filter(|v| v.is_dir()) {
            s.args.extend([
                "--config".into(),
                "source.crates-io.replace-with=\"divax-vendor\"".into(),
                "--config".into(),
                format!(
                    "source.divax-vendor.directory={}",
                    toml_string(&vendor.display().to_string())
                ),
            ]);
        }
        let mut flags: Vec<String> = Vec::new();
        let mut summary = Vec::new();
        if let Some(cpu) = target_cpu() {
            summary.push(target_cpu_label(&cpu).to_string());
            flags.extend(["-C".into(), format!("target-cpu={cpu}")]);
        }
        if cfg!(any(target_os = "linux", windows, target_os = "macos")) {
            let lto = game_lto();
            summary.push(format!("LTO {lto}"));
            s.env.push(("CARGO_PROFILE_RELEASE_LTO".into(), lto));
        }
        // Several codegen units per crate, alongside several crates in flight: rustc splits each
        // translation unit further instead of leaving a core idle on one large crate.
        s.env
            .push(("CARGO_PROFILE_RELEASE_CODEGEN_UNITS".into(), "16".into()));
        if cfg!(windows) {
            // The C runtime linked in: the game runs without the Visual C++ Redistributable,
            // which a fresh Windows does not have.
            flags.extend(["-C".into(), "target-feature=+crt-static".into()]);
        }
        if cfg!(target_os = "linux") {
            // The game finds the libraries DivaX carries (FFmpeg's decoder, xkbcommon) in the
            // `lib` folder beside it, also those it opens itself while running.
            let lld = if system_cc().is_none() {
                tc.rust_lld()
            } else {
                None
            };
            flags.extend([
                "-C".into(),
                if lld.is_some() {
                    "link-arg=-rpath=$ORIGIN/lib".into()
                } else {
                    "link-arg=-Wl,-rpath,$ORIGIN/lib".into()
                },
            ]);
            if let Some(lld) = lld {
                summary.push("rust-lld".into());
                let dir = linker_dir(paths);
                s.env.push((
                    "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER".into(),
                    dir.join(LINKER_DRIVER).display().to_string(),
                ));
                s.env.push(("DIVAX_RUST_LLD".into(), lld.display().to_string()));
                flags.extend([
                    "-C".into(),
                    "linker-flavor=ld.lld".into(),
                    "-L".into(),
                    format!("native={}", dir.display()),
                ]);
            }
        }
        if !flags.is_empty() {
            s.env
                .push(("CARGO_ENCODED_RUSTFLAGS".into(), flags.join("\u{1f}")));
        }
        s.summary = summary.join(", ");
        s
    }

    /// Add these settings to a `cargo <subcommand>` command.
    pub fn apply(&self, command: &mut Command) {
        command.args(&self.args);
        for (k, v) in &self.env {
            command.env(k, v);
        }
    }
}

/// `text` as a TOML basic string, quoted and escaped (Windows paths hold backslashes).
pub fn toml_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The workspace these programs were built from, when they run from it (development).
fn development_runtime() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    root.join("crates/divax-rt/Cargo.toml")
        .is_file()
        .then(|| root.canonicalize().ok())
        .flatten()
}

/// The runtime source to build against: `DIVAX_RUNTIME`, else the copy in `DivaX/Toolchain`,
/// else (outside the app) the workspace these programs were built from.
pub fn runtime_source(paths: &Paths) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("DIVAX_RUNTIME") {
        return Some(PathBuf::from(dir));
    }
    // A binary run from the source tree builds against that tree, not an older staged copy.
    if let Some(dev) = development_runtime() {
        return Some(dev);
    }
    if let Some(bundled) = bundled_runtime() {
        let copied = paths.components.join("runtime");
        if copied.join("Cargo.toml").is_file() && stamp(&copied) == stamp(&bundled) {
            return Some(copied);
        }
        return Some(bundled);
    }
    None
}

/// The stamp the app's runtime source carries (`STAMP`): which build of DivaX it belongs to.
pub fn stamp(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("STAMP"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Whether the copy in `DivaX/Toolchain/runtime` is the app's (always, outside the app).
pub fn runtime_current(paths: &Paths) -> bool {
    match bundled_runtime() {
        Some(bundled) => {
            let copied = paths.components.join("runtime");
            copied.join("Cargo.toml").is_file() && stamp(&copied) == stamp(&bundled)
        }
        None => true,
    }
}

/// The marker setup leaves once the runtime's crates are fetched.
fn fetched_marker(paths: &Paths) -> PathBuf {
    paths.components.join("fetched")
}

/// What the marker says for `runtime`: its path and its lock file's length.
fn fetch_key(runtime: &Path) -> String {
    let lock = std::fs::metadata(runtime.join("Cargo.lock")).map_or(0, |m| m.len());
    format!("{}\n{lock}\n", runtime.display())
}

/// Note that the crates of `runtime` are fetched.
pub fn mark_fetched(paths: &Paths, runtime: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(&paths.components)?;
    std::fs::write(fetched_marker(paths), fetch_key(runtime))
}

/// Whether the crates of `runtime` were fetched.
pub fn fetched(paths: &Paths, runtime: &Path) -> bool {
    std::fs::read_to_string(fetched_marker(paths)).is_ok_and(|t| t == fetch_key(runtime))
}

/// Everything at once, for the launcher.
#[derive(Debug, Clone)]
pub struct Status {
    pub developer_tools: bool,
    pub rust: Option<Toolchain>,
    pub runtime: Option<PathBuf>,
    pub fetched: bool,
}

impl Status {
    pub fn check(paths: &Paths) -> Self {
        let runtime = runtime_source(paths);
        Self {
            developer_tools: developer_tools(),
            rust: find(paths),
            fetched: runtime.as_deref().is_some_and(|r| fetched(paths, r)),
            runtime,
        }
    }

    /// Per step of [`SETUP_STEPS`]: done, and what to show.
    pub fn steps(&self) -> [(bool, String); 4] {
        [
            (
                self.developer_tools,
                if self.developer_tools {
                    "installed"
                } else {
                    "missing"
                }
                .into(),
            ),
            match &self.rust {
                Some(tc) => (
                    true,
                    format!(
                        "Rust {} ({})",
                        tc.version,
                        if tc.is_own() {
                            "DivaX"
                        } else if cfg!(target_os = "macos") {
                            "this Mac"
                        } else {
                            "this computer"
                        }
                    ),
                ),
                None => (false, "missing (1.88 or later needed)".into()),
            },
            (
                self.runtime.is_some(),
                if self.runtime.is_some() {
                    "ready"
                } else {
                    "missing"
                }
                .into(),
            ),
            (
                self.fetched,
                if self.fetched {
                    "downloaded"
                } else {
                    "not downloaded"
                }
                .into(),
            ),
        ]
    }

    pub fn ready(&self) -> bool {
        self.developer_tools && self.rust.is_some() && self.runtime.is_some() && self.fetched
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_major_and_minor() {
        assert!(new_enough("1.88.0"));
        assert!(new_enough("1.91.1"));
        assert!(new_enough("2.0.0"));
        assert!(!new_enough("1.87.9"));
        assert!(!new_enough("1.90.0-nightly") || new_enough("1.90.0"));
        assert!(!new_enough("junk"));
    }

    #[test]
    fn a_carried_vendor_folder_replaces_crates_io() {
        let root = std::env::temp_dir().join(format!("divax-vendor-{}", std::process::id()));
        // A name that needs escaping in TOML: a quote, or on Windows (no quotes in file names)
        // the backslashes of the path itself.
        let runtime = root.join(if cfg!(windows) { "run time" } else { "run \"time\"" });
        std::fs::create_dir_all(runtime.join("vendor")).unwrap();
        let tc = Toolchain {
            cargo: "cargo".into(),
            env: Vec::new(),
            version: "1.88.0".into(),
        };
        let paths = Paths::from_root(&root);
        let settings = BuildSettings::new(&paths, &tc, Some(&runtime));
        assert_eq!(settings.args[1], "source.crates-io.replace-with=\"divax-vendor\"");
        let expected = if cfg!(windows) {
            "\\\\run time\\\\vendor\""
        } else {
            "run \\\"time\\\"/vendor\""
        };
        assert!(settings.args[3].ends_with(expected), "{}", settings.args[3]);
        let without = BuildSettings::new(&paths, &tc, Some(&root));
        assert!(without.args.is_empty());
        if cfg!(target_arch = "x86_64") {
            assert!(target_cpu().is_some_and(|c| c.starts_with("x86-64") || !c.is_empty()));
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_fetch_marker_follows_the_runtime() {
        let root = std::env::temp_dir().join(format!("divax-fetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::from_root(&root);
        let runtime = root.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("Cargo.lock"), "a").unwrap();
        assert!(!fetched(&paths, &runtime));
        mark_fetched(&paths, &runtime).unwrap();
        assert!(fetched(&paths, &runtime));
        std::fs::write(runtime.join("Cargo.lock"), "ab").unwrap();
        assert!(
            !fetched(&paths, &runtime),
            "a changed lock file needs a new fetch"
        );
        std::fs::remove_dir_all(&root).ok();
    }
}
