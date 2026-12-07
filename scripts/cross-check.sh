#!/bin/sh
# Type-check the workspace for Linux and Windows from a Mac, without a cross linker.
#
#   scripts/cross-check.sh                    # both targets
#   scripts/cross-check.sh x86_64-pc-windows-msvc
#
# `cargo check` needs only the target's standard library, but it has to come from
# the same rustc build that compiles the code: Homebrew's rustc refuses the official
# rust-std tarballs (different metadata hash). So this downloads the official
# toolchain of the same version once into target/cross-toolchain and uses it.
# Nothing outside target/ is touched. Needs network the first time and after
# `cargo fetch` for new dependencies.
set -eu
cd "$(dirname "$0")/.."
ver="${DIVAX_RUST_VERSION:-$(rustc --version | cut -d' ' -f2)}"
host="$(rustc -vV | sed -n 's/^host: //p')"
targets="${*:-x86_64-unknown-linux-gnu x86_64-pc-windows-msvc}"
tc="$PWD/target/cross-toolchain/$ver"
dl="$PWD/target/cross-toolchain/dl"
mkdir -p "$dl"

fetch() { # component target
    name="$1-$ver-$2"
    [ -f "$dl/$name.tar.xz" ] || curl -sfL -o "$dl/$name.tar.xz" "https://static.rust-lang.org/dist/$name.tar.xz"
    rm -rf "$dl/$name"
    tar -xf "$dl/$name.tar.xz" -C "$dl"
    "$dl/$name/install.sh" --prefix="$tc" --disable-ldconfig >/dev/null
}

if [ ! -x "$tc/bin/rustc" ]; then
    echo "→ fetching rustc $ver for $host into $tc"
    fetch rustc "$host"
    fetch rust-std "$host"
fi
for t in $targets; do
    if [ ! -d "$tc/lib/rustlib/$t" ]; then
        echo "→ fetching rust-std $ver for $t"
        fetch rust-std "$t"
    fi
done

cargo fetch $(for t in $targets; do printf -- '--target %s ' "$t"; done) >/dev/null 2>&1 || true
stub="$PWD/target/cross-toolchain/pkgconfig"
mkdir -p "$stub"
printf 'Name: fontconfig\nDescription: check-only stub\nVersion: 2.15.0\nLibs: -lfontconfig\nCflags:\n' > "$stub/fontconfig.pc"
status=0
for t in $targets; do
    echo "== cargo check --target $t"
    # fontconfig (Slint's Linux font backend) asks pkg-config for a Linux sysroot.
    # Nothing is linked by `cargo check`, so a stub .pc file answers it.
    PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_PATH="$stub" PKG_CONFIG_LIBDIR="$stub" RUSTC="$tc/bin/rustc" cargo check --offline --keep-going \
        --workspace --all-targets --target "$t" --target-dir target/xcheck || status=1
done
exit $status
