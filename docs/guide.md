# Using Damson

[Install Damson](install.md) on both computers. You can choose your own
display name. There is no online account to register.

## Connect two profiles

1. On each computer, enter a name under **Create your profile** and select
   **Create**. Friends see this name. You can't change it later.
2. One of you opens **Add Friend**, selects **Create Code**, then **Copy Code**.
   Share the code privately and keep Damson open.
3. The other person opens **Add Friend**, pastes the code under **Got a code?**
   and selects **Send Request**.
4. The person who created the code opens the bell beside **Settings** and
   accepts the request. The chat opens on both computers.

A code expires after 15 minutes or one acceptance. If Damson can't reach
enough relays, use **Try Again** in **Add Friend**. You can still read
saved conversations while disconnected.

**Request sent** means the other app received your request. The inviter
receives your display name and public key even if they decline.

If pairing stops after approval, open **Add Friend** and choose **Try Again**
under **Not friends yet** while both profiles are open. If both show a
pending request, retry on both at the same time. If either profile lost
the request, use a new code.

A display name can belong to more than one person. Compare verification
values over a channel you already trust. After an unexpected shutdown,
you may need to verify again.

## Friends and profiles

A green frame means you're connected to that friend. A gray frame means
you're disconnected. Friends can see your bio while you're connected.
Edit it under **Settings** → **My Profile**. Nicknames stay on your computer.

Removing or blocking someone ends the connection and stops queued messages.
Your conversation and draft stay on your computer. The other person keeps
their copy. Blocking also declines new requests from that profile. After
unblocking, use a new invitation to reconnect.

Each profile can hold 64 contacts, including removed and blocked contacts
and interrupted pairings that saved a contact. At the limit, you can still
pair with a saved contact. A new request you send at the limit can use up
the other person's code even if you can't add them.

## Messages and delivery

Damson shows incoming messages and calls in the app. It doesn't play an
alert or send a system notification when the window is minimized.

Damson saves unsent drafts locally. **Search** works offline and shows up
to 50 matches in the current conversation, newest first.

| Indicator | What it means |
| --- | --- |
| Queued | Your app saved the text and will try to send it when both profiles are connected. |
| Check mark | The other app saved the message and yours saved the receipt. It doesn't tell you whether the person read it. |
| Not confirmed | The recipient may have a copy. Check with them before sending it again. |

Each chat can hold 256 queued texts. If a queued text can't be read,
delivery pauses for that chat to preserve message order. Use **Try Now**
to check the queue again. Damson retries temporary connection failures
automatically.

If Damson reports a missing or damaged connection, pair again with a new
code. Your history and draft stay on your computer. Texts from the previous
queue remain unconfirmed.

## Files and media

Use **+** or drag one file into a chat, then select **Send**. The limit is
100 MB per file. Both people must stay connected. A transfer that stops
must start over. If the file cannot be sent, remove it to send or queue
the text alone. Once sent, the file and text have separate receipts.

- **Save** writes an ordinary, unencrypted copy to Downloads. Right-click
  the offer and choose **Save In…** for another folder. Only open files
  you trust. If saving fails, try a local folder that supports the system
  download marker and either file cloning on macOS or hard links on Windows.
- **View** opens supported PNG, JPEG, GIF and MP4 files up to 12 MiB in
  the chat. Videos show a still frame until you press **Play**. If the
  preview is unavailable, you can still save the file.
- **Settings** → **Messages** controls automatic downloads. **Never** is
  the default. **Images only** includes PNG and JPEG. **All supported media**
  adds GIFs and, where available, MP4 videos. GIF autoplay is a separate
  setting.

Damson keeps media you view in your encrypted profile. You can save a
copy later from the chat. Each profile can retain up to 1,024 items or
256 MiB, whichever comes first. For other files, history keeps the name,
size and transfer result.

## Calls and screen sharing

Select **Call** in a connected chat. Audio starts when the other person
answers. Use headphones with two profiles on one computer. On macOS,
microphone access requires the [app bundle](install.md#macos).
Without permission you can still listen.

**Mute** turns off your microphone. **Deafen** also silences incoming
voice and remembers your previous mute setting. Under **Settings** →
**Keybindings**, you can assign shortcuts that work during calls even
when another app is in front. **Push to Talk** sends voice only while
you hold the shortcut. The microphone can stay active between presses.

Choose **Share Screen** to select a window or display. The other person
chooses **Watch** to view it. On macOS, optional system audio can include
other apps. **Mute** and **Deafen** leave shared system audio on. Use
**Stop Sharing** to end the share.

A disconnect ends the call. Damson doesn't record audio or automatically
restart the call.

## Local data and privacy

Damson protects profile keys with Keychain on macOS and the Windows Data
Protection API on Windows. Anyone who can open a profile in your operating
system account can read its conversations. There is no hosted backup or
account recovery. Saving data can upgrade a profile permanently. Older
versions may no longer be able to open it.

Each invitation identifies two relays, one of which serves as a backup.
Damson checks GitHub for a signed relay list when you open
Add Friend or start pairing. It can also check while trying to reconnect
to a saved friend. GitHub sees your IP address and the time of the request.
The request contains no invitation code or friend identifiers.

If the check fails, Damson can use a previously verified list. If there
are too few usable relays, open Add Friend and select **Try Again**.
After mutual approval, friends can connect directly or use a relay.
Your friend, relay operators and discovery nodes may see your IP address
and connection timing. A friend or relay can also cause Damson to contact
another computer, exposing your IP address to it even if the connection
fails.

Damson encrypts chat content, but its local database still reveals record
sizes, order and which records belong together.

If you enable [AgentHub access](../AGENTHUB.md), agents and their providers
may keep text they receive. Revoking access cannot recall that text.
