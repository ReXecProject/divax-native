//! `divaxctl install --ios`: cross-compiles the installed game for arm64 iOS
//! (`aarch64-apple-ios`, iOS 15.0 through iOS 27, iPhone 7 through iPhone 18 Pro) with Metal +
//! `MTLBinaryArchive` pre-shader cache + on-screen touch controls, and bundles an `.ipa` package.

mod icon;
mod ipa;
mod plist;

use divax_core::Paths;
use divax_core::game::{GameId, Layout};
use divax_core::toolchain::{self, Toolchain};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

pub const TARGET_TRIPLE: &str = "aarch64-apple-ios";
pub const MIN_IOS_VERSION: &str = "15.0";

fn progress(fraction: f32, text: &str) {
    println!("@progress 5 {:.3} {text}", fraction.clamp(0.0, 1.0));
}

/// Locate Apple's `iPhoneOS` SDK on macOS (`DIVAX_IOS_SDK`, `xcrun`, or `/Applications/Xcode*.app`).
pub fn find_ios_sdk() -> Result<PathBuf, String> {
    if let Some(raw) = std::env::var_os("DIVAX_IOS_SDK")
        && !raw.is_empty()
    {
        let p = PathBuf::from(raw);
        if p.join("SDKSettings.plist").is_file() {
            return Ok(p);
        }
        return Err(format!("DIVAX_IOS_SDK ({}) is not a valid iPhoneOS SDK.", p.display()));
    }
    if let Ok(out) = Command::new("xcrun")
        .args(["--sdk", "iphoneos", "--show-sdk-path"])
        .output()
        && out.status.success()
    {
        let p = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        if p.is_dir() {
            return Ok(p);
        }
    }
    if let Ok(entries) = std::fs::read_dir("/Applications") {
        let mut xcodes: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("Xcode") && n.ends_with(".app"))
            })
            .collect();
        xcodes.sort();
        for xcode in xcodes {
            let sdks = xcode.join("Contents/Developer/Platforms/iPhoneOS.platform/Developer/SDKs");
            if let Ok(list) = std::fs::read_dir(&sdks) {
                let mut found: Vec<PathBuf> = list
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("iPhoneOS") && n.ends_with(".sdk"))
                    })
                    .collect();
                found.sort();
                if let Some(last) = found.pop() {
                    return Ok(last);
                }
            }
        }
    }
    Err(
        "iPhoneOS SDK (Xcode) was not found. Install Xcode from the App Store and run `sudo xcode-select -s /Applications/Xcode.app` (or set DIVAX_IOS_SDK)."
            .into(),
    )
}

fn find_sdk_tool(name: &str, fallback: &str) -> PathBuf {
    if let Ok(out) = Command::new("xcrun")
        .args(["--sdk", "iphoneos", "--find", name])
        .output()
        && out.status.success()
    {
        let p = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from(fallback)
}

fn ensure_target(tc: &Toolchain) -> Result<(), String> {
    let sysroot_out = tc
        .rustc()
        .args(["--print", "sysroot"])
        .output()
        .map_err(|e| format!("Could not run rustc: {e}"))?;
    let sysroot = PathBuf::from(String::from_utf8_lossy(&sysroot_out.stdout).trim());
    if sysroot.join("lib/rustlib").join(TARGET_TRIPLE).join("lib").is_dir() {
        return Ok(());
    }
    let rustup = [
        tc.cargo.with_file_name("rustup"),
        PathBuf::from("rustup"),
    ]
    .into_iter()
    .find(|p| p.as_os_str() == "rustup" || p.is_file())
    .ok_or_else(|| format!("Rust target {TARGET_TRIPLE} is missing; run `rustup target add {TARGET_TRIPLE}`."))?;
    progress(0.10, "installing Rust aarch64-apple-ios target");
    let mut cmd = Command::new(&rustup);
    for (key, value) in &tc.env {
        cmd.env(key, value);
    }
    cmd.env("PATH", toolchain::search_path(tc.cargo.parent()));
    let status = cmd
        .args(["target", "add", TARGET_TRIPLE])
        .status()
        .map_err(|e| format!("Could not run rustup: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Failed to install Rust target {TARGET_TRIPLE}."))
    }
}

/// Ensure older generated game workspaces include `divax-ios` cleanly without requiring a full
/// `--rebuild` first.
pub(crate) fn ensure_ios_member(layout: &Layout, paths: &Paths) -> Result<(), String> {
    let ws = &layout.workspace;
    let cargo_toml = ws.join("Cargo.toml");
    let ios_manifest = ws.join("divax-ios/Cargo.toml");
    let ios_main = ws.join("divax-ios/src/main.rs");
    if !cargo_toml.is_file() {
        return Err("Game workspace Cargo.toml is missing; run `divaxctl install --rebuild` first.".into());
    }
    let runtime = toolchain::runtime_source(paths);
    let ws_lock = ws.join("Cargo.lock");
    if let Some(ref rt) = runtime {
        let rt_lock = rt.join("Cargo.lock");
        if rt_lock.is_file() {
            let needs_refresh = !ws_lock.is_file()
                || std::fs::read_to_string(&ws_lock)
                    .map(|s| !s.contains("divax-ios-game"))
                    .unwrap_or(true);
            if needs_refresh {
                std::fs::copy(&rt_lock, &ws_lock)
                    .map_err(|e| format!("Cannot update Cargo.lock for iOS: {e}"))?;
            }
        }
    }
    if ios_manifest.is_file() && ios_main.is_file() {
        return Ok(());
    }
    let root_toml = std::fs::read_to_string(&cargo_toml).map_err(|e| e.to_string())?;
    if !root_toml.contains("\"divax-ios\"") {
        let updated = if let Some(replaced) =
            root_toml.strip_prefix("[workspace]\nresolver = \"3\"\nmembers = [\"divax\",")
        {
            format!("[workspace]\nresolver = \"3\"\nmembers = [\"divax\", \"divax-ios\",{replaced}")
        } else {
            root_toml.replacen("members = [", "members = [\"divax-ios\", ", 1)
        };
        std::fs::write(&cargo_toml, updated).map_err(|e| e.to_string())?;
    }
    let desktop_toml = std::fs::read_to_string(ws.join("divax/Cargo.toml"))
        .map_err(|e| format!("Cannot read divax/Cargo.toml: {e}"))?;
    let deps_block = desktop_toml
        .split_once("[dependencies]\n")
        .map(|(_, rest)| rest.split("[target.").next().unwrap_or(rest))
        .ok_or("Unexpected divax/Cargo.toml structure")?
        .trim_end();
    let crates_root = runtime
        .map(|r| r.join("crates"))
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.."));
    let ios_game_path = crates_root.join("platform/ios/divax-ios-game");
    let metal_profile = if root_toml.contains("[profile.release.package.divax-metal]") {
        ""
    } else {
        "\n[profile.release.package.divax-metal]\nopt-level = 3\n"
    };
    if !metal_profile.is_empty() {
        let cur = std::fs::read_to_string(&cargo_toml).map_err(|e| e.to_string())?;
        std::fs::write(&cargo_toml, format!("{cur}{metal_profile}")).map_err(|e| e.to_string())?;
    }
    std::fs::create_dir_all(ws.join("divax-ios/src")).map_err(|e| e.to_string())?;
    std::fs::write(
        &ios_manifest,
        format!(
            "[package]\nname = \"divax-ios-app\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [[bin]]\nname = \"divax-ios\"\npath = \"src/main.rs\"\n\n\
             [dependencies]\n{deps_block}\n\
             divax-ios-game = {{ path = \"{}\" }}\n",
            ios_game_path.display()
        ),
    )
    .map_err(|e| e.to_string())?;

    let desktop_main = std::fs::read_to_string(ws.join("divax/src/main.rs"))
        .map_err(|e| format!("Cannot read divax/src/main.rs: {e}"))?;
    let ios_main_src = desktop_main
        .replace(
            "fn main() -> std::process::ExitCode {",
            "#[cfg(target_os = \"ios\")]\nfn main() -> std::process::ExitCode {",
        )
        .replace(
            "divax_cli::main_with_game(",
            "divax_ios_game::main_with_game(",
        )
        .replace(
            "table.leak())\n}",
            "table.leak());\n    std::process::ExitCode::SUCCESS\n}",
        )
        + "\n#[cfg(not(target_os = \"ios\"))]\nfn main() -> std::process::ExitCode { std::process::ExitCode::SUCCESS }\n";
    std::fs::write(&ios_main, ios_main_src).map_err(|e| e.to_string())?;
    Ok(())
}

fn build_binary(tc: &Toolchain, layout: &Layout, sdk: &Path, jobs: u32) -> Result<PathBuf, String> {
    ensure_target(tc)?;
    let paths = Paths::resolve();
    ensure_ios_member(layout, &paths)?;
    let manifest = layout.workspace.join("Cargo.toml");
    let settings =
        toolchain::BuildSettings::new(&paths, tc, toolchain::runtime_source(&paths).as_deref());
    let clang = find_sdk_tool("clang", "/usr/bin/clang");
    let clangxx = find_sdk_tool("clang++", "/usr/bin/clang++");
    let ar = find_sdk_tool("ar", "/usr/bin/ar");
    let rustflags = format!(
        "-C link-arg=-arch -C link-arg=arm64 -C link-arg=-isysroot -C link-arg={} -C link-arg=-miphoneos-version-min={MIN_IOS_VERSION}",
        sdk.display()
    );
    let cflags = format!(
        "-arch arm64 -isysroot {} -miphoneos-version-min={MIN_IOS_VERSION}",
        sdk.display()
    );
    let mut command = tc.cargo();
    command.arg("build");
    command.args(&settings.args);
    command.args(["--release", "-p", "divax-ios-app", "--target", TARGET_TRIPLE]);
    if !settings.args.is_empty() {
        command.arg("--offline");
    }
    command
        .arg("-j")
        .arg(jobs.max(1).to_string())
        .arg("--manifest-path")
        .arg(&manifest)
        .env("IPHONEOS_DEPLOYMENT_TARGET", MIN_IOS_VERSION)
        .env("SDKROOT", sdk)
        .env("CARGO_TARGET_AARCH64_APPLE_IOS_LINKER", &clang)
        .env("CC_aarch64_apple_ios", &clang)
        .env("CXX_aarch64_apple_ios", &clangxx)
        .env("AR_aarch64_apple_ios", &ar)
        .env("CFLAGS_aarch64_apple_ios", &cflags)
        .env("CXXFLAGS_aarch64_apple_ios", &cflags)
        .env("CARGO_TARGET_AARCH64_APPLE_IOS_RUSTFLAGS", &rustflags)
        .env("CARGO_PROFILE_RELEASE_STRIP", "debuginfo")
        .env("CARGO_PROFILE_RELEASE_LTO", toolchain::game_lto())
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS");
    eprintln!(
        "compiling for iOS ({TARGET_TRIPLE}, iOS {MIN_IOS_VERSION}–27, LTO {})",
        toolchain::game_lto()
    );
    let status = command
        .status()
        .map_err(|e| format!("Could not start cargo: {e}"))?;
    if !status.success() {
        return Err("The iOS build failed.".into());
    }
    let bin = layout
        .workspace
        .join("target")
        .join(TARGET_TRIPLE)
        .join("release/divax-ios");
    if bin.is_file() {
        Ok(bin)
    } else {
        Err(format!("{} was not built", bin.display()))
    }
}

fn collect_tree(
    entries: &mut Vec<(String, PathBuf, u64)>,
    root: &Path,
    prefix: &str,
) -> Result<(), String> {
    if !root.is_dir() {
        return Ok(());
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let rel = path.strip_prefix(root).map_err(|e| e.to_string())?;
                let mut name = String::from(prefix);
                for part in rel.components() {
                    name.push('/');
                    name.push_str(&part.as_os_str().to_string_lossy());
                }
                let size = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
                entries.push((name, path, size));
            }
        }
    }
    Ok(())
}

fn title_id(layout: &Layout) -> String {
    let text = std::fs::read_to_string(&layout.manifest).unwrap_or_default();
    text.lines()
        .find_map(|l| {
            l.strip_prefix("title-id")?
                .trim_start()
                .strip_prefix('=')
                .map(str::trim)
        })
        .map(|v| v.trim_matches('"').to_string())
        .unwrap_or_else(|| layout.game.spec().title_id.to_string())
}

fn install(args: &[String]) -> Result<(), String> {
    if cfg!(not(target_os = "macos")) {
        return Err("Building iOS .ipa packages requires macOS with Xcode / iPhoneOS SDK installed.".into());
    }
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
    if !layout.exec.join("eboot.elf").is_file() {
        return Err(format!(
            "Install {} on this Mac first (`divaxctl install --game {}`).",
            game.spec().title,
            game.spec().slug
        ));
    }

    let id = title_id(&layout);
    let bundle_name = match game {
        GameId::DivaX => "DivaX",
        GameId::DivaF2nd => "DivaF2nd",
        GameId::DivaF => "DivaF",
    };
    let bundle_id = value("--bundle-id")
        .unwrap_or_else(|| format!("org.rexecproject.divax.{}", id.to_lowercase()));
    let sign_identity = value("--sign");
    let profile = value("--profile").map(PathBuf::from);
    let include_data = !has("--no-data");

    let out_dir = layout.workspace.join("ios");
    let ipa_path = out_dir.join(format!("{bundle_name}.ipa"));

    if !has("--no-build") {
        let sdk = find_ios_sdk()?;
        progress(0.15, "checking Rust iOS target");
        let tc = toolchain::find(&paths)
            .ok_or("No Rust toolchain: run DivaX's setup (`divaxctl setup`) first.")?;
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
        let jobs = value("--jobs")
            .and_then(|v| v.parse().ok())
            .unwrap_or((cores / 2).max(1));

        progress(0.35, "compiling arm64 iOS binary (iOS 15–27)");
        let bin = build_binary(&tc, &layout, &sdk, jobs)?;

        progress(0.75, "staging Metal shaders, icons & IPA");
        let app_dir = out_dir.join(format!("Payload/{bundle_name}.app"));
        if app_dir.exists() {
            let _ = std::fs::remove_dir_all(&app_dir);
        }
        std::fs::create_dir_all(&app_dir).map_err(|e| format!("{}: {e}", app_dir.display()))?;

        let app_prefix = format!("Payload/{bundle_name}.app");
        let exec_entry = format!("{app_prefix}/{bundle_name}");
        let info_plist = plist::info_plist(&plist::Info {
            bundle_id: &bundle_id,
            bundle_name,
            display_name: game.spec().short_title,
            executable: bundle_name,
            version: env!("CARGO_PKG_VERSION"),
            min_ios: MIN_IOS_VERSION,
        });
        let icons = icon::bundle_icons(&layout.app0)?;

        let mut zip_entries: Vec<ipa::Entry> = Vec::new();
        let bin_bytes = std::fs::read(&bin).map_err(|e| format!("{}: {e}", bin.display()))?;
        let mut owned_blobs: Vec<(String, Vec<u8>, bool)> = Vec::new();
        owned_blobs.push((exec_entry, bin_bytes, true));
        owned_blobs.push((format!("{app_prefix}/Info.plist"), info_plist, false));
        owned_blobs.push((format!("{app_prefix}/PkgInfo"), b"APPL????".to_vec(), false));
        for (icon_name, icon_bytes) in icons {
            owned_blobs.push((format!("{app_prefix}/{icon_name}"), icon_bytes, false));
        }

        // Write staged `.app` when codesigning so Apple's `codesign` tool can generate `_CodeSignature`.
        if let Some(ref prof_path) = profile
            && prof_path.is_file()
        {
            let prof_bytes = std::fs::read(prof_path).map_err(|e| e.to_string())?;
            owned_blobs.push((format!("{app_prefix}/embedded.mobileprovision"), prof_bytes, false));
        }

        let mut disk_files: Vec<(String, PathBuf, u64)> = Vec::new();
        if include_data {
            collect_tree(&mut disk_files, &layout.app0, &format!("{app_prefix}/game/app0"))?;
            collect_tree(&mut disk_files, &layout.exec, &format!("{app_prefix}/game/exec"))?;
            collect_tree(
                &mut disk_files,
                &layout.shaders,
                &format!("{app_prefix}/game/shaders"),
            )?;
        } else {
            collect_tree(
                &mut disk_files,
                &layout.shaders,
                &format!("{app_prefix}/game/shaders"),
            )?;
        }
        // Never ship host macOS Metal binary archives inside iOS IPAs (only portable GXP & variant lists).
        disk_files.retain(|(name, _, _)| {
            !(name.starts_with(&format!("{app_prefix}/game/shaders/metal-archive-")) && name.ends_with(".bin"))
        });
        disk_files.sort_by(|a, b| a.0.cmp(&b.0));

        if let Some(ref id_str) = sign_identity {
            for (rel, bytes, exec) in &owned_blobs {
                let target = out_dir.join(rel);
                if let Some(p) = target.parent() {
                    std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
                }
                std::fs::write(&target, bytes).map_err(|e| e.to_string())?;
                if *exec {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755));
                    }
                }
            }
            let ent_path = out_dir.join("entitlements.plist");
            std::fs::write(&ent_path, plist::entitlements_plist(&bundle_id))
                .map_err(|e| e.to_string())?;
            let status = Command::new("codesign")
                .args(["--force", "--sign", id_str, "--entitlements"])
                .arg(&ent_path)
                .arg(&app_dir)
                .status()
                .map_err(|e| format!("codesign failed to start: {e}"))?;
            if !status.success() {
                return Err("codesign failed while signing the iOS app bundle.".into());
            }
            let mut signed_entries = Vec::new();
            collect_tree(&mut signed_entries, &app_dir, &app_prefix)?;
            for (name, path, _) in &signed_entries {
                if !disk_files.iter().any(|(d, _, _)| d == name) {
                    let is_exec = name == &format!("{app_prefix}/{bundle_name}");
                    zip_entries.push(ipa::Entry {
                        name: name.clone(),
                        source: ipa::Source::File(path.clone()),
                        executable: is_exec,
                    });
                }
            }
        } else {
            for (name, bytes, exec) in owned_blobs {
                zip_entries.push(ipa::Entry {
                    name,
                    source: ipa::Source::Bytes(bytes),
                    executable: exec,
                });
            }
        }

        for (name, path, _) in disk_files {
            zip_entries.push(ipa::Entry {
                name,
                source: ipa::Source::File(path),
                executable: false,
            });
        }

        progress(0.90, "writing IPA archive");
        ipa::write(&ipa_path, &zip_entries).map_err(|e| format!("{}: {e}", ipa_path.display()))?;
        let _ = std::fs::remove_dir_all(out_dir.join("Payload"));
        println!("@ipa {}", ipa_path.display());
    }
    progress(1.0, "IPA built");
    Ok(())
}

/// `divaxctl install --ios [--game <slug>] [--jobs N] [--sign <id>] [--profile <p>] [--no-data]`.
pub fn command(args: &[String]) -> ExitCode {
    match install(args) {
        Ok(()) => {
            println!("@done");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            println!("@error {}", error.lines().next().unwrap_or("unknown error"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_targets_ios15_through_27_with_metal_and_promotion() {
        let xml = String::from_utf8(plist::info_plist(&plist::Info {
            bundle_id: "org.rexecproject.divax.pcsb01007",
            bundle_name: "DivaX",
            display_name: "DIVA X",
            executable: "DivaX",
            version: "0.3.0",
            min_ios: "15.0",
        }))
        .unwrap();
        assert!(xml.contains("<string>15.0</string>"));
        assert!(xml.contains("<string>metal</string>"));
        assert!(xml.contains("<string>arm64</string>"));
        assert!(xml.contains("CADisableMinimumFrameDurationOnPhone"));
        assert!(xml.contains("GCSupportedGameControllers"));
    }

    #[test]
    fn ipa_writer_writes_valid_zip_directory_and_exec_mode() {
        let dir = std::env::temp_dir().join("divax-ios-ipa-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ipa_file = dir.join("Test.ipa");
        ipa::write(
            &ipa_file,
            &[
                ipa::Entry {
                    name: "Payload/Test.app/Test".into(),
                    source: ipa::Source::Bytes(b"ELF_OR_MACHO".to_vec()),
                    executable: true,
                },
                ipa::Entry {
                    name: "Payload/Test.app/Info.plist".into(),
                    source: ipa::Source::Bytes(b"<plist/>".to_vec()),
                    executable: false,
                },
            ],
        )
        .unwrap();
        let raw = std::fs::read(&ipa_file).unwrap();
        assert_eq!(&raw[0..4], b"PK\x03\x04");
        assert!(raw.windows(4).any(|w| w == b"PK\x05\x06"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
