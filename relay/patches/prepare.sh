#!/bin/sh
# Apply only to verified Cargo archives. Never modify the shared registry.
set -eu
[ "$#" -eq 1 ] && [ -f desktop/Cargo.lock ] || exit 1
platform=$1
cache=${CARGO_HOME:-"$HOME/.cargo"}/registry/cache
if [ ! -f "$cache/index.crates.io-1949cf8c6b5b557f/iroh-1.7.0.crate" ] ||
   [ ! -f "$cache/index.crates.io-1949cf8c6b5b557f/noq-proto-1.7.0.crate" ] ||
   [ ! -f "$cache/index.crates.io-1949cf8c6b5b557f/n0-mainline-0.8.1.crate" ]; then
    cargo fetch --locked --manifest-path desktop/Cargo.toml --target "$platform" >&2
fi
mkdir -p target/build
work=$(mktemp -d target/build/network.XXXXXXXX)
for package in iroh-1.7.0 n0-mainline-0.8.1 noq-proto-1.7.0; do
    archive="$cache/index.crates.io-1949cf8c6b5b557f/$package.crate"
    cp "$archive" "$work/$package.crate"
    expected=$(awk -v name="${package%-*}" -v version="${package##*-}" '
        { sub(/\r$/, "") }
        /^name = / { current = $3 }
        /^version = / { release = $3 }
        /^checksum = / && current == "\"" name "\"" && release == "\"" version "\"" {
            gsub(/"/, "", $3)
            print $3
        }
    ' desktop/Cargo.lock)
    if command -v sha256sum >/dev/null; then
        actual=$(sha256sum < "$work/$package.crate")
    else
        actual=$(shasum -a 256 < "$work/$package.crate")
    fi
    [ "${#expected}" = 64 ] && [ "${actual%% *}" = "$expected" ] || {
        echo "Checksum mismatch for $package" >&2
        exit 1
    }
    tar -xzf "$work/$package.crate" -C "$work"
    git apply --no-index --whitespace=error --directory="$work/$package" \
        "relay/patches/$package.patch" >&2
done
printf '%s\n' "$work"
