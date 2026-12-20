---
type: "Reference"
title: "Built-in plugins"
openwiki_generated: true
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-f98d5e43880dd30d88e63765
    resource: repo://crates/ferrocord/src/notify.rs
  - id: openwiki-source-f24558310fd6f72cdfe28972
    resource: repo://crates/ferrocord/src/plugins.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---


# Built-in plugins

All plugins live in `crates/ferrocord/src/plugins.rs` and implement the hooks described in [Plugin API](plugin-api.md). They are switched by name in `config.toml` (see [Configuration](../configuration.md)): on unless set to `false`, reloaded live. `MessageLogger` and the deleted/edited message machinery have their own page: [Message logging and ghosts](message-logging-and-ghosts.md). The list shown to users is `CATALOG` in `ferrocord-core`, which must be kept in step with `plugins::all`; a test checks that.

## Registration order

`plugins::all` registers plugins in this order: NoTrack, SilentTyping, NoReplyMention, TextReplace, ClearURLs, NoBlockedMessages, HideOthersTyping, KeywordLogger, RelationshipNotifier, FriendOnlineNotifier, MessageLogger, IgnoreActivities. The order matters because gateway dispatch stops at the first plugin whose result is not `Pass`, while request bodies go through every plugin in order:

- plugins that only watch events come before ones that rewrite the same events (IgnoreActivities rewrites `GUILD_CREATE`, which RelationshipNotifier reads for names);
- NoBlockedMessages drops blocked users' `MESSAGE_CREATE` before the loggers see it;
- TextReplace runs before ClearURLs so links it inserts get cleaned too.

## Request-side plugins

| Plugin | Behaviour |
|---|---|
| **NoTrack** | Drops any request whose path ends in `/science` or `/metrics`, whatever the API version. Sentry crash reporting is a separate host that is only tunnelled, so it is untouched. |
| **SilentTyping** | Drops `POST …/typing`, so the typing indicator is never broadcast. The overlay's typing button flips this switch (see [Panel, input and docking](../overlay/panel-input-and-docking.md)). |
| **NoReplyMention** | On a message send with a `message_reference`, sets `allowed_mentions.replied_user = false`. When the body has no `allowed_mentions`, it adds one with `parse: [users, roles, everyone]` as well, because otherwise Discord's default of parsing every mention would stop applying once any `allowed_mentions` is sent. |
| **TextReplace** | In sent or edited messages (`POST` or `PATCH` on `/channels/…/messages`), applies the `[TextReplace] rules` from the live config in order as plain-text replacements; empty `find` values are skipped. |
| **ClearURLs** | In the same sent/edited messages, strips tracking parameters from `http(s)` links: any `utm_*`, plus `fbclid`, `gclid`, `dclid`, `gbraid`, `wbraid`, `msclkid`, `yclid`, `igshid`, `igsh`, `mc_cid`, `mc_eid`, `_hsenc`, `_hsmi` and `ref_src`. `si` is removed only on YouTube, youtu.be and Spotify hosts (and their subdomains), since it may be meaningful elsewhere. A link ends at `>` or `)`, trailing sentence punctuation is not part of it, the fragment is kept, and non-link text is untouched. |

## Gateway-side plugins

### NoBlockedMessages

Hides messages from users you have blocked (relationship type 2). It learns the blocked set from `READY`, and keeps it current from `RELATIONSHIP_ADD`/`UPDATE` (type 2 adds, anything else removes) and `RELATIONSHIP_REMOVE`. A live `MESSAGE_CREATE` from a blocked author is dropped. It also strips blocked authors from the history the client loads over REST (`GET …/channels/{id}/messages`): for history requests that scroll back (no `around` or `after`) and while any user is blocked, it rewrites the query to `limit=100`, then filters the response and truncates it back to the client's requested limit (default 50). The larger fetch is there because a short page makes the client think it reached the channel's start. The source records a known limitation: a 100-message window that is almost entirely blocked still comes back short.

### HideOthersTyping

Drops `TYPING_START` unless it is from your own user id, which it learns from `READY`.

### IgnoreActivities

Hides what other people are playing or listening to. For `PRESENCE_UPDATE`, `READY_SUPPLEMENTAL`, `GUILD_CREATE`, `GUILD_MEMBER_LIST_UPDATE`, `GUILD_MEMBERS_CHUNK` and `PRESENCES_REPLACE`, it first checks whether any `activities` array holds something other than a custom status (activity type 4). Only then does it clone the payload, which can be megabytes, remove those activities everywhere and return a replacement. Custom statuses stay.

### KeywordLogger

For each `MESSAGE_CREATE` from someone other than you, it looks for the first configured `[KeywordLogger] keywords` entry that matches case-insensitively as a **whole word**: the characters just before and after the match must not be letters or digits, so `art` does not fire on "start". On a match it:

1. tells the overlay link about the hit, so the message can be highlighted gold (see [Proxy link](../overlay/proxy-link.md));
2. shows a toast with a deep link to the message, at most one per 3 seconds so a spammed keyword cannot spawn a flood of PowerShell processes;
3. appends a JSON record to `keywords.log` (timestamp, keyword, message, channel and guild ids, author, content). Every match is logged even when its toast is suppressed.

### RelationshipNotifier

Notices when a friend removes you or you lose a server (kick, ban, deletion). It records names by id from `READY`, `RELATIONSHIP_ADD` and `GUILD_CREATE` (guild names may be nested under `properties`), because the removal events carry only an id. It reacts to `RELATIONSHIP_REMOVE`, labelling the relationship as friend, blocked, incoming or outgoing request, and to `GUILD_DELETE` unless `unavailable` is true, which means an outage.

Removals you made yourself are recognised from your own REST `DELETE` on `/users/@me/relationships/<id>` or `/users/@me/guilds/<id>`: the id is remembered, and a matching event within 60 seconds is logged with `by_you: true` and produces no toast. An older entry, such as from a failed request, cannot hide a later real removal. Everything is appended to `relationships.log`; "Friend removed" and "Server removed" toasts are shown for non-self removals, with no rate limit.

### FriendOnlineNotifier

Toasts when a friend goes from offline to online, idle or do-not-disturb; invisible counts as offline. Friends come from `READY` relationships of type 1. The initial presences arrive in `READY_SUPPLEMENTAL`, and until that has been seen the plugin cannot tell "just came online" from "was already online", so the first batch only seeds state and never notifies. A new `READY` resets everything. Later `PRESENCE_UPDATE` events notify, sharing the same 3-second toast gap.

## Notifications

`notify.rs` shows toasts through PowerShell's WinRT bridge. The sender is the AppUserModelID `Ferrocord`, registered on first use under `HKCU\Software\Classes\AppUserModelId\Ferrocord` with the bundled icon written to the data directory; `uninstall` removes the key. Title, body and URL travel in environment variables and are XML-escaped in the script, so message text cannot break the toast XML. Clicking a toast opens a `discord://` link: a message link is `discord://-/channels/<guild or @me>/<channel>/<message>`. It is fire-and-forget (errors only warn), starts one hidden `powershell.exe` per toast, is a no-op on non-Windows targets, and does nothing under test. The source marks one process per toast as an accepted shortcut.

## JSONL logs

`JsonlLog` is a private, append-only JSON Lines file: `keywords.log`, `relationships.log` and `messages.log` in the data directory. When a log is larger than 10 MiB at startup it is renamed to `<name>.1`, replacing any older one, so disk use stays under roughly twice the cap; the check happens only at startup. On Unix files are created with mode `0600`; on Windows the per-user data directory is already private. A failed write only logs a warning and never stops the proxy.
