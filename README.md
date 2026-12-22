# Ferrocord

**Iron-clad plugins for Discord Phoenix.** Looking for something like Vencord for Discord Phoenix? Ferrocord brings Vencord-style plugins to Discord's new native Rust client: see deleted messages and edit history, hide your typing, block telemetry and more.

<!-- DEMO GIF: save a 10-15 second recording as docs/demo.gif, then replace this comment with:
![A deleted message turning red, the edit history window and the Ferrocord plugin menu](docs/demo.gif)
-->

**[Download Ferrocord](https://github.com/Frozn0014/ferrocord/releases)** · [Plugins](#plugins) · [What it changes on your PC](#what-it-changes-on-your-pc) · [Uninstall](#uninstall)

## Install

You need **Windows 10/11** and **Discord Phoenix** (currently only available to Nitro users). For Linux and macOS, see [Other platforms](#other-platforms).

1. Download `ferrocord-<version>-windows-x64.zip` from [Releases](https://github.com/Frozn0014/ferrocord/releases). The [UI overlay](#ui-overlay) needs v0.3.0 or later, and is on by default in versions after v0.3.0.
2. **Unzip it to a folder you'll keep**, e.g. `%LOCALAPPDATA%\Programs\Ferrocord`. Your Discord shortcuts will point at this folder, so don't run it from Downloads. Keep all included files together, including `ferrocord_ui.dll`.
3. Double-click `ferrocord.exe`, answer the setup questions, then restart Discord. (From a terminal, the same thing is `.\ferrocord.exe install`.)

The exes aren't code-signed, so Windows SmartScreen may warn about an unrecognized app. Click **More info**, then **Run anyway**. To check your download first, compare the output of `Get-FileHash <the zip>` with the SHA-256 shown next to the file on the release page.

> [!IMPORTANT]
> Discord Phoenix doesn't fall back to a direct connection. **While Ferrocord is installed, Discord stays offline whenever the proxy isn't running.** The login entry and wrapped shortcuts normally keep it running. To go back to plain Discord, run `ferrocord uninstall`.

### From source

If you'd rather not run a prebuilt exe, install [Rust](https://rustup.rs), then run:

```powershell
cargo install --git https://github.com/Frozn0014/ferrocord ferrocord
ferrocord install
```

This installs the proxy and its plugins, without the UI overlay.

## Plugins

| Plugin | What it does |
|---|---|
| **NoTrack** | Blocks Discord's analytics and telemetry (`/science`, `/metrics`) |
| **SilentTyping** | Others don't see when you're typing. With the UI overlay, a button in the message box shows whether it's on and switches it |
| **NoReplyMention** | Replies don't ping the person you reply to |
| **ClearURLs** | Strips tracking parameters (`utm_*`, `fbclid`, `si`, …) from links you send |
| **TextReplace** | Replaces text in messages you send, by rules you set in the config |
| **MessageLogger** | Logs deleted and edited messages to a private file |
| **ReviveDeleted** | Deleted messages stay visible with their text in red (needs MessageLogger; without the UI overlay they are marked `🗑️🔴 [DELETED]` instead). With the overlay you can clear one from its toolbar or right-click menu, or all of them from the Messages panel |
| **EditHistory** | Edited messages show their earlier versions: with the UI overlay, in a window opened by a pencil next to "(edited)"; without it, as small text underneath (needs MessageLogger) |
| **NoBlockedMessages** | New messages from people you blocked are hidden completely |
| **HideOthersTyping** | You don't see when others are typing |
| **KeywordLogger** | Logs messages that contain your keywords and shows a notification. With the UI overlay, those messages get gold text and a gold bar, like a mention |
| **RelationshipNotifier** | Tells you when a friend removes you or you lose a server |
| **FriendOnlineNotifier** | Shows a notification when a friend comes online |
| **IgnoreActivities** | Hides what other people are playing or listening to |

## What it changes on your PC

Ferrocord decrypts Discord's traffic, so you should know exactly what you're installing. `ferrocord install` asks which Discord apps to route through Ferrocord and which plugins to turn on. The plugin list is grouped by category; type to search it. Then it:

- creates a local CA and adds it to your user certificate store (you'll see a Windows prompt to confirm),
- points Windows' proxy auto-config (PAC) at Ferrocord, so only Discord domains go to the proxy,
- starts the proxy hidden at login,
- wraps your Discord shortcuts so opening Discord starts the proxy first.

**What limits it:**

- The CA is created on your PC and name-constrained to Discord's domains, so it can't be used to sign certificates for any other site.
- Ferrocord has no telemetry or update checks. See [Privacy](#privacy).
- The UI overlay is on by default: when you open Discord Phoenix, Ferrocord loads `ferrocord_ui.dll` (`libferrocord_ui.so` on Linux) into its process. To use only the proxy, [turn the overlay off](#ui-overlay).
- [`ferrocord uninstall`](#uninstall) reverses all of the steps above.

## Uninstall

```powershell
ferrocord uninstall
```

This restores your Discord shortcuts, removes the login entry and the proxy setting, stops the proxy, and removes the CA from Windows' trust store. **Run it before deleting `ferrocord.exe` and `ferrocordw.exe`.** Otherwise your Discord shortcuts will point at an exe that no longer exists.

Uninstall keeps your data folder, `%LOCALAPPDATA%\ferrocord`: your config, the CA key, and the message logs (which hold other people's deleted and edited messages). Delete that folder afterwards to remove them too.

## How it works

Discord Phoenix is a compiled native app with no JavaScript, DOM or React, so Vencord-style patching can't work on it. Ferrocord works at the network layer instead. It runs as a local HTTPS proxy on `127.0.0.1:47380` between Discord and Discord's servers, decrypts that traffic with a certificate authority created on your PC, and lets plugins pass, change or drop REST requests and gateway events.

- The network plugins work without knowing anything about the client's internals.
- Its optional UI overlay adds buttons, panels and themes inside Discord Phoenix; network plugins continue to change traffic.
- Only Discord's own domains are decrypted. The CA is name-constrained to them, so it can't be used to sign certificates for any other site, and all other traffic is never touched.

## Configuration

Settings live in `%LOCALAPPDATA%\ferrocord\config.toml`. Edits apply live, except `ReviveDeleted`, which needs a proxy restart (rerun `ferrocord install`).

```toml
[plugins]
# Every plugin runs unless set to false here.
SilentTyping = false
ReviveDeleted = true

[KeywordLogger]
keywords = ["ferrocord", "my-username"]

[TextReplace]
# Plain text, applied in order to messages you send or edit.
rules = [
  { find = "{{shrug}}", replace = "¯\\_(ツ)_/¯" },
]

[install]
channels = ["canary"]

[ui]
# On by default. Set to false to start Discord without the overlay.
enabled = true
```

### UI overlay

The overlay is on by default on Windows and Linux and loads when you open Discord Phoenix from its shortcut or menu entry, or with `ferrocordw launch canary` (or `stable`/`ptb`). To turn it off, set `enabled = false` under `[ui]` and restart Discord. To skip it once on Windows, hold Shift while Discord starts. [Linux](#linux) has some limits of its own. If the overlay can't load, Discord starts without it and the reason is in `launch.log`.

Discord still updates itself with the overlay on: Phoenix downloads updates while it runs, and Ferrocord starts the new version the next time you open it. If you use the restart button inside Discord to update, the overlay is missing until you close Discord fully and open it again from its shortcut.

The overlay adds:

- **Ferrocord menu** (the Ferrocord logo in the title bar): plugin switches grouped by category with a search box, overlay switches and themes. Ctrl+Shift+F12 also opens it. While you type in the search box, Discord doesn't get your key presses; Escape or a click in Discord gives them back.
- **Messages panel** (MessageLogger, channel header): deleted and edited messages for the open channel or all channels, plus a button that clears every deleted message kept on screen.
- **Deleted messages** (ReviveDeleted): red text. A bin button next to the message toolbar and a "Clear deleted message" row in the right-click menu remove that message only.
- **Edit history** (EditHistory): a pencil next to "(edited)" opens a scrollable window listing every known version.
- **Keyword highlights** (KeywordLogger): gold text and a gold bar on messages that contain your keywords.
- **SilentTyping switch**: a speech-bubble button inside the message box, crossed out while your typing is hidden. A change takes up to two seconds to apply.
- **Member counts**: online, total and in-voice members in a row above the member list, which moves down to make room. Hover the row for the full numbers.

Each feature with a plugin in brackets shows only while that plugin is on (and MessageLogger, which the others need). The member counts and the SilentTyping switch have their own switches in the menu's Overlay section, saved under `[ui]` as `member_counts` and `typing_button`:

```toml
[ui]
enabled = true
member_counts = false   # hide the member counts
typing_button = true
```

The overlay draws its text in Discord's own font, gg sans, taken from the running app. Recolouring assumes Discord's dark theme. The overlay finds Discord's controls through accessibility data, so buttons can appear a moment after the layout changes. The proxy and overlay must come from the same build.

## Files

Everything is in `%LOCALAPPDATA%\ferrocord\`:

| File | Contents |
|---|---|
| `ca-cert.pem`, `ca-key.pem` | Your local CA. **Keep the key private:** anyone with it can impersonate Discord to your PC. |
| `messages.log` | Deleted and edited messages (MessageLogger) |
| `keywords.log` | Keyword matches (KeywordLogger) |
| `relationships.log` | Removed friends and servers (RelationshipNotifier) |
| `proxy.log`, `launch.log` | Proxy output, for troubleshooting |

Logs are JSON Lines. Files over 10 MB are rotated at startup, and one old copy is kept.

## Commands

| Command | Description |
|---|---|
| `ferrocord` | Run the proxy in this terminal (Ctrl+C to stop). Double-clicked from Explorer, it runs `install` instead. |
| `ferrocord install` | Interactive setup (see above). Rerun to change your choices. |
| `ferrocord uninstall` | Undo everything `install` did |
| `ferrocord launch [stable\|canary\|ptb]` | Start the proxy and a Discord client |
| `ferrocord launch -- <cmd>` | Start the proxy and any command pointed at it |
| `ferrocord trust` / `untrust` | Add or remove the local CA in the Windows store |

Set `$env:RUST_LOG="debug"` for more detailed logs.

## Other platforms

### Linux

You need Discord's own `.deb` or `.tar.gz` package, switched to Phoenix. Flatpak and Snap aren't supported.

1. Download `ferrocord-<version>-linux-x64.tar.gz` from [Releases](https://github.com/Frozn0014/ferrocord/releases) and unpack it to a folder you'll keep. Discord's menu entry will point at it.
2. Run `./ferrocord install` in that folder and answer the setup questions. Don't use `sudo`.
3. Fully quit Discord and open it again from your app menu.

Install wraps Discord's menu entry, and its "open at login" entry if there is one, so that opening Discord starts the proxy first. A package's own entry isn't touched: a wrapped copy goes in `~/.local/share/applications`. Ferrocord gives its proxy and CA only to the Discord it starts, so nothing is added to your system's proxy settings or trust store, and there is no login entry. Discord started any other way, such as by typing `discord` in a terminal, runs without Ferrocord.

`./ferrocord uninstall` puts the entries back. Restart Discord afterwards. Settings, logs and the CA stay in `~/.config/ferrocord/`.

- Keep `libferrocord_ui.so` beside `ferrocord`; it's the [UI overlay](#ui-overlay). It can't load from a folder with a space or colon in its path.
- The overlay runs Discord on X11. On a Wayland desktop that means XWayland, where Discord can look blurry at fractional scaling. Turn the overlay off to have Discord on Wayland.
- The overlay needs Vulkan. If Discord falls back to OpenGL, it runs without the overlay.
- Accents typed with dead keys or an input method don't reach the overlay's search box.
- If something goes wrong, the overlay's log is `~/.config/ferrocord/ui.log`.
- Notifications need `notify-send`, and clicking one doesn't open the message.
- A browser that Discord starts by opening a link inherits its proxy setting, so discord.com can show a certificate warning there. Open the browser yourself first to avoid it.

### macOS

You need Discord switched to Phoenix, and a Mac with Apple silicon.

1. Download `ferrocord-<version>-macos-arm64.tar.gz` from [Releases](https://github.com/Frozn0014/ferrocord/releases) and unpack it to a folder you'll keep, such as `~/Applications`. Avoid Downloads, Documents and Desktop, which macOS guards from background programs.
2. The build isn't signed, so macOS blocks it at first. In that folder, run `xattr -d com.apple.quarantine ferrocord ferrocordw`.
3. Run `./ferrocord install` and answer the setup questions. Don't use `sudo`; macOS asks for your password when it needs it.
4. Fully quit Discord (Cmd+Q) and open it again.

Install does three things:

- Trusts Ferrocord's CA in your login keychain. It can only sign for Discord's domains.
- Adds a login agent (`~/Library/LaunchAgents/io.github.frozn0014.ferrocord.plist`) that keeps the proxy running.
- Sets the automatic proxy configuration of each network service, such as Wi-Fi, to `http://127.0.0.1:47380/proxy.pac`, which sends only Discord's domains through Ferrocord. This includes Discord in a browser. If you add a network service later, run install again.

If a work or school proxy script is already set, install stops without changing anything. `./ferrocord uninstall` undoes all three. Settings, logs and the CA files stay in `~/Library/Application Support/ferrocord/`.

- There's no UI overlay on macOS.
- Clicking a notification doesn't open the message.

## Disclaimer

> **Not affiliated with Discord.** Ferrocord is an independent project, not made, endorsed or supported by Discord Inc. It isn't affiliated with Vencord either.

> [!WARNING]
> Modifying the Discord client or its traffic **breaks Discord's Terms of Service** and can get your account limited or banned. However, Discord has not been known to take action against users using client mods. You use Ferrocord at your own risk.

## Privacy

Ferrocord sends nothing anywhere. It has no telemetry or update checks, and nothing leaves your PC except Discord's own traffic. Message content is written only to the local log files above, and never to the console. Tokens and `Authorization` headers are never logged.

## License

Copyright (C) 2026 Frozn0014

Ferrocord is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. See [LICENSE](LICENSE).

Ferrocord is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.
