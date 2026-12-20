---
type: reference
title: Configuration and data files
description: The config.toml schema shared by the proxy, installer and overlay, its on-by-default and live-reload semantics, how it is written safely, and the files kept in Ferrocord's data directory.
tags: [configuration, config-toml, data-directory, live-reload, logs]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-d65aa6c986dd6be47e2af616
    resource: repo://crates/ferrocord-core/src/ca.rs
  - id: openwiki-source-8178615180671e0228e5b752
    resource: repo://crates/ferrocord-ui/src/config.rs
  - id: openwiki-source-f5411d911ea1b6571e836dc7
    resource: repo://crates/ferrocord-ui/src/theme.rs
  - id: openwiki-source-6357234ef5f3ec54c45fe428
    resource: repo://crates/ferrocord/src/bin/ferrocordw.rs
  - id: openwiki-source-42f0bf8ea71e8d045a3d604b
    resource: repo://crates/ferrocord/src/config.rs
  - id: openwiki-source-f24558310fd6f72cdfe28972
    resource: repo://crates/ferrocord/src/plugins.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# Configuration and data files

Everything Ferrocord keeps on disk lives in one **data directory**. On Windows that is `%LOCALAPPDATA%\ferrocord`. On Linux it is `~/.config/ferrocord` and on macOS `~/Library/Application Support/ferrocord`. Older installs used the roaming directory, and the proxy moves them over on start (see [Certificate authority](proxy/certificate-authority.md)). `config.toml` sits beside the CA in that directory.

Three components read or write `config.toml`:

| Component | Code | Reads | Writes |
|---|---|---|---|
| Proxy | `crates/ferrocord/src/config.rs` | everything it understands, polled every 2 s | never at runtime |
| Installer | `config::save` via `setup.rs` | current choices to preselect | `[plugins]`, `[install] channels`, `[KeywordLogger] keywords` |
| Overlay | `crates/ferrocord-ui/src/config.rs`, `theme.rs` | `[plugins]`, `[ui.theme]` | `[plugins]` switches, `[ui.theme]` |

## Schema

```toml
[plugins]
# Every plugin runs unless listed as false here. Keys are Plugin::name() values.
SilentTyping = false
ReviveDeleted = true      # read once at proxy start
EditHistory = true

[KeywordLogger]
keywords = ["ferrocord", "my-username"]   # case-insensitive whole-word match

[TextReplace]
rules = [ { find = "{{shrug}}", replace = "¯\\_(ツ)_/¯" } ]   # plain text, in order

[install]
channels = ["canary"]     # Discord channels routed through Ferrocord

[ui]
enabled = false           # inject the overlay on `ferrocord launch`

[ui.theme]                # overlay recolouring (see Themes page)
enabled = true
reach = 0.1               # clamped to 0.02..=0.4
colors = [ { from = "#121214", to = "#1e1e2e" } ]   # at most 16 pairs
```

The proxy deserializes `[plugins]`, `[KeywordLogger]`, `[TextReplace]`, `[install]` and `[ui] enabled` into `Config`. Any other table is ignored by the proxy, but the installer and overlay keep it when they rewrite the file.

### On by default

`Config::enabled(name)` returns true unless `[plugins]` lists the name as `false`. So a missing file, an empty file, or a plugin nobody listed means **everything runs**. The overlay's `Switches::enabled` follows the same rule.

The installer uses a different question. `Config::chosen(name)` is true only when the plugin is listed as `true`, so a fresh install starts with nothing ticked in the plugin picker.

`ReviveDeleted` and `EditHistory` are switches rather than plugins: they appear in `CATALOG` but not in `plugins::all`. `MessageLogger` reads `EditHistory` live. The proxy reads `ReviveDeleted` once in `run_proxy`, so changing it needs a proxy restart (rerunning `ferrocord install` restarts the proxy).

### Plugin settings tables

Plugins with settings get a table named after the plugin. `KeywordLogger` and `TextReplace` hold the shared `Arc<RwLock<Config>>` and read it on every event, so edits apply without a restart. When adding a setting, add a field to `Config` with the plugin's name as the serde `rename` (see [Plugin API](plugins/plugin-api.md)).

## Live reload

`config::watch` spawns a Tokio task that re-reads the file every 2 seconds and swaps the shared config only when the parsed value differs. A parse error is logged and **the last good config is kept**, so a typo can't silently turn every plugin back on.

At startup `config::load` is more lenient: a malformed file logs a warning and falls back to defaults (all plugins on).

Plugins must not hold the config lock while dispatch is running. Both the gateway and REST paths take a read lock only for each on/off check and never across a plugin call. This matters because `parking_lot` readers queue behind a waiting writer, so a plugin that reads the config itself could otherwise deadlock behind the watcher's write.

## Writing the file safely

Every writer does read → merge → write to a temp file → rename:

- The installer's `config::save` merges its `Choices` into the existing TOML table, keeping every other key, then writes `config.toml.tmp` and renames it. A malformed existing file is an error and is left untouched. Rewriting does drop comments (noted as a shortcut in the source).
- The overlay's `config::update` does the same with `config.toml.ui-tmp`, behind a process-wide mutex. The plugin switches and the theme saver run on different threads, and the mutex serializes them.

The rename matters because the proxy would read a half-written or empty file as "all defaults".

The overlay locates the file with `ferrocord_core::ca::current_ca_dir()`, which never moves files, because the overlay runs inside Discord and mustn't migrate the proxy's data. `FERROCORD_UI_CONFIG` overrides the path, which is handy for trying the panel in the GPUI testbed.

## Environment variables

| Variable | Read by | Effect |
|---|---|---|
| `RUST_LOG` | proxy | `tracing` filter; default `info` |
| `FERROCORD_UI_ENABLED`, `FERROCORD_UI_SKIP` | proxy (`start_client`) | set by `launch` on the client command to decide injection |
| `FERROCORD_UI_READY_EVENT` | overlay | name of the event the DLL signals once its hooks are installed |
| `FERROCORD_UI_CONFIG` | overlay | alternate `config.toml` path |
| `FERROCORD_UI_DLL` | GPUI testbed | DLL to load before opening the window |

Holding **Shift** while `ferrocord launch` starts skips the overlay for that launch.

## Data directory contents

| File | Written by | Contents |
|---|---|---|
| `ca-cert.pem`, `ca-key.pem` | `CertAuthority::load_or_create` | Local root CA; the key is private (0600 on Unix). |
| `config.toml` | installer, overlay, user | Settings above. |
| `messages.log` | MessageLogger | Deleted and edited messages, JSON Lines. |
| `keywords.log` | KeywordLogger | Keyword matches. |
| `relationships.log` | RelationshipNotifier | Friend and server removals. |
| `proxy.log`, `launch.log` | `ferrocordw` | Proxy stdout/stderr; `proxy.log` is truncated each start, `launch.log` is appended until 1 MB. |
| `ui.log` | overlay | Overlay diagnostics (always under `%LOCALAPPDATA%\ferrocord`). |
| `icon.png` | `notify::icon_path` | Toast icon, written on first toast. |

Plugin logs go through `JsonlLog`. It opens files append-only (0600 on Unix) and rotates a file to `<name>.1` at startup when it is over 10 MB, keeping one old copy. A failed write only logs a warning. Message content is never written to the console.
