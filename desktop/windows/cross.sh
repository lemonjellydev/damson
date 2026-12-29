#!/bin/sh
# Cross-compile the x64 Windows desktop from macOS with Clang and Rust's LLD.
set -eu

[ "$#" -eq 2 ] || {
    echo 'Usage: sh desktop/windows/cross.sh mingw-headers import-libraries' >&2
    exit 1
}
headers=$(cd "$1" && pwd -P)
libs=$(cd "$2" && pwd -P)
host=$(rustc -vV | awk '$1 == "host:" {print $2}')
sysroot=$(rustc --print sysroot)
case "$host" in
    *-apple-darwin) ;;
    *) echo "Run on macOS" >&2; exit 1 ;;
esac
case "$headers$libs$PWD" in
    *[[:space:]]*) echo 'Use paths without spaces for cross-compilation' >&2; exit 1 ;;
esac
export LLD_COFF="$sysroot/lib/rustlib/$host/bin/rust-lld"
test -x "$LLD_COFF"
test -f "$headers/windows.h"
test -f "$libs/libwindows.a"
command -v nasm >/dev/null
export CARGO_TARGET_DIR="$PWD/target/build"
export CARGO_BUILD_TARGET=x86_64-pc-windows-gnullvm
export CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER=rust-lld
export CC_x86_64_pc_windows_gnullvm=clang
export AR_x86_64_pc_windows_gnullvm="$PWD/desktop/windows/coff-ar.sh"
export CFLAGS_x86_64_pc_windows_gnullvm="--target=x86_64-w64-windows-gnu -isystem $headers -ffile-prefix-map=$headers=/include -ffile-prefix-map=$PWD=/src ${CFLAGS_x86_64_pc_windows_gnullvm:-}"
export AWS_LC_SYS_CMAKE_BUILDER=0
export CARGO_PROFILE_RELEASE_STRIP=symbols
export RUSTFLAGS="-Clinker-flavor=ld.lld -Clink-self-contained=yes -Ctarget-feature=+crt-static -Lnative=$libs ${RUSTFLAGS:-} --remap-path-prefix=$PWD=/src"
exec sh desktop/build.sh
