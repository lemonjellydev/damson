# Contributing to Damson

To install Damson or build it for yourself, see [Install Damson](docs/install.md).

## Build the desktop app

Install Rust 1.95 or later and the [AWS-LC build tools](https://aws.github.io/aws-lc-rs/requirements/).
Use a POSIX shell with Git, tar and either shasum or sha256sum. Run the
commands from the repository root.

| Platform | Prerequisites | Command | Output |
| --- | --- | --- | --- |
| macOS 14.4 or later | Xcode command line tools | `sh desktop/build.sh` | `target/Damson.app` |
| Windows x64 | x64 MSVC Rust toolchain, C++ build tools, Windows SDK, NASM and Git Bash | `sh desktop/build.sh` in Git Bash | `target/Damson/damson.exe` |

The script builds the app and its media helpers using the lockfiles.
On macOS it assembles and ad hoc signs the app and sandboxed services
locally. No Apple developer account is required. On Windows, keep both
helper executables beside the app. Move the previous output before
rebuilding. Use the script for runnable builds. A plain Cargo build lacks
the [networking patches](relay/patches/BUILD.md) and stops at startup.

### Cross-compile Windows x64 on macOS

Use the `x86_64-pc-windows-gnullvm` Rust target, Clang and NASM. Supply
the MinGW-w64 headers and the directory containing the Windows x64
import libraries. The x64 build uses MinGW-w64 14.0.0 headers and
`libwindows.a` from [windows_x86_64_gnullvm 0.52.6](https://crates.io/crates/windows_x86_64_gnullvm/0.52.6).
Use paths without spaces.
The cross-build uses Rust's LLD to create COFF archives and link the
static runtime. The app and its two x64 media helpers go in `target/Damson`.

```sh
sh desktop/windows/cross.sh "$headers" "$libraries"
```

The cross-build script only produces x64 files. For Windows on Arm, build
the [native media helpers](#media-previews) separately and include them
alongside the x64 files.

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
sh desktop/build.sh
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

### Local macOS app

Run `sh desktop/build.sh` to build the app and its XPC services together.
The script adds the microphone permission description and packages the
same helper as three XPC services. It checks each service's App Sandbox
entitlement and verifies the ad hoc signature before placing `Damson.app`
in the output directory. Both executables have to target the version of
macOS in `desktop/macos/Info.plist`. To change it, also update the two
`build.rs` files and rebuild both. An existing app stays intact.

Verify that an incoming MP4 shows a still frame until Play is selected.
Check pause, seek, mute and replay. Verify that an incoming call pauses
playback and that ending the call leaves the video paused. If a decoder
is unavailable, the recipient can still save the file.

## Desktop routing

To volunteer server capacity, see [Run a volunteer relay](relay/operator/README.md).

The desktop retrieves a [signed relay list](docs/relays-v1.txt) from
GitHub Pages. It checks the signing authority against the public key
compiled into the app. If the download fails, Damson can use a verified
cached list. Without two available operators it cannot create an invitation.
Keep development relay addresses out of user builds.

An invitation identifies two operators by number. Keep each number bound
to its original operator. Remove a relay by retiring its number. The
[verifier](desktop/src/runtime/routing/roster.rs) checks signatures,
revisions and hostnames before a new list can replace the cached copy.
Use public IPv4 addresses for Mainline bootstrap nodes. Isolated tests
can pass loopback nodes to `Links::new` directly.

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
Keep the version, Windows archive name and executable path in
[agenthub.json](agenthub.json) consistent with the Windows package.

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
