---
type: reference
title: Local certificate authority and trust
description: The per-install, name-constrained root CA, how leaf certificates are minted and cached, where the CA lives and how the roaming-to-local migration works, and how trust and untrust use certutil.
tags: [tls, certificate-authority, trust, certutil, security, ferrocord-core]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-d65aa6c986dd6be47e2af616
    resource: repo://crates/ferrocord-core/src/ca.rs
  - id: openwiki-source-e1ec3e7855b0ddf0f8c54e71
    resource: repo://crates/ferrocord/src/main.rs
  - id: openwiki-source-767a31c25fe29c9da324a736
    resource: repo://crates/ferrocord/src/trust.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# Local certificate authority and trust

To read Discord's encrypted traffic the proxy terminates TLS itself, so the client must trust certificates that Ferrocord signs. That is the job of a **per-install root CA** created on first use (`crates/ferrocord-core/src/ca.rs`). Which connections get intercepted is covered in [Connection routing](connection-routing.md), and `trust` is run during [install](../operations/install-and-launch.md).

## Files and loading

`CertAuthority::load_or_create(dir)` creates the directory if needed and uses two files there:

- `ca-cert.pem`: the public certificate, which can be imported into an OS trust store.
- `ca-key.pem`: the private key, written with mode `0600` on Unix. On Windows it relies on the per-user data directory's ACLs.

If both files exist they are loaded. Otherwise a new key is generated, a self-signed root is created from it and both are written. Reloading reuses the same CA, which a unit test checks. Every install therefore has its own CA key, and nothing ships in the binary.

## What the root may do

The root is deliberately weak for a CA (`root_params`):

- it can sign leaves only: `BasicConstraints` path length **0** (no intermediates) and key usage limited to certificate signing;
- subject name `Ferrocord Local CA`; validity 2025 to 2045;
- **name constraints** permit only Discord's DNS subtrees (`discord.com`, `discord.gg`, `discordapp.com`, `discordapp.net`, `discord.media`, which also cover subdomains by RFC 5280) and **exclude every IPv4 and IPv6 address**. A DNS-only constraint says nothing about IP SANs, which would otherwise leave the CA able to sign for any IP literal.

So even if the key leaked, a conforming client that trusts the CA would still refuse certificates it signs for any other site. A unit test asserts that the constraints list the Discord domains and both "everything" IP ranges. The same `DISCORD_DOMAINS` constant feeds the proxy's own host checks.

## Leaf certificates

When the proxy intercepts a `CONNECT` it answers `200 Connection Established`, calls `leaf_for(host)` and accepts TLS with that certificate. `leaf_for` mints a fresh key and a certificate for the host (common name and DNS SAN, `DigitalSignature` plus `ServerAuth`, valid 2025 to 2035) signed by the root, and caches it per host so each host is minted only once. The proxy advertises no ALPN, so clients stay on HTTP/1.1. Upstream, the proxy makes its own separate TLS connection to the real server with the real name as SNI.

## Where the CA lives

`default_ca_dir()` is the data directory shared with the config and logs (see [Configuration](../configuration.md)): the user's **local** config directory plus `ferrocord`, which is `%LOCALAPPDATA%\ferrocord` on Windows, so the CA key and message logs never roam to a profile server.

Older installs kept it in the roaming directory. `default_ca_dir` migrates them: if only the old directory holds a `ca-key.pem`, it is renamed into place. The presence of the key decides, not the rename result, because another process (login starts two) may move it first. If the move fails, for instance because a running proxy holds its log files open, the old directory keeps being used so the trusted CA and config stay in effect, and a later start retries. A stale old directory never wins over a new one that has a CA.

`current_ca_dir()` returns the same answer without moving anything, for readers outside the proxy such as the overlay inside Discord, which should not move the proxy's files.

## Trust and untrust

`ferrocord trust` (run by `install`) loads or creates the CA and installs `ca-cert.pem` with `certutil -user -f -addstore Root`: the current user's Trusted Root store, with no admin rights needed. `untrust` (run by `uninstall`) runs `certutil -user -delstore Root "Ferrocord Local CA"`, matching on the common name. A non-zero `certutil` exit fails the command. On other platforms both commands only print what to import or remove manually; trust is Windows-only for now.
