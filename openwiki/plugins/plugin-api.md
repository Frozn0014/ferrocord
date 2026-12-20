---
type: reference
title: Plugin API and dispatch rules
description: The Plugin trait and Action enum, which hooks are first-wins and which run for every plugin, ordering constraints, config gating, READY delivery to disabled plugins, and the steps and rules for adding a plugin.
tags: [plugins, plugin-trait, dispatch, contributing]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-f317ee207e1653d2033c81a4
    resource: repo://CONTRIBUTING.md
  - id: openwiki-source-25cf521af66ac2c756aa2fbc
    resource: repo://crates/ferrocord-core/src/lib.rs
  - id: openwiki-source-c0e6257e900738a1972470c5
    resource: repo://crates/ferrocord/src/gateway.rs
  - id: openwiki-source-a849da32da29205bb96f53ad
    resource: repo://crates/ferrocord/src/lib.rs
  - id: openwiki-source-e1ec3e7855b0ddf0f8c54e71
    resource: repo://crates/ferrocord/src/main.rs
  - id: openwiki-source-f24558310fd6f72cdfe28972
    resource: repo://crates/ferrocord/src/plugins.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# Plugin API and dispatch rules

A plugin is a Rust struct implementing the `Plugin` trait in `crates/ferrocord/src/lib.rs`. Built-in plugins live in `crates/ferrocord/src/plugins.rs` ([catalogue](built-in-plugins.md)). Third-party plugins loaded at runtime are not supported; every plugin is compiled in.

## `Action`

| Variant | Meaning |
|---|---|
| `Pass` | leave it alone |
| `Replace(Value)` | swap in a modified payload. For the gateway this is the event's `d`; for a REST request the client gets a canned `200` carrying that JSON |
| `Drop` | swallow it. For a REST request the client gets a canned `204` |
| `ReplaceEvents(Vec<(String, Value)>)` | gateway only: re-emit the dispatch as these `(t, d)` events, each keeping the frame's `op` and `s`. Used to turn `MESSAGE_DELETE` into `MESSAGE_UPDATE`, or a bulk delete into one update per message |

## Hooks

| Hook | Called for | Semantics |
|---|---|---|
| `name()` | n/a | the plugin's identity **and** its key in `config.toml` |
| `on_gateway_event(event, data)` | each gateway dispatch (op 0); `data` is `d` | first-wins |
| `on_request(method, path)` | each REST request | first-wins |
| `on_request_query(method, path, &mut query)` | requests `on_request` passed, before sending | every enabled plugin edits in order |
| `on_request_body(method, path, &mut body)` | JSON bodies (up to 1 MiB, see [REST pipeline](../proxy/rest-pipeline.md)) | every enabled plugin edits in order, because two plugins may both touch one message send |
| `wants_response(method, path)` | before sending | asked first; a `true` makes the proxy request an uncompressed reply |
| `on_response_body(method, path, query, &mut body)` | responses a plugin asked for | every enabled plugin that wanted it edits in order |

All hooks except `name` default to doing nothing, so implement only what you need. Plugins are shared across connections, so every hook takes `&self`.

## Dispatch rules

`first_action` is the rule for the first-wins hooks: skip plugins that config says are off, call the rest in registration order, and return the first answer that is not `Pass`, or `Pass` when there is none. Both the REST path (`decide` in `main.rs`) and the gateway (`dispatch` in `gateway.rs`) use it. They take the config read lock only for each on/off check and never while a plugin runs, because a plugin that reads the config itself (as KeywordLogger does) would otherwise deadlock behind a waiting writer. The body, query and response hooks instead loop over every enabled plugin.

Before any plugin runs, the proxy shows each gateway event to the overlay link's state so it can learn channel and guild names (see [Proxy link](../overlay/proxy-link.md)). Only op 0 dispatches reach plugins.

### Config gating

A plugin is enabled unless `[plugins] <name> = false` (see [Configuration](../configuration.md)). The config reloads about every 2 seconds, so switching a plugin takes effect without a restart. One exception: `ReviveDeleted` is read once at startup (see [MessageLogger and ghosts](message-logging-and-ghosts.md)).

### `READY` reaches disabled plugins

For `READY`, the gateway also calls `on_gateway_event` on every **disabled** plugin and ignores the result. This lets them learn who you are, plus names and relationships, so that turning one on live later works without waiting for a reconnect. A plugin must therefore treat `READY` as a state-learning event and must not rely on being enabled to see it.

### Registration order

Order in `plugins::all` matters because of first-wins gateway dispatch: plugins that only watch an event come before plugins that rewrite the same event, and body hooks run in that same order. The concrete constraints are listed in [Built-in plugins](built-in-plugins.md).

## Adding a plugin

From `CONTRIBUTING.md`, checked against the code:

1. **Implement** `Plugin` and **register** it in `plugins::all()` in the right place in the order.
2. **Add it to `CATALOG`** in `crates/ferrocord-core/src/lib.rs` with a short description, so the installer and the overlay's menu offer it. A test (`every_plugin_is_in_the_installer_catalog`) fails if a plugin is missing, and also requires the catalogue to hold exactly the plugins plus the `ReviveDeleted` and `EditHistory` switches.
3. **Write tests** in the `tests` module of `plugins.rs`: feed in a sample payload and check the `Action` or the edited body, including the case where the plugin should leave things alone.
4. **Add a row** to the plugin table in `README.md`.

`name()` cannot be changed later without breaking users' configs. Keep state in a `parking_lot::Mutex`, cap any cache (see MessageLogger's 10,000-message cap), and for settings read a table named after the plugin from the live config (see `KeywordLogger`).

### Rules for proxy code

All Discord traffic passes through the proxy, so a crash takes Discord offline:

- no `unwrap()` or `expect()` in proxy paths (tests may);
- never slice strings by byte index on user text; use `char_indices`, `split` and similar;
- use `parking_lot` locks, which do not poison;
- never log tokens, `Authorization` headers or message content to the console; files holding message content go through `JsonlLog` ([Built-in plugins](built-in-plugins.md));
- no network calls to third parties.

### UI from a plugin

`CONTRIBUTING.md` says ideas that need new UI inside Discord cannot work. That is out of date: the [overlay](../overlay/architecture.md) now exists. A plugin can feed it through the process-wide link state (`crate::link::client()`), for example `logged`, `ghost` and `keyword` as MessageLogger and KeywordLogger do. New panels or docked buttons then require changes in `ferrocord-ui` and the shared message types in `ferrocord-core::link`, with a `VERSION` bump if one side cannot read the other's messages.
