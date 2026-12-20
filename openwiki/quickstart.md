---
type: guide
title: Quickstart
description: What Ferrocord is, its three crates, how to build, run and test it, and a task-routing map into the rest of the wiki.
tags: [quickstart, overview, build, navigation]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-f317ee207e1653d2033c81a4
    resource: repo://CONTRIBUTING.md
  - id: openwiki-source-e1ec3e7855b0ddf0f8c54e71
    resource: repo://crates/ferrocord/src/main.rs
  - id: openwiki-source-23775c3de52f3ab95a13cb8b
    resource: repo://README.md
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# Quickstart

Ferrocord is a Vencord-style plugin system for **Discord Phoenix**, Discord's native Rust client, written in Rust. Phoenix has no JavaScript or DOM to patch, so Ferrocord works at the network layer: a local HTTPS proxy on `127.0.0.1:47380` sits between Discord and its servers, decrypts only Discord's own domains using a CA created on your machine, and lets plugins pass, change or drop REST requests and gateway events. An optional in-process UI overlay, injected into Phoenix, adds buttons, panels and themes. Install, CA trust and shortcut wrapping are Windows-only for now; the proxy itself can run elsewhere.

## The workspace

`Cargo.toml` is a workspace with `members = ["crates/*"]`:

| Crate | Role |
|---|---|
| `crates/ferrocord` | The proxy binary `ferrocord.exe`, the windowless stub `ferrocordw.exe`, the `Plugin` trait, and all built-in plugins |
| `crates/ferrocord-core` | Shared pieces: the local CA, gateway codecs, the plugin `CATALOG` and Discord domain list, and the proxy-overlay link types |
| `crates/ferrocord-ui` | The overlay, a Windows `cdylib` (`ferrocord_ui.dll`) loaded into Phoenix; an empty library on other targets |

`tools/gpui-testbed` is a separate workspace for trying the overlay outside Discord. See [Architecture overview](architecture/overview.md) for how they fit together.

## Build, run and test

You need a stable Rust toolchain.

```powershell
cargo build
cargo run -p ferrocord -- trust   # once: trust the local CA
cargo run -p ferrocord            # run the proxy on 127.0.0.1:47380
```

Only one proxy can hold the port, so stop an installed background proxy first (`taskkill /F /IM ferrocord.exe`) and restart Discord to send it through your build. `RUST_LOG=debug` gives more logging. A quick check without Discord uses `curl` through the proxy with the CA from the data directory, as shown in `CONTRIBUTING.md`.

Before a pull request, run the same checks CI runs:

```powershell
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

CI, the testbed and the release script are covered in [Testing, CI and releases](development/testing-and-release.md).

## Commands

`ferrocord` takes: no argument (run the proxy), `launch [stable|canary|ptb | -- <cmd>]`, `install`, `uninstall`, `trust`, `untrust`, and the hidden `background` used at login. Double-clicking `ferrocord.exe` runs install. Details are in [Install, launch and the windowless stub](operations/install-and-launch.md).

## Where to look

| If you want to… | Read |
|---|---|
| understand the whole system and its constraints | [Architecture overview](architecture/overview.md) |
| change `config.toml`, understand live reload, find logs and data files | [Configuration and data files](configuration.md) |
| install, uninstall, launch Discord, understand shortcut wrapping or the PAC | [Install and launch](operations/install-and-launch.md) |
| see how a connection is accepted, passed through or intercepted | [Connection routing](proxy/connection-routing.md) |
| work on the CA, leaf certificates or trust | [Certificate authority](proxy/certificate-authority.md) |
| change how REST requests, bodies or responses are rewritten | [REST pipeline](proxy/rest-pipeline.md) |
| change how gateway events are decoded, rewritten or injected | [Gateway pipeline](proxy/gateway-pipeline.md) |
| write a plugin or understand hook and dispatch rules | [Plugin API](plugins/plugin-api.md) |
| find out what a specific built-in plugin does | [Built-in plugins](plugins/built-in-plugins.md) |
| work on deleted or edited message handling, ghosts or edit history | [MessageLogger and ghosts](plugins/message-logging-and-ghosts.md) |
| understand how the overlay hooks into Phoenix or why it uses DirectComposition | [Overlay architecture](overlay/architecture.md) |
| change the proxy-overlay messages or the named pipe | [Proxy link](overlay/proxy-link.md) |
| change panels, mouse routing, the hotkey or docked buttons | [Panels, input and docking](overlay/panel-input-and-docking.md) |
| change themes, recolouring or red/gold message text | [Themes and tinting](overlay/themes-and-tinting.md) |
| run tests, CI, the testbed or cut a release | [Testing, CI and releases](development/testing-and-release.md) |

## Things worth knowing first

- **Phoenix goes offline when the proxy is not running.** It does not fall back to a direct connection, which is why the install order and the wrapped shortcuts matter.
- **Proxy code must not panic.** All Discord traffic passes through it. The rules (no `unwrap` in proxy paths, no byte-index string slicing, `parking_lot` locks, no logging of content, no third-party network calls) are in [Plugin API](plugins/plugin-api.md).
- **`CONTRIBUTING.md` is partly out of date.** It says ideas that need new UI inside Discord cannot work; the overlay now exists. Treat source and tests as authoritative.
- **Plugin switches are live**, except `ReviveDeleted`, which is read at startup.
