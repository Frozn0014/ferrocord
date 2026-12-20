---
type: architecture
title: System overview
description: How Ferrocord's proxy process, shared core crate and optional in-process overlay DLL fit together, and how Discord traffic and plugin data flow between them.
tags: [architecture, proxy, overlay, plugins, workspace]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-25cf521af66ac2c756aa2fbc
    resource: repo://crates/ferrocord-core/src/lib.rs
  - id: openwiki-source-6c5089df04b7756665c945c1
    resource: repo://crates/ferrocord-ui/src/lib.rs
  - id: openwiki-source-42f0bf8ea71e8d045a3d604b
    resource: repo://crates/ferrocord/src/config.rs
  - id: openwiki-source-c0e6257e900738a1972470c5
    resource: repo://crates/ferrocord/src/gateway.rs
  - id: openwiki-source-ca6675b1354f6a61b0dc31cb
    resource: repo://crates/ferrocord/src/launch.rs
  - id: openwiki-source-327fb5b8411a78df7f7aed92
    resource: repo://crates/ferrocord/src/link.rs
  - id: openwiki-source-e1ec3e7855b0ddf0f8c54e71
    resource: repo://crates/ferrocord/src/main.rs
  - id: openwiki-source-f24558310fd6f72cdfe28972
    resource: repo://crates/ferrocord/src/plugins.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# System overview

Ferrocord adds plugins to Discord Phoenix, Discord's native Rust/GPUI client. Phoenix has no JavaScript or DOM to patch, so Ferrocord works mainly at the **network layer**. A local HTTPS proxy decrypts Discord's REST and gateway traffic with a per-install certificate authority, and built-in plugins pass, rewrite or drop that traffic. An optional **UI overlay** DLL is injected into Phoenix to draw buttons, panels, themes and coloured text on top of the client.

## Workspace layout

The Cargo workspace (`Cargo.toml`, `members = ["crates/*"]`) has three crates. A separate GPUI testbed under `tools/` is its own workspace.

| Crate | Kind | Responsibility |
|---|---|---|
| `crates/ferrocord-core` | library | The shared pieces both other crates need: the Discord domain list, the plugin `CATALOG`, the local CA (`ca`), the gateway stream codecs (`gateway`) and the overlay link protocol types (`link`). |
| `crates/ferrocord` | binaries `ferrocord` and `ferrocordw`, plus a small library | The proxy, the plugin trait and the built-in plugins, config, install/uninstall, launching Discord, toasts and the proxy end of the overlay link. |
| `crates/ferrocord-ui` | `cdylib` (`ferrocord_ui.dll`) | The in-process overlay: DXGI/DirectComposition hooks, egui rendering, input routing, UI Automation anchors, themes and the overlay end of the link. It is Windows-only and builds to an empty library elsewhere. |
| `tools/gpui-testbed` | standalone binary | A small GPUI window that loads the overlay DLL, so the overlay can be developed without Discord. |

`ferrocord-core::CATALOG` lives in the core crate so that the installer (in `ferrocord`) and the overlay's plugin switches (in `ferrocord-ui`) show the same list.

## Runtime picture

```text
 Discord Phoenix process                         ferrocord.exe (proxy, 127.0.0.1:47380)
┌──────────────────────────────┐   HTTPS via   ┌───────────────────────────────────────┐
│ GPUI client                  │──CONNECT────▶ │ accept_loop → handle                  │
│                              │   (PAC)       │   ├─ /proxy.pac  → PAC script          │
│ ferrocord_ui.dll (optional)  │               │   ├─ passthrough (CDN, voice, other    │
│   hooks, egui, UIA anchors   │               │   │   channels) → raw TCP tunnel       │
│   link thread ───────────────┼─named pipe───▶│   └─ intercept (REST + gateway hosts)  │
└──────────────────────────────┘ \\.\pipe\     │        TLS MITM with minted leaf       │
                                 ferrocord-ui  │        ├─ REST: proxy_request + hooks  │──▶ discord.com
                                               │        └─ gateway: WebSocket + codecs  │──▶ gateway.discord.gg
                                               │   plugins (Vec<Box<dyn Plugin>>)       │
                                               │   link::ClientState (channel, logs,    │
                                               │     ghosts, keyword hits)              │
                                               └───────────────────────────────────────┘
```

### Proxy startup

`run_proxy` in `crates/ferrocord/src/main.rs` does this when it starts:

1. Binds `127.0.0.1:47380` first. If the port is taken and this is a `launch`, it checks that the holder is a `ferrocord.exe` and only then starts Discord pointed at that proxy (see [Connection routing](../proxy/connection-routing.md)).
2. Loads or creates the CA from the data directory (see [Certificate authority](../proxy/certificate-authority.md)).
3. Loads `config.toml`, reads `ReviveDeleted` once, and starts the 2-second config watcher (see [Configuration](../configuration.md)).
4. Builds the plugin list with `plugins::all`, in dispatch order.
5. On Windows, spawns the named-pipe server for the overlay link.
6. Accepts connections until Ctrl+C.

### Traffic flow

Windows' proxy auto-config (PAC) sends only Discord's domains to the proxy. Each connection opens with an HTTP `CONNECT`. Only REST hosts (`discord.com`, `canary.`/`ptb.discord.com`) and gateway hosts (`gateway*.discord.gg`) are decrypted. Everything else, and traffic from Discord channels that weren't chosen at install, is tunnelled untouched.

- **REST** requests go through `on_request` (first non-`Pass` wins), then query, body and response edits that every enabled plugin can make. See [REST request pipeline](../proxy/rest-pipeline.md).
- **Gateway** messages from Discord are decompressed (`zlib-stream` or Phoenix's `zstd-stream`) and parsed as JSON. Dispatch events go to `on_gateway_event`, and the result is compressed again for the client. Client-to-Discord frames are forwarded untouched, except that a RESUME is refused before this proxy has seen a READY. See [Gateway WebSocket pipeline](../proxy/gateway-pipeline.md).

### Plugins

Plugins implement the `Plugin` trait in `crates/ferrocord/src/lib.rs` and return an `Action` (`Pass`, `Replace`, `Drop`, `ReplaceEvents`). All plugins stay constructed for the whole run. `config.toml` only gates dispatch, so turning a plugin off and on keeps its state. See [Plugin API](../plugins/plugin-api.md), [Built-in plugins](../plugins/built-in-plugins.md) and [MessageLogger, ReviveDeleted and EditHistory](../plugins/message-logging-and-ghosts.md).

### The overlay and the link

When `[ui] enabled = true`, `ferrocord launch` starts the real Phoenix build suspended, injects `ferrocord_ui.dll` with `LoadLibraryA` in a remote thread, waits for the DLL to signal that its hooks are in, and then resumes the process. The DLL's `DllMain` starts threads for hook installation, the proxy link, theme watching and UI Automation anchors.

The proxy keeps one process-wide `link::ClientState`. The REST and gateway paths feed it with the channel you are viewing, channel names, deleted and edited messages, ghosts and keyword hits. The pipe server streams that state to each connected overlay as a backlog followed by live updates. The overlay can send `ClearGhosts` back, and the proxy answers by injecting `MESSAGE_DELETE` events into every gateway connection. See [Proxy–overlay link](../overlay/proxy-link.md) and [UI overlay architecture](../overlay/architecture.md).

Plugins change behaviour depending on whether an overlay is connected. For example, ghosts carry a `🗑️🔴 [DELETED]` marker only when no overlay is connected, because the overlay draws their text in red instead.

## Design constraints to keep in mind

- **The proxy is on Discord's critical path.** Phoenix doesn't fall back to a direct connection, so Discord is offline whenever the proxy is down. CONTRIBUTING.md forbids `unwrap`/`expect` in proxy paths and requires `parking_lot` locks.
- **Privacy.** Message content is only written to private JSON Lines logs, never to the console. Webhook tokens are cut out of logged paths. The overlay pipe accepts only the current user.
- **Least-privilege CA.** The CA is name-constrained to Discord's domains and excludes every IP address.
- **Windows-first.** Install, trust, channel ownership lookup, toasts, the pipe and the overlay are Windows-only. On other platforms the proxy runs and the user trusts the CA themselves.
