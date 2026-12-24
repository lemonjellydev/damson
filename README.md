# Damson

Damson is a desktop messenger for gaming friends, currently in development.
This repository contains the Rust libraries behind direct messaging.
There is no desktop release yet.

## Messaging core

[`damson-core`](src/lib.rs) tracks outgoing messages, matches delivery
receipts and rejects conflicting duplicates. A message stays unconfirmed
until its receipt has been saved.

The [history interface](src/history.rs) supports per-profile storage.
The default [SQLite adapter](src/sqlite.rs) requires a caller-supplied
record protection implementation. Disable the `sqlite` feature to use
the delivery logic without SQLite.

## Development

See [Contributing](CONTRIBUTING.md) for build requirements and checks.

## License

[GNU General Public License, version 3 only](LICENSE).
