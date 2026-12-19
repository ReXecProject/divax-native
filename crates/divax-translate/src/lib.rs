//! The native translation pipeline: a decrypted guest ELF (and the modules that run
//! as guest code) in, a Cargo workspace of generated Rust out — the workspace builds
//! into one native program against the runtime crates.
//!
//! This crate is the seam every target goes through: loading and relocation
//! (`divax-loader`), function discovery (`divax-analyze`), Thumb-2 translation
//! (`divax-codegen`), and workspace writing live here, while everything a target
//! must supply — its module layout, its HLE replacements, its game identity —
//! arrives as parameters. See `docs/native-layer.md` for the full map and for
//! what a second target (another console's ELF) needs to add.
//!
//! The generated code is derived from the game, so it is written where the caller says and is not
//! part of this repository.

use divax_core::GameId;
use divax_core::toolchain::toml_string;
use divax_analyze::Source;
use divax_codegen::recomp::{self, Function, Module, Report};
use divax_loader::reloc::{self, Image, Patchable};
use divax_loader::{Elf32, ModuleInfo, NidMap};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

/// Generated crates: enough that they build in parallel and none needs much memory.
const CRATES: usize = 48;

/// An image that notes every address its relocations take.
struct Noting {
    image: Image,
    targets: BTreeSet<u32>,
}

impl Patchable for Noting {
    fn read_u32(&self, address: u32) -> Option<u32> {
        self.image.read_u32(address)
    }
    fn write_u32(&mut self, address: u32, value: u32) -> Option<()> {
        self.image.write_u32(address, value)
    }
    fn write_u8(&mut self, address: u32, value: u8) -> Option<()> {
        self.image.write_u8(address, value)
    }
    fn target(&mut self, value: u32) {
        self.targets.insert(value);
    }
}

/// Translate one module placed `shift` bytes above its linked addresses.
fn module(elf: &Elf32, shift: u32) -> Result<(Vec<Function>, Report), String> {
    let info = ModuleInfo::read(elf).map_err(|e| e.to_string())?;
    let mut placements = reloc::preferred_placements(elf);
    for p in &mut placements {
        p.load = p.load.wrapping_add(shift);
    }
    let mut noting = Noting {
        image: Image::from_elf_shifted(elf, shift),
        targets: BTreeSet::new(),
    };
    for stream in reloc::streams(elf) {
        reloc::apply(stream, &placements, &mut noting).map_err(|e| e.to_string())?;
    }
    // Words the loader patches for imported variables.
    let mut patched = HashSet::new();
    for library in &info.imports {
        for entry in &library.variable_entries {
            let Some(h) = elf.read(*entry, 4) else {
                continue;
            };
            let size = (u32::from_le_bytes([h[0], h[1], h[2], h[3]]) >> 4) & 0xFF_FFFF;
            let refs = size
                .checked_sub(4)
                .and_then(|len| elf.read(entry + 4, len as usize))
                .unwrap_or_default();
            patched.extend(reloc::variable_patches(refs, &placements));
        }
    }
    let (lo, hi) = elf.text().ok_or("no text segment")?;
    let stubs: Vec<u32> = info.import_stubs().map(|(_, _, s)| s & !1).collect();
    let code_end = stubs.iter().copied().min().unwrap_or(hi);
    let code = (lo.wrapping_add(shift), code_end.wrapping_add(shift));
    let in_code = |a: u32| code.0 <= a && a < code.1;

    // Strong entries: exports, Thumb relocations, and verified exports/calls from analysis.
    // Weak entries (pointers, prologues, leaf heuristics) are promoted only if they fall outside
    // all walked strong functions, so mid-function `push` or 32-bit halfwords never split a body.
    let analysis = divax_analyze::analyze(elf, &info, &NidMap::bundled());
    let mut entries: BTreeSet<u32> = info
        .exported_functions()
        .map(|e| e.entry().wrapping_add(shift) & !1)
        .collect();
    entries.extend(
        noting
            .targets
            .iter()
            .filter(|t| **t & 1 == 1)
            .map(|t| t & !1),
    );
    let mut pointers = BTreeSet::new();
    let mut prologues = BTreeSet::new();
    let mut leaves = BTreeSet::new();
    for f in analysis.functions.iter().filter(|f| f.thumb) {
        let addr = f.entry.wrapping_add(shift);
        if !in_code(addr) {
            continue;
        }
        match f.source {
            Source::Export | Source::Call => {
                entries.insert(addr);
            }
            Source::Pointer => {
                pointers.insert(addr);
            }
            Source::Prologue => {
                prologues.insert(addr);
            }
            Source::Leaf => {
                leaves.insert(addr);
            }
        }
    }
    entries.retain(|e| in_code(*e));
    let mut weak_entries = Vec::with_capacity(pointers.len() + prologues.len() + leaves.len());
    weak_entries.extend(pointers);
    weak_entries.extend(prologues);
    weak_entries.extend(leaves);

    let image = &noting.image;
    let read = |a: u32| -> Option<u16> {
        let word = image.read_u32(a & !3)?;
        Some(if a & 2 == 0 { word } else { word >> 16 } as u16)
    };
    Ok(recomp::translate(&Module {
        read: &read,
        code,
        constant_end: hi.wrapping_add(shift),
        patched,
        entries: entries.into_iter().collect(),
        weak_entries,
    }))
}

/// Translate `eboot` and the modules in `modules`, and write the workspace into `out`.
pub fn recompile(
    eboot: &Path,
    modules: Option<&Path>,
    out: &Path,
    game: GameId,
) -> Result<usize, String> {
    let started = std::time::Instant::now();
    let mut all = Vec::new();
    let elf = Elf32::open(eboot).map_err(|e| e.to_string())?;
    let mut parts = vec![("eboot".to_string(), elf, 0u32)];
    if let Some(dir) = modules {
        for m in divax_boot::module_layout(dir)? {
            parts.push((m.name.to_string(), m.elf, m.shift));
        }
    }
    for (name, elf, shift) in &parts {
        let (functions, report) = module(elf, *shift).map_err(|e| format!("{name}: {e}"))?;
        print(name, &report);
        all.extend(functions);
    }
    let written = write(&mut all, out, game).map_err(|e| format!("{}: {e}", out.display()))?;
    println!(
        "{} functions, {:.1} MiB of Rust → {} ({:.1} s)",
        all.len(),
        written as f64 / 1048576.0,
        out.display(),
        started.elapsed().as_secs_f32()
    );
    std::fs::write(out.join("functions.txt"), all.len().to_string())
        .map_err(|e| format!("{}: {e}", out.display()))?;
    Ok(all.len())
}

fn print(name: &str, r: &Report) {
    println!(
        "{name}: {} functions, {} instructions · irreducible {} · indirect branches {} · FPSCR writes {} · flags across calls {}",
        r.functions,
        r.instructions,
        r.irreducible,
        r.indirect_jumps,
        r.fpscr_writes,
        r.foreign_flags.len()
    );
    for (kind, at) in &r.traps {
        println!(
            "  not translated {kind}: {} (first at 0x{:08x})",
            at.len(),
            at[0]
        );
    }
    let slow: usize = r.simd_calls.values().sum();
    if slow != 0 {
        let mut forms: Vec<_> = r.simd_calls.iter().collect();
        forms.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
        println!("  genel NEON yolu: {slow}");
        for (form, n) in forms.iter().take(12) {
            println!("    {n:5} {form}");
        }
    }
    for at in r.foreign_flags.iter().take(5) {
        println!("  bayrak 0x{at:08x}");
    }
}

/// Write only what changed, so an unchanged crate is not rebuilt.
fn put(path: &Path, text: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text)
}

/// Tighten inclusive AET 2D loop-boundary checks (`<=` / `>=`) to exclusive (`<` / `>`) so
/// looping HUD elements (e.g. the difficulty badge) never linger on the exclusive end frame and
/// blink at 60 FPS (`dt = 0.5`).
fn patch_aet_loop(title_id: &str, address: u32, source: &str) -> String {
    let rules: &[(&str, &str)] = match (title_id, address) {
        ("PCSB00419", 0x8100_242e) => &[
            ("if p1 <= w1 {\nbreak 'b12;\n}", "if p1 < w1 {\nbreak 'b12;\n}"),
            ("if p1 >= w1 {\nbreak 'b16;\n}", "if p1 > w1 {\nbreak 'b16;\n}"),
        ],
        ("PCSB00554", 0x8120_e6be) => &[
            ("if p1 <= w1 {\nbreak 'b10;\n}", "if p1 < w1 {\nbreak 'b10;\n}"),
            ("if p1 >= w1 {\nbreak 'b14;\n}", "if p1 > w1 {\nbreak 'b14;\n}"),
        ],
        ("PCSB01007", 0x8120_efde) => &[
            ("if p2 <= w2 {\nbreak 'b36;\n}", "if p2 < w2 {\nbreak 'b36;\n}"),
            ("if p2 >= w2 {\nbreak 'b40;\n}", "if p2 > w2 {\nbreak 'b40;\n}"),
        ],
        _ => return source.to_string(),
    };
    let mut out = source.to_string();
    for (from, to) in rules {
        out = out.replace(from, to);
    }
    out
}

fn write(all: &mut Vec<Function>, out: &Path, game: GameId) -> std::io::Result<usize> {
    // Engine functions with a native replacement are linked from `divax-native` instead.
    let replaced: HashSet<u32> =
        divax_native::replaced_for(game.spec().has_native_overrides, game.spec().title_id)
            .into_iter()
            .collect();
    all.retain(|f| !replaced.contains(&f.address));
    all.sort_by_key(|f| f.address);
    let total: usize = all.iter().map(|f| f.size).sum();
    // The runtime the generated code links against: the app's copy in `DivaX/Toolchain`, or
    // the workspace this program was built from.
    let root =
        divax_core::toolchain::runtime_source(&divax_core::Paths::resolve()).ok_or_else(|| {
            std::io::Error::other("The DivaX runtime source is missing; run setup first.")
        })?;
    let root = root.canonicalize()?;
    let crates = root.join("crates");
    let mut members = Vec::new();
    let mut written = 0;
    // Neighbours stay together: a crate takes consecutive functions up to its share.
    let mut rest = &all[..];
    for k in 0..CRATES {
        let share = total.div_ceil(CRATES);
        let mut size = 0;
        let mut count = 0;
        while count < rest.len() && (size < share || k + 1 == CRATES) {
            size += rest[count].size;
            count += 1;
        }
        let (mine, later) = rest.split_at(count);
        rest = later;
        let own: HashSet<u32> = mine.iter().map(|f| f.address).collect();
        let foreign: BTreeSet<u32> = mine
            .iter()
            .flat_map(|f| f.calls.iter().copied())
            .filter(|c| !own.contains(c))
            .collect();
        let mut text = String::from(
            "// Generated by `divaxctl recompile` from the game's code. Do not edit or distribute.\n\
             #![allow(warnings)]\n\
             use divax_rt::alu::{self, ShiftType};\n\
             use divax_rt::exec::call;\n\
             use divax_rt::fast::*;\n\
             use divax_rt::{Cpu, GuestMemory, ops, vfp};\n\n\
             unsafe extern \"Rust\" {\n",
        );
        for f in foreign {
            text.push_str(&format!(
                "fn {}(c: &mut Cpu, m: &mut GuestMemory);\n",
                recomp::name(f)
            ));
        }
        text.push_str("}\n\n");
        for f in mine {
            let patched = patch_aet_loop(game.spec().title_id, f.address, &f.source);
            text.push_str(&patched);
            text.push('\n');
        }
        text.push_str("pub static FUNCTIONS: &[(u32, divax_rt::exec::GuestFn)] = &[\n");
        for f in mine {
            text.push_str(&format!(
                "(0x{:08x}, {}),\n",
                f.address,
                recomp::name(f.address)
            ));
        }
        text.push_str("];\n");
        written += text.len();
        let crate_name = format!("g{k:02}");
        let dir = out.join(&crate_name);
        put(&dir.join("src/lib.rs"), &text)?;
        put(
            &dir.join("Cargo.toml"),
            &format!(
                "[package]\nname = \"{crate_name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\ndivax-rt = {{ path = {} }}\n",
                toml_string(&crates.join("divax-rt").display().to_string())
            ),
        )?;
        members.push(crate_name);
    }
    let list: Vec<String> = members.iter().map(|m| format!("\"{m}\"")).collect();
    put(
        &out.join("Cargo.toml"),
        &format!(
            "[workspace]\nresolver = \"3\"\nmembers = [\"divax\", \"divax-android\", \"divax-ios\", \"divax-xbone\", {}]\n\n\
             [profile.release]\nopt-level = 3\ndebug = false\nlto = \"off\"\ncodegen-units = 16\n\n\
             [profile.release.package.divax-rt]\nopt-level = 3\n\n\
             [profile.release.package.divax-boot]\nopt-level = 3\n\n\
             [profile.release.package.divax-native]\nopt-level = 3\n\n\
             [profile.release.package.divax-engine]\nopt-level = 3\n\n\
             [profile.release.package.divax-metal]\nopt-level = 3\n\n\
             [profile.release.package.divax-vulkan]\nopt-level = 3\n\n\
             [profile.release.package.divax-d3d12]\nopt-level = 3\n\n\
             [profile.release.package.divax-xbone]\nopt-level = 3\n\n\
             [profile.release.package.divax-gpu]\nopt-level = 3\n\n\
             [profile.release.package.divax-input]\nopt-level = 3\n\n\
             [profile.release.package.divax-cli]\nopt-level = 3\n\n\
             [profile.release.package.divax-audio]\nopt-level = 3\n\n\
             [profile.release.package.divax-core]\nopt-level = 3\n",
            list.join(", ")
        ),
    )?;
    let deps: String = members
        .iter()
        .map(|m| format!("{m} = {{ path = \"../{m}\" }}\n"))
        .collect();
    let cli_dep = if game.spec().has_native_overrides {
        format!(
            "divax-cli = {{ path = {}, default-features = false, features = [\"game-divax\"] }}",
            toml_string(&crates.join("divax-cli").display().to_string())
        )
    } else {
        format!(
            "divax-cli = {{ path = {}, default-features = false }}",
            toml_string(&crates.join("divax-cli").display().to_string())
        )
    };
    let game_expr = match game {
        GameId::DivaX => "divax_cli::GameId::DivaX",
        GameId::DivaF2nd => "divax_cli::GameId::DivaF2nd",
        GameId::DivaF => "divax_cli::GameId::DivaF",
    };
    put(
        &out.join("divax/Cargo.toml"),
        &format!(
            "[package]\nname = \"divax\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\n{cli_dep}\n{deps}\n\
             [target.'cfg(windows)'.build-dependencies]\nwinresource = \"0.1\"\n",
        ),
    )?;
    // Windows: the DivaX Native logo as the game program's .exe icon, next to
    // the launcher's own (`assets/icon.ico`, the same file the launcher embeds).
    put(
        &out.join("divax/build.rs"),
        "fn main() {\n    \
         #[cfg(windows)]\n    \
         if std::env::var(\"CARGO_CFG_TARGET_OS\").as_deref() == Ok(\"windows\") {\n        \
         let icon = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/icon.ico\");\n        \
         println!(\"cargo::rerun-if-changed={icon}\");\n        \
         winresource::WindowsResource::new().set_icon(icon).compile().expect(\"cannot embed the icon\");\n    \
         }\n}\n",
    )?;
    std::fs::write(
        out.join("divax/icon.ico"),
        include_bytes!("../../../assets/icon.ico"),
    )?;
    let parts: String = members
        .iter()
        .map(|m| format!("    table.extend_from_slice({m}::FUNCTIONS);\n"))
        .collect();
    put(
        &out.join("divax/src/main.rs"),
        &format!(
            "// Generated by `divaxctl recompile`.\n\
             fn main() -> std::process::ExitCode {{\n    let mut table = Vec::new();\n{parts}    \
             divax_cli::main_with_game({game_expr}, table.leak())\n}}\n"
        ),
    )?;
    // Android: the game as `libdivax.so`, which the platform's NativeActivity loads.
    put(
        &out.join("divax-android/Cargo.toml"),
        &format!(
            "[package]\nname = \"divax-android\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [lib]\nname = \"divax\"\ncrate-type = [\"cdylib\"]\n\n\
             [dependencies]\n{cli_dep}\n{deps}\
             divax-android-game = {{ path = {} }}\n",
            toml_string(&crates.join("platform/android/divax-android-game").display().to_string())
        ),
    )?;
    put(
        &out.join("divax-android/src/lib.rs"),
        &format!(
            "// Generated by `divaxctl recompile`.\n#![cfg(target_os = \"android\")]\n\n\
             #[unsafe(no_mangle)]\n\
             fn android_main(app: divax_android_game::AndroidApp) {{\n    let mut table = Vec::new();\n\
             {parts}    divax_android_game::main_with_game(app, {game_expr}, table.leak())\n}}\n"
        ),
    )?;
    // Xbox One UWP (`xbone`): pure Direct3D 12 CoreApplication binary (`x86_64-uwp-windows-msvc`).
    put(
        &out.join("divax-xbone/Cargo.toml"),
        &format!(
            "[package]\nname = \"divax-xbone-app\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [[bin]]\nname = \"divax-xbone\"\npath = \"src/main.rs\"\n\n\
             [dependencies]\n{cli_dep}\n{deps}\
             divax-xbone-game = {{ path = {} }}\n",
            toml_string(&crates.join("platform/xbox/divax-xbone-game").display().to_string())
        ),
    )?;
    put(
        &out.join("divax-xbone/src/main.rs"),
        &format!(
            "// Generated by `divaxctl recompile` for Xbox One UWP (xbone).\n\
             #![cfg_attr(target_vendor = \"uwp\", windows_subsystem = \"windows\")]\n\n\
             #[cfg(target_vendor = \"uwp\")]\n\
             fn main() -> std::process::ExitCode {{\n    let mut table = Vec::new();\n{parts}    \
             divax_xbone_game::main_with_game({game_expr}, table.leak())\n}}\n\n\
             #[cfg(not(target_vendor = \"uwp\"))]\n\
             fn main() -> std::process::ExitCode {{\n    std::process::ExitCode::SUCCESS\n}}\n"
        ),
    )?;
    // The same dependency versions as this workspace, so nothing has to be fetched.
    // iOS: native UIKit + Metal arm64 binary (`aarch64-apple-ios`).
    put(
        &out.join("divax-ios/Cargo.toml"),
        &format!(
            "[package]\nname = \"divax-ios-app\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [[bin]]\nname = \"divax-ios\"\npath = \"src/main.rs\"\n\n\
             [dependencies]\n{cli_dep}\n{deps}\
             divax-ios-game = {{ path = {} }}\n",
            toml_string(&crates.join("platform/ios/divax-ios-game").display().to_string())
        ),
    )?;
    put(
        &out.join("divax-ios/src/main.rs"),
        &format!(
            "// Generated by `divaxctl recompile` for arm64 iOS.\n\n\
             #[cfg(target_os = \"ios\")]\n\
             fn main() {{\n    let mut table = Vec::new();\n{parts}    \
             divax_ios_game::main_with_game({game_expr}, table.leak());\n}}\n\n\
             #[cfg(not(target_os = \"ios\"))]\n\
             fn main() {{}}\n"
        ),
    )?;
    if !out.join("Cargo.lock").exists() {
        std::fs::copy(root.join("Cargo.lock"), out.join("Cargo.lock"))?;
    }
    Ok(written)
}
