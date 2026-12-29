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

### Media previews

The desktop runs image and video decoders in separate processes. Check the
helpers independently and test previews in the packaged application.

```sh
cargo fmt --manifest-path desktop/preview/Cargo.toml --check
cargo test --locked --manifest-path desktop/preview/Cargo.toml --all-features
cargo clippy --locked --manifest-path desktop/preview/Cargo.toml --all-features --all-targets -- -D warnings
```

On Windows, build both helpers for the host architecture, including when
the desktop runs under emulation.

```sh
cargo build --locked --release --manifest-path desktop/preview/Cargo.toml --bin damson-preview
cargo build --locked --release --manifest-path desktop/preview/Cargo.toml --features clip --bin damson-clip
```

Place the matching pair beside `damson.exe` and beside the desktop test
executable. A package can include both architectures.

| Windows host | Images and shared screens | MP4 thumbnails and playback |
| --- | --- | --- |
| x64 | `damson-preview.exe` | `damson-clip.exe` |
| Arm64 | `damson-preview-arm64.exe` | `damson-clip-arm64.exe` |

On macOS, build the XPC executable once.

```sh
cargo build --locked --release --manifest-path desktop/preview/Cargo.toml --features xpc --bin damson-picture-service
```

### Local macOS app

Build the desktop and XPC executable as shown above. From the repository
root, supply a reverse DNS identifier, the two executable paths and an
existing output directory. These paths assume Cargo's default target directories.

```sh
sh desktop/macos/bundle.sh org.example.Damson \
    "$PWD/desktop/target/release/damson" \
    "$PWD/desktop/preview/target/release/damson-picture-service" \
    "$PWD/desktop/target"
```

The script adds the microphone permission description and packages the
same helper as three XPC services. It checks each service's App Sandbox
entitlement and verifies the ad hoc signature before placing `Damson.app`
in the output directory. Both executables have to target the version of
macOS in `desktop/macos/Info.plist`. To change it, also update the two
`build.rs` files and rebuild both. An existing app stays intact. Use
this build only for local testing.

Verify that an incoming MP4 shows a still frame until Play is selected.
Check pause, seek, mute and replay. Verify that an incoming call pauses
playback and that ending the call leaves the video paused. If a decoder
is unavailable, the recipient can still save the file.

## Desktop routing

To volunteer server capacity, see [Run a volunteer relay](relay/operator/README.md).

Keep the default build local. For Internet deployments, apply the
[networking patches](relay/patches/BUILD.md) and supply a trusted relay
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

Keep a call active over a direct connection while the relay is offline
long enough for its path to expire. Restore the relay and verify that
the same session regains its backup. Then interrupt direct traffic.
Check that audio resumes in both directions without redialing and that
each message arrives once.

The [AgentHub integration](AGENTHUB.md) uses the desktop binary.
Keep the version, archive names and executable paths in [agenthub.json](agenthub.json)
consistent with the native packages.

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
