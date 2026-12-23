# Contributing to Ferrocord

Thanks for helping. Bug reports, fixes and new plugins are all welcome.

## Before you start

- For anything bigger than a small fix, open an issue first so we can agree on the approach.
- Ferrocord is a network-layer mod: plugins can only pass, change or drop Discord's REST requests and gateway events. Ideas that need new UI inside Discord can't work. See [How it works](README.md#how-it-works).
- By contributing you agree your work is licensed under [GPL-3.0-or-later](LICENSE), like the rest of the project.

## Set up

You need a stable Rust toolchain ([rustup](https://rustup.rs)).

```powershell
git clone https://github.com/Frozn0014/ferrocord.git
cd ferrocord
cargo build
cargo run -p ferrocord -- trust   # once: trust the local CA
cargo run -p ferrocord            # run the proxy in this terminal on 127.0.0.1:47380
```

If Ferrocord is already installed, stop its background proxy first (`taskkill /F /IM ferrocord.exe`), since only one proxy can hold the port. Restart Discord to send it through your build. `$env:RUST_LOG="debug"` gives more logging.

Quick check without Discord:

```powershell
curl.exe --ssl-no-revoke -x http://127.0.0.1:47380 --cacert "$env:LOCALAPPDATA\ferrocord\ca-cert.pem" https://discord.com/api/v9/gateway
```

## Before you open a pull request

Run these. CI runs the same checks, and a PR has to pass them:

```powershell
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

## Rules for proxy code

All Discord traffic goes through the proxy, so a crash takes Discord offline.

- **No `unwrap()` or `expect()` in proxy paths.** One bad message must never bring down the proxy. Return an error, log a warning, or pass the message through unchanged. (Tests may unwrap.)
- **Never slice strings by byte index** on user text. Multi-byte characters will panic. Use `char_indices`, `split` and similar methods.
- **Use `parking_lot` locks**, which don't poison if a thread panics while holding one.
- **Never log tokens, `Authorization` headers or message content** to the console. Files that hold message content go through `JsonlLog`, which keeps them private.
- **No network calls to third parties.** Plugins work on traffic that is already passing through and must not send your data anywhere else. The one exception is `update.rs`, which asks GitHub for new versions if you allowed it.

## Writing a plugin

Built-in plugins live in `crates/ferrocord/src/plugins.rs`. A plugin is a struct that implements the `Plugin` trait from `crates/ferrocord/src/lib.rs`. Implement only the hooks you need:

| Hook | Called for | Returns |
|---|---|---|
| `on_request(method, path)` | every REST request | `Pass`, `Drop` (client gets `204`) or `Replace(json)` (client gets `200` with that JSON) |
| `on_request_body(method, path, &mut body)` | JSON request bodies up to 1 MiB | nothing: edit `body` in place |
| `on_gateway_event(event, data)` | every gateway dispatch (`MESSAGE_CREATE`, …); `data` is the event's `d` | `Pass`, `Drop`, `Replace(new_d)` or `ReplaceEvents(vec![(event, d), …])` |

A minimal example:

```rust
/// Hide the "X is typing…" indicator.
struct HideTyping;

impl Plugin for HideTyping {
    fn name(&self) -> &'static str {
        "HideTyping"
    }

    fn on_gateway_event(&self, event: &str, _data: &Value) -> Action {
        if event == "TYPING_START" { Action::Drop } else { Action::Pass }
    }
}
```

Then:

1. **Register it** in `plugins::all()`. Gateway dispatch stops at the first plugin that doesn't return `Pass`, so a plugin that only *watches* events goes before any plugin that *rewrites* the same events.
2. **Add it to `CATALOG`** (in `crates/ferrocord-core/src/lib.rs`), under the category it fits best, with a short description, so the installer and the overlay's menu offer it. A test fails if you forget.
3. **Write tests** in the `tests` module at the bottom of `plugins.rs`: feed in a sample payload and check the `Action` or the edited body. Cover the case where your plugin should leave things alone.
4. **Add a row** to the plugin table in `README.md`.

Things to know:

- `name()` is also the plugin's key in `config.toml` (`[plugins] HideTyping = false`). It can't be changed later without breaking people's configs.
- Plugins are shared across connections, so `&self` is all you get. Keep state in a `parking_lot::Mutex`, and cap any cache so it can't grow forever (see `MessageLogger`).
- For settings, read a table named after your plugin from the live config (see `KeywordLogger`). Edits apply without a restart.
- To let people switch your plugin per server, add it to `PER_SERVER` in `crates/ferrocord-core/src/lib.rs`. That covers `on_request`, `on_request_body` and `on_gateway_event`; the other hooks don't look at the server yet.
- Show notifications with `notify::toast`, which keeps quiet hours.
- Field names in Discord's payloads are often taken from Discord's API docs and may differ in Phoenix. If you checked against real Phoenix traffic, say so in the PR.

Third-party plugins loaded at runtime aren't supported yet. For now every plugin is built in.

## Pull requests

- Keep each PR to one change, and say in the description what it does and how you tested it.
- Commit messages: a short summary ("Add HideTyping plugin"), with details in the body if needed.
- Plugins that are especially likely to get accounts flagged (spoofing Nitro, automating actions, self-botting) won't be accepted.

## Reporting bugs

Open an issue with your OS, Discord channel (Stable, PTB or Canary) and build number, Ferrocord version, and what happened. Logs are in `%LOCALAPPDATA%\ferrocord\proxy.log`. **Remove tokens, message content and usernames before you paste them.**
