# Contributing to Damson

## Build and test

Use Rust 1.95 or later with rustfmt and Clippy. The default core build
links to the system SQLite library. Install the SQLite development files
if your platform does not include them. SQLite 3.45.3 or later is recommended.

Run the following commands from the repository root.

```sh
cargo fmt --check
cargo test --locked
cargo test --locked --no-default-features
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --no-default-features -- -D warnings
```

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
