# Contributing to Damson

## Build and test

Use Rust 1.95 or later with rustfmt and Clippy. Windows builds SQLite
from the source bundled with the Rust binding. Other platforms link to
the system SQLite library. Install the SQLite development files if
needed. SQLite 3.45.3 or later is recommended.

Run the following commands from the repository root.

```sh
cargo fmt --check
cargo test --locked
cargo test --locked --no-default-features
cargo test --locked --all-features
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --no-default-features -- -D warnings
cargo clippy --locked --all-targets --all-features -- -D warnings
```

Encrypted history and transport build AWS-LC from source.
The transport also uses rustls and has its own lockfile. Install the [AWS-LC build prerequisites](https://aws.github.io/aws-lc-rs/requirements/).
Run these checks for transport changes and changes to shared messaging behavior.

```sh
cargo fmt --manifest-path transport/Cargo.toml --check
cargo test --locked --manifest-path transport/Cargo.toml
cargo clippy --locked --manifest-path transport/Cargo.toml --all-targets -- -D warnings
```

The relay connector has a separate lockfile. Run its checks when changing
the connector or the transport stream interface.

```sh
cargo fmt --manifest-path relay/Cargo.toml --check
cargo test --locked --manifest-path relay/Cargo.toml
cargo clippy --locked --manifest-path relay/Cargo.toml --all-targets -- -D warnings
```

These tests cover local policy and shutdown. For changes to connections,
use isolated local relays to check pairing, interrupted sends, reconnects
and operator outages. Include a relay with a hostname that resolves
only through the test network's DNS configuration. Verify that both
registrations succeed, a message receives a delivery receipt, and no
query reaches a fallback nameserver. A numeric address skips DNS.

The desktop app uses Slint and has its own lockfile. On macOS, install
the Xcode command line tools. For 64-bit x86 Windows, use a C/C++ toolchain
with Windows headers and install [NASM](https://www.nasm.us/) on the build
path. Damson disables prebuilt AWS-LC assembly objects. See the
[Windows prerequisites](https://aws.github.io/aws-lc-rs/requirements/windows.html).

Run the following checks after changes to the app or its local libraries.

```sh
cargo fmt --manifest-path desktop/Cargo.toml --check
cargo test --locked --manifest-path desktop/Cargo.toml
cargo clippy --locked --manifest-path desktop/Cargo.toml --all-targets -- -D warnings
cargo build --locked --release --manifest-path desktop/Cargo.toml
```

### Picture previews

The desktop runs picture decoders in a separate process. Check the
helper independently and test previews in the packaged application.

```sh
cargo fmt --manifest-path desktop/preview/Cargo.toml --check
cargo test --locked --manifest-path desktop/preview/Cargo.toml --all-features
cargo clippy --locked --manifest-path desktop/preview/Cargo.toml --all-features --all-targets -- -D warnings
```

Use a decoder built for the Windows host architecture, including when
the desktop runs under emulation. Place the x64 decoder beside `damson.exe`
as `damson-preview.exe` and the Arm64 decoder as `damson-preview-arm64.exe`.
A package can include both. Without a matching decoder, users can still
save files. Place the matching decoder beside the test executable when
running the desktop tests on Windows.

```sh
cargo build --locked --release --manifest-path desktop/preview/Cargo.toml --bin damson-preview
```

On macOS, build the XPC service.

```sh
cargo build --locked --release --manifest-path desktop/preview/Cargo.toml --features xpc --bin damson-picture-service
```

Create `Contents/XPCServices/org.damson.PictureDecoder.xpc/Contents`
in the application bundle. Copy `desktop/preview/Info.plist` into that
directory and place `damson-picture-service` in its `MacOS` subdirectory.
Sign the XPC service with `desktop/preview/preview.entitlements` before
signing the application. Keep the service sandboxed.

## Desktop routing

Keep the default build local. A routed build supplies a trusted relay
table and Mainline bootstrap nodes in [the routing module](desktop/src/runtime/routing/mod.rs).
Use public IPv4 addresses for bootstrap nodes. A local or reserved address
invalidates the entire table. Isolated tests can supply loopback nodes to
`Links::new` directly.

Operator numbers are part of the protocol. Keep each number bound to
the same operator. Only HTTPS relay URLs are accepted by the deployment
configuration.

Use isolated nodes and disposable profiles for integration tests.
Mainline can follow referrals beyond its bootstrap nodes. Restrict
outbound traffic independently. Check pairing with the primary relay
unavailable, restart both profiles with queued messages, then interrupt
both paths during a conversation. Check that each message arrives once
and remains unconfirmed until the matching receipt. Verify that blocking
or removing the friend prevents reconnection.

For direct paths, count traffic on both the peer sockets and relays.
Verify that pending contacts receive no probes. Drop direct traffic
during a conversation and check delivery through the relay. Repeat
with a change of network and verify that the old socket stops sending
when the selected source address changes.

## Changes

Keep changes focused. Include a regression test for bug fixes and update
documentation when behavior changes. Explain dependency changes and keep
unrelated updates out of the lockfile. Use short commit subjects in the
form `type(scope): summary`.

Use synthetic data in tests. Keep credentials, chat logs, local paths and
personal information out of commits, screenshots and reports.

Contributions are licensed under [GPL version 3 only](LICENSE).

## Reporting problems

Include the affected revision, platform, steps to reproduce and expected
behavior. For security issues, contact the maintainer privately. If no
private reporting channel is listed, request one without disclosing details.
