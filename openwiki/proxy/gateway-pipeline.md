---
type: guide
title: Gateway WebSocket pipeline
description: How the proxy terminates Discord's gateway WebSocket and opens its own, mirrors the query string, handles zlib-stream and zstd-stream transports, runs dispatch events through plugins, splits events, handles sequence numbers, refuses early resumes and injects events of its own.
tags: [gateway, websocket, zlib-stream, zstd-stream, dispatch, injection]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-1569cb74a3f3e3e3152f0c04
    resource: repo://crates/ferrocord-core/src/gateway.rs
  - id: openwiki-source-c0e6257e900738a1972470c5
    resource: repo://crates/ferrocord/src/gateway.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# Gateway WebSocket pipeline

Gateway hosts are chosen in [Connection routing](connection-routing.md); once TLS has been terminated, `gateway::proxy` in `crates/ferrocord/src/gateway.rs` takes both decrypted streams. The codecs live in `crates/ferrocord-core/src/gateway.rs` so they can be tested on their own. Plugins see events through the hooks in [Plugin API](../plugins/plugin-api.md).

## Setting up the two legs

1. The proxy accepts the client's WebSocket and captures the request target (path and query).
2. It opens its own WebSocket to `wss://<host><same target>` over the already-verified upstream TLS stream. Copying the query means both legs negotiate the same API version, encoding and compression, so frames can be re-encoded consistently.
3. From the query it decides:
   - **JSON dispatch** is on unless `encoding=etf`. ETF connections are forwarded byte for byte with no dispatch (a stated shortcut: add an ETF codec if a target client defaults to it).
   - **Codec**: `compress=zstd-stream` selects the zstd codec (the Phoenix client's transport), otherwise zlib.
   - **Compressed** is any query containing `compress=`.

Client-to-Discord frames are forwarded untouched; there is no hook for client ops yet, other than the resume check below. Close frames from Discord are passed on and end the loop.

## Codecs

Both transports are continuous streams whose compression context lasts for the whole connection, so each connection holds one inflater and one deflater.

- **zlib-stream.** Message boundaries are the sync-flush suffix `00 00 ff ff`. The inflater accumulates frames until one ends with that suffix, then inflates the batch; before that it returns "nothing yet". If more than 64 MiB piles up without a sync flush it fails, since frames that never end in one (such as per-message `compress: true` zlib) would otherwise grow forever while the client gets nothing. The deflater sync-flushes each message so the client can read it at once. The proxy's own deflate stream only has to be self-consistent for the client, not byte-identical to Discord's.
- **zstd-stream.** Each operation feeds all input through the streaming codec and then flushes the block boundary (the per-message flush Discord uses on the encoder side). A frame that yields no output is treated as partial.

Both assume one message per WebSocket frame, which the source marks as a shortcut to revisit.

## Discord to client

For each text or binary message from Discord (when JSON dispatch is on), `process_discord`:

1. Inflates binary frames; returns no output yet for a partial frame.
2. Parses the JSON; anything that is not JSON is re-encoded and forwarded verbatim.
3. Records the `s` field as the latest sequence number.
4. Runs `dispatch`, then re-encodes the result in the same transport (compressed or plain text).

`dispatch` offers only op 0 events (those with `t` and `d`) to plugins, as described in [Plugin API](../plugins/plugin-api.md): the overlay link state sees the event first, `READY` also reaches disabled plugins, and the first non-`Pass` answer from an enabled plugin wins. The outcome is applied like this:

| Action | Result |
|---|---|
| `Pass` | the original bytes are re-encoded unchanged |
| `Drop` | no frame is sent |
| `Replace(data)` | `d` is swapped and the frame re-encoded |
| `ReplaceEvents(events)` | one frame per `(t, d)`, each keeping the original `op` and `s` |

`ReplaceEvents` is how a delete becomes an update, or a bulk delete one update per message (see [MessageLogger and ghosts](../plugins/message-logging-and-ghosts.md)). Several frames then share one `s`. That is harmless, because the client keeps only the latest sequence number for heartbeats and resume.

## Refusing an early resume

The proxy remembers whether any gateway connection in the process has seen a `READY`. If a client sends a RESUME (op 6) before that, its session is from before the proxy started: plugins never saw its `READY`, so they lack your user id, names and relationships. The proxy answers with op 9 (invalid session, not resumable) instead of forwarding. Discord has not heard from that client yet, so the client's next IDENTIFY goes straight upstream and a fresh `READY` follows.

## Injected events

The proxy can speak to every connected client as if it were Discord. A process-wide broadcast channel (16 deep) carries batches of `(event, data)` pairs. Each connection subscribes, and when a batch arrives it builds `{"op":0,"t":…,"s":…,"d":…}` frames and sends them through the connection's codec. The frames use the connection's latest sequence number, and nothing is sent before the first event has set it or when JSON dispatch is off. A lagging receiver just misses a batch. Injected events skip the plugins.

The one user today is `delete_ghosts`, called when the overlay clears deleted messages kept on screen: it injects a `MESSAGE_DELETE` for each ghost into every client, and a client that does not have the message ignores it. See [Proxy link](../overlay/proxy-link.md).
