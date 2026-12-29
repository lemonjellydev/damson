#!/bin/sh
# Build the desktop and the media helpers used by the current platform.
set -eu

fail() {
    echo "$1" >&2
    exit 1
}

[ "$#" -eq 0 ] && [ -f desktop/preview/Cargo.toml ] ||
    fail "Run sh desktop/build.sh from the repository root."
host=$(rustc -vV) || exit 1
host=$(printf '%s\n' "$host" | awk '$1 == "host:" {print $2}')
platform=${CARGO_BUILD_TARGET:-$host}
case "$platform" in
    aarch64-apple-darwin|x86_64-apple-darwin)
        [ "$platform" = "$host" ] || fail "Build on the target Mac."
        output=target/Damson.app
        MACOSX_DEPLOYMENT_TARGET=$(plutil -extract LSMinimumSystemVersion raw -o - desktop/macos/Info.plist)
        export MACOSX_DEPLOYMENT_TARGET
        ;;
    x86_64-pc-windows-msvc|x86_64-pc-windows-gnullvm)
        output=target/Damson
        export LIBSQLITE3_FLAGS="-USQLITE_ENABLE_LOAD_EXTENSION SQLITE_OMIT_LOAD_EXTENSION"
        ;;
    *) fail "Use macOS or an x64 Windows toolchain." ;;
esac
[ ! -e "$output" ] && [ ! -L "$output" ] || fail "Move the existing $output before rebuilding."

export AWS_LC_SYS_USE_SYSTEM=0 AWS_LC_SYS_PREBUILT_NASM=0

build() {
    cargo build --locked --release --target "$platform" --target-dir target/build "$@"
}
work=$(sh relay/patches/prepare.sh "$platform")
[ -d "$work" ] || fail "Could not prepare the networking dependencies."
network="paths=[\"$work/iroh-1.7.0\",\"$work/n0-mainline-0.8.1\",\"$work/noq-proto-1.7.0\"]"
tree=$(cargo --config "$network" tree --locked --target "$platform" --prefix none \
    --manifest-path desktop/Cargo.toml)
tree=$(printf '%s\n' "$tree" | tr '\\' '/')
for package in iroh-1.7.0 n0-mainline-0.8.1 noq-proto-1.7.0; do
    case "$tree" in
        *"/$work/$package)"*) ;;
        *) fail "Cargo did not select the patched $package." ;;
    esac
done
DAMSON_NETWORK_PATCHES=1 cargo --config "$network" build --locked --release --target "$platform" \
    --target-dir target/build --manifest-path desktop/Cargo.toml --bin damson
binaries="$PWD/target/build/$platform/release"
helpers=desktop/preview/Cargo.toml
if [ "$output" = target/Damson.app ]; then
    build --manifest-path "$helpers" --features xpc --bin damson-picture-service
    sh desktop/macos/bundle.sh org.damson.Damson "$binaries/damson" \
        "$binaries/damson-picture-service" "$PWD/target"
else
    build --manifest-path "$helpers" --bin damson-preview
    build --manifest-path "$helpers" --features clip --bin damson-clip
    mkdir "$output"
    cp "$binaries/damson.exe" "$binaries/damson-preview.exe" "$binaries/damson-clip.exe" \
        LICENSE NOTICE.md desktop/fonts/OFL-Scada.txt "$output/"
fi
printf 'Built %s\n' "$output"
