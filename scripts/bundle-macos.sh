#!/bin/sh
# Build the launcher and the installer, and wrap them in "DivaX Native.app" under target/.
# Nothing from the game is included: the app installs it from the user's own PKG.
set -eu
cd "$(dirname "$0")/.."
cargo build --release --offline -p divax-ui -p divax-cli
app="target/DivaX Native.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
cp target/release/divax "$app/Contents/MacOS/DivaX"
cp target/release/divaxctl "$app/Contents/MacOS/divaxctl"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>DivaX Native</string>
  <key>CFBundleDisplayName</key><string>DivaX Native</string>
  <key>CFBundleIdentifier</key><string>org.divax.native</string>
  <key>CFBundleExecutable</key><string>DivaX</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
codesign --force --deep -s - "$app" 2>/dev/null || true
echo "→ $app"
