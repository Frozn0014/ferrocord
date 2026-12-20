---
type: guide
title: Connection routing and TLS interception
description: How the proxy accepts connections on 127.0.0.1:47380, serves the PAC script, chooses between passthrough and interception by host class and by which Discord channel owns the socket, and terminates and re-originates TLS.
tags: [proxy, routing, pac, connect, tls, passthrough, owner-lookup]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-e1ec3e7855b0ddf0f8c54e71
    resource: repo://crates/ferrocord/src/main.rs
  - id: openwiki-source-e199aae3fda9cb9d1bf0c950
    resource: repo://crates/ferrocord/src/owner.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# Connection routing and TLS interception

Everything starts in `crates/ferrocord/src/main.rs`. The proxy listens on `127.0.0.1:47380`, an uncommon port so dev servers (often on 8080) do not clash with it. For each accepted connection a Tokio task runs `handle`, and an error in one connection is only logged, never fatal. Startup order and the overall runtime are in [Architecture overview](../architecture/overview.md).

## How traffic arrives

Discord clients reach the proxy in one of two ways:

- **PAC** (Windows, Phoenix): `install` points the system `AutoConfigURL` at `http://127.0.0.1:47380/proxy.pac`, which the proxy serves itself. Phoenix 2.0.101493 and later ignores `HTTPS_PROXY`, so this is how it is routed. See [Install and launch](../operations/install-and-launch.md).
- **Environment variables**: `launch` sets `HTTPS_PROXY` for programs that read them, such as curl or a custom `launch -- <cmd>`.

Either way, the client sends an HTTP `CONNECT host:port`.

### The PAC script

`pac_script()` is generated from `DISCORD_DOMAINS` in `ferrocord-core` (`discord.com`, `discord.gg`, `discordapp.com`, `discordapp.net`, `discord.media`). For each domain it matches the host itself and any subdomain; those go to `PROXY 127.0.0.1:47380; DIRECT`, and everything else goes `DIRECT`. A `GET /proxy.pac` (with or without a query) is answered with `application/x-ns-proxy-autoconfig` and `Cache-Control: no-store`, then the connection closes.

If the proxy is down the PAC cannot be fetched. Other apps then go direct, but Phoenix has no fallback and stays offline, which is why `install` sets the PAC last and opening Discord starts the proxy first.

## Reading the request

`read_connect_header` reads until `\r\n\r\n`, rejecting headers over 16 KiB. If the peer closes without sending anything it returns "no request" and `handle` returns quietly: that is `launch` probing who holds the port, not an error. Bytes that arrive after the header are kept as `leftover`.

## Passthrough or intercept

After the PAC check, `handle` parses the `CONNECT` target and classifies it:

| Host | Treatment |
|---|---|
| Not under a Discord domain | passthrough |
| Discord, but neither gateway nor REST (CDN, voice and so on) | passthrough |
| Gateway host | intercept, then the [gateway pipeline](gateway-pipeline.md) |
| REST host | intercept, then the [REST pipeline](rest-pipeline.md) |
| Gateway or REST host, but from a client of a channel you did not choose at install | passthrough |

- A host is a Discord host if it equals a Discord domain or ends with `.` plus one.
- **Gateway hosts** start with `gateway` and end with `.discord.gg`. That covers `gateway.discord.gg` and the regional nodes that `resume_gateway_url` in READY sends clients to on resume, such as `gateway-us-east1-b.discord.gg`.
- **REST hosts** are exactly `discord.com`, `canary.discord.com` and `ptb.discord.com`; Canary and PTB clients call their own hosts.
- Only REST and gateway traffic can reach plugins. Decrypting the rest gains nothing and would cost the client HTTP/2, because no ALPN is offered.

### The unchosen-channel check

The PAC sends every app's Discord traffic to the proxy, including channels you did not select in the installer. To honour the choice, `unchosen_client` first reads the saved channels from config; if none are saved, or none are recognised, it intercepts. Otherwise it asks `owner::channel_of` which process owns the client end of the socket:

1. It walks the IPv4 TCP table with `GetExtendedTcpTable` (owner PID), matching the row whose local end is the client's peer address and whose remote end is the proxy's listener. The buffer is regrown up to four times because the table can grow between calls.
2. It resolves the PID's executable path.
3. It maps the path to a channel: the path must be below `%LOCALAPPDATA%\<channel folder>\…` for Discord, DiscordCanary or DiscordPTB, so the stub and any `phoenix-…` or `app-…` build below it all count. Slicing uses `get`, so a multi-byte path cannot panic.

If the owner is a recognised Discord install whose channel is not in the saved list, the connection is tunnelled untouched. A program that is not a Discord install under `%LOCALAPPDATA%` (curl, a custom launch) fails the lookup and is intercepted.

The same TCP-table technique answers "is the port holder `ferrocord.exe`?" for `launch` (`ferrocord_listening`, which retries every 200 ms), described in [Install and launch](../operations/install-and-launch.md). Off Windows that check simply assumes yes.

## Passthrough

`passthrough` connects to the target, replies `200 Connection Established`, forwards any leftover bytes upstream, and then copies bytes both ways without looking at them.

## Interception

`intercept` is the man-in-the-middle for the Discord hosts above:

1. Fail closed if the client sent bytes before the TLS ClientHello (clients wait for the 200, so normally there are none). The source marks a replaying reader as a possible future need.
2. Reply `200 Connection Established`.
3. Mint or reuse the leaf for the host from the [local CA](certificate-authority.md) and accept the client's TLS with it. The server config is rebuilt per connection, a noted shortcut.
4. Open a separate TCP and TLS connection to the real target, verified against the bundled `webpki` roots, with the host as SNI.
5. For gateway hosts, hand both TLS streams to `gateway::proxy`. For REST hosts, run an HTTP/1.1 server toward the client and an HTTP/1.1 client toward Discord, passing each request through `proxy_request`. Only HTTP/1.1 is supported, with no ALPN advertised so the client falls back; an h2 path would be needed if Discord ever refused to.
6. If Discord closes its side, for example an idle keep-alive, the client side is shut down gracefully so its next request opens a fresh connection instead of failing on a dead one.
