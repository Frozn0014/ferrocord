---
type: guide
title: Install, launch and the windowless stub
description: How `ferrocord install`, `uninstall`, `background` and `launch` work on Windows, including shortcut wrapping, PAC ordering, the ferrocordw stub and its logs, client detection, and suspended-start overlay injection.
tags: [install, launch, ferrocordw, pac, shortcuts, injection]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-6357234ef5f3ec54c45fe428
    resource: repo://crates/ferrocord/src/bin/ferrocordw.rs
  - id: openwiki-source-4790fa62750259c061b24ecb
    resource: repo://crates/ferrocord/src/install.rs
  - id: openwiki-source-ca6675b1354f6a61b0dc31cb
    resource: repo://crates/ferrocord/src/launch.rs
  - id: openwiki-source-e1ec3e7855b0ddf0f8c54e71
    resource: repo://crates/ferrocord/src/main.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# Install, launch and the windowless stub

Ferrocord is two binaries: the console `ferrocord.exe` and `ferrocordw.exe`, a GUI-subsystem stub that runs the first without a console window. Shortcuts and the login entry point at the stub so that no terminal flashes. See [Architecture overview](../architecture/overview.md) for the runtime and [Configuration](../configuration.md) for the files mentioned here.

## Commands

| Command | Effect |
|---|---|
| `ferrocord` | Run the proxy on `127.0.0.1:47380`. |
| `ferrocord launch [stable\|canary\|ptb]` or `launch -- <cmd>` | Run the proxy (or reuse one) and start a Discord client. |
| `ferrocord install` / `uninstall` | Set up or undo the Windows integration. |
| `ferrocord background` | The proxy started hidden at login. |
| `trust` / `untrust` | Add or remove the CA in the user trust store. |

Double-clicking `ferrocord.exe` runs `install` and waits for Enter instead of starting a bare proxy; the check requires that the console has a single attached process and that stdin is a terminal, so `ferrocordw`'s hidden console never matches. Install is Windows-only; elsewhere use `launch -- <cmd>`.

## Install

`cmd_install` runs in this order:

1. `check_pac` refuses to continue if Windows already has an `AutoConfigURL` that is not Ferrocord's own, so a work or school script is never replaced.
2. `setup::run` shows the interactive picker for channels, plugins and keywords and saves them to `config.toml`. Cancelling changes nothing. See [Configuration](../configuration.md).
3. `cmd_trust` creates the CA if needed and installs it with `certutil`.
4. `install::install` does the rest, in the order below.

Inside `install::install`:

1. Writes the per-user Run key value `Ferrocord` as `"<ferrocordw.exe>" background`.
2. Wraps Discord shortcuts and Discord's own Run entry (see below).
3. Stops any running `ferrocord.exe` (every instance except itself), waits 300 ms, and starts `ferrocordw background`.
4. Waits up to 5 s for the proxy to answer on the port, and fails with a pointer to `proxy.log` otherwise.
5. Only then sets `AutoConfigURL` to `http://127.0.0.1:47380/proxy.pac`.

The PAC setting is deliberately last. Once Windows sends Discord's hosts to Ferrocord, Phoenix is offline without the proxy, so an earlier failure must not leave it set. Phoenix 2.0.101493 and later ignores `HTTPS_PROXY`, which is why the PAC is the routing mechanism (see [Connection routing](../proxy/connection-routing.md)). A warning is logged when installing from a `target` build folder, because `cargo clean` would break the shortcuts.

### Shortcut and Run-key wrapping

`sync` lists every Discord shortcut and Run-key value through PowerShell (`WScript.Shell` for `.lnk` files). `plan` then decides what to change:

- A channel is wanted only if the target sits directly under `%LOCALAPPDATA%\Discord`, `DiscordCanary` or `DiscordPTB` (the channel's stub or `Update.exe`) **and** that install's `launcher_settings.toml` mentions `phoenix`.
- A wanted shortcut gets target `ferrocordw.exe` and arguments `launch -- "<original target>" <original args>`. Its icon is pinned to the original target when it had none.
- A wanted Run entry becomes `"<ferrocordw.exe>" launch -- <original command line>`.
- An entry already pointing at the stub whose wrapped original is no longer wanted is restored from its own arguments. No backup file exists because the original command is kept inside the wrapped one.
- Entries already in the right state are left alone, and Ferrocord's own `Ferrocord` Run value is skipped.

PowerShell receives values through environment variables, never spliced into the script, so unusual paths cannot break quoting.

### Uninstall

`uninstall` restores every wrapped entry (`sync(None, [])`), removes the Run value, and removes `AutoConfigURL` only if it still equals Ferrocord's PAC URL. It also stops the running proxy and deletes the `Ferrocord` AppUserModelId toast registration. The `uninstall` command then also untrusts the CA.

## Background mode and re-wrapping

`background` starts a blocking task that calls `install::reapply` with the channels saved at install time (`None` means every installed Phoenix channel), and serves the proxy at once so PowerShell's slow start does not keep Phoenix offline. This repairs shortcuts and Run entries that Discord's updater recreated. A failed re-wrap only logs a warning.

## The `ferrocordw` stub

`ferrocordw` starts the `ferrocord` binary next to it with the same arguments, no stdin and `CREATE_NO_WINDOW`, then exits. Output goes to the data directory:

- `launch.log` for `launch`, appended to until it reaches 1 MB, because an earlier `launch` may still be the running proxy writing to it.
- `proxy.log` for everything else, truncated on each start.

If the spawn itself fails, the error is written to the log.

## Launch

`launch` loads the config and decides whether to use the overlay: it is on when `ui_enabled()` and Shift is **not** held (`GetAsyncKeyState(VK_SHIFT)`). It then builds the client command, sets `FERROCORD_UI_ENABLED` and `FERROCORD_UI_SKIP`, and calls `run_proxy`.

**Already-running proxy.** If binding the port fails with address-in-use, `launch` checks that the holder really is `ferrocord.exe` (`ferrocord_listening`). If so, it only starts the client against the existing proxy and returns. If another program owns the port it refuses, because that program would receive Discord's traffic.

**Client detection.** `CLIENTS` lists stable, canary and ptb with their folders under `%LOCALAPPDATA%`. With a channel the detection is limited to it, otherwise the first found wins. Normally the launcher stub (`Discord.exe` etc.) is used. When the overlay is on, `real_build` makes detection pick the highest-numbered `phoenix-<version>\<exe>` build directly, comparing versions as numbers, because the overlay must be loaded into the process that draws the window, not the stub that exits. This skips the stub's update check. The command also gets `HTTPS_PROXY`/`https_proxy` and `NO_PROXY=localhost,127.0.0.1,::1`, which only help programs that read them.

### Overlay injection

With the overlay enabled, `launch::start` does a suspended start:

1. Create a named event `Local\FerrocordUiReady-<pid>-<nanos>` and pass it in `FERROCORD_UI_READY_EVENT`.
2. Spawn the client with `CREATE_SUSPENDED`.
3. `inject` loads `ferrocord_ui.dll` from beside `ferrocord.exe` through `CreateRemoteThread` on `LoadLibraryA`, waiting up to 30 s. A missing DLL is an error.
4. Wait up to 10 s for the DLL to signal that its hooks are installed. Phoenix can create its swap chain before a normal post-spawn injection lands, so the primary thread must not run before this.
5. `resume_primary_thread` finds the suspended thread by probing each thread's suspend count (suspend, then immediately resume, and pick the one whose previous count was above zero), then resumes it.

Any failure after spawning kills the child. See [Overlay architecture](../overlay/architecture.md) for what the DLL does once loaded. Without the overlay, the client is just spawned and the proxy logs when it exits while continuing to run.
