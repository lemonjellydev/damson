<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/damson-dark.svg">
    <img src="docs/images/damson.svg" width="270" alt="Damson">
  </picture>
</p>

Damson is a desktop messenger for Windows and macOS. You can message
friends, share files and make voice calls without creating an online account.
Your chat history stays encrypted on your computer.

**In development.** Version 0.1.0 is planned for public testing over the Internet.

<p align="center">
  <img src="docs/images/chat.png" width="800" alt="Damson showing a conversation beside the list of friends">
</p>

## Features

- Add friends with a one-time invitation code.
- Search conversations offline and queue messages until you both reconnect.
- Share files up to 100 MB and view pictures, GIFs and MP4 videos in chat.
- Make voice calls and share a window or your entire screen.
- Open a chat in its own window and customize the layout, theme and shortcuts.

### Roadmap

| Status | Features |
| --- | --- |
| In testing | Decentralized discovery, direct connections and automatic relay fallback |
| Next | Small, private group chats |
| Planned | Linux support, video calls and optional game activity sharing |
| Exploring | Self-hosted communities |

## Downloads

There are no public downloads yet. The [default source build](CONTRIBUTING.md#build-and-test)
connects [two profiles on the same computer](docs/guide.md#connect-two-profiles).
[Internet builds](CONTRIBUTING.md#desktop-routing) also need relay and discovery settings.

## Privacy

Messages, files, calls and screen shares are end-to-end encrypted.
In Internet builds, friends, relays and discovery nodes may see your IP
address, even if a connection fails. To verify a friend's identity, compare
verification values over a channel you already trust.

Someone signed in to your computer account can open your chats. Damson has
no backup or account recovery service.

Damson hasn't had an independent security audit. Use disposable profiles
and avoid sensitive information for now.

The optional [AgentHub integration](AGENTHUB.md) lets you grant access
to individual chats. Agent access is off by default.

## Contributing

See the [contribution guide](CONTRIBUTING.md) or learn how to
[run a volunteer relay](relay/operator/README.md).

## License

[GNU General Public License, version 3 only](LICENSE) · [Third-party notices](NOTICE.md)
