# Networking patches

Run `sh desktop/build.sh` from the repository root. The [preparation
script](prepare.sh) verifies each crates.io archive against the
[desktop lockfile](../../desktop/Cargo.lock) and applies these patches to
fresh copies under `target/build`. The build checks that Cargo selected
all three copies before it enables the app. The registry cache remains
unmodified.

- [iroh 1.7.0](iroh-1.7.0.patch) disables the default and staging relay
  maps. Damson supplies the approved relay addresses.
- [n0-mainline 0.8.1](https://crates.io/crates/n0-mainline/0.8.1) checks the
  destination of every outgoing DHT datagram, including referrals. It rejects
  nonpublic IPv4 addresses, IPv6, ports below 1024 and packets over 2048 bytes.
- [noq-proto 1.7.0](https://crates.io/crates/noq-proto/1.7.0) requeues
  unacknowledged stream data when a path is abandoned. Otherwise the receiver
  can wait for loss detection on the old path even after the relay is ready.
  Each peer handles its own outgoing data. Apply the patch on both ends.
