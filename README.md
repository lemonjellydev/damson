# Damson

Damson is a desktop messenger for gaming friends, currently in development.
This repository contains the Rust libraries behind direct messaging.
There is no desktop release yet.

## Messaging core

[`damson-core`](src/lib.rs) tracks outgoing messages, matches delivery
receipts and rejects conflicting duplicates. A message stays unconfirmed
until its receipt has been saved.

The [history interface](src/history.rs) supports per-profile storage.
The [SQLite adapter](src/sqlite.rs) stores protected messages and receipts
in local order. Enable `encrypted-history` for [authenticated record
encryption](src/sqlite/protection.rs) with a per-profile key. The database
still exposes record sizes, order and which records belong together.
Older schemas cannot be opened with this version.

## Local transport

[`damson-transport`](transport/src/lib.rs) provides temporary invitations,
mutual authentication and encrypted message exchange over loopback.
Connections are limited to one computer. Each profile has an ML-DSA-65
signing key. The TLS 1.3 handshake requires X25519MLKEM768, and messages
use AES-256-GCM. Pairing uses a fresh invitation key. The requester
discloses a public key and display name to the inviter before approval.

Use disposable profiles. The separate prearranged certificate API exposes
the listening certificate to a connecting peer before authentication.

## Development

See [Contributing](CONTRIBUTING.md) for build requirements and checks.

## License

[GNU General Public License, version 3 only](LICENSE).
