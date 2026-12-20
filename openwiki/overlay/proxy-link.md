---
type: "Reference"
title: "Proxy–overlay link protocol"
openwiki_generated: true
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-6c704e897812ba924f36d1a6
    resource: repo://crates/ferrocord-core/src/link.rs
  - id: openwiki-source-693d9189436d6ae368b293c7
    resource: repo://crates/ferrocord-ui/src/link.rs
  - id: openwiki-source-327fb5b8411a78df7f7aed92
    resource: repo://crates/ferrocord/src/link.rs
  - id: openwiki-source-f24558310fd6f72cdfe28972
    resource: repo://crates/ferrocord/src/plugins.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---


# Proxy–overlay link protocol

The proxy knows things the overlay cannot see, such as deleted and edited messages, ghosts and keyword hits (see [Message logging and ghosts](../plugins/message-logging-and-ghosts.md)). A Windows named pipe carries them, one JSON object per line. Both ends use the types in `ferrocord-core::link` (`crates/ferrocord-core/src/link.rs`), so they cannot drift apart. The runtime layout is in [Architecture overview](../architecture/overview.md); the consumer is the panel described in [Panel, input and docking](panel-input-and-docking.md).

## Constants

| Item | Value |
|---|---|
| Pipe name | `\\.\pipe\ferrocord-ui` |
| `VERSION` | 4, bumped on any change one side cannot read; a hello with another version closes the link |
| `MAX_LINE` | 16 MiB per line, so a broken peer cannot make the other buffer without end |
| Overlay retry | every 2 s while the pipe is unavailable |
| Hello timeout (proxy) | 10 s for a connected overlay to say hello |
| Cap per list | 1000 entries (deleted/edited log, ghosts, keyword hits) on both sides |
| Update queue | 256 updates before a slow overlay is resent the full backlog |

## Messages

Messages are tagged by `type` in snake case.

**Overlay → proxy (`ToProxy`)**

- `hello { version }`
- `clear_ghosts { message_ids }`: take these ghosts off the screen.

**Proxy → overlay (`ToUi`)**

- `hello { version }`
- `backlog { entries, channel, ghosts, keywords }`: the full state; `ghosts` and `keywords` default to empty.
- `logged { entry }`: a message was deleted or edited. A `Logged` has `ts` (Unix ms), `channel` (`id` and an optional display name), `message_id`, `author` and a `change` tagged `kind`: `deleted { content }` or `edited { old, new }`.
- `channel { channel }`: you moved to another channel.
- `ghost { ghost }` and `ghosts_cleared { message_ids }`.
- `keyword { hit }`: someone else's message matched one of your keywords.

## Sequence

1. The overlay opens the pipe and sends its hello.
2. The proxy waits up to 10 s for it, checks the version, answers with its own hello, then sends a `backlog` of everything it holds and the channel you are on.
3. From then on the proxy pushes each change as it happens.
4. The overlay applies each message to its `History` and asks every window to redraw. On connect and disconnect it also wakes the windows, so the "connected" state shows.

If the overlay's hello is missing or malformed, or is a `clear_ghosts`, the proxy drops the connection. If the versions differ, each side reports the mismatch and closes. The overlay treats any line that fails to parse, or exceeds `MAX_LINE`, as a broken peer.

The proxy subscribes the new client to updates while taking the backlog in one step, so nothing is lost between the two. If a client lags past the update queue, the proxy sends the whole backlog again instead of the missed updates.

## Clearing ghosts

When you click *Clear*, the overlay opens a short connection of its own on a separate thread. The long-lived link thread is busy reading, and reads and writes on one pipe handle wait for each other. The short connection sends hello, reads the proxy's hello and backlog, sends `clear_ghosts`, and waits for the matching `ghosts_cleared` so the proxy is not cut off mid-reply.

On the proxy, `take_ghosts` forgets the listed ids and returns them, and the gateway then deletes them from the client's screen. The overlay always hears back, even when no ghost was left. See [Gateway pipeline](../proxy/gateway-pipeline.md) for the injected deletion events.

## Proxy side

`link.rs` in the proxy keeps a process-wide `ClientState` with the lists above, the viewed channel, and channel and guild names for display. It learns names from gateway dispatches before any plugin sees them (guilds from READY/GUILD_CREATE, guild channels, and DMs whose recipients may come as objects or as ids to look up).

The channel you are viewing comes from REST traffic. These requests show you are in a channel: `GET …/channels/{id}/messages`, `POST …/channels/{id}/typing`, `POST …/channels/{id}/messages`, and `POST …/channels/{id}/messages/{m}/ack`, where the ids must look like snowflakes.

The proxy counts connected overlays. A plugin consults this count (for example to decide whether ghosts are drawn red by the overlay).

### Pipe server and security

The server runs on a Tokio task, started only on Windows. It keeps one listening instance free so the overlay can reconnect whenever the proxy restarts. The pipe carries message text, and the default pipe permissions would let every account on the machine read it, so the server builds a security descriptor `D:P(A;;GA;;;<user SID>)`: a protected DACL granting full access to the proxy's user only. Remote clients are rejected. The first instance is created with the first-instance flag, so if another process already holds the name, the link is switched off with a warning rather than talking to their pipe.

## Overlay side

`crates/ferrocord-ui/src/link.rs` runs a thread that connects and reads forever: it reconnects every 2 s, logs a failure only when its message changes, and stops itself if it panics. The state it keeps is read by the panel through `with`. See [Overlay architecture](architecture.md) for how redraw wake-ups reach the windows.
