# Third-party software

Damson is licensed under the [GNU General Public License, version 3 only](LICENSE).
The libraries, fonts and other materials it uses retain their own licenses.
See [NOTICE.md](NOTICE.md) for the application copyright and credits.

## Desktop components

The table lists the main components and the license options used by Damson.
The [desktop lockfile](desktop/Cargo.lock) and [media helper lockfile](desktop/preview/Cargo.lock)
pin the package versions. The set used by a particular build depends on the
target, enabled features and helper programs.

| Component | Use | License |
| --- | --- | --- |
| Slint | Desktop interface | [GPL-3.0-only](LICENSE) |
| Microsoft Fluent UI System Icons | Scroll bars | [MIT](https://github.com/microsoft/fluentui-system-icons/blob/06f559c2/LICENSE) |
| Rust standard library | Runtime support | MIT or Apache-2.0 |
| ICU4X data | Unicode text processing | Unicode-3.0 |
| winit and AccessKit | Window management and accessibility | Apache-2.0 |
| Parley and Swash | Text layout and rendering | MIT |
| Scada | Bundled typeface | [SIL Open Font License 1.1](desktop/fonts/OFL-Scada.txt) |
| resvg | SVG rendering | MIT |
| tiny-skia | Raster graphics | BSD-3-Clause |
| image, png, gif and zune-jpeg | Image decoding | MIT |
| re_mp4 | MP4 parsing | MIT |
| rusqlite and libsqlite3-sys | SQLite bindings | MIT |
| SQLite | Local storage | [Public domain](https://www.sqlite.org/copyright.html) |
| Iroh and iroh-relay | Peer connections and relay transport | Apache-2.0, with portions under BSD-3-Clause |
| n0-mainline and noq-proto | Discovery and QUIC transport | MIT |
| rustls | TLS | MIT |
| webpki-roots | Root certificates | CDLA-Permissive-2.0 |
| rustls-webpki | Certificate verification | ISC |
| AWS-LC and its Rust bindings | Cryptography | ISC, Apache-2.0, MIT and BSD terms by component |

Additional terms apply to embedded code. The
[resvg blur filter](https://github.com/linebender/resvg/blob/66ee0dc7d787d7e0b0ab3085b7849f78838cf2ba/crates/resvg/src/filter/iir_blur.rs)
credits Pascal Getreuer's work under the Simplified BSD License.
This software is based in part on the work of the Independent JPEG Group.

## Platform components

The macOS build uses the system SQLite library. Native bindings include
`dispatch`, `block2` and `objc2` under MIT, and `dispatch2` under Apache-2.0.
The [dispatch 0.2.0 manifest](https://github.com/SSheldon/rust-dispatch/blob/0.2.0/Cargo.toml)
names Steven Sheldon as the author and declares MIT. The crate contains
no license file.

The Windows build compiles SQLite from the source bundled with
`libsqlite3-sys`. It uses the `windows` and `windows-sys` bindings under MIT.

## Networking patches

The [desktop build](relay/patches/BUILD.md) applies these changes dated
December 29, 2026.

| Package | Change | Upstream notice |
| --- | --- | --- |
| [iroh 1.7.0](relay/patches/iroh-1.7.0.patch) | Disable the default and staging relay maps. | [Apache-2.0](https://www.apache.org/licenses/LICENSE-2.0), [BSD-3-Clause](relay/patches/iroh-1.7.0-BSD3.txt) |
| [n0-mainline 0.8.1](relay/patches/n0-mainline-0.8.1.patch) | Restrict outgoing discovery datagrams by destination, port and size. | [MIT](relay/patches/n0-mainline-0.8.1-MIT.txt) |
| [noq-proto 1.7.0](relay/patches/noq-proto-1.7.0.patch) | Requeue unacknowledged stream data when a network path is abandoned. | [MIT](relay/patches/noq-proto-1.7.0-MIT.txt) |

## Redistributing a build

Include the [license](LICENSE), [copyright notice](NOTICE.md), [font license](desktop/fonts/OFL-Scada.txt)
and the license texts and notices required for the code and assets you ship.
Check the desktop executable, media helpers, embedded resources and linked
runtime libraries. A lockfile alone cannot tell you which components a build
includes. This overview does not replace the required notices.

For downloads under [GPLv3 section 6(d)](LICENSE), offer equivalent access
to the matching Corresponding Source at no additional charge.
Include the scripts and configuration needed to build the software, the
applicable dependency sources and any changes used in that build. For the
desktop, include the three networking patches and their upstream notices.
