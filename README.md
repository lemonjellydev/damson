<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/damson-dark.svg">
    <img src="docs/images/damson.svg" width="270" alt="Damson">
  </picture>
</p>

Damson is a desktop messenger for Windows and macOS. You can message
friends, share files and make voice calls without creating an online account.
Your chat history stays encrypted on your computer.

[Download for Windows](https://github.com/lemonjellydev/damson/releases)
· [Install on macOS](docs/install.md#macos)
· [Add your first friend](docs/guide.md#connect-two-profiles)

On Windows, choose `Damson-Windows-x64.zip` under **Assets**.
[Installation instructions](docs/install.md) cover both platforms.

<p align="center">
  <img src="docs/images/chat.png" width="800" alt="Damson showing a conversation beside the list of friends">
</p>

## Features

- Add friends with a one-time code and connect over the Internet.
- Connect directly when possible, with automatic relay fallback.
- Search conversations offline and queue messages until you both reconnect.
- Share files up to 100 MB and view pictures, GIFs and MP4 videos in chat.
- Make voice calls and share a window or your entire screen.
- Open a chat in its own window and customize the layout, theme and shortcuts.

### Roadmap

| Status | Features |
| --- | --- |
| Next | Small, private group chats |
| Planned | Linux support, video calls and optional game activity sharing |
| Exploring | Self-hosted communities |

## Privacy

Messages, files, calls and screen shares are end-to-end encrypted.
Friends, relays and discovery nodes may see your IP address, even if a
connection fails. GitHub sees your IP address when Damson checks the
relay list. To verify a friend's identity, compare verification values
over a channel you already trust.

Someone signed in to your computer account can open your chats. Damson has
no backup or account recovery service.

Use disposable profiles and avoid sensitive information for now.

The optional [AgentHub integration](AGENTHUB.md) lets you grant access
to individual chats. Agent access is off by default.

## Contributing

See the [contribution guide](CONTRIBUTING.md) or learn how to
[run a volunteer relay](relay/operator/README.md).

## License

[GNU General Public License, version 3 only](LICENSE) · [Third-party software](THIRD-PARTY.md)
