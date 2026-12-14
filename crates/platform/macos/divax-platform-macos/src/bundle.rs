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

/// Put the built program into `app` (`bin/DivaX.app`), write `Info.plist`, copy icon, and sign.
pub fn place_macos_app(app: &Path, bin_dir: &Path, built: &Path, version: &str) -> Result<(), String> {
    let macos = app.join("Contents/MacOS");
    std::fs::create_dir_all(&macos).map_err(|e| e.to_string())?;
    let program = macos.join("divax");
    let staged = program.with_extension("new");
    std::fs::copy(built, &staged).map_err(|e| format!("{}: {e}", built.display()))?;
    std::fs::rename(&staged, &program).map_err(|e| e.to_string())?;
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
