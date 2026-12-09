//! `divaxctl`: the installer (`setup`, `install`, `precache`), the game's entry point (`run`, via
//! [`main_with`]) and the developer tools (package, code and shader commands). Each command
//! reports what it actually did.

#[cfg(feature = "android-package")]
pub mod apk;
#[cfg(feature = "android-package")]
mod android_icon;
#[cfg(feature = "android-package")]
mod android_install;
#[cfg(feature = "xbone-package")]
mod xbone_install;
mod gamepad;
mod gpu;
pub mod install;
mod recompile;
pub mod setup;
mod window;
/// The game as an Android NativeActivity.
#[cfg(target_os = "android")]
pub mod android;
/// The game as an Xbox One UWP `CoreApplication` (`xbone`).
#[cfg(target_vendor = "uwp")]
pub mod xbone;
#[cfg(any(target_os = "android", test))]
mod touch_controls;
#[cfg(any(target_os = "android", test))]
mod loading;

use divax_core::toolchain::toml_string;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use divax_container::{pfs, pkg, rif};
pub use divax_core::GameId;
use divax_core::display::DisplayInfo;
use divax_core::paths::Paths;
use divax_core::{ResolutionMode, Settings, resolution};

/// The recompiled functions this program was built with (none in the plain `divaxctl`).
static FUNCTIONS: std::sync::OnceLock<&'static [(u32, divax_rt::exec::GuestFn)]> =
    std::sync::OnceLock::new();

/// Which supported game this process was built for.
static ACTIVE_GAME: std::sync::OnceLock<GameId> = std::sync::OnceLock::new();

pub(crate) fn set_active_game(game: GameId) {
    let _ = ACTIVE_GAME.set(game);
}

/// The game this binary runs (defaults to DivaX when invoked via `divaxctl`).
pub fn active_game() -> GameId {
    ACTIVE_GAME.get().copied().unwrap_or(GameId::DivaX)
}

/// Run the command line, with `functions` as the recompiled DivaX game.
pub fn main_with(functions: &'static [(u32, divax_rt::exec::GuestFn)]) -> ExitCode {
    main_with_game(GameId::DivaX, functions)
}

/// Run the command line for a specific game, with `functions` as its recompiled code.
pub fn main_with_game(
    game: GameId,
    functions: &'static [(u32, divax_rt::exec::GuestFn)],
) -> ExitCode {
    set_active_game(game);
    command(functions, std::env::args().skip(1).collect())
}

/// Run one command line (`args` without the program's name), with `functions` as the game.
pub(crate) fn command(
    functions: &'static [(u32, divax_rt::exec::GuestFn)],
    mut args: Vec<String>,
) -> ExitCode {
    // The engine functions replaced by native code are left out of the generated crates.
    let mut table = functions.to_vec();
    table.extend(divax_native::functions_for(
        active_game().spec().has_native_overrides,
    ));
    let _ = FUNCTIONS.set(table.leak());
    use_key_file(&mut args);
    match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => {
            help();
            ExitCode::SUCCESS
        }
        Some("doctor") => doctor(),
        Some("keys") => keys_command(&args[1..]),
        Some("stages") => stages(),
        Some("settings") => settings(),
        Some("peek") => peek(&args[1..]),
        Some("verify") => verify(&args[1..]),
        Some("decrypt") => decrypt(&args[1..]),
        Some("pfs") => pfs_decrypt(&args[1..]),
        Some("self") => self_to_elf(&args[1..]),
        Some("probe") => probe_self(&args[1..]),
        Some("analyze") => analyze_elf(&args[1..]),
        Some("decode") => decode_file(&args[1..]),
        Some("codegen") => codegen_file(&args[1..]),
        Some("recompile") => recompile_game(&args[1..]),
        #[cfg(feature = "android-package")]
        Some("install") if args.iter().any(|a| a == "--android") => {
            android_install::command(&args[1..])
        }
        #[cfg(feature = "xbone-package")]
        Some("install") if args.iter().any(|a| a == "--xbone") => {
            xbone_install::command(&args[1..])
        }
        Some("install") => install::command(&args[1..]),
        Some("setup") => setup::command(&args[1..]),
        Some("census") => census(&args[1..]),
        Some("reloc") => reloc(&args[1..]),
        Some("run") => run_guest(&args[1..]),
        Some("precache") => precache(&args[1..]),
        #[cfg(target_os = "macos")]
        Some("msl") => gpu::translate(&args[1..]),
        Some("compare") => gpu::compare(&args[1..]),
        #[cfg(any(windows, target_os = "linux"))]
        Some("gpu-check") => gpu::gpu_check(&args[1..]),
        Some("imports") => list_imports(&args[1..]),
        Some("gxp") => gxp(&args[1..]),
        Some("render") => render(&args[1..]),
        Some("dump") => dump_words(&args[1..]),
        Some(command) => {
            eprintln!("unknown command: {command}\n");
            help();
            ExitCode::from(2)
        }
    }
}

/// The user's key file: `--keys <file>` (taken out of `args`), else `DIVAX_KEYS_FILE`, else the one
/// picked in the launcher, else `keys.txt` in the data folder, else a `keys.txt` beside the package
/// or the licence. Keys are never part of this program.
fn use_key_file(args: &mut Vec<String>) {
    let mut chosen = None;
    if let Some(i) = args.iter().position(|a| a == "--keys") {
        if i + 1 < args.len() {
            chosen = Some(PathBuf::from(args.remove(i + 1)));
        }
        args.remove(i);
    }
    if chosen.is_none() && std::env::var_os("DIVAX_KEYS_FILE").is_some() {
        return;
    }
    let paths = Paths::resolve();
    let chosen = chosen.or_else(|| {
        let saved = Settings::load(&paths.config).ok()?.library.keys_file;
        Some(PathBuf::from(saved)).filter(|p| p.is_file())
    });
    let chosen = chosen.or_else(|| Some(paths.root.join(divax_container::keys::FILE_NAME)).filter(|p| p.is_file()));
    // Then a `keys.txt` beside the package or the licence, which is kept in the data folder so it
    // is needed only once.
    let chosen = chosen.or_else(|| {
        let beside = |flag: &str| {
            let i = args.iter().position(|a| a == flag)?;
            let file = Path::new(args.get(i + 1)?).parent()?.join(divax_container::keys::FILE_NAME);
            file.is_file().then_some(file)
        };
        let found = beside("--pkg").or_else(|| beside("--license"))?;
        let kept = paths.root.join(divax_container::keys::FILE_NAME);
        Some(
            if divax_container::keys::add_to_file(&found, &kept).is_ok() {
                kept
            } else {
                found
            },
        )
    });
    if let Some(file) = chosen {
        // SAFETY: called first thing in `main`, before any other thread exists.
        unsafe { std::env::set_var("DIVAX_KEYS_FILE", file) };
    }
}

fn help() {
    println!(
        "divaxctl {} — DivaX Native installer and tools\n\
         \n\
         USAGE:\n\
         \x20   divaxctl <command> [options]     (--keys <keys.txt> works with every command)\n\
         \n\
         SET UP AND INSTALL:\n\
         \x20   setup                            Get the developer tools, Rust, the runtime and its crates\n\
         \x20   install --pkg <.pkg> --license <work.bin> [--jobs <n>]\n\
         \x20                                    Decrypt, recompile, build and pre-cache the game\n\
         \x20   install --assets <folder>        Build from an already-decrypted game folder\n\
         \x20   install --pkg <pkg> --license <work.bin> --pkg2zip <bin> --psvpfsparser <bin>\n\
         \x20       [--f00d <file|endpoint>]     Unpack and decrypt with the player's own tools\n\
         \x20   install --rebuild                Recompile and rebuild the installed game\n\
         \x20   install --android [--jobs <n>]  Build the installed game as a signed arm64 APK\n\
         \x20                                    (the NDK is downloaded and set up as needed)\n\
         \x20   install --xbone [--no-data]      Build a signed Xbox One UWP .msix package (btver2,\n\
         \x20                                    pure Direct3D 12, 1080p @ 60 FPS)\n\
         \x20   precache --file <eboot.elf> --app <app0> --modules <dir>\n\
         \x20                                    Compile the game's Metal pipelines ahead of time\n\
         \n\
         PLAY:\n\
         \x20   run --file <eboot.elf> --app <app0> --modules <dir> [--window]\n\
         \x20       [--fps <60|120|0>] [--scale <auto|1..8>] [--resolution <WxH>]\n\
         \x20       [--no-vsync] [--fullscreen]\n\
         \x20       [--gamepad-layout <auto|ps|xbox|switch>] [--software]\n\
         \n\
         INFORMATION:\n\
         \x20   doctor                           Data folder, display and render resolution\n\
         \x20   stages                           The install stages, in order\n\
         \x20   settings                         The saved settings\n\
         \n\
         PACKAGE:\n\
         \x20   peek    --pkg <.pkg>             Read the package's identity (no licence needed)\n\
         \x20   verify  --pkg <.pkg>             Decrypt every entry and check it\n\
         \x20   decrypt --pkg <.pkg> [--license <work.bin>] [--out <dir>] [--only <prefix>]\n\
         \x20                                    Decrypt the PKG layer (the tree is still PFS-encrypted)\n\
         \x20   pfs     --root <dir> --license <work.bin> [--out <dir>]\n\
         \x20                                    Decrypt the PFS layer into plain files\n\
         \x20   probe   --file <eboot.bin>       Read a SELF header\n\
         \x20   self    --file <eboot.bin> [--license <work.bin>] [-o <eboot.elf>]\n\
         \x20                                    Turn a SELF into an ELF (checked against its SHA-256)\n\
         \n\
         CODE:\n\
         \x20   analyze   --file <eboot.elf> [--nidmap <tsv>] [--json <out>]\n\
         \x20                                    Segments, module info, imports, function discovery\n\
         \x20   decode    --file <eboot.elf> [--at <addr>] [--count <n>]   Print instructions as IR\n\
         \x20   dump      --file <eboot.elf> --out <tsv>   Every instruction, for the Capstone checks\n\
         \x20   census    --file <eboot.elf> [--top <n>]   Untranslated instructions by encoding\n\
         \x20   recompile --file <eboot.elf> [--modules <dir>] --out <dir>   Translate to Rust crates\n\
         \x20   imports   --file <eboot.elf>       Which import stubs are linked or bound\n\
         \n\
         SHADERS:\n\
         \x20   gxp, msl, compare, render        Parse, translate and render GXP shaders offline\n\
         \x20   gpu-check [--dir <shader cache>]  Every cached shader through HLSL (Direct3D 12)\n\
         \n\
         The docs: https://github.com/ReXecProject/divax-native/tree/main/docs\n\
         Environment variables are listed in docs/development.md (DIVAX_DATA_DIR moves the data folder).",
        env!("CARGO_PKG_VERSION")
    );
}

struct Options {
    pkg: Option<PathBuf>,
    input: Option<PathBuf>,
    license: Option<PathBuf>,
    out: Option<PathBuf>,
    only: Option<String>,
    game: Option<String>,
    nidmap: Option<PathBuf>,
    json: Option<PathBuf>,
    at: Option<u32>,
    count: Option<u32>,
    app: Option<PathBuf>,
    modules: Option<PathBuf>,
    window: bool,
    software: bool,
    fullscreen: bool,
    fps: Option<u32>,
    scale: Option<String>,
    resolution: Option<(u32, u32)>,
    vsync: Option<bool>,
    gamepad_layout: Option<divax_core::GamepadLayout>,
}

impl Options {
    fn parse(args: &[String]) -> Option<Self> {
        let mut options = Self {
            pkg: None,
            input: None,
            license: None,
            out: None,
            only: None,
            game: None,
            nidmap: None,
            json: None,
            at: None,
            count: None,
            app: None,
            modules: None,
            window: false,
            software: false,
            fullscreen: false,
            fps: None,
            scale: None,
            resolution: None,
            vsync: None,
            gamepad_layout: None,
        };
        let mut index = 0;
        while index < args.len() {
            let key = args[index].as_str();
            let value = args.get(index + 1).map(PathBuf::from);
            match key {
                "--pkg" => options.pkg = value,
                "--file" | "--eboot" => options.input = value,
                "--license" | "--rif" => options.license = value,
                "--out" | "--root" | "-o" => options.out = value,
                "--only" => options.only = args.get(index + 1).cloned(),
                "--game" => options.game = args.get(index + 1).cloned(),
                "--nidmap" => options.nidmap = value,
                "--json" => options.json = value,
                "--software" => {
                    options.software = true;
                    index += 1;
                    continue;
                }
                "--window" => {
                    options.window = true;
                    index += 1;
                    continue;
                }
                "--resolution" => {
                    let Some(v) = args.get(index + 1).map(String::as_str) else {
                        eprintln!("--resolution needs WxH (for example 1920x1080)");
                        return None;
                    };
                    let Some((w, h)) = v.split_once(['x', 'X'])
                        .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                        .filter(|&(w, h)| w > 0 && h > 0)
                    else {
                        eprintln!("invalid --resolution value: {v}");
                        return None;
                    };
                    options.resolution = Some((w, h));
                }
                "--fullscreen" => {
                    options.fullscreen = true;
                    index += 1;
                    continue;
                }
                "--no-vsync" => {
                    options.vsync = Some(false);
                    index += 1;
                    continue;
                }
                "--vsync" => {
                    let Some(v) = args.get(index + 1).map(String::as_str) else {
                        eprintln!("--vsync needs on or off");
                        return None;
                    };
                    options.vsync = match v {
                        "on" | "true" | "1" => Some(true),
                        "off" | "false" | "0" => Some(false),
                        _ => {
                            eprintln!("invalid --vsync value: {v}");
                            return None;
                        }
                    };
                }
                "--fps" => {
                    options.fps = args.get(index + 1).and_then(|v| parse_u32(v));
                }
                "--scale" => {
                    options.scale = args.get(index + 1).cloned();
                }
                "--gamepad-layout" => {
                    let Some(v) = args.get(index + 1).map(String::as_str) else {
                        eprintln!("--gamepad-layout needs auto, ps, xbox or switch");
                        return None;
                    };
                    let Some(parsed) = divax_core::GamepadLayout::parse(v) else {
                        eprintln!("invalid --gamepad-layout value: {v}");
                        return None;
                    };
                    options.gamepad_layout = Some(parsed);
                }
                "--app" => options.app = value,
                "--modules" => options.modules = value,
                "--at" => {
                    options.at = args.get(index + 1).and_then(|v| parse_u32(v));
                }
                "--top" | "--count" => {
                    options.count = args.get(index + 1).and_then(|v| parse_u32(v));
                }
                _ => {
                    eprintln!("unknown option: {key}");
                    return None;
                }
            }
            index += 2;
        }
        Some(options)
    }
}

/// Parse a `u32` given in decimal or `0x` hex.
fn parse_u32(text: &str) -> Option<u32> {
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

fn peek(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.pkg else {
        eprintln!("--pkg is required");
        return ExitCode::from(2);
    };
    match pkg::identify(&path) {
        Ok(info) => {
            println!("{}", info.summary());
            println!("  total size    {} bytes", info.total_size);
            println!("  package key   rev {}", info.key_type);
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cannot read the package: {error}");
            ExitCode::FAILURE
        }
    }
}

fn verify(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.pkg else {
        eprintln!("--pkg is required");
        return ExitCode::from(2);
    };
    let mut package = match pkg::Pkg::open(&path) {
        Ok(package) => package,
        Err(error) => {
            eprintln!("cannot open the package: {error}");
            return ExitCode::FAILURE;
        }
    };
    println!("{}", package.info().summary());
    if let Some(licence) = options.license.as_deref() {
        match rif::Licence::read(licence) {
            Ok(licence) => {
                println!(
                    "  licence       {} (title {})",
                    licence.content_id, licence.title_id
                );
                if !package.info().title_id.is_empty()
                    && licence.title_id != package.info().title_id
                {
                    eprintln!(
                        "  warning       the licence is for {}, the package is {}",
                        licence.title_id,
                        package.info().title_id
                    );
                }
            }
            Err(error) => {
                eprintln!("cannot read the licence: {error}");
                return ExitCode::FAILURE;
            }
        }
    }

    let started = std::time::Instant::now();
    match package.verify() {
        Ok(report) => {
            println!(
                "  {} files, {} bytes decrypted ({:.1} s)",
                report.files,
                report.bytes,
                started.elapsed().as_secs_f32()
            );
            println!(
                "  PFS image     {}",
                if report.pfs_image {
                    "present — files.db and unicv.db verified"
                } else {
                    "missing or incomplete"
                }
            );
            if report.problems.is_empty() {
                println!("  result        consistent");
                ExitCode::SUCCESS
            } else {
                for problem in &report.problems {
                    eprintln!("  problem       {problem}");
                }
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("verification failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn decrypt(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.pkg else {
        eprintln!("--pkg is required");
        return ExitCode::from(2);
    };
    let mut package = match pkg::Pkg::open(&path) {
        Ok(package) => package,
        Err(error) => {
            eprintln!("cannot open the package: {error}");
            return ExitCode::FAILURE;
        }
    };
    let info = package.info().clone();
    println!("{}", info.summary());

    let out = options.out.clone().unwrap_or_else(|| {
        Paths::resolve()
            .library
            .join(if info.title_id.is_empty() {
                "unknown"
            } else {
                &info.title_id
            })
            .join("pkg")
    });

    let licence_bytes = match options.license.as_deref() {
        Some(path) => match std::fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                eprintln!("cannot read the licence ({error}): {}", path.display());
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    let started = std::time::Instant::now();
    let result = package.extract(
        &out,
        licence_bytes.as_deref(),
        options.only.as_deref(),
        |entry, size| {
            if entry.size > 8 * 1024 * 1024 {
                println!("  {:<44} {:>10} bytes", entry.name, size);
            }
        },
    );
    match result {
        Ok(report) => {
            println!(
                "  {} files, {} folders, {} bytes → {} ({:.1} s)",
                report.files,
                report.dirs,
                report.bytes,
                out.display(),
                started.elapsed().as_secs_f32()
            );
            if report.skipped > 0 {
                println!("  {} entries skipped by --only", report.skipped);
            }
            if pfs::is_pfs_image(&out) {
                println!(
                    "  the tree is still PFS-encrypted: `divaxctl pfs --root {} --license <work.bin>`",
                    out.display()
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("extraction failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn pfs_decrypt(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(root) = options.out else {
        eprintln!("--root is required");
        return ExitCode::from(2);
    };
    let Some(license_path) = options.license.as_deref() else {
        eprintln!("--license (work.bin) is required");
        return ExitCode::from(2);
    };
    let licence = match rif::Licence::read(license_path) {
        Ok(licence) => licence,
        Err(error) => {
            eprintln!("cannot read the licence: {error}");
            return ExitCode::FAILURE;
        }
    };
    let out = root.join("decrypted");
    let started = std::time::Instant::now();
    match pfs::decrypt_tree(&root, &out, &licence.klicensee) {
        Ok(report) => {
            println!(
                "  {} decrypted, {} copied, {} empty, {} folders, {} bytes ({:.1} s)",
                report.decrypted,
                report.copied,
                report.empty,
                report.dirs,
                report.bytes,
                started.elapsed().as_secs_f32()
            );
            println!("  → {}", out.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cannot decrypt the PFS: {error}");
            ExitCode::FAILURE
        }
    }
}

fn probe_self(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file is required");
        return ExitCode::from(2);
    };
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(error) => {
            eprintln!("cannot read: {error}");
            return ExitCode::FAILURE;
        }
    };
    match divax_container::self_format::probe(&raw) {
        Ok(Some(header)) => {
            println!("SELF · {}", path.display());
            println!("  kind           {:?}", header.kind);
            println!("  header version {}", header.version);
            println!("  key revision   {}", header.key_revision);
            println!("  sysver         {:#x}", header.sys_version);
            println!("  header size    {:#x}", header.header_len);
            println!("  ELF size       {} bytes", header.elf_size);
            println!("  segment        {}", header.segments);
            ExitCode::SUCCESS
        }
        Ok(None) => {
            println!("{}: not a SELF (an ELF or another format)", path.display());
            ExitCode::from(1)
        }
        Err(error) => {
            eprintln!("cannot read: {error}");
            ExitCode::FAILURE
        }
    }
}

fn self_to_elf(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(source) = options.input else {
        eprintln!("--file (eboot.bin / .suprx) is required");
        return ExitCode::from(2);
    };
    let klicensee = match options.license.as_deref() {
        Some(path) => match rif::Licence::read(path) {
            Ok(licence) => Some(licence.klicensee),
            Err(error) => {
                eprintln!("cannot read the licence: {error}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let target = options.out.unwrap_or_else(|| source.with_extension("elf"));

    let started = std::time::Instant::now();
    match divax_container::self_decrypt::decrypt_file(&source, &target, klicensee.as_ref()) {
        Ok(elf) => {
            println!(
                "  {} byte ELF → {} ({:.1} s)",
                elf.bytes.len(),
                target.display(),
                started.elapsed().as_secs_f32()
            );
            println!(
                "  {} segments ({} compressed)",
                elf.segments, elf.compressed_segments
            );
            println!(
                "  SHA-256        {}",
                if elf.digest_verified {
                    "matches the SELF's own digest"
                } else {
                    "the SELF carries no digest (not verified)"
                }
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cannot decrypt the SELF: {error}");
            ExitCode::FAILURE
        }
    }
}

fn analyze_elf(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file (an .elf made by `self`) is required");
        return ExitCode::from(2);
    };
    let started = std::time::Instant::now();
    let elf = match divax_loader::Elf32::open(&path) {
        Ok(elf) => elf,
        Err(error) => {
            eprintln!("cannot read the ELF: {error}");
            return ExitCode::FAILURE;
        }
    };
    let module = match divax_loader::ModuleInfo::read(&elf) {
        Ok(module) => module,
        Err(error) => {
            eprintln!("cannot read the module info: {error}");
            return ExitCode::FAILURE;
        }
    };
    let nids = match options.nidmap.as_deref() {
        Some(path) => match divax_loader::NidMap::load(path) {
            Ok(map) => map,
            Err(error) => {
                eprintln!("cannot read the NID table: {error}");
                return ExitCode::FAILURE;
            }
        },
        None => divax_loader::NidMap::bundled(),
    };

    let analysis = divax_analyze::analyze(&elf, &module, &nids);
    let elapsed = started.elapsed().as_secs_f32();

    let (text_lo, text_hi) = elf.text().unwrap_or((0, 0));
    println!(
        "{} · {} · {:.1} MiB of text",
        path.display(),
        module.name,
        analysis.text_bytes as f64 / (1024.0 * 1024.0)
    );
    println!("  text           {text_lo:#010x}–{text_hi:#010x}");
    let exported = module.exported_functions().count();
    let exported_vars = module.exports.len() - exported;
    println!("  exports        {exported} functions, {exported_vars} variables");
    println!(
        "  imports        {} libraries, {} functions, {} variables",
        module.imports.len(),
        module.imported_function_count(),
        module.imported_variable_count()
    );
    println!(
        "  NID table      {} / {} imports named (table of {} lines)",
        analysis.named_imports(),
        analysis.imports.len(),
        nids.len()
    );
    println!(
        "  discovered     {} functions ({} thumb, {} arm)",
        analysis.functions.len(),
        analysis.thumb_functions(),
        analysis.arm_functions()
    );
    println!(
        "                 export {}, call {}, prologue {}, leaf {}, pointer {}",
        analysis.functions_by_source(divax_analyze::Source::Export),
        analysis.functions_by_source(divax_analyze::Source::Call),
        analysis.functions_by_source(divax_analyze::Source::Prologue),
        analysis.functions_by_source(divax_analyze::Source::Leaf),
        analysis.functions_by_source(divax_analyze::Source::Pointer)
    );
    let covered = if analysis.text_bytes == 0 {
        0.0
    } else {
        analysis.text_covered_bytes as f64 * 100.0 / analysis.text_bytes as f64
    };
    println!(
        "  text covered   {:.1}% ({:.1} MiB, {} instructions)",
        covered,
        analysis.text_covered_bytes as f64 / (1024.0 * 1024.0),
        analysis
            .functions
            .iter()
            .map(|function| function.instructions)
            .sum::<usize>()
    );
    println!(
        "  calls          {} → {} functions, {} imports, {} outside the text",
        analysis.calls,
        analysis.calls_to_functions,
        analysis.calls_to_imports,
        analysis.calls_outside
    );
    println!(
        "  unresolved     {} call targets ({} inside another function's body)",
        analysis.unresolved.len(),
        analysis.unresolved_inside_bodies
    );
    for unresolved in analysis.unresolved.iter().take(20) {
        let callers: Vec<String> = unresolved
            .callers
            .iter()
            .take(3)
            .map(|caller| format!("{caller:#010x}"))
            .collect();
        println!(
            "    {:#010x} ({}) · {} calls: {}{}",
            unresolved.target,
            if unresolved.thumb { "thumb" } else { "arm" },
            unresolved.callers.len(),
            callers.join(", "),
            if unresolved.callers.len() > 3 {
                ", …"
            } else {
                ""
            }
        );
    }
    if analysis.unresolved.len() > 20 {
        println!("    … {} more", analysis.unresolved.len() - 20);
    }
    let mut busiest: Vec<&divax_analyze::ImportedFunction> = analysis
        .imports
        .iter()
        .filter(|import| import.calls > 0)
        .collect();
    busiest.sort_by_key(|import| std::cmp::Reverse(import.calls));
    if !busiest.is_empty() {
        println!("  most called imports");
        for import in busiest.iter().take(5) {
            println!(
                "    {:>6} × {}",
                import.calls,
                import
                    .name
                    .as_deref()
                    .map(|name| name.to_owned())
                    .unwrap_or_else(|| format!("{}::{:#010x}", import.library, import.nid))
            );
        }
    }
    if let Some(path) = options.json.as_deref() {
        match write_analysis_json(path, &module, &analysis) {
            Ok(bytes) => println!("  JSON           {} ({} bytes)", path.display(), bytes),
            Err(error) => {
                eprintln!("cannot write the JSON: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    println!("  time           {elapsed:.1} s");
    ExitCode::SUCCESS
}

/// Write the analysis in the reference analyser's shape: functions by name, ARM entries, body ranges
/// and the unresolved call targets, so two analyses can be compared directly.
fn write_analysis_json(
    path: &std::path::Path,
    module: &divax_loader::ModuleInfo,
    analysis: &divax_analyze::Analysis,
) -> std::io::Result<u64> {
    let mut out = String::with_capacity(analysis.functions.len() * 64);
    out.push_str("{\"module\":");
    out.push_str(&json_string(&module.name));
    out.push_str(",\"functions\":{");
    for (index, function) in analysis.functions.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&json_string(&function.name));
        out.push_str(&format!(":\"0x{:08x}\"", function.entry));
    }
    out.push_str("},\"arm\":[");
    for (index, function) in analysis
        .functions
        .iter()
        .filter(|function| !function.thumb)
        .enumerate()
    {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&format!("\"0x{:08x}\"", function.entry));
    }
    out.push_str("],\"bodies\":[");
    for (index, function) in analysis.functions.iter().enumerate() {
        for (range_index, (start, end)) in function.ranges.iter().enumerate() {
            if index > 0 || range_index > 0 {
                out.push(',');
            }
            out.push_str(&format!("[{start},{end}]"));
        }
    }
    out.push_str("],\"stubs\":[");
    for (index, import) in analysis.imports.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&format!("\"0x{:08x}\"", import.stub & !1));
    }
    out.push_str("],\"unresolved\":[");
    for (index, unresolved) in analysis.unresolved.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&format!("\"0x{:08x}\"", unresolved.target));
    }
    out.push_str("]}");
    std::fs::write(path, &out)?;
    Ok(out.len() as u64)
}

fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `divaxctl keys <keys.txt or its folder> [--save]`: which keys a key file holds, never their
/// values; `--save` adds them to the data folder's `keys.txt`.
fn keys_command(args: &[String]) -> ExitCode {
    use divax_container::keys::KeySet;
    let save = args.iter().any(|a| a == "--save");
    let Some(source) = args.iter().find(|a| !a.starts_with("--")) else {
        eprintln!("usage: divaxctl keys <keys.txt or its folder> [--save]");
        return ExitCode::FAILURE;
    };
    let source = Path::new(source);
    let keys = match KeySet::from_path(source) {
        Ok(keys) => keys,
        Err(e) => {
            eprintln!("cannot read {}: {e}", source.display());
            return ExitCode::FAILURE;
        }
    };
    println!("{}", keys.describe());
    if save {
        let to = Paths::resolve().root.join(divax_container::keys::FILE_NAME);
        match divax_container::keys::add_to_file(source, &to) {
            Ok(all) => println!("saved to {}\n{}", to.display(), all.describe()),
            Err(e) => {
                eprintln!("cannot write {}: {e}", to.display());
                return ExitCode::FAILURE;
            }
        }
    }
    if keys.is_complete() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn doctor() -> ExitCode {
    let paths = Paths::resolve();
    let display = DisplayInfo::primary_or_fallback();
    let settings = match Settings::load(&paths.config) {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("cannot read the settings: {error}");
            Settings::default()
        }
    };
    let scale = settings.effective_scale(&display);
    let (width, height) = resolution::render_size(scale);
    let mode = match settings.graphics.resolution {
        ResolutionMode::Auto => "auto",
        ResolutionMode::Fixed => "fixed",
    };

    println!("DivaX Native {}", env!("CARGO_PKG_VERSION"));
    println!(
        "  system           {}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("  data folder      {}", paths.root.display());
    println!("  settings file    {}", paths.config.display());
    println!("  display          {}", display.describe());
    println!(
        "  resolution       {width} × {height} ({scale}x, {mode})"
    );
    println!(
        "  song frame rate  {} fps, vsync {}",
        settings.graphics.target_fps, settings.graphics.vsync
    );
    println!("  toolchain        {}", paths.components.display());

    match paths.ensure() {
        Ok(()) => println!("  folders          ready"),
        Err(error) => {
            eprintln!("  folders          cannot be created: {error}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn stages() -> ExitCode {
    for (index, (name, _)) in divax_core::game::INSTALL_STAGES.iter().enumerate() {
        println!("{index}. {name}");
    }
    ExitCode::SUCCESS
}

fn settings() -> ExitCode {
    let paths = Paths::resolve();
    let settings = match Settings::load(&paths.config) {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("cannot read the settings: {error}");
            return ExitCode::FAILURE;
        }
    };
    println!("# {}", Path::new(&paths.config).display());
    match toml::to_string_pretty(&settings) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cannot print the settings: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `decode`: read guest words at an address and print them as IR, one per line.
fn decode_file(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file (an .elf made by `self`) is required");
        return ExitCode::from(2);
    };
    let elf = match divax_loader::Elf32::open(&path) {
        Ok(elf) => elf,
        Err(error) => {
            eprintln!("cannot read the ELF: {error}");
            return ExitCode::FAILURE;
        }
    };
    let Some((text_lo, text_hi)) = elf.text() else {
        eprintln!("no text segment");
        return ExitCode::FAILURE;
    };
    let at = options.at.unwrap_or(text_lo);
    let count = options.count.unwrap_or(16);

    let mut address = at;
    let mut shown = 0u32;
    let mut it = divax_codegen::ItState::default();
    while shown < count && address < text_hi {
        let Some(half) = read_half(&elf, address) else {
            eprintln!("0x{address:08x}: cannot read");
            break;
        };
        // Thumb state is the low bit of the address for entry points; for a raw walk we try the
        // 16-bit decoder first and fall back to the 32-bit pair.
        let high = read_half(&elf, address.wrapping_add(2)).unwrap_or(0);
        match divax_codegen::decode_thumb(half, high, address, it) {
            Ok(decoded) => {
                let size = decoded.size;
                it = decoded.next_it;
                println!(
                    "0x{address:08x}  {:04x}{}  {}",
                    half,
                    if size == 4 {
                        format!(" {:04x}", high)
                    } else {
                        String::new()
                    },
                    format_insn(&decoded.insn)
                );
                address = address.wrapping_add(u32::from(size));
                shown += 1;
            }
            Err(_) => {
                // Report undecodable words instead of stopping: this is an inspection tool.
                println!("0x{address:08x}  {half:04x}      <undecoded>");
                it = it.advance();
                address = address.wrapping_add(thumb_size(half));
                shown += 1;
            }
        }
    }
    ExitCode::SUCCESS
}

/// `codegen`: discover functions in an ELF, decode each one and emit Rust for the covered ones.
fn codegen_file(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file (an .elf made by `self`) is required");
        return ExitCode::from(2);
    };
    let started = std::time::Instant::now();
    let elf = match divax_loader::Elf32::open(&path) {
        Ok(elf) => elf,
        Err(error) => {
            eprintln!("cannot read the ELF: {error}");
            return ExitCode::FAILURE;
        }
    };
    let module = match divax_loader::ModuleInfo::read(&elf) {
        Ok(module) => module,
        Err(error) => {
            eprintln!("cannot read the module info: {error}");
            return ExitCode::FAILURE;
        }
    };
    let nids = divax_loader::NidMap::bundled();
    let analysis = divax_analyze::analyze(&elf, &module, &nids);

    // Both callbacks append to the function being built, so it lives in a RefCell.
    let functions: std::cell::RefCell<Vec<divax_codegen::emit::Function>> = Default::default();
    let mut covered = 0usize;
    let mut unsupported = 0usize;
    let current = |entry: u32| {
        let mut list = functions.borrow_mut();
        if list.last().is_none_or(|f| f.address != entry) {
            list.push(divax_codegen::emit::Function {
                name: format!("guest_{entry:08x}"),
                address: entry,
                insns: Vec::new(),
                end: entry,
                labels: Vec::new(),
            });
        }
    };
    walk_functions(
        &elf,
        &analysis,
        Walk::PerFunction,
        |function, step| {
            current(function.entry);
            let insn = match step.decoded {
                Ok(decoded) => decoded.insn,
                // Undecodable words stay in the stream as traps: dropping them would make the
                // code around them fall through into the wrong place.
                Err(_) => divax_codegen::Insn::Unsupported {
                    word: u32::from(step.half),
                    kind: divax_codegen::ir::UnsupportedKind::Other,
                },
            };
            if matches!(insn, divax_codegen::Insn::Unsupported { .. }) {
                unsupported += 1;
            } else {
                covered += 1;
            }
            if let Some(f) = functions.borrow_mut().last_mut() {
                f.insns.push((step.address, insn));
            }
        },
        |function, next| {
            // Ranges are not contiguous, so falling off the end of one is not falling into the
            // next block: it continues at `next`, which is another function's entry when the
            // walk stopped there (and unreachable when the range ended in a branch or return).
            current(function.entry);
            if let Some(f) = functions.borrow_mut().last_mut() {
                f.insns.push((
                    next,
                    divax_codegen::Insn::B {
                        target: next,
                        cond: 0xE,
                    },
                ));
            }
        },
    );
    let mut functions = functions.into_inner();

    // Each function ends with the synthetic jump at its last range; jump tables name their cases
    // as blocks, read from the table the way the hardware will: entries right after the TBB/TBH,
    // up to the first case.
    for function in &mut functions {
        function.end = function.insns.last().map_or(function.address, |(a, _)| *a);
        let tables: Vec<(u32, bool)> = function
            .insns
            .iter()
            .filter_map(|(a, insn)| match insn {
                divax_codegen::Insn::Table { rn, halfword, .. } if rn.0 == 15 => {
                    Some((*a, *halfword))
                }
                _ => None,
            })
            .collect();
        for (address, halfword) in tables {
            function.labels.extend(table_cases(&elf, address, halfword));
        }
    }

    // `--only reach`: keep what module_start reaches through direct calls and tail calls. Calls
    // through registers are found at run time; the dispatcher names any target that is missing.
    if options.only.as_deref() == Some("reach") {
        let by_entry: std::collections::HashMap<u32, usize> = functions
            .iter()
            .enumerate()
            .map(|(i, f)| (f.address, i))
            .collect();
        let mut keep = std::collections::HashSet::new();
        let mut queue: Vec<u32> = module
            .exported_functions()
            .filter(|e| e.special_name() == Some("module_start"))
            .map(|e| e.entry() & !1)
            .collect();
        while let Some(entry) = queue.pop() {
            let Some(&i) = by_entry.get(&entry) else {
                continue;
            };
            if !keep.insert(i) {
                continue;
            }
            for (_, insn) in &functions[i].insns {
                let target = match insn {
                    divax_codegen::Insn::Bl { target, .. }
                    | divax_codegen::Insn::Blx { target, .. }
                    | divax_codegen::Insn::B { target, .. }
                    | divax_codegen::Insn::BCond { target, .. }
                    | divax_codegen::Insn::CompareZeroBranch { target, .. } => *target & !1,
                    _ => continue,
                };
                if by_entry.contains_key(&target) {
                    queue.push(target);
                }
            }
        }
        let total = functions.len();
        let mut index = 0;
        functions.retain(|_| {
            let kept = keep.contains(&index);
            index += 1;
            kept
        });
        println!(
            "{} / {total} functions reachable from module_start",
            functions.len()
        );
    }

    let out_dir = options
        .out
        .unwrap_or_else(|| std::path::PathBuf::from("guest"));
    // A Cargo project: the translated functions as a library, and a binary that boots them.
    if let Err(error) = std::fs::create_dir_all(out_dir.join("src")) {
        eprintln!("cannot create the output folder: {error}");
        return ExitCode::FAILURE;
    }
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let manifest = format!(
        "[package]\nname = \"divax-guest\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
         [dependencies]\ndivax-rt = {{ path = {} }}\ndivax-boot = {{ path = {} }}\n\n\
         [profile.dev]\nopt-level = 1\ndebug = false\n\n\
         [profile.release]\ncodegen-units = 256\ndebug = false\n",
        toml_string(&crates.join("divax-rt").display().to_string()),
        toml_string(&crates.join("divax-boot").display().to_string())
    );
    let main =
        "fn main() {\n    std::process::exit(divax_boot::main(divax_guest::FUNCTIONS));\n}\n";
    let source = divax_codegen::emit::emit_module(&functions);
    let out_file = out_dir.join("src/lib.rs");
    let written = std::fs::write(out_dir.join("Cargo.toml"), manifest)
        .and_then(|()| std::fs::write(out_dir.join("src/main.rs"), main))
        .and_then(|()| std::fs::write(&out_file, source));
    if let Err(error) = written {
        eprintln!("cannot write: {error}");
        return ExitCode::FAILURE;
    }

    println!(
        "{} functions → {} ({:.1} KiB of source, {} instructions translated, {} not, {:.1} s)",
        functions.len(),
        out_file.display(),
        std::fs::metadata(&out_file)
            .map(|m| m.len() as f64 / 1024.0)
            .unwrap_or(0.0),
        covered,
        unsupported,
        started.elapsed().as_secs_f32()
    );
    if unsupported > 0 {
        println!("note: instructions not translated are trap() in the generated code");
    }
    ExitCode::SUCCESS
}

/// One instruction of a function walk.
struct Step {
    address: u32,
    half: u16,
    high: u16,
    decoded: Result<divax_codegen::ir::ThumbDecoded, divax_codegen::DecodeError>,
}

impl Step {
    /// Whether the instruction has a translation (decoded, and not `Unsupported`).
    fn translated(&self) -> bool {
        matches!(&self.decoded, Ok(d) if !matches!(d.insn, divax_codegen::Insn::Unsupported { .. }))
    }
}

/// How `walk_functions` visits the text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Walk {
    /// Every function's own body ranges, as code generation needs them. Code two functions
    /// share is visited once per function.
    PerFunction,
    /// Each address once, for statistics over the code itself.
    Unique,
}

/// Walk the code the analyser found: each function's body ranges, decoded in order with IT state
/// carried from one instruction to the next as execution would. The range holding the entry comes
/// first, because generated code starts at the first instruction it is given.
///
/// Only the ranges are walked, not "entry to next entry": what lies between ranges is literal
/// pools, jump-table bytes, padding, the import stubs and data tables, and translating it as code
/// produced garbage instructions and multi-megabyte functions. `range_end` is told where control
/// would fall through after each range.
fn walk_functions(
    elf: &divax_loader::Elf32,
    analysis: &divax_analyze::Analysis,
    mode: Walk,
    mut visit: impl FnMut(&divax_analyze::Function, Step),
    mut range_end: impl FnMut(&divax_analyze::Function, u32),
) {
    let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for function in &analysis.functions {
        // There is no ARM code in this game outside the import stubs, which the runtime provides.
        if !function.thumb {
            continue;
        }
        let mut ranges = function.ranges.clone();
        ranges.sort_by_key(|&(lo, hi)| (!(lo <= function.entry && function.entry <= hi), lo));
        for (lo, hi) in ranges {
            let mut address = lo;
            let mut it = divax_codegen::ItState::default();
            while address <= hi {
                let Some(half) = read_half(elf, address) else {
                    break;
                };
                let high = read_half(elf, address.wrapping_add(2)).unwrap_or(0);
                let decoded = divax_codegen::decode_thumb(half, high, address, it);
                let size = match &decoded {
                    Ok(d) => {
                        it = d.next_it;
                        u32::from(d.size)
                    }
                    Err(_) => {
                        it = it.advance();
                        thumb_size(half)
                    }
                };
                if mode == Walk::PerFunction || seen.insert(address) {
                    visit(
                        function,
                        Step {
                            address,
                            half,
                            high,
                            decoded,
                        },
                    );
                }
                address = address.wrapping_add(size);
            }
            range_end(function, address);
        }
    }
}

/// Size of the Thumb instruction starting with `half`, whether or not it decodes: a first
/// halfword of 11101, 11110 or 11111 always begins a 32-bit encoding.
fn thumb_size(half: u16) -> u32 {
    if half >> 11 >= 0b11101 { 4 } else { 2 }
}

/// Read a little-endian halfword from the ELF's loaded image.
fn read_half(elf: &divax_loader::Elf32, address: u32) -> Option<u16> {
    let bytes = elf.read(address, 2)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// The IR variant of an instruction, with the operation for the generic data-processing forms
/// (`DataProcReg:Add`), as a stable key for cross-checking.
fn ir_form(insn: &divax_codegen::Insn) -> String {
    let debug = format!("{insn:?}");
    let name: String = debug.chars().take_while(|c| c.is_alphanumeric()).collect();
    match insn {
        divax_codegen::Insn::DataProcImm { op, .. }
        | divax_codegen::Insn::DataProcReg { op, .. } => {
            format!("{name}:{op:?}")
        }
        divax_codegen::Insn::Shift { kind, .. } | divax_codegen::Insn::ShiftReg { kind, .. } => {
            format!("{name}:{kind:?}")
        }
        divax_codegen::Insn::VArith { op, .. } => format!("{name}:{op:?}"),
        divax_codegen::Insn::VUnary { op, .. } => format!("{name}:{op:?}"),
        divax_codegen::Insn::VCvt { op, .. } => {
            let op = format!("{op:?}");
            format!("{name}:{}", op.split(' ').next().unwrap_or(""))
        }
        divax_codegen::Insn::Neon { op, .. } => {
            let debug = format!("{op:?}");
            // `Three { op: Vmulf, ..` -> `Neon:Vmulf`; the load/store forms use their variant name.
            let inner = debug
                .split("op: ")
                .nth(1)
                .map(|rest| rest.split([',', ' ']).next().unwrap_or("").to_string())
                .unwrap_or_else(|| debug.chars().take_while(|c| c.is_alphanumeric()).collect());
            let unsigned = if debug.contains("unsigned: true") {
                ":u"
            } else {
                ""
            };
            let store = if debug.contains("load: false") {
                ":st"
            } else {
                ""
            };
            format!("{name}:{inner}{unsigned}{store}")
        }
        divax_codegen::Insn::Load { size, .. } => format!("{name}:{size:?}"),
        divax_codegen::Insn::Store { size, .. } => format!("{name}:{size:?}"),
        divax_codegen::Insn::Extend { op, .. } | divax_codegen::Insn::ExtendAdd { op, .. } => {
            let op = format!("{op:?}");
            format!("{name}:{}", op.split('(').next().unwrap_or(""))
        }
        divax_codegen::Insn::Parallel { op, .. } => format!(
            "{name}:{:?}:{:?}:{}",
            op.lanes,
            op.kind,
            if op.signed { "s" } else { "u" }
        ),
        _ => name,
    }
}

/// The VFP operands of an instruction, in Capstone's order, for the operand cross-check:
/// registers as `s3`/`d17` joined by commas, then `|off=<n>` for a register-relative VLDR/VSTR
/// and `|imm=<bits>` for VMOV (immediate). `-` for everything else.
fn vfp_operands(insn: &divax_codegen::Insn) -> String {
    use divax_codegen::Insn::*;
    use divax_codegen::ir::VReg;
    let name = |v: &VReg| format!("{}{}", if v.double { 'd' } else { 's' }, v.n);
    let single = |n: u8| format!("s{n}");
    let regs: Vec<String> = match insn {
        VLoad { vd, .. } | VStore { vd, .. } | VMovImm { vd, .. } => vec![name(vd)],
        VTransferMultiple { first, count, .. } => (0..*count)
            .map(|i| {
                name(&VReg {
                    n: first.n + i,
                    double: first.double,
                })
            })
            .collect(),
        VArith { vd, vn, vm, .. } => vec![name(vd), name(vn), name(vm)],
        VUnary { vd, vm, .. } | VCvt { vd, vm, .. } => vec![name(vd), name(vm)],
        VCmp { vd, vm, .. } => std::iter::once(name(vd))
            .chain(vm.iter().map(name))
            .collect(),
        VMovCore { sn, .. } => vec![single(*sn)],
        VMovCorePair { vm, .. } if vm.double => vec![name(vm)],
        VMovCorePair { vm, .. } => vec![single(vm.n), single(vm.n + 1)],
        VMovLane { dn, lane, .. } => vec![format!("d{dn}[{lane}]")],
        Neon { op, .. } => return neon_operands(op),
        _ => return "-".to_string(),
    };
    let mut text = regs.join(",");
    match insn {
        VLoad { rn, offset, .. } | VStore { rn, offset, .. } if rn.0 != 15 => {
            text.push_str(&format!("|off={offset}"));
        }
        VMovImm { vd, bits, .. } => {
            let value = if vd.double {
                *bits
            } else {
                *bits & 0xFFFF_FFFF
            };
            text.push_str(&format!("|imm={value:x}"));
        }
        _ => {}
    }
    text
}

/// NEON operands in Capstone's order: `q`/`d` registers, `d5[1]` scalars, `d17[]` all-lanes
/// list entries, and `|sh=<n>` for shift amounts.
fn neon_operands(op: &divax_rt::neon::Neon) -> String {
    use divax_rt::neon::{Long3, Misc2, Neon as N, ShOp};
    let v = |q: bool, r: u8| {
        if q {
            format!("q{}", r / 2)
        } else {
            format!("d{r}")
        }
    };
    let dreg = |r: u8| format!("d{r}");
    let (regs, extra): (Vec<String>, Option<u32>) = match *op {
        // VSHL/VRSHL (register) print the shifted register before the amount register.
        N::Three {
            op: divax_rt::neon::Bin3::Vshl | divax_rt::neon::Bin3::Vrshl,
            q,
            d,
            n,
            m,
            ..
        } => (vec![v(q, d), v(q, m), v(q, n)], None),
        N::Three { q, d, n, m, .. } => (vec![v(q, d), v(q, n), v(q, m)], None),
        N::Imm { q, d, .. } => (vec![v(q, d)], None),
        N::Shift {
            op, q, d, m, shift, ..
        } => {
            let regs = match op {
                ShOp::Vshrn | ShOp::Vrshrn => vec![dreg(d), v(true, m)],
                ShOp::Vshll => vec![v(true, d), dreg(m)],
                _ => vec![v(q, d), v(q, m)],
            };
            // VMOVL has no shift operand.
            let shown = !(op == ShOp::Vshll && shift == 0);
            (regs, shown.then_some(u32::from(shift)))
        }
        N::Long { op, d, n, m, .. } => {
            let narrow = matches!(
                op,
                Long3::Vaddhn | Long3::Vraddhn | Long3::Vsubhn | Long3::Vrsubhn
            );
            let wide_n = matches!(op, Long3::Vaddw | Long3::Vsubw);
            if narrow {
                (vec![dreg(d), v(true, n), v(true, m)], None)
            } else {
                (vec![v(true, d), v(wide_n, n), dreg(m)], None)
            }
        }
        N::Scalar {
            op,
            q,
            d,
            n,
            m,
            index,
            ..
        } => {
            use divax_rt::neon::ScOp;
            let long = matches!(op, ScOp::ScMlal | ScOp::ScMlsl | ScOp::ScMull);
            let (dd, nn) = if long {
                (v(true, d), dreg(n))
            } else {
                (v(q, d), v(q, n))
            };
            (vec![dd, nn, format!("d{m}[{index}]")], None)
        }
        N::Misc {
            op, size, q, d, m, ..
        } => match op {
            Misc2::Vmovn | Misc2::Vqmovn | Misc2::Vqmovun => (vec![dreg(d), v(true, m)], None),
            Misc2::VshllMax => (vec![v(true, d), dreg(m)], Some(size.bits())),
            _ => (vec![v(q, d), v(q, m)], None),
        },
        N::Ext { q, d, n, m, imm } => (vec![v(q, d), v(q, n), v(q, m)], Some(u32::from(imm))),
        N::Tbl { d, n, len, m, .. } => {
            let mut regs = vec![dreg(d)];
            regs.extend((0..len).map(|i| dreg(n + i)));
            regs.push(dreg(m));
            (regs, None)
        }
        N::DupScalar { q, d, m, index, .. } => (vec![v(q, d), format!("d{m}[{index}]")], None),
        N::DupCore { q, d, .. } => (vec![v(q, d)], None),
        N::LaneMove { d, index, .. } => (vec![format!("d{d}[{index}]")], None),
        N::ElemMultiple {
            structure,
            regs,
            inc,
            d,
            ..
        } => {
            let mut list: Vec<u8> = (0..regs)
                .flat_map(|r| (0..structure).map(move |s| d + r + s * inc))
                .collect();
            list.sort_unstable();
            (list.into_iter().map(dreg).collect(), None)
        }
        N::ElemLane {
            structure,
            inc,
            index,
            d,
            ..
        } => (
            (0..structure)
                .map(|s| format!("d{}[{index}]", d + s * inc))
                .collect(),
            None,
        ),
        N::ElemAllLanes {
            structure,
            regs,
            inc,
            d,
            ..
        } => {
            let count = if structure == 1 { regs } else { structure };
            let step = if structure == 1 { 1 } else { inc };
            (
                (0..count).map(|i| format!("d{}[]", d + i * step)).collect(),
                None,
            )
        }
    };
    let mut text = regs.join(",");
    if let Some(x) = extra {
        text.push_str(&format!("|sh={x}"));
    }
    text
}

/// One-line rendering of a decoded instruction.
fn format_insn(insn: &divax_codegen::Insn) -> String {
    format!("{insn:?}")
}

/// The case addresses of a PC-based TBB/TBH at `address`: the table starts at `address + 4` and
/// ends where the first case begins, which is the usual layout and the only one the walk assumes.
fn table_cases(elf: &divax_loader::Elf32, address: u32, halfword: bool) -> Vec<u32> {
    let pc = address.wrapping_add(4);
    let size = if halfword { 2 } else { 1 };
    let mut cases = Vec::new();
    let mut first_case = u32::MAX;
    let mut i = 0u32;
    while i < 1024 && pc + i * size < first_case {
        let entry = if halfword {
            read_half(elf, pc + i * 2).map(u32::from)
        } else {
            elf.u8(pc + i).map(u32::from)
        };
        let Some(entry) = entry else { break };
        let target = pc + entry * 2;
        first_case = first_case.min(target);
        cases.push(target);
        i += 1;
    }
    cases
}

/// `imports`: every imported function by library, with its name, and how many the native layer
/// binds.
fn list_imports(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file is required");
        return ExitCode::from(2);
    };
    let Ok(elf) = divax_loader::Elf32::open(&path) else {
        return ExitCode::FAILURE;
    };
    let Ok(module) = divax_loader::ModuleInfo::read(&elf) else {
        return ExitCode::FAILURE;
    };
    let names = divax_loader::NidMap::bundled();
    let native: std::collections::HashSet<u32> = divax_native::replaced().collect();
    // With `--modules`, what the bundled modules that run as guest code export counts too.
    let mut lle = std::collections::HashSet::new();
    if let Some(dir) = &options.modules {
        for name in divax_boot::LLE_MODULES {
            let Ok(lib) = divax_loader::Elf32::open(&dir.join(format!("{name}.elf"))) else {
                continue;
            };
            if let Ok(info) = divax_loader::ModuleInfo::read(&lib) {
                for e in info.exports {
                    if let Some(library) = e.library {
                        lle.insert((library, e.nid));
                    }
                }
            }
        }
    }
    let mut total = 0;
    let mut done = 0;
    for library in &module.imports {
        let name_of = |nid: u32| names.name(&library.library, nid).unwrap_or("?");
        let provided = |nid: u32, stub: u32| {
            lle.contains(&(library.library.clone(), nid)) || native.contains(&stub)
        };
        let have = library
            .functions
            .iter()
            .filter(|f| provided(f.nid, f.stub))
            .count();
        println!("{} ({}/{})", library.library, have, library.functions.len());
        for function in &library.functions {
            let name = name_of(function.nid);
            let mark = if lle.contains(&(library.library.clone(), function.nid)) {
                "↪"
            } else if native.contains(&function.stub) {
                "✔"
            } else {
                " "
            };
            println!("  {mark} {name:<40} 0x{:08x}", function.stub);
        }
        total += library.functions.len();
        done += have;
    }
    println!("{done} / {total} imports provided");
    ExitCode::SUCCESS
}

/// The files of a frame dump (`DIVAX_DUMP_DIR`).
struct Dump(PathBuf);

impl divax_gfx::raster::Store for Dump {
    fn program(&self, hash: u64) -> Option<Arc<Vec<u8>>> {
        let file = self.0.join(format!("programs/{hash:016x}.gxp"));
        std::fs::read(file).ok().map(Arc::new)
    }
    fn blob(&self, hash: u64) -> Option<Arc<Vec<u8>>> {
        let file = self.0.join(format!("blobs/{hash:016x}.bin"));
        std::fs::read(file).ok().map(Arc::new)
    }
}

/// `render`: draw a dumped frame (`--file <dump>/frame_N.json`) with the software renderer and
/// write its surfaces as PNG into `--out` (default: next to the frame).
fn render(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file <frame_N.json> is required");
        return ExitCode::from(2);
    };
    let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let frame: divax_gfx::stream::Frame = match std::fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{}: {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let started = std::time::Instant::now();
    let mut renderer = divax_gfx::raster::Renderer::default();
    let outcome = renderer.render(&frame, &Dump(dir.clone()));
    println!(
        "frame {} · {} scenes · {}/{} draws · {} vertices · {} fragments · {:.1} s",
        frame.index,
        frame.scenes.len(),
        outcome.draws,
        frame.draw_count(),
        outcome.vertices,
        outcome.fragments,
        started.elapsed().as_secs_f32()
    );
    for (what, n) in &outcome.notes {
        println!("  not ({n}): {what}");
    }
    let out = options.out.unwrap_or(dir);
    if let Err(e) = std::fs::create_dir_all(&out) {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    for (address, s) in &renderer.surfaces {
        let (w, h, rgb) = s.rgb8();
        let shown = if *address == frame.displayed {
            " (shown)"
        } else {
            ""
        };
        let file = out.join(format!("frame_{}_{address:08x}.png", frame.index));
        match divax_gfx::png::encode(w, h, &rgb).and_then(|b| std::fs::write(&file, b)) {
            Ok(()) => println!("  {}{shown} {w}x{h}", file.display()),
            Err(e) => eprintln!("{e}"),
        }
    }
    ExitCode::SUCCESS
}

/// `gxp`: disassemble a shader program (`--file x.gxp`), or decode every `.gxp` under `--root` and
/// check the registers they use against what their headers declare.
fn gxp(args: &[String]) -> ExitCode {
    use divax_gfx::{gxp::Program, usse};
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let load = |path: &Path| -> Result<Program, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Program::parse(&bytes).map_err(|e| format!("{}: {e}", path.display()))
    };
    if let Some(path) = &options.input {
        let program = match load(path) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        };
        println!(
            "{:?} {:016x} · PA {} · SA {} · temp {}",
            program.kind,
            program.hash,
            program.primary_regs,
            program.secondary_regs,
            program.temp_regs
        );
        for p in &program.parameters {
            println!(
                "  {:?} {} {:?}x{} @{}",
                p.category, p.name, p.kind, p.component_count, p.resource_index
            );
        }
        for (name, code, secondary) in [
            ("secondary", &program.secondary, true),
            ("primary", &program.primary, false),
        ] {
            println!("{name}:");
            for (i, word) in code.iter().enumerate() {
                match usse::decode(*word, secondary) {
                    Ok(inst) => println!("  {i:3} {word:016x}  {inst}"),
                    Err(e) => println!("  {i:3} {e}"),
                }
            }
        }
        for v in usse::check(&program).violations {
            println!("OUT OF BOUNDS {v}");
        }
        return ExitCode::SUCCESS;
    }
    let Some(root) = &options.out else {
        eprintln!("--file or --root is required");
        return ExitCode::from(2);
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        eprintln!("cannot read {}", root.display());
        return ExitCode::FAILURE;
    };
    let (mut programs, mut decoded, mut compared, mut bad_programs) = (0, 0, 0, 0);
    let mut violations = 0;
    let mut errors = std::collections::BTreeMap::<String, usize>::new();
    let mut examples = std::collections::BTreeMap::<String, (usize, String)>::new();
    let mut exact = [0usize; 3];
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().is_none_or(|e| e != "gxp") {
            continue;
        }
        let program = match load(&path) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        };
        let report = usse::check(&program);
        programs += 1;
        decoded += report.decoded;
        compared += report.compared;
        bad_programs += usize::from(!report.violations.is_empty());
        violations += report.violations.len();
        for (i, declared) in [
            u32::from(program.primary_regs),
            u32::from(program.secondary_regs),
            program.temp_regs,
        ]
        .into_iter()
        .enumerate()
        {
            exact[i] += usize::from(report.used[i] == declared);
        }
        for e in &report.errors {
            let key = match e {
                usse::Error::Unmatched(_) => "no encoding".to_string(),
                usse::Error::NoSemantics(form, _) => format!("{form}: not decoded"),
                usse::Error::Invalid(form, what, _) => format!("{form}: invalid {what}"),
            };
            *errors.entry(key).or_default() += 1;
        }
        for v in report.violations {
            let key = v.split_whitespace().nth(1).unwrap_or("?").to_string();
            let entry = examples
                .entry(key)
                .or_insert((0, format!("{} {v}", path.display())));
            entry.0 += 1;
        }
    }
    println!(
        "{programs} programs · {decoded} instructions decoded · not decoded {}",
        errors.values().sum::<usize>()
    );
    for (what, n) in &errors {
        println!("  {n:6} {what}");
    }
    println!(
        "{compared} register/branch checks · out of bounds {violations} ({bad_programs} programs)"
    );
    for (what, (n, example)) in &examples {
        println!("  {n:6} {what}: {example}");
    }
    println!(
        "exactly at the declared count: PA {} · SA {} · temp {}",
        exact[0], exact[1], exact[2]
    );
    ExitCode::SUCCESS
}

/// `run`: boot the module with the functions this program was built with (everything goes through
/// the interpreter when there are none) and report where `module_start` ends or the guest stops.
fn run_guest(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file is required");
        return ExitCode::from(2);
    };
    std::panic::set_hook(Box::new(|info| {
        if info
            .payload()
            .downcast_ref::<divax_rt::exec::Stop>()
            .is_none()
        {
            eprintln!("{info}");
            #[cfg(target_vendor = "uwp")]
            divax_xbone::log::line(&format!("[xbone] PANIC: {info}"));
        }
    }));
    // The application tree and bundled modules: the options, else the environment; the memory card
    // lives in the data folder.
    let saved = Settings::load(&Paths::resolve().config).unwrap_or_default();
    let target_fps = options
        .fps
        .or_else(|| std::env::var("DIVAX_FPS").ok().and_then(|v| v.parse().ok()))
        .unwrap_or(saved.graphics.target_fps);
    divax_boot::devices::set_target_fps(target_fps);
    {
        use divax_gfx::screen::{Fit, set_fit};
        let fit = std::env::var("DIVAX_SCREEN").ok().and_then(|v| Fit::parse(&v)).unwrap_or(
            match saved.graphics.screen_fit {
                divax_core::config::ScreenFit::Original => Fit::Original,
                divax_core::config::ScreenFit::Ambient => Fit::Ambient,
                divax_core::config::ScreenFit::Zoom => Fit::Zoom,
                divax_core::config::ScreenFit::Stretch => Fit::Stretch,
            },
        );
        set_fit(fit);
    }
    let scale_arg = options.scale.or_else(|| std::env::var("DIVAX_SCALE").ok());
    let display = DisplayInfo::primary_or_fallback();
    let max_scale = saved
        .graphics
        .max_scale
        .clamp(resolution::MIN_SCALE, resolution::MAX_SCALE);
    let ((scale, auto_scale), (target_width, target_height)) =
        if let Some((rw, rh)) = options.resolution {
            let s = resolution::scale_for_resolution(rw, rh);
            ((s, false), (rw, rh))
        } else {
            let pair = match scale_arg.as_deref() {
                Some("auto") => (resolution::auto_scale(&display, max_scale), true),
                Some(s) => match s.parse::<u32>() {
                    Ok(n) => (n.clamp(resolution::MIN_SCALE, resolution::MAX_SCALE), false),
                    Err(_) => {
                        eprintln!("invalid --scale value: {s}");
                        return ExitCode::from(2);
                    }
                },
                // Phones draw at the game's own resolution unless told otherwise (`DIVAX_SCALE`).
                None if cfg!(target_os = "android") => (1, false),
                // Xbox One targets crisp 1080p (2× Vita = 1920×1088) at 60 FPS.
                None if cfg!(target_vendor = "uwp") => (divax_xbone::TARGET_SCALE, false),
                None => (
                    saved.effective_scale(&display),
                    saved.graphics.resolution == ResolutionMode::Auto,
                ),
            };
            let dims = if !pair.1
                && saved.graphics.target_width > 0
                && saved.graphics.target_height > 0
            {
                (saved.graphics.target_width, saved.graphics.target_height)
            } else {
                (0, 0)
            };
            (pair, dims)
        };
    let vsync = options
        .vsync
        .or_else(|| {
            std::env::var("DIVAX_VSYNC")
                .ok()
                .and_then(|v| match v.as_str() {
                    "1" | "on" | "true" => Some(true),
                    "0" | "off" | "false" => Some(false),
                    _ => None,
                })
        })
        .unwrap_or(target_fps != 0 && target_fps <= 60 && saved.graphics.vsync);

    let mut config = divax_boot::Config::from_env();
    config.app0 = options.app.or(config.app0);
    config.modules = options.modules.or(config.modules);
    use_data_folder(&mut config);
    let gamepad_layout = options
        .gamepad_layout
        .or_else(|| {
            std::env::var("DIVAX_GAMEPAD_LAYOUT")
                .ok()
                .and_then(|v| divax_core::GamepadLayout::parse(&v))
        })
        .unwrap_or(saved.input.gamepad_layout);

    if options.window {
        if let Some(app0) = &config.app0 {
            window::use_icon_of(app0);
        }
        #[cfg(not(any(target_os = "android", target_vendor = "uwp")))]
        use window::run as run_window;
        #[cfg(target_os = "android")]
        use android::run as run_window;
        #[cfg(target_vendor = "uwp")]
        use xbone::run as run_window;
        run_window(
            window::WindowOptions {
                software: options.software,
                scale,
                auto_scale,
                max_scale,
                target_width,
                target_height,
                vsync,
                gamepad_layout,
                deadzone: saved.input.deadzone,
                fullscreen: options.fullscreen || saved.graphics.fullscreen,
                mouse_touch: saved.input.touch_enabled,
            },
            &saved.input,
            move || boot_guest(path, config),
        );
    }
    ExitCode::from(boot_guest(path, config))
}

/// Shader variants known to be drawn in the game (derived from play sessions: program hashes and
/// pipeline state only, no game data). The cache compiles the ones whose programs it has.
pub const SHADER_SEED: &str = include_str!("../shaders/PCSB01007.jsonl");

/// Shader variants known to be drawn in the active game.
pub fn shader_seed() -> &'static str {
    match active_game() {
        GameId::DivaX => SHADER_SEED,
        GameId::DivaF2nd | GameId::DivaF => "",
    }
}

/// The installed game's shader cache, unless `DIVAX_SHADER_CACHE=0`.
pub fn shader_cache_dir() -> Option<PathBuf> {
    if std::env::var_os("DIVAX_SHADER_CACHE").is_some_and(|v| v == "0") {
        return None;
    }
    Some(divax_core::game::Layout::for_game(&Paths::resolve(), active_game()).shaders)
}

/// `precache`: fill the shader cache before the first start. The game boots without a window
/// until it has registered its shader programs (it registers them all while it starts), those are
/// kept in the cache, and every known variant is compiled once so the system's Metal cache holds
/// it. Progress goes to stdout as `@programs <n>` and `@warm <done> <total>`.
fn precache(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file is required");
        return ExitCode::from(2);
    };
    let Some(dir) = shader_cache_dir() else {
        return ExitCode::SUCCESS;
    };
    divax_boot::capture::keep_programs_in(dir.join("programs"));
    divax_boot::devices::set_target_fps(60);
    let mut config = divax_boot::Config::from_env();
    config.app0 = options.app.or(config.app0);
    config.modules = options.modules.or(config.modules);
    use_data_folder(&mut config);
    std::thread::spawn(move || boot_guest(path, config));
    // Registration is over once the count has not moved for a while.
    let started = std::time::Instant::now();
    let (mut last, mut still) = (0, std::time::Instant::now());
    while started.elapsed() < std::time::Duration::from_secs(90) {
        std::thread::sleep(std::time::Duration::from_millis(250));
        let n = divax_boot::capture::registered_programs();
        if n != last {
            (last, still) = (n, std::time::Instant::now());
            println!("@programs {n}");
        } else if n > 0 && still.elapsed() > std::time::Duration::from_secs(6) {
            break;
        }
    }
    {
        let mut renderer = match divax_gpu::Renderer::new() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        };
        renderer.set_shader_cache(&dir);
        let ready = renderer.warm(shader_seed(), |done, total| {
            if done == total || done % 16 == 0 {
                println!("@warm {done} {total}");
            }
        });
        println!("@ready {ready}");
    }
    // The guest is still running; the process ends here.
    std::process::exit(0);
}

/// Boot on a thread of its own, report how it ended, and give the process's exit code.
fn boot_guest(path: PathBuf, config: divax_boot::Config) -> u8 {
    let started = std::time::Instant::now();
    let worker = std::thread::Builder::new()
        .name("guest-main".into())
        .stack_size(if cfg!(target_vendor = "uwp") {
            32 << 20
        } else {
            256 << 20
        })
        .spawn(move || {
            // The game's main loop and the threads it starts stay on the fast cores.
            #[cfg(target_os = "android")]
            android::pin_to_fast_cores();
            let functions = FUNCTIONS.get().copied().unwrap_or(&[]);
            divax_boot::boot_with(&path, functions, &config)
        })
        .expect("thread");
    let result = worker.join();
    let elapsed = started.elapsed().as_secs_f32();
    match result {
        Ok(Ok(divax_boot::Outcome::Returned(value))) => {
            let msg = format!("module_start returned 0x{value:08x} ({elapsed:.2} s)");
            println!("{msg}");
            #[cfg(target_vendor = "uwp")]
            divax_xbone::log::line(&format!("[xbone] {msg}"));
            0
        }
        Ok(Ok(divax_boot::Outcome::Stopped(stop))) => {
            let msg = format!("stopped: {stop} ({elapsed:.2} s)");
            println!("{msg}");
            #[cfg(target_vendor = "uwp")]
            divax_xbone::log::line(&format!("[xbone] {msg}"));
            1
        }
        Ok(Err(error)) => {
            eprintln!("{error}");
            #[cfg(target_vendor = "uwp")]
            divax_xbone::log::line(&format!("[xbone] boot error: {error}"));
            1
        }
        Err(_) => {
            #[cfg(target_vendor = "uwp")]
            divax_xbone::log::line("[xbone] guest-main thread panicked");
            1
        }
    }
}

/// `recompile`: see [`recompile`].
fn recompile_game(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let (Some(path), Some(out)) = (options.input, options.out) else {
        eprintln!("--file and --out are required");
        return ExitCode::from(2);
    };
    let game = options
        .game
        .as_deref()
        .and_then(GameId::parse)
        .unwrap_or(GameId::DivaX);
    match recompile::recompile(&path, options.modules.as_deref(), &out, game) {
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// `reloc`: apply the module's SCE relocations at the linked addresses and report what changes.
/// At the preferred base every patch should reproduce the word already in the file; a change means
/// the file holds unrelocated values that statically translated code must not trust.
fn reloc(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file is required");
        return ExitCode::from(2);
    };
    let elf = match divax_loader::Elf32::open(&path) {
        Ok(elf) => elf,
        Err(error) => {
            eprintln!("cannot read the ELF: {error}");
            return ExitCode::FAILURE;
        }
    };
    // `--at <shift>` places the module that many bytes above its linked addresses, to check the
    // relocation code itself: every changed absolute value must move by exactly the shift.
    let shift = options.at.unwrap_or(0);
    let mut placements = divax_loader::reloc::preferred_placements(&elf);
    for p in &mut placements {
        p.load = p.load.wrapping_add(shift);
    }
    let mut image = divax_loader::reloc::Image::from_elf_shifted(&elf, shift);
    let original = divax_loader::reloc::Image::from_elf_shifted(&elf, shift);
    for (i, stream) in divax_loader::reloc::streams(&elf).iter().enumerate() {
        match divax_loader::reloc::apply(stream, &placements, &mut image) {
            Ok(applied) => println!(
                "stream {i}: {} bytes · {} patches · {} changed · {} unknown codes",
                stream.len(),
                applied.patches,
                applied.changed,
                applied.unhandled
            ),
            Err(error) => {
                eprintln!("stream {i}: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    // Where the image differs from the file, by segment, with a few examples.
    for ((base, after), (_, before)) in image.segments.iter().zip(original.segments.iter()) {
        let mut diffs = Vec::new();
        for off in (0..after.len().min(before.len()).saturating_sub(3)).step_by(4) {
            if after[off..off + 4] != before[off..off + 4] {
                diffs.push(off);
            }
        }
        let moved = diffs
            .iter()
            .filter(|off| {
                let w = |b: &[u8]| {
                    u32::from_le_bytes([b[**off], b[**off + 1], b[**off + 2], b[**off + 3]])
                };
                w(after).wrapping_sub(w(before)) == shift
            })
            .count();
        print!(
            "segment {base:#010x}: {} words differ ({moved} by exactly the offset)",
            diffs.len()
        );
        for off in diffs.iter().take(4) {
            let word = |b: &[u8]| u32::from_le_bytes([b[*off], b[off + 1], b[off + 2], b[off + 3]]);
            print!(
                " · {:#010x}: {:#010x}→{:#010x}",
                base + *off as u32,
                word(before),
                word(after)
            );
        }
        println!();
    }
    ExitCode::SUCCESS
}

/// `census`: walk the analyser's functions and report which 32-bit encodings are not yet decoded.
///
/// The key is `op1:op2` from the Thumb-2 encoding tables (ARMv7-A A5.3): `op1` is bits 12..11 of
/// the first halfword, `op2` bits 14..12 of the second. That names the instruction group, which is
/// what an implementation decision is made about — not the individual opcode.
fn census(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file (an .elf made by `self`) is required");
        return ExitCode::from(2);
    };
    let elf = match divax_loader::Elf32::open(&path) {
        Ok(elf) => elf,
        Err(error) => {
            eprintln!("cannot read the ELF: {error}");
            return ExitCode::FAILURE;
        }
    };
    let module = match divax_loader::ModuleInfo::read(&elf) {
        Ok(module) => module,
        Err(error) => {
            eprintln!("cannot read the module info: {error}");
            return ExitCode::FAILURE;
        }
    };
    let analysis = divax_analyze::analyze(&elf, &module, &divax_loader::NidMap::bundled());
    let mut covered = 0u64;
    let mut untranslated = 0u64;
    // group key -> (count, example word)
    let mut groups: std::collections::HashMap<String, (u64, u32)> =
        std::collections::HashMap::new();

    walk_functions(
        &elf,
        &analysis,
        Walk::Unique,
        |_, step| {
            if step.translated() {
                covered += 1;
                return;
            }
            untranslated += 1;
            let key = encoding_group(step.half, step.high);
            let entry = groups.entry(key).or_insert((0, 0));
            entry.0 += 1;
            if entry.1 == 0 {
                entry.1 = (u32::from(step.half) << 16) | u32::from(step.high);
            }
        },
        |_, _| {},
    );

    let top = options.count.unwrap_or(20) as usize;
    let mut rows: Vec<(String, u64, u32)> =
        groups.into_iter().map(|(k, (n, w))| (k, n, w)).collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.1));

    let total = covered + untranslated;
    println!(
        "{total} instructions · translated {covered} ({:.1} %) · not translated {untranslated} ({:.1} %)",
        covered as f64 * 100.0 / total.max(1) as f64,
        untranslated as f64 * 100.0 / total.max(1) as f64
    );
    println!(
        "\n{:<10} {:>10}  {:<10} description",
        "group", "count", "example"
    );
    for (key, count, word) in rows.iter().take(top) {
        println!(
            "{:<10} {:>10}  0x{word:08x}  {}",
            key,
            count,
            group_description(key)
        );
    }
    ExitCode::SUCCESS
}

/// `op1:op2` key for a Thumb-2 32-bit encoding; 16-bit encodings are keyed by bits 15..10.
fn encoding_group(low: u16, high: u16) -> String {
    if (low >> 11) < 0b11101 {
        return format!("t16:{:06b}", low >> 10);
    }
    let op1 = (low >> 11) & 0x03;
    let op2 = (high >> 12) & 0x07;
    format!("{op1:02b}:{op2:03b}")
}

/// Human name for a group key, from the ARMv7-A A5.3 encoding tables.
fn group_description(key: &str) -> &'static str {
    match key {
        "01:000" | "01:001" => "load/store multiple, SRS/RFE",
        "01:010" | "01:011" => "load/store dual, exclusive, table branch",
        "01:100" | "01:101" | "01:110" | "01:111" => "data-processing (shifted register)",
        "10:000" | "10:001" => "data-processing (modified immediate)",
        "10:010" | "10:011" => "data-processing (plain binary immediate)",
        "10:100" | "10:101" => "branches and miscellaneous control",
        "11:000" | "11:001" => "store single data item",
        "10:110" | "10:111" => "load byte/halfword/word (immediate)",
        "11:010" | "11:011" => "load (literal) / data-processing (register)",
        "11:100" | "11:101" => "data-processing (register) / multiply",
        "11:110" | "11:111" => "coprocessor, advanced SIMD and FP",
        key if key.starts_with("t16:") => "16-bit (opcode bits 15..10)",
        _ => "unknown",
    }
}

/// `dump`: write `address<TAB>low<TAB>high` for every instruction the analyser reaches, so an
/// external reference disassembler can be compared against our decoder.
fn dump_words(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        return ExitCode::from(2);
    };
    let Some(path) = options.input else {
        eprintln!("--file is required");
        return ExitCode::from(2);
    };
    let Some(out_path) = options.out else {
        eprintln!("--out is required");
        return ExitCode::from(2);
    };
    let elf = match divax_loader::Elf32::open(&path) {
        Ok(elf) => elf,
        Err(error) => {
            eprintln!("cannot read the ELF: {error}");
            return ExitCode::FAILURE;
        }
    };
    let module = match divax_loader::ModuleInfo::read(&elf) {
        Ok(module) => module,
        Err(error) => {
            eprintln!("cannot read the module info: {error}");
            return ExitCode::FAILURE;
        }
    };
    let analysis = divax_analyze::analyze(&elf, &module, &divax_loader::NidMap::bundled());
    // Columns: address, low, high, size, translated (1/0), IR form (variant name, or `-` when the
    // word did not decode), VFP operands (see `vfp_operands`). The IR form lets tools/census_mnemonics.py check the decoder's choice
    // of instruction against Capstone, not just its size.
    let mut text = String::new();
    walk_functions(
        &elf,
        &analysis,
        Walk::Unique,
        |_, step| {
            let size = step
                .decoded
                .as_ref()
                .map(|d| d.size)
                .unwrap_or_else(|_| thumb_size(step.half) as u8);
            let (form, operands) = match &step.decoded {
                Ok(d) => (ir_form(&d.insn), vfp_operands(&d.insn)),
                Err(_) => ("-".to_string(), "-".to_string()),
            };
            text.push_str(&format!(
                "{:08x}\t{:04x}\t{:04x}\t{size}\t{}\t{form}\t{operands}\n",
                step.address,
                step.half,
                step.high,
                u8::from(step.translated())
            ));
        },
        |_, _| {},
    );
    let lines = text.lines().count();
    if let Err(error) = std::fs::write(&out_path, text) {
        eprintln!("cannot write: {error}");
        return ExitCode::FAILURE;
    }
    println!("{lines} lines → {}", out_path.display());
    ExitCode::SUCCESS
}

/// The memory card and the active game's saves in the data folder, unless the environment named
/// others.
fn use_data_folder(config: &mut divax_boot::Config) {
    let paths = Paths::resolve();
    config.ux0.get_or_insert(paths.ux0.clone());
    config
        .saves
        .get_or_insert(divax_core::game::save_dir_for(&paths, active_game()));
}
