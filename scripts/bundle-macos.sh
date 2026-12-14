#!/bin/sh
# Build the launcher and the installer, and wrap them in "DivaX Native.app" under target/.
# Nothing from the game is included: the app installs it from the user's own PKG.
set -eu
cd "$(dirname "$0")/.."
jobs=${JOBS:-$(sysctl -n hw.physicalcpu 2>/dev/null || echo 4)}
command -v cargo >/dev/null 2>&1 || { echo "cargo not found: install Rust from https://rustup.rs" >&2; exit 1; }
rust_ver=$(rustc --version | awk '{print $2}' | cut -d. -f1-2 | cut -d- -f1)
awk -v v="$rust_ver" 'BEGIN { split(v, a, "."); if (a[1] < 1 || (a[1] == 1 && a[2] < 88)) { print "Rust " v " is too old (1.88+ needed): rustup update stable" > "/dev/stderr"; exit 1 } }'
# macOS 26+ on Apple Silicon only: link against the macOS 26 SDK floor so binaries
# carry a 26.0 minimum and new system APIs need no availability fallbacks.
if [ "$(uname -m)" != "arm64" ]; then echo "Apple Silicon (arm64) build host required" >&2; exit 1; fi
MACOSX_DEPLOYMENT_TARGET=26.0
export MACOSX_DEPLOYMENT_TARGET
cargo build --release --offline -j "$jobs" -p divax-ui -p divax-cli
app="target/DivaX Native.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
cp target/release/divax "$app/Contents/MacOS/DivaX"
cp target/release/divaxctl "$app/Contents/MacOS/divaxctl"

# The runtime source the installer compiles the game against (everything but the launcher),
# with a lock file of its own and a stamp that tells setup when its copy is out of date.
stage="target/runtime-stage"
rm -rf "$stage"
mkdir -p "$stage/crates"
for c in crates/*/; do
  name=$(basename "$c")
  [ "$name" = "divax-ui" ] && continue
  rsync -a --exclude target --exclude tests --exclude .DS_Store "$c" "$stage/crates/$name/"
done
cp -R assets "$stage/assets"
sed '/"crates\/divax-ui",/d' Cargo.toml > "$stage/Cargo.toml"
cp Cargo.lock "$stage/Cargo.lock"
cargo update --workspace --offline --quiet --manifest-path "$stage/Cargo.toml"
hash=$(cd "$stage" && find . -type f ! -name STAMP | LC_ALL=C sort | xargs shasum -a 256 | shasum -a 256 | cut -c1-12)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
echo "DivaX runtime $version ($hash)" > "$stage/STAMP"
mkdir -p "$app/Contents/Resources"
cp -R "$stage" "$app/Contents/Resources/runtime"
cp assets/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>DivaX Native</string>
  <key>CFBundleDisplayName</key><string>DivaX Native</string>
  <key>CFBundleIdentifier</key><string>org.divax.native</string>
  <key>CFBundleExecutable</key><string>DivaX</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>26.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
codesign --force --deep -s - "$app" 2>/dev/null || true
echo "→ $app"
