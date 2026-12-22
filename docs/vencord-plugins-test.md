# Testing the Vencord plugins in a VM

For the `vencord-plugins` branch, which adds nine plugins. The format, lint and
unit tests pass on Windows. **None of the plugins has been seen working inside
Discord yet.** The overlay ones find Phoenix's controls by `AutomationId`s that
were read from strings in the program, not from a running window, so a wrong id
is the first thing to suspect: the plugin then does nothing.

On Linux the overlay reads the same controls through AT-SPI, and there
(2.0.102128) `emoji-cell-*`, `gif-picker-result-*` and `gif-picker-fav-*` don't
exist: emoji are table cells in `emoji-picker-grid`, and GIFs are buttons in
`gif-results`. The Windows code still looks for the old ids, so check
CopyEmojiMarkdown and GifPaste there first. The buttons of the link warning have
no ids on Linux either, only names.

This list is written for a Claude Code session in the Claude desktop app inside
the VM, driving Discord by screen, mouse and keyboard. It works by hand too.

## Rules

- Use Discord Canary only, never the regular Discord app.
- The user signs in to Discord. Don't type passwords or codes.
- Ask the user before sending any message, unless they've already approved it
  for the test server. Test only in the private test server.
- Leave clicks on web links to the user (the AlwaysTrust test needs one).
- Keep the VM's desktop unlocked and visible. While Windows is locked, it
  refuses access to the clipboard.
- Don't put tokens, message text or people's names in logs, notes or commits.

## Set up

Needed: Discord Canary with Phoenix (signed in), Rust, the Visual Studio C++
build tools, and working 3D graphics in the VM. In the test server: a voice
channel, a custom emoji, a role with an icon, and a second account to send
messages from.

1. Check out `vencord-plugins`, then run these one at a time:

   ```powershell
   cargo build --workspace
   ```

   ```powershell
   .\target\debug\ferrocord.exe trust
   ```

   Windows asks to confirm the certificate; that's for the user to answer.

2. Put this in `%LOCALAPPDATA%\ferrocord\config.toml`, keeping anything that's
   already there. The overlay is on unless this says
   `enabled = false`.

   ```toml
   [plugins]
   AlwaysTrust = true
   DontRoundMyTimestamps = true

   [CustomIdle]
   idle_timeout = 1

   [ui]
   enabled = true
   ```

3. Quit Discord Canary completely, tray icon included, and start it through
   Ferrocord:

   ```powershell
   .\target\debug\ferrocord.exe launch canary
   ```

4. Before testing any plugin, check that the Ferrocord logo is in Discord's
   title bar and that Ctrl+Shift+F12 opens its menu. If not, the overlay itself
   isn't running in this VM (graphics are a likely cause), and none of the
   overlay results below mean anything.

If the overlay can't load, Discord starts without it, and the reason is printed in
the terminal (or in `launch.log` when started from the shortcut). Once loaded, the
overlay writes to `ui.log` in `%LOCALAPPDATA%\ferrocord\`. To rebuild, quit
Discord and the proxy first, since both hold files the build replaces. The proxy
and the overlay must come from the same build.

### On Linux

- Build with `cargo build --workspace`. There's no certificate to trust: the
  proxy gives its own only to the Discord it starts.
- The config is `~/.config/ferrocord/config.toml`, and the overlay's log is
  `ui.log` in the same folder.
- Start Discord with `./target/debug/ferrocord launch canary`.
- Discord reads how long you've been away from GNOME, if it's running, even when
  Discord itself is on another X display. CustomIdle asks the X server instead,
  so on a separate test display the two can disagree. Discord's own window then
  shows you as idle while others see you online. To see what Discord's servers
  have, start with `RUST_LOG=info,ferrocord::idle=debug`.

## Checks

Fill in the result: works, broken (and how), or not tested (and why).

| Plugin | Do | Expect | Relies on | Result |
|---|---|---|---|---|
| CallTimer | Join the voice channel, wait, then leave | Green `00:00:05`, counting up, by the call status above the user panel; gone after leaving | `rtc-status` | Linux: works |
| CallTimer | Set `[CallTimer] format = "human"` | `5s`, `1m 5s` | | Linux: works |
| CharacterCounter | Type in the message box without sending | `12/2000` above its right end (`/4000` with full Nitro); nothing when empty | `chat-composer`, its Value pattern | Linux: works |
| CharacterCounter | Select 3 of 12 characters | `3/12/2000` | Its Text pattern | Linux: works |
| CharacterCounter | Fill the box to 50%, 75%, 90% | Yellow, orange, red | | Linux: works |
| CopyEmojiMarkdown | Right-click a custom emoji in the emoji picker, click "Copy Emoji Markdown", paste | `<:name:id>`, or `<a:name:id>` if animated | `emoji-cell-*` | Linux: not tested (the server has no custom emoji) |
| CopyEmojiMarkdown | The same with a standard emoji | The emoji, or `:name:` | `emoji-cell-*` and its name | Linux: works |
| GifPaste | Copy some text, click a GIF in the picker | Nothing is sent; the picker closes and the GIF's link is in the message box; the clipboard has the first text again | `gif-picker-result-*`, `gif-picker-copy-link`, `chat-composer` | Linux: works |
| GifPaste | Click the star on a GIF | It becomes a favourite; no link is pasted | `gif-picker-fav-*` | Linux: works |
| MentionAvatars | View a message that mentions a user, and one that mentions the role with an icon | Avatar or role icon over the `@`; it follows scrolling and isn't drawn over menus | Mentions exposed as `@name` elements inside `message-content-*` | Linux: user mentions work and follow scrolling; roles and menus not tested |
| CustomIdle | With status Online, use neither mouse nor keyboard for over a minute, then move the mouse | Idle after a minute; then "Welcome back! You're still shown as idle." | The proxy and the overlay | Linux: works |
| CustomIdle | Click "Exit idle"; repeat with "Stay idle" | Back online; stays idle with the prompt gone | | Linux: works |
| CustomIdle | Pick Do Not Disturb and wait over a minute | Stays Do Not Disturb | | Linux: works. Going back to Online while Discord thought you were away left you idle; fixed |
| AlwaysTrust | The user clicks a link whose text hides an untrusted address, `[text](https://…)`; Discord doesn't warn about plain ones | The warning closes by itself and the browser opens the link | `masked-link-confirm` | Linux: the warning is answered and Firefox is started with the link; it didn't stay open on the test display |
| AlwaysTrust | Download a harmless file that Discord warns about | The warning is answered | `suspicious-download-continue` | Linux: not tested |
| DontRoundMyTimestamps | The second account sends the timestamp below | Reads as 1 day, not 2, and has no hover date | English client language | Linux: works |
| DontRoundMyTimestamps | The first account sends the same one | Discord's own "2 days ago" | | Linux: not tested |
| iLoveSpam | Read a message from an account Discord marks as a likely spammer | Not hidden. Hard to arrange; "not tested" is fine | The proxy | Linux: not tested |

For the timestamp, 45 hours ago:

```powershell
"<t:$([DateTimeOffset]::UtcNow.AddHours(-45).ToUnixTimeSeconds()):R>"
```

After the plugin checks, turn each one off in the Ferrocord menu and confirm its
effect stops.

## When something does nothing

1. Read `ui.log`.
2. Bring up the control in question and list the `AutomationId`s in Canary's
   window with UI Automation from PowerShell. Replace long numbers, and don't
   print names, since those hold message text. The first query can come back
   nearly empty; ask again after a second.
3. Fix the id. Pickers, dialogs, mentions and the message box are in
   `crates/ferrocord-ui/src/anchor/actions.rs`; where the timer and counter sit
   is in `crates/ferrocord-ui/src/dock.rs`.

GifPaste gives up after one failure and lets clicks send GIFs until Discord
restarts, so **after a failed GIF test the next click on a GIF sends it**.
Restart Discord before trying again.

## Known limits, not bugs

- DontRoundMyTimestamps leaves hours and minutes alone, skips your own messages,
  and its times don't count on.
- MentionAvatars covers the `@`; it can't sit beside it.
- CallTimer times only your own call.
- GifPaste puts back clipboard text, but not pictures or files.
