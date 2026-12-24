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
Connections are limited to one computer. Contacts live in memory and
callers supply the profile credentials.

The transport is experimental. Use disposable identities. A listening
peer can expose its certificate before authenticating the caller.

## Development

See [Contributing](CONTRIBUTING.md) for build requirements and checks.

## License

[GNU General Public License, version 3 only](LICENSE).
