# Networking dependencies for Internet builds

The local desktop build needs no patches. For an Internet deployment, apply
both patches before building the desktop. They leave the dependency graph
and wire format unchanged.

- [n0-mainline 0.8.1](https://crates.io/crates/n0-mainline/0.8.1) checks the
  destination of every outgoing DHT datagram, including referrals. It rejects
  nonpublic IPv4 addresses, IPv6, ports below 1024 and packets over 2048 bytes.
- [noq-proto 1.7.0](https://crates.io/crates/noq-proto/1.7.0) requeues
  unacknowledged stream data when a path is abandoned. Otherwise the receiver
  can wait for loss detection on the old path even after the relay is ready.
  Each peer handles its own outgoing data. Apply the patch on both ends.

## Prepare the sources

Use the original `.crate` archives from crates.io or the Cargo registry cache.
Verify their SHA-256 checksums against [the desktop lockfile](../../desktop/Cargo.lock).
The commands below extract both archives into `damson-deps` beside the
repository and leave the registry cache unchanged.

Run these commands from the Damson repository root in a POSIX shell. Set
`archives` to the directory containing the two verified archives.

```sh
(
    set -eu
    for package in n0-mainline-0.8.1 noq-proto-1.7.0; do
        test -f "$archives/$package.crate" && test -r "$archives/$package.crate" || {
            echo "Missing or unreadable archive for $package" >&2
            exit 1
        }
    done
    mkdir ../damson-deps
    for package in n0-mainline-0.8.1 noq-proto-1.7.0; do
        tar -xzf "$archives/$package.crate" -C ../damson-deps
        git -C "../damson-deps/$package" apply --no-index --whitespace=error \
            "$PWD/relay/patches/$package.patch"
    done
)
```

## Build and verify

Run all three commands with the same overrides. Cargo resolves these paths
from the current directory. Check that the output lists the extracted
directories for both packages. Use the same options for each desktop target.

```sh
overrides='paths=["../damson-deps/n0-mainline-0.8.1","../damson-deps/noq-proto-1.7.0"]'
cargo --config "$overrides" tree --locked --manifest-path desktop/Cargo.toml
cargo --config "$overrides" test --locked --manifest-path desktop/Cargo.toml
cargo --config "$overrides" build --locked --release --manifest-path desktop/Cargo.toml
```

## Test with isolated nodes

The overrides supply no operator list or bootstrap nodes. The Mainline
patch rejects loopback destinations. For the [isolated routing checks](../../CONTRIBUTING.md#desktop-routing)
with local discovery nodes, apply only the QUIC override and restrict
outbound traffic to the test network.

```sh
cargo --config 'paths=["../damson-deps/noq-proto-1.7.0"]' test --locked --manifest-path desktop/Cargo.toml
```

Test a direct call with both peers updated. After a relay outage, wait
for the backup to return and interrupt direct traffic. Verify that speech
resumes in both directions in the same call and queued text arrives
exactly once. Repeat with both patches on the intended Internet build.

The changes are dated December 29, 2026. Preserve the upstream notices for
[n0-mainline](n0-mainline-0.8.1-MIT.txt) and
[noq-proto](noq-proto-1.7.0-MIT.txt) in distributions using the patches.
