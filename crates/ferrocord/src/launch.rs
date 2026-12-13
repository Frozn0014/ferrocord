//! Start a Discord client that routes its traffic through Ferrocord (milestone 7).
//!
//! Phoenix (2.0.101493+) ignores proxy env vars; it is routed by the system PAC
//! that `install` sets, so for it `launch` just makes sure the proxy runs first.
//! The `HTTPS_PROXY` env we set only helps programs that read it (curl, a custom
//! `launch -- <cmd>`). An Electron client needs the Chromium `--proxy-server=`
//! flag instead; add it to your own `launch -- <cmd>`.
//!
//! shortcut: auto-detect is Windows-only. For another OS or a custom install,
//! pass the client command: `ferrocord launch -- C:\path\to\Discord.exe`.

use std::process::Command;

use anyhow::{Result, bail};

/// Discord channels: (name, folder under `%LOCALAPPDATA%`, launcher stub).
pub const CLIENTS: [(&str, &str, &str); 3] = [
    ("stable", "Discord", "Discord.exe"),
    ("canary", "DiscordCanary", "DiscordCanary.exe"),
    ("ptb", "DiscordPTB", "DiscordPTB.exe"),
];

/// Build the command that starts the client, told to use the proxy at `addr`.
/// `args` is an explicit client command (everything after `launch --`), or empty
/// to auto-detect. `channel` ("stable"/"canary"/"ptb") picks which installed
/// client to detect; `None` takes the first one found.
pub fn command(args: &[String], addr: &str, channel: Option<&str>) -> Result<Command> {
    let mut cmd = match args.split_first() {
        Some((prog, rest)) => {
            let mut c = Command::new(prog);
            c.args(rest);
            c
        }
        None => detect(channel)?,
    };
    let proxy = format!("http://{addr}");
    cmd.envs([
        // Both spellings: tools disagree on which one they read.
        ("HTTPS_PROXY", proxy.as_str()),
        ("https_proxy", proxy.as_str()),
        // Loopback stays direct, so the client can still reach us and itself.
        ("NO_PROXY", "localhost,127.0.0.1,::1"),
    ]);
    Ok(cmd)
}

/// The per-channel launcher stub under `%LOCALAPPDATA%` (e.g.
/// `DiscordCanary\DiscordCanary.exe`). It reads `launcher_settings.toml`
/// (`distribution = "phoenix"`) and starts the current build, so it's the right
/// entry point for both Phoenix and the legacy Electron build.
#[cfg(windows)]
fn detect(channel: Option<&str>) -> Result<Command> {
    let local = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    for (ch, dir, exe) in CLIENTS {
        if channel.is_some_and(|want| want != ch) {
            continue;
        }
        let stub = local.join(dir).join(exe);
        if stub.is_file() {
            return Ok(Command::new(stub));
        }
    }
    let which = channel.unwrap_or("");
    bail!(
        "no {which} Discord found under %LOCALAPPDATA%; pass the command: \
         ferrocord launch -- C:\\path\\to\\Discord.exe"
    )
}

#[cfg(not(windows))]
fn detect(_channel: Option<&str>) -> Result<Command> {
    bail!(
        "auto-detect is Windows-only; pass the client command: \
         ferrocord launch -- /path/to/discord"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_command_sets_proxy_env_and_no_bogus_flag() {
        let cmd = command(
            &["my-discord".into(), "--foo".into()],
            "127.0.0.1:8080",
            None,
        )
        .unwrap();

        // We run exactly what the user gave; no Chromium flag is injected.
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["--foo"]);
        assert!(!args.iter().any(|a| a.starts_with("--proxy-server")));

        let https_set = cmd.get_envs().any(|(k, v)| {
            k == "HTTPS_PROXY" && v.is_some_and(|v| v.to_string_lossy() == "http://127.0.0.1:8080")
        });
        assert!(https_set);
    }
}
