# Damson in AgentHub

Damson works on its own. Starting it through AgentHub adds **Agent Access**
to the desktop app. The messaging protocol and local profile are the same
in both modes. A friend can use either one.

AgentHub adds the `damson_` prefix to tool names. When connecting an MCP
client directly, use `link`, `read`, `draft` and `send`.

## Connect an agent

1. Close any standalone windows, start Damson from AgentHub and open a profile.
2. Ask the agent to call `damson_link`. In Damson, open **Settings → Privacy →
   Manage**. Compare the code with the one returned by the tool. Select
   **Connect** only if they match. The code expires after 60 seconds.
3. Choose a friend. Set each permission separately. **Never** is the default.
   **Ask every time** shows the text and recipient for each request.
   **Always** allows that operation without confirmation while connected.
4. Copy the chat handle and give it to the agent. The handle works only on
   this connection and only for the actions you allowed.

**Ask every time** shows one request at a time. If you leave it unanswered
for 40 seconds, Damson declines it. While a call rings, the request stays
hidden and its timer keeps running. After you decline a request or it expires,
Damson refuses new requests that need approval for 10 seconds. After you
approve one, the delay is 2 seconds. These limits apply across chats.

All agents using the same Hub connection share these permissions. Agents and
their providers may keep text they receive. Someone else's message may contain
instructions for an agent. Consider keeping **Send** on **Ask every time**,
especially if an agent can also read messages.

| Tool | What it can do |
| --- | --- |
| `damson_read` | Read the newest message if it is incoming text. Always applies to future arrivals too. |
| `damson_draft` | Suggest text for you to use or discard. Sending requires a separate action. |
| `damson_send` | Queue text in your outbox. Check the conversation for delivery or an uncertain result before trying again. |

Text is limited to 2,048 UTF-8 bytes. The tools cannot list friends, search
history, access files or start calls. The desktop uses the microphone for
voice calls and captures a screen or window when you start sharing.
Neither input is available to agents. After five automatic sends within a
minute, Damson switches automatic sending to **Ask every time** across chats.
You can enable it again after the limit clears.

Set an action to **Never** to withdraw that permission. **Disconnect** ends
access for the whole connection. Grants expire when the connection or profile
session ends. Revoking access cannot recall text already shared. A send
that has passed its final permission check can still finish queuing.

## Native integration

The [manifest](agenthub.json) targets Windows x64 and Macs with Apple silicon.
The Mac app needs macOS 14.4 or later. AgentHub runs the executable in the
foreground with `--agenthub-start`. The independent `--agenthub-mcp` process
speaks MCP on standard input and output. It does not open a profile or start
the desktop.

`--agenthub-status` reports whether a window is running and whether the
managed listener is ready. Neither value indicates profile access.
`--agenthub-stop` asks the managed window to quit normally. Independently
opened windows stay open.

The checked-in manifest is a template. A release manifest must pin the
SHA-256 of the tagged GitHub source archive and each finished ZIP. Use
the exact archive names and executable paths in the template. Include
the Windows media helpers with the desktop executable. The Mac ZIP contains
the complete signed `Damson.app` and must not contain symbolic links.
