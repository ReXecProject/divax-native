//! macOS `.app` bundle placement, Game Mode `Info.plist`, ad-hoc codesign, and Launch Services.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
  <key>LSMinimumSystemVersion</key><string>26.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category-games</string>
  <key>LSSupportsGameMode</key><true/>
  <key>GCSupportsGameMode</key><true/>
  <key>GCSupportsControllerUserInteraction</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><false/>
</dict></plist>
"#;

fn app_icon() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let icon = exe.parent()?.parent()?.join("Resources/AppIcon.icns");
    icon.exists().then_some(icon)
}

/// The bundled Vulkan loader + KosmicKrisp driver (`Contents/Frameworks` of the launcher
/// app, or `DIVAX_VULKAN_FRAMEWORKS`), to copy into a game app so it finds its loader
/// without a system Vulkan SDK. `None` when this host has neither.
fn vulkan_frameworks() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::var_os("DIVAX_VULKAN_FRAMEWORKS") {
        candidates.push(PathBuf::from(dir));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("../Frameworks"));
        candidates.push(dir.to_path_buf());
    }
    candidates.push("/opt/homebrew/lib".into());
    candidates.push("/usr/local/lib".into());
    candidates
        .into_iter()
        .find(|dir| dir.join("libvulkan.dylib").is_file() || dir.join("libvulkan.1.dylib").is_file())
}

/// Copy the Vulkan loader and KosmicKrisp driver into the game app's `Frameworks`, and
/// add the matching `@executable_path` rpath to its binary.
fn bundle_vulkan(app: &Path, program: &Path) {
    let Some(src) = vulkan_frameworks() else {
        return;
    };
    let frameworks = app.join("Contents/Frameworks");
    if std::fs::create_dir_all(&frameworks).is_err() {
        return;
    }
    let loader_src = ["libvulkan.dylib", "libvulkan.1.dylib"]
        .iter()
        .map(|name| src.join(name))
        .find(|p| p.is_file());
    if let Some(loader_src) = loader_src {
        let loader_dst = frameworks.join("libvulkan.dylib");
        let _ = std::fs::copy(&loader_src, &loader_dst);
        let _ = Command::new("install_name_tool")
            .args(["-id", "@rpath/libvulkan.dylib"])
            .arg(&loader_dst)
            .status();
    }
    let driver_src = src.join("libvulkan_kosmickrisp.dylib");
    let has_driver = driver_src.is_file()
        && std::fs::copy(&driver_src, frameworks.join("libvulkan_kosmickrisp.dylib")).is_ok();
    if has_driver {
        let _ = Command::new("install_name_tool")
            .args(["-id", "@rpath/libvulkan_kosmickrisp.dylib"])
            .arg(frameworks.join("libvulkan_kosmickrisp.dylib"))
            .status();
        let json = frameworks.join("libkosmickrisp_icd.json");
        let bundled_json = src.join("libkosmickrisp_icd.json");
        if bundled_json.is_file() {
            let _ = std::fs::copy(&bundled_json, &json);
        } else {
            let _ = std::fs::write(
                &json,
                "{\n    \"ICD\": {\n        \"api_version\": \"1.4.0\",\n        \"library_path\": \"./libvulkan_kosmickrisp.dylib\"\n    },\n    \"file_format_version\": \"1.0.0\"\n}\n",
            );
        }
    }
    let _ = Command::new("install_name_tool")
        .args(["-add_rpath", "@executable_path/../Frameworks"])
        .arg(program)
        .stderr(Stdio::null())
        .status();
}

/// Put the built program into `app` (`bin/DivaX.app`), write `Info.plist`, copy icon, and sign.
pub fn place_macos_app(app: &Path, bin_dir: &Path, built: &Path, version: &str) -> Result<(), String> {
    let macos = app.join("Contents/MacOS");
    std::fs::create_dir_all(&macos).map_err(|e| e.to_string())?;
    let program = macos.join("divax");
    let staged = program.with_extension("new");
    std::fs::copy(built, &staged).map_err(|e| format!("{}: {e}", built.display()))?;
    std::fs::rename(&staged, &program).map_err(|e| e.to_string())?;
    bundle_vulkan(app, &program);
    std::fs::write(
        app.join("Contents/Info.plist"),
        GAME_PLIST.replace("VERSION", version),
    )
    .map_err(|e| e.to_string())?;
    if let Some(icon) = app_icon() {
        let resources = app.join("Contents/Resources");
        let _ = std::fs::create_dir_all(&resources);
        let _ = std::fs::copy(icon, resources.join("AppIcon.icns"));
    }
    let _ = Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(app)
        .stderr(Stdio::null())
        .status();
    let _ = Command::new(
        "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
    )
    .arg("-f")
    .arg(app)
    .stderr(Stdio::null())
    .status();
    let _ = std::fs::remove_file(bin_dir.join("divax"));
    Ok(())
}
