#!/bin/sh
# Build DivaX Native for Linux (x86-64) as one AppImage under target/appimage/.
#
# The launcher and the installer are built twice, for x86-64-v3 (AVX2, FMA, BMI2) and for
# x86-64-v2 (SSE4.2, POPCNT), with fat LTO; AppRun picks the one this processor runs best.
# Everything installing the game needs comes along, so the user installs nothing:
#
#   usr/bin/<level>/        divax-native (the launcher) and divaxctl
#   usr/lib/                libavcodec + libavutil (FFmpeg, H.264 decoder only, LGPL),
#                           libxkbcommon (keyboard handling for the windows)
#   usr/share/divax/rust    a Rust toolchain (rustc, cargo, std, rust-lld)
#   usr/share/divax/runtime the runtime's source, with every crate it uses in vendor/
#   usr/share/divax/link    the C start-up objects rust-lld links with when there is no cc
#
# Nothing from the game is included: the app installs it from a folder the user already decrypted.
#
# Needs: a C compiler and make (for FFmpeg), curl, and network access the first time (FFmpeg's
# source, the crates to vendor, appimagetool). nasm makes FFmpeg's decoder faster; without it
# the decoder is built in plain C. libva's development files (and a pkg-config that can run)
# add FFmpeg's VA-API H.264 decoder in usr/lib/ffmpeg-hw; without them the AppImage decodes on
# the CPU only.
#
# The programs need at least the glibc of the system they are built on. Build on the oldest
# distribution to support (for example in an Ubuntu 22.04 container: glibc 2.35).
#
# Environment: LTO (fat), LEVELS ("x86-64-v3 x86-64-v2"), FFMPEG_VERSION (7.1.1),
# FFMPEG_SHA256 (checked when set), SKIP_APPIMAGE=1 (stop after AppDir).
set -eu
cd "$(dirname "$0")/.."
root=$(pwd)
out="$root/target/appimage"
appdir="$out/AppDir"
cache="$out/cache"
levels=${LEVELS:-"x86-64-v4 x86-64-v3 x86-64-v2"}
lto=${LTO:-fat}
ffmpeg_version=${FFMPEG_VERSION:-7.1.1}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
jobs=${JOBS:-$(nproc 2>/dev/null || echo 4)}

command -v cargo >/dev/null 2>&1 || { echo "cargo not found: install Rust from https://rustup.rs" >&2; exit 1; }
rust_ver=$(rustc --version | awk '{print $2}' | cut -d. -f1-2 | cut -d- -f1)
awk -v v="$rust_ver" 'BEGIN { split(v, a, "."); if (a[1] < 1 || (a[1] == 1 && a[2] < 88)) { print "Rust " v " is too old (1.88+ needed): rustup update stable" > "/dev/stderr"; exit 1 } }'

say() { printf '\033[1m→ %s\033[0m\n' "$*"; }

rm -rf "$appdir"
mkdir -p "$appdir/usr/bin" "$appdir/usr/lib" "$appdir/usr/share/divax" "$cache"

# 1. The launcher and the installer, once per processor level. Their RUNPATH finds usr/lib.
for level in $levels; do
  say "launcher and installer for $level (LTO $lto)"
  CARGO_TARGET_DIR="$root/target/linux-$level" \
  CARGO_PROFILE_RELEASE_LTO="$lto" \
  CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
  CARGO_PROFILE_RELEASE_STRIP=symbols \
  RUSTFLAGS="-C target-cpu=$level -C link-arg=-Wl,-rpath,\$ORIGIN/../../lib" \
    cargo build --release -j "$jobs" -p divax-ui -p divax-cli -p divax-debug
  mkdir -p "$appdir/usr/bin/$level"
  cp "$root/target/linux-$level/release/divax" "$appdir/usr/bin/$level/divax-native"
  cp "$root/target/linux-$level/release/divaxctl" "$appdir/usr/bin/$level/divaxctl"
  cp "$root/target/linux-$level/release/divax-debug" "$appdir/usr/bin/$level/divax-debug"
done

# 2. The runtime source the installer compiles the game against (everything but the launcher),
#    with a lock file of its own, its crates, and a stamp that tells setup when its copy is old.
say "runtime source and its crates"
stage="$out/runtime"
rm -rf "$stage"
mkdir -p "$stage/crates"
for c in crates/*/; do
  name=$(basename "$c")
  [ "$name" = "divax-ui" ] && continue
  # The debug tool ships as a binary (below), not as runtime source.
  [ "$name" = "divax-debug" ] && continue
  # crates/platform/{macos,linux,windows}/… keep their layout.
  rsync -a --exclude target --exclude tests --exclude .DS_Store "$c" "$stage/crates/$name/"
done
cp -a assets "$stage/assets"
sed -e '/"crates\/divax-ui",/d' -e '/"crates\/divax-debug",/d' Cargo.toml > "$stage/Cargo.toml"
cp Cargo.lock "$stage/Cargo.lock"
cargo update --workspace --offline --quiet --manifest-path "$stage/Cargo.toml"
cargo vendor --quiet --versioned-dirs --manifest-path "$stage/Cargo.toml" "$stage/vendor" >/dev/null
hash=$(cd "$stage" && find . -path ./vendor -prune -o -type f ! -name STAMP -print | LC_ALL=C sort \
  | xargs sha256sum | sha256sum | cut -c1-12)
stamp="DivaX runtime $version ($hash)"
echo "$stamp" > "$stage/STAMP"
cp -a "$stage" "$appdir/usr/share/divax/runtime"
echo "$stamp" > "$appdir/usr/share/divax/STAMP"

# 3. The Rust toolchain: only what building for this computer needs.
say "Rust toolchain"
sysroot=$(rustc --print sysroot)
host=x86_64-unknown-linux-gnu
rust="$appdir/usr/share/divax/rust"
mkdir -p "$rust/bin" "$rust/lib/rustlib/$host"
cp "$sysroot/bin/cargo" "$sysroot/bin/rustc" "$rust/bin/"
cp "$sysroot"/lib/*.so* "$rust/lib/"
cp -a "$sysroot/lib/rustlib/$host/lib" "$sysroot/lib/rustlib/$host/bin" "$rust/lib/rustlib/$host/"
# rustc's one library beyond glibc.
for dir in /lib/x86_64-linux-gnu /usr/lib/x86_64-linux-gnu /usr/lib64 /usr/lib; do
  if [ -e "$dir/libz.so.1" ]; then cp -L "$dir/libz.so.1" "$rust/lib/"; break; fi
done
rustc -V > "$rust/STAMP"

# 4. The C start-up objects, for linking with rust-lld on systems without a C compiler.
say "start-up objects"
link="$appdir/usr/share/divax/link"
mkdir -p "$link"
for f in Scrt1.o crti.o crtn.o libc_nonshared.a; do
  found=""
  for dir in /usr/lib/x86_64-linux-gnu /usr/lib64 /usr/lib; do
    if [ -f "$dir/$f" ]; then found="$dir/$f"; break; fi
  done
  [ -n "$found" ] || { echo "$f not found: install glibc's development package" >&2; exit 1; }
  cp "$found" "$link/"
done

# 5. FFmpeg: libavcodec with the H.264 decoder only (LGPL, no GPL parts), and libavutil.
say "FFmpeg $ffmpeg_version (H.264 decoder)"
ffbuild="$cache/ffmpeg-$ffmpeg_version-build"
# Needed by both builds below, also when the software one is already in the cache.
asm=""
command -v nasm >/dev/null || { asm="--disable-x86asm"; echo "nasm not found: FFmpeg's decoder is built in plain C" >&2; }
if [ ! -f "$ffbuild/.done" ]; then
  tarball="$cache/ffmpeg-$ffmpeg_version.tar.xz"
  [ -f "$tarball" ] || curl -fL --retry 3 -o "$tarball" "https://ffmpeg.org/releases/ffmpeg-$ffmpeg_version.tar.xz"
  if [ -n "${FFMPEG_SHA256:-}" ]; then
    echo "$FFMPEG_SHA256  $tarball" | sha256sum -c -
  fi
  rm -rf "$cache/ffmpeg-$ffmpeg_version" "$ffbuild"
  tar -xJf "$tarball" -C "$cache"
  # FFmpeg 7.1's H.264 SEI code calls into aom_film_grain.c, which its Makefile only builds
  # for HEVC: with H.264 alone libavcodec would be left with an undefined symbol and not load.
  sed -i 's/^\(OBJS-$(CONFIG_H264_SEI) *+= h264_sei.o h2645_sei.o\)$/\1 aom_film_grain.o/' \
    "$cache/ffmpeg-$ffmpeg_version/libavcodec/Makefile"
  (
    cd "$cache/ffmpeg-$ffmpeg_version"
    ./configure --prefix="$ffbuild" --enable-shared --disable-static --enable-pic \
      --disable-programs --disable-doc --disable-debug --disable-autodetect --disable-network \
      --disable-everything --enable-decoder=h264 --enable-parser=h264 \
      --disable-avdevice --disable-avformat --disable-avfilter --disable-swscale \
      --disable-swresample $asm
    make -j"$(nproc)"
    make install
  )
  touch "$ffbuild/.done"
fi
# Under their sonames (libavcodec.so.61, libavutil.so.59), as DivaX opens them.
for name in avcodec avutil; do
  so=$(ls "$ffbuild/lib/" | grep -E "^lib$name\.so\.[0-9]+\$" | head -n 1)
  cp -L "$ffbuild/lib/$so" "$appdir/usr/lib/"
done
# A libavcodec that references FFmpeg's own internals it lacks would fail to load at run time.
if nm -D --undefined-only "$appdir/usr/lib/"libavcodec.so.* | grep -q ' ff_'; then
  echo "libavcodec has undefined FFmpeg symbols:" >&2
  nm -D --undefined-only "$appdir/usr/lib/"libavcodec.so.* | grep ' ff_' >&2
  exit 1
fi

# 5b. The same FFmpeg with GPU (VA-API) H.264 decoding. Hardware video is the default,
#     not an option: `usr/lib/ffmpeg-hw/` is tried before `usr/lib/`, and only a machine
#     whose driver cannot load it (no libva, an unsupported GPU) falls back to the
#     software pair. When the build host has libva's headers they are used; when it has
#     only the runtime libraries, libva's headers are fetched and linked against those,
#     so building the AppImage never needs a `-dev` package.
hwbuild="$cache/ffmpeg-$ffmpeg_version-hw"
va_cflags=""
va_ldflags=""
if [ ! -f "$hwbuild/.done" ] && ! { command -v pkg-config >/dev/null 2>&1 && pkg-config --exists libva 2>/dev/null; }; then
  va_version=2.24.0
  va_src="$cache/libva-$va_version"
  va_link="$cache/libva-link"
  if [ ! -f "$va_src/va/va.h" ]; then
    mkdir -p "$va_src"
    curl -fL --retry 3 -o "$cache/libva-$va_version.tar.gz" \
      "https://gitlab.freedesktop.org/libva/libva/-/archive/$va_version/libva-$va_version.tar.gz"
    tar -xzf "$cache/libva-$va_version.tar.gz" -C "$va_src" --strip-components=1
  fi
  mkdir -p "$va_link"
  for lib in libva libva-drm; do
    so=$(ldconfig -p 2>/dev/null | awk -v pat="$lib.so.2" '$1 == pat { print $NF; exit }')
    [ -n "$so" ] && ln -sf "$so" "$va_link/$lib.so"
  done
  if [ -f "$va_src/va/va.h" ] && [ -e "$va_link/libva.so" ]; then
    va_cflags="-I$va_src"
    va_ldflags="-L$va_link"
  fi
fi
# A cached VA-API build is enough on its own: the headers are only needed to make a new one.
if [ -f "$hwbuild/.done" ] || [ -n "$va_cflags" ] || { command -v pkg-config >/dev/null 2>&1 && pkg-config --exists libva 2>/dev/null; }; then
  say "FFmpeg $ffmpeg_version (H.264 decoder, VA-API)"
  if [ ! -f "$hwbuild/.done" ]; then
    rm -rf "$hwbuild"
    (
      cd "$cache/ffmpeg-$ffmpeg_version"
      make distclean >/dev/null 2>&1 || true
      ./configure --prefix="$hwbuild" --enable-shared --disable-static --enable-pic \
        --disable-programs --disable-doc --disable-debug --disable-autodetect --disable-network \
        --disable-everything --enable-decoder=h264 --enable-parser=h264 \
        --enable-vaapi --enable-hwaccel=h264_vaapi \
        --extra-cflags="$va_cflags" --extra-ldflags="$va_ldflags" \
        --disable-avdevice --disable-avformat --disable-avfilter --disable-swscale \
        --disable-swresample $asm
      make -j"$(nproc)"
      make install
    )
    touch "$hwbuild/.done"
  fi
  mkdir -p "$appdir/usr/lib/ffmpeg-hw"
  for name in avcodec avutil; do
    so=$(ls "$hwbuild/lib/" | grep -E "^lib$name\.so\.[0-9]+\$" | head -n 1)
    cp -L "$hwbuild/lib/$so" "$appdir/usr/lib/ffmpeg-hw/"
  done
  if nm -D --undefined-only "$appdir/usr/lib/ffmpeg-hw/"libavcodec.so.* | grep -q ' ff_'; then
    echo "the VA-API libavcodec has undefined FFmpeg symbols:" >&2
    nm -D --undefined-only "$appdir/usr/lib/ffmpeg-hw/"libavcodec.so.* | grep ' ff_' >&2
    exit 1
  fi
else
  echo "no libva headers: the AppImage ships FFmpeg without GPU decoding" >&2
fi

# 6. Keyboard handling the windows open at run time (not on every system).
for lib in libxkbcommon.so.0 libxkbcommon-x11.so.0; do
  for dir in /lib/x86_64-linux-gnu /usr/lib/x86_64-linux-gnu /usr/lib64 /usr/lib; do
    if [ -e "$dir/$lib" ]; then cp -L "$dir/$lib" "$appdir/usr/lib/"; break; fi
  done
done

# 7. AppRun, the desktop entry and the icon.
cat > "$appdir/AppRun" <<'APPRUN'
#!/bin/sh
# Start DivaX Native's launcher (or `divaxctl` with "divaxctl" as first argument), built for the
# best processor level this computer has: x86-64-v3 (AVX2) or x86-64-v2 (SSE4.2).
here=$(dirname "$(readlink -f "$0")")
export APPDIR="${APPDIR:-$here}"
# Where FFmpeg lives: `usr/lib/ffmpeg-hw` (GPU decoding) is tried before `usr/lib`, and a
# machine whose driver cannot load it uses the software pair beside it.
export DIVAX_LIB_DIR="${DIVAX_LIB_DIR:-$APPDIR/usr/lib}"
level=${DIVAX_CPU_LEVEL:-}
if [ -z "$level" ]; then
  flags=$(grep -m1 '^flags' /proc/cpuinfo)
  has() { case " $flags " in *" $1 "*) return 0;; esac; return 1; }
  if has avx512f && has avx512bw && has avx512cd && has avx512dq && has avx512vl \
     && [ -d "$APPDIR/usr/bin/x86-64-v4" ]; then
    level=x86-64-v4
  elif has avx2 && has fma && has bmi1 && has bmi2 && has movbe && has f16c && has abm \
     && [ -d "$APPDIR/usr/bin/x86-64-v3" ]; then
    level=x86-64-v3
  elif has sse4_2 && has popcnt && has ssse3 && has cx16; then
    level=x86-64-v2
  else
    echo "DivaX Native needs a processor with SSE4.2." >&2
    exit 1
  fi
fi
if [ "${1:-}" = divaxctl ]; then
  shift
  exec "$APPDIR/usr/bin/$level/divaxctl" "$@"
fi
if [ "${1:-}" = divax-debug ]; then
  shift
  exec "$APPDIR/usr/bin/$level/divax-debug" "$@"
fi
exec "$APPDIR/usr/bin/$level/divax-native" "$@"
APPRUN
chmod +x "$appdir/AppRun"
cat > "$appdir/divax-native.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=DivaX Native
Comment=Install and play Project DIVA X from your own copy
Exec=divax-native
Icon=divax-native
Categories=Game;
Terminal=false
X-AppImage-Version=$version
DESKTOP
cp assets/icon.png "$appdir/divax-native.png"
ln -sf divax-native.png "$appdir/.DirIcon"

say "AppDir: $(du -sh "$appdir" | cut -f1)"
[ "${SKIP_APPIMAGE:-0}" = 1 ] && exit 0

# 8. The AppImage, with zstd-compressed squashfs.
tool="$cache/appimagetool-x86_64.AppImage"
if [ ! -x "$tool" ]; then
  curl -fL --retry 3 -o "$tool" \
    https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage
  chmod +x "$tool"
fi
image="$out/DivaX_Native-$version-x86_64.AppImage"
rm -f "$image"
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$tool" --comp zstd --no-appstream "$appdir" "$image"
say "$image ($(du -h "$image" | cut -f1))"
