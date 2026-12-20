---
type: guide
title: MessageLogger, ReviveDeleted and EditHistory
description: How MessageLogger caches messages, logs deletes and edits, turns deletes into on-screen ghosts (ReviveDeleted), renders edit history with or without the overlay, and how ghosts are cleared through the proxy link and an injected MESSAGE_DELETE.
tags: [plugins, messagelogger, revivedeleted, edithistory, ghosts, gateway]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-c0e6257e900738a1972470c5
    resource: repo://crates/ferrocord/src/gateway.rs
  - id: openwiki-source-4790fa62750259c061b24ecb
    resource: repo://crates/ferrocord/src/install.rs
  - id: openwiki-source-327fb5b8411a78df7f7aed92
    resource: repo://crates/ferrocord/src/link.rs
  - id: openwiki-source-e1ec3e7855b0ddf0f8c54e71
    resource: repo://crates/ferrocord/src/main.rs
  - id: openwiki-source-f24558310fd6f72cdfe28972
    resource: repo://crates/ferrocord/src/plugins.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# MessageLogger, ReviveDeleted and EditHistory

`MessageLogger` is the one plugin that both records and rewrites traffic. It is registered late in the plugin order, after the watchers and before `IgnoreActivities` (see [Built-in plugins](built-in-plugins.md)). Its three user-visible features are:

| Name | What it does | Switch |
|---|---|---|
| MessageLogger | Writes deleted and edited messages to `messages.log` and reports them to the overlay | plugin switch, live |
| ReviveDeleted | Keeps a deleted message on screen as a "ghost" | `ReviveDeleted` in config, read **once at startup**; needs a restart |
| EditHistory | Shows earlier versions of an edited message | `EditHistory`, read live |

The switches follow the rules in [Configuration](../configuration.md). The proxy reads `ReviveDeleted` when it starts, so toggling it later needs a restart (the installer restarts the proxy for this reason, see [Install and launch](../operations/install-and-launch.md)).

## The cache

Discord's `MESSAGE_DELETE` carries only an id and `MESSAGE_UPDATE` only the new text, so the logger remembers each `MESSAGE_CREATE`: author name and id, content and channel id, plus earlier versions of the text. The cache holds at most 10,000 messages, evicting the oldest by insertion order (an update with the same id overwrites and does not re-queue). At most 5 earlier versions are kept per message. Your own user id comes from `READY`.

## Deletes and ghosts

On `MESSAGE_DELETE`, and per id on `MESSAGE_DELETE_BULK` (mod purges), the logger removes the message from the cache and appends a record to `messages.log` (`event: "delete"`, with a `bulk` flag and the author and content if it was cached; see [Built-in plugins](built-in-plugins.md) for log rotation). If the message and its channel are known it also reports a `Deleted` entry to the overlay link, so it appears in the messages panel.

When ReviveDeleted is on, the delete is **not forwarded**. The plugin returns `ReplaceEvents` with a `MESSAGE_UPDATE` carrying the original content, so the client keeps showing the message. This is a ghost: it is gone server-side, vanishes on reload, and acting on it will error. Details:

- Your own deletes are never revived: the client removes them itself when its REST `DELETE` returns, so a ghost would only flicker.
- A message that was never cached cannot be revived and passes through as a delete.
- For a bulk delete, each revived message becomes its own `MESSAGE_UPDATE`, and any ids that could not be revived stay in a trimmed `MESSAGE_DELETE_BULK`.
- Several rewritten frames share the original sequence number, which is harmless because the client only keeps the latest one for heartbeats and resume (see [Gateway pipeline](../proxy/gateway-pipeline.md)).
- The proxy records the ghost in its link state (capped at 1000) and pushes it to connected overlays.

### What a ghost says

Markdown has no colour, so the ghost's text depends on whether an overlay is connected. With one, the content is the message exactly as it was, and the overlay draws it in red (see [Themes and tinting](../overlay/themes-and-tinting.md)). Without one, a marker is prefixed: `🗑️🔴 [DELETED] <content>`.

## Edits and EditHistory

On `MESSAGE_UPDATE` with `content` (partial updates such as resolving embeds carry none and are skipped):

1. The cached text is replaced and the old text is pushed onto the message's version list (when it actually changed). An update for an uncached message is simply remembered.
2. If the text is unchanged, as happens with link previews and pins, nothing is logged or reported.
3. Otherwise an `edit` record (old and new) is written to `messages.log` and, if the old text is known, an `Edited` entry goes to the overlay.

EditHistory decides what the client sees. It is on when the `EditHistory` switch is on **and no overlay is connected**: the event is then rewritten so the new text is followed by each earlier version as a `-# ✏️ …` subtext line, oldest first, with newlines folded onto one line and `(empty)` for blank versions. History is never added to your own messages, because the client edits from the text it shows and the history would end up in the edit box. A same-text update still gets the history re-added, or it would wipe the history shown. With the overlay connected, the text stays as written and the overlay shows the versions in a popup opened from the pencil next to "(edited)" (see [Panel, input and docking](../overlay/panel-input-and-docking.md)).

## Ghost lifecycle

1. **Created.** A revived delete adds a ghost to the link state and pushes `ghost` to overlays. New overlay connections receive existing ghosts in their backlog (see [Proxy link](../overlay/proxy-link.md)).
2. **Shown.** The client displays the ghost as an ordinary message; the overlay marks its text red using UI Automation and the mirror.
3. **Cleared.** The overlay sends `clear_ghosts`. The proxy drops those ghosts from its state, always replies `ghosts_cleared` (even when none were left, so the overlay does not wait), and hands the removed ghosts to the gateway. The gateway injects a `MESSAGE_DELETE` for each into every connected client connection, as if from Discord and without running the plugins. Each frame uses the connection's last sequence number and is sent only after that connection's first event; a client that does not have the message ignores the delete.

If the connection is not JSON-encoded or no event has been seen yet, no frame is injected for it.
