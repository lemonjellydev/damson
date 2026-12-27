# Damson

Damson is a desktop messenger. The prototype lets profiles on one computer
exchange encrypted messages and files and make voice calls without a hosted account.

## Relay status

The default build has no public relays or discovery nodes configured.
It connects profiles on one computer without contacting the public network.

## Desktop app

Build and run the [desktop app](desktop/src/main.rs) with
`cargo run --locked --release --manifest-path desktop/Cargo.toml`.
See [build requirements](CONTRIBUTING.md#build-and-test).

Each running instance opens one local profile. Choose **Open Another Profile**
from the profile menu to start another instance. Friends connect through
**Add Friend**. Invitation codes expire after 15 minutes or one acceptance.
**Request sent** means the other app received the request. You can cancel
a pending request. If approval finished first, the chat opens.

When somebody uses your code, the bell beside **Settings** shows how many
people are waiting. Click it to see them and choose one to answer. A request
stays there until you accept or decline it, or until it ends. A chat starts
only after you accept.

If pairing stops after approval, open **Add Friend**.
Under **Not friends yet**, choose **Try Again** while your friend is
online. If you both see the request, try again at the same time.
If either profile lost the request, use a new code.

If you are already connected to that friend, **Accept** stays disabled.
The request can wait or you can decline it. This keeps your current
call, file transfers and messages on the same connection.

Damson warns when a different profile uses an existing friend's name.
A display name alone cannot identify someone. Compare verification values
over a trusted channel. If Damson closes unexpectedly, you may need
to compare again.

Write a short bio under **Settings** > **My Profile**. Friends see it on
your profile card while you are connected to them.

**Settings** > **Keybindings** lists the shortcuts for search, navigation
and calls. Mute and Deafen can also have shortcuts that work while another
program is in front. Assigning a **Push to Talk** shortcut limits voice
transmission to the time you hold that combination. The microphone can
remain active between presses. Use **Mute** to turn it off.

Damson checks global shortcuts when you assign them and registers them
during calls. It checks the keys in the push-to-talk combination every
50 milliseconds while held. If registration or a key check fails, Damson
stops sending voice. Removing the shortcut restores hands-free talking.

Nicknames stay on this computer. Removing or blocking a friend ends
the connection and keeps the conversation and draft. Blocking also
declines new requests from that profile. Unblocking leaves the chat
disconnected. Use a new invitation to become friends again.

A profile can store up to 64 contacts. Removed and blocked contacts still
count, as do pairings interrupted after the contact was saved. At the limit,
you can still pair again with a saved contact. If you try to accept a new
contact, Damson declines the request without using up your code. If you
send the request, Damson can only recognize a saved contact after the other
person approves, which uses up their code.

Older builds cannot open a profile while it stores a nickname, a removed
or blocked contact, or non-default appearance settings. Clear your bio,
restore the default shortcuts and remove push to talk before opening the
profile in a version without them.

Each profile remembers its theme, chat layout, message spacing and zoom.
If a change can't be saved, it stays visible for the session. Use **Try Again**
in Appearance to save it.

The app keeps friendships and encrypted history on this computer.
On macOS, the picker lists profiles by number and creation time. Names
stay encrypted until you open a profile. Only the selected profile requests
its key from Keychain. Windows uses the current
user's Data Protection API to protect the key in local app data.
Anyone who can open a profile in the same operating system account can
read its conversations. There is no account recovery or backup service.
Use disposable profiles and avoid sensitive information.

Damson saves unsent text as an encrypted draft on this computer.
When you reopen a conversation, the draft is ready to edit. It stays
local until you send it. Saving a draft upgrades older history files.
Earlier versions of Damson cannot open upgraded history.

Open **Search** in a chat to find text in that conversation on this device,
including while offline. Search shows up to 50 matches, newest first.
It tells you if it skipped an unreadable message.

A green frame around a friend's picture means this device is connected
to them. A gray frame means there is no connection.

You can send a text while either person is offline. **Queued** means
Damson saved it on your device for delivery when you both connect.
Each chat can hold up to 256 queued texts. Damson spaces out long bursts
of messages as the queue empties. Other chats can keep sending and
receiving messages. Removing or blocking a friend ends retries.
Pairing again with a new code starts a new queue. Earlier messages stay
in history.

If Damson reports a missing or damaged connection, use **Add Friend**
to pair again. Your history and draft stay on this computer. Messages
queued under the previous pairing remain unconfirmed. If the connection
record is temporarily unavailable, Damson retries automatically.

After repeated interruptions, Damson waits longer between attempts.
If it can't read a queued text, it pauses delivery to that friend
and keeps the later texts in order. **Try Now** checks the queue again.

A check mark means the other app saved the message and this app
saved its receipt. If a receipt gets lost, Damson tries again with
the same message ID so the recipient sees one copy. Older texts
marked **Not confirmed** stay in history without being sent again.

### Files

Use **+** or drop a single file into a chat. Press **Send** to offer it. Each file
can be up to 100 MB. The other person sees the name and size before
deciding whether to save it. A file and its accompanying text have
separate delivery confirmations.

**Save** writes an ordinary, unencrypted copy to Downloads. Right-click
the offer and choose **Save In…** to pick another folder. If a file
with that name already exists, Damson tries a numbered name. The folder
must support hard links and the system's download marker. Damson never
opens a download for you. Only open files you trust.

Use **View** to open a PNG, JPEG or GIF of up to 12 MiB in the chat.
Damson checks the picture in a separate process and stores the original
in the encrypted profile. Right-click a received picture to save a copy
outside Damson. Outgoing pictures appear as files on the sender's side.

**Settings** > **Messages** can download pictures from friends without
asking. This is off until you choose it. Other files always wait for your
answer. The same page controls whether GIFs play by themselves. Click a GIF
to play or stop it.

Both people must stay connected during the transfer. Reconnecting does
not resume it. If the sender sees no confirmation, the recipient may
still have a copy. File history records the original name, size and
outcome. Only pictures retained in the profile can be exported again.
Each profile can hold up to 1,024 pictures or 256 MiB of picture data,
whichever limit comes first.

The first file record and the first retained picture each upgrade the
history format. Older versions that lack support for either format will
refuse to open the upgraded profile.

### Voice calls

Choose **Call** in a connected chat. An incoming call opens a pop-up with
**Answer** and **Decline** in the current Damson window. Audio starts after
the other person answers. The call and its controls appear above the
messages of that chat. While you look at anything else, they stay below
the list of chats.

**Mute** turns off your microphone. **Deafen** silences both directions and
remembers your mute setting. A disconnect ends the call.
Damson does not save call audio or automatically restart a call.

Choose **Share Screen** during a call to share a display or a window.
The system asks which one. On macOS you can also select system audio in
the menu each time you share. It may include other apps. **Mute** and
**Deafen** don't turn it off. The call shows what you share and whether
your friend is watching. Choose **Stop Sharing** to end it.

A screen that your friend shares appears as a tile in the call. Damson
doesn't show it until you choose **Watch**. You can watch in the call, in
a separate window or in full screen. Press **Escape** to leave full
screen. Pictures pause while nothing on your side shows them.

On macOS, sharing requires macOS 14 or later. Viewing pictures and shared
screens requires macOS 14.4 or later. You can still save files when a
preview is unavailable.

When you make or answer a call, Damson slows file transfers to leave
bandwidth for audio. This also applies to files in other chats.

Each friend can ring you up to four times in 30 seconds. Reconnecting
does not reset the limit. While the limit applies, Damson declines extra
calls from that friend and keeps the chat open.

On macOS, microphone input requires an app bundle with a microphone usage
description. A standalone executable without that description can only
listen. If you decline microphone access, you can still hear the other
person. Use headphones when testing two profiles on one computer.

## Messaging core

[`damson-core`](src/lib.rs) tracks outgoing messages, matches delivery
receipts and rejects conflicting duplicates. A message stays unconfirmed
until its receipt has been saved.

The [history interface](src/history.rs) supports per-profile storage.
The [SQLite adapter](src/sqlite.rs) stores protected messages and receipts
in local order. Enable `encrypted-history` for [authenticated record
encryption](src/sqlite/protection.rs) with a per-profile key. The database
still exposes record sizes, order and which records belong together.
Schema 3 histories upgrade to schema 4 on the first saved draft.
The first file record upgrades schema 3 or 4 to schema 5. It stores the
offered name, size and completion state in encrypted history. File bytes
and local paths stay outside the database. The first queued text upgrades
the store to schema 6. The [encrypted outbox](src/sqlite/outbox.rs)
records retry permission separately for each friendship. Saving the
receipt removes that permission in the same transaction. Older builds
cannot open an upgraded history. Versions before schema 3 are unsupported.

## Transport

[`damson-transport`](transport/src/lib.rs) provides temporary invitations,
mutual authentication and encrypted message exchange. The desktop app
connects profiles on one computer. Each profile has an ML-DSA-65
signing key. The TLS 1.3 handshake requires X25519MLKEM768, and messages
use AES-256-GCM. Pairing uses a fresh invitation key. The requester
discloses a public key and display name to the inviter before approval.

Applications can also supply a relay stream for a new invitation and its
chat. The application must validate both relay operators and temporary
endpoint keys. It can try the backup before sending a request. Once the
request starts, sending it again requires a new user action.

[`damson-relay`](relay/src/lib.rs) implements the relay stream over Iroh.
The caller supplies the approved operators and selects a route. The
connector has no built-in operators. It asks the operating system to
resolve relay hostnames, so system DNS policy applies. Iroh's fallback
nameservers and Iroh endpoint discovery are disabled.

The [desktop routing module](desktop/src/runtime/routing/mod.rs) supports
two relays per invitation. An invitation identifies approved operators
by number and contains temporary endpoint keys. After pairing, friends
can find each other through signed, encrypted Mainline records. The
records identify possible routes. Only an authenticated peer can
confirm delivery.

In routed builds, introductions stay on relays. After mutual approval,
compatible clients try a direct IPv4 path and use a relay if it fails.
The clients exchange addresses inside the authenticated connection.
Each can send up to three random 32-byte UDP probes per attempt to
one public address. A friend could supply someone else's address,
exposing your IP to that computer. Both clients must confirm receipt
over the encrypted session before using the path for chat.

Profile sessions also support file offers up to 100 MB. The recipient
must accept before content is sent. A file receipt follows a successful
save. Transfers end when the connection closes. Both peers need the same
invitation and chat protocol. `Session::poll_event` keeps incomplete input
between calls so a slow sender can share a worker with other chats.
Storage and outgoing writes can still block.

The transport library can reconnect saved profiles over a loopback socket
or an approved relay stream. Both require the public key and shared secret
saved during pairing. A relay address alone cannot identify a friend.
The default desktop build uses local files to arrange reconnection.

The separate prearranged certificate API exposes
the listening certificate to a connecting peer before authentication.

## Development

See [Contributing](CONTRIBUTING.md) for build requirements and checks.

## License

[GNU General Public License, version 3 only](LICENSE).
