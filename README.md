# Ferrocord

**Iron-clad plugins for Discord Phoenix.** Vencord-style plugins for Discord's new native Rust client, written in Rust.

## How it works

Discord Phoenix is a compiled native app with no JavaScript, DOM or React, so Vencord-style patching can't work on it. Ferrocord works at the network layer instead. It runs as a local HTTPS proxy on `127.0.0.1:47380` between Discord and Discord's servers, decrypts that traffic with a certificate authority created on your PC, and lets plugins pass, change or drop REST requests and gateway events.

- It works with Phoenix without knowing anything about the client's internals.
- Its optional UI overlay adds buttons, panels and themes inside Discord Phoenix; network plugins continue to change traffic.
- Only Discord's own domains are decrypted. The CA is name-constrained to them, so it can't be used to sign certificates for any other site, and all other traffic is never touched.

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
| **KeywordLogger** | Logs messages that contain your keywords and shows a Windows notification. With the UI overlay, those messages get gold text and a gold bar, like a mention |
| **RelationshipNotifier** | Tells you when a friend removes you or you lose a server |
| **FriendOnlineNotifier** | Shows a Windows notification when a friend comes online |
| **IgnoreActivities** | Hides what other people are playing or listening to |
| **AlwaysTrust** | Skips the warnings for untrusted links and risky downloads. **Off unless you turn it on**, since those warnings protect you. Needs the UI overlay |
| **CallTimer** | Shows how long you've been in a call. Needs the UI overlay |
| **CharacterCounter** | Counts the characters in the message box, and how many are selected. Needs the UI overlay |
| **CopyEmojiMarkdown** | Adds "Copy Emoji Markdown" to an emoji's right-click menu in the emoji picker. Needs the UI overlay |
| **CustomIdle** | You choose when you go idle, and stay idle until you say you're back (Windows only) |
| **DontRoundMyTimestamps** | Relative times in messages round down: 7.6 years ago is "7 years ago", not "8". **Off unless you turn it on**, since it replaces those times with plain English text |
| **GifPaste** | Picking a GIF puts its link in the message box instead of sending it. Needs the UI overlay |
| **iLoveSpam** | Messages from "likely spammers" aren't hidden |
| **MentionAvatars** | Shows avatars and role icons in mentions. Needs the UI overlay |

## Requirements

- **Windows 10/11.** Install, CA trust and shortcuts are Windows-only for now. On other OSes you can run the proxy and import the CA yourself (see [Other platforms](#other-platforms)).
- **Discord Phoenix** (currently only available to Nitro users)

## Install

### From a release

1. Download `ferrocord-<version>-windows-x64.zip` from [Releases](https://github.com/Frozn0014/ferrocord/releases).
2. **Unzip it to a folder you'll keep**, e.g. `%LOCALAPPDATA%\Programs\Ferrocord`. Your Discord shortcuts will point at this folder, so don't run it from Downloads. Keep all included files together, including `ferrocord_ui.dll`.
3. Double-click `ferrocord.exe` and answer the setup questions. (From a terminal, the same thing is `.\ferrocord.exe install`.)
4. Restart Discord.

The exes aren't code-signed, so Windows SmartScreen may warn about an unrecognized app. Click **More info**, then **Run anyway**.

### From source

You need [Rust](https://rustup.rs). Then run:

```powershell
cargo install --git https://github.com/Frozn0014/ferrocord ferrocord
ferrocord install
```

### What `install` does

It asks which Discord apps to route through Ferrocord and which plugins to turn on. Then it:

- creates a local CA and adds it to your user certificate store (you'll see a Windows prompt to confirm),
- points Windows' proxy auto-config (PAC) at Ferrocord, so only Discord domains go to the proxy,
- starts the proxy hidden at login,
- wraps your Discord shortcuts so opening Discord starts the proxy first.

> [!IMPORTANT]
> Discord Phoenix doesn't fall back to a direct connection. **While Ferrocord is installed, Discord stays offline whenever the proxy isn't running.** The login entry and wrapped shortcuts normally keep it running. To go back to plain Discord, run `ferrocord uninstall`.

## Uninstall

```powershell
ferrocord uninstall
```

This restores your Discord shortcuts, removes the login entry and the proxy setting, stops the proxy, and removes the CA from Windows' trust store. **Run it before deleting `ferrocord.exe` and `ferrocordw.exe`.** Otherwise your Discord shortcuts will point at an exe that no longer exists.

Uninstall keeps your data folder, `%LOCALAPPDATA%\ferrocord`: your config, the CA key, and the message logs (which hold other people's deleted and edited messages). Delete that folder afterwards to remove them too.

## Configuration

Settings live in `%LOCALAPPDATA%\ferrocord\config.toml`. Edits apply live, except `ReviveDeleted`, which needs a proxy restart (rerun `ferrocord install`).

```toml
[plugins]
# Every plugin runs unless set to false here, except AlwaysTrust and
# DontRoundMyTimestamps, which run only if set to true.
SilentTyping = false
ReviveDeleted = true

[KeywordLogger]
keywords = ["ferrocord", "my-username"]

[TextReplace]
# Plain text, applied in order to messages you send or edit.
rules = [
  { find = "{{shrug}}", replace = "¯\\_(ツ)_/¯" },
]

[CustomIdle]
idle_timeout = 10       # minutes without using the PC; 0 for never
remain_in_idle = true   # ask before going back online (needs the UI overlay)

[AlwaysTrust]           # needs AlwaysTrust = true under [plugins]
domain = true           # links
file = true             # downloads

[CallTimer]
format = "stopwatch"    # 01:02:03, or "human" for 1h 2m 3s

[CharacterCounter]
color_effects = true    # yellow, orange and red as the message fills up

[CopyEmojiMarkdown]
copy_unicode = true     # standard emojis too, not just custom ones

[install]
channels = ["canary"]

[ui]
# Load the in-process overlay when launching Discord. Holding Shift skips it.
enabled = false
```

### UI overlay

With `[ui] enabled = true`, start Discord with `ferrocordw launch canary` (or `stable`/`ptb`). `ferrocordw` runs without a console window, so your terminal stays free. The overlay adds:

- **Ferrocord menu** (the Ferrocord logo in the title bar): plugin switches, overlay switches and themes. Ctrl+Shift+F12 also opens it.
- **Messages panel** (MessageLogger, channel header): deleted and edited messages for the open channel or all channels, plus a button that clears every deleted message kept on screen.
- **Deleted messages** (ReviveDeleted): red text. A bin button next to the message toolbar and a "Clear deleted message" row in the right-click menu remove that message only.
- **Edit history** (EditHistory): a pencil next to "(edited)" opens a scrollable window listing every known version.
- **Keyword highlights** (KeywordLogger): gold text and a gold bar on messages that contain your keywords.
- **SilentTyping switch**: a speech-bubble button inside the message box, crossed out while your typing is hidden. A change takes up to two seconds to apply.
- **Member counts**: online, total and in-voice members in a row above the member list, which moves down to make room. Hover the row for the full numbers.
- **Call timer** (CallTimer): by the call's status above your user panel.
- **Character counter** (CharacterCounter): above the right end of the message box, once you type.
- **Copy Emoji Markdown** (CopyEmojiMarkdown): a row joined to the menu you get by right-clicking an emoji in the emoji picker.
- **GIF links** (GifPaste): a click on a GIF copies its link through Discord's own menu, pastes it into the message box and puts your clipboard's text back. If that fails once, clicks send GIFs as usual until you restart Discord.
- **Mention avatars** (MentionAvatars): drawn over the `@`. The pictures come from Discord's own CDN.
- **Idle prompt** (CustomIdle): asks whether to go back online when you return.
- **Trusted links and downloads** (AlwaysTrust): the warning is answered as soon as it opens. Links Discord blocks outright stay blocked.

Each feature with a plugin in brackets shows only while that plugin is on (and MessageLogger, for the message ones). The member counts and the SilentTyping switch have their own switches in the menu's Overlay section, saved under `[ui]` as `member_counts` and `typing_button`:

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

[Releases](https://github.com/Frozn0014/ferrocord/releases) also have `ferrocord-<version>-linux-x64.tar.gz` and `ferrocord-<version>-macos-arm64.tar.gz` (Apple silicon). Unpack one, run `ferrocord` to start the proxy, then trust `ca-cert.pem` from your config directory (`~/.config/ferrocord/` on Linux, `~/Library/Application Support/ferrocord/` on macOS) and set your system or client proxy to `http://127.0.0.1:47380`, or to the PAC at `http://127.0.0.1:47380/proxy.pac`. Automatic install isn't supported there yet. The macOS build isn't signed, so macOS blocks it at first; run `xattr -d com.apple.quarantine ferrocord ferrocordw` in the unpacked folder.

## Disclaimer

> **Not affiliated with Discord.** Ferrocord is an independent project, not made, endorsed or supported by Discord Inc.

> [!WARNING]
> Modifying the Discord client or its traffic **breaks Discord's Terms of Service** and can get your account limited or banned. You use Ferrocord at your own risk.

## Privacy

Ferrocord sends nothing anywhere. It has no telemetry or update checks, and nothing leaves your PC except Discord's own traffic. Message content is written only to the local log files above, and never to the console. Tokens and `Authorization` headers are never logged.

## License

Copyright (C) 2026 Frozn0014

Ferrocord is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. See [LICENSE](LICENSE).

Ferrocord is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.
