//! `ferrocord install` / `uninstall`: make Discord run through Ferrocord with no
//! terminal, so the user just opens Discord. This is the Windows side, no admin
//! needed; Linux's is in `linux.rs` and macOS's in `macos.rs`.
//!
//! Install (after `trust`):
//! 1. A `Ferrocord` value in the per-user Run key starts `ferrocordw background`
//!    at login: the proxy, hidden, which also re-runs step 2 because Discord's
//!    updater can recreate its shortcuts and its own Run entry.
//! 2. Every Discord shortcut (Start menu, desktop, taskbar pins) and Discord's
//!    own Run entry are wrapped to start `ferrocordw launch -- <original command>`.
//!    `launch` reuses the running proxy (or starts one), so opening Discord
//!    brings the proxy up first.
//! 3. Windows' proxy auto-config (`AutoConfigURL`) points at the PAC script the
//!    proxy serves, which sends only Discord's hosts through Ferrocord. This is
//!    how Phoenix is routed: it (2.0.101493+) ignores `HTTPS_PROXY`. If the
//!    proxy isn't running, other apps go direct, but Phoenix stays offline, which
//!    is why step 2 makes opening Discord start the proxy first.
//!
//! The original command is kept inside the wrapped one, so uninstall restores it
//! exactly without a backup file. Only Phoenix installs (`launcher_settings.toml`
//! says `phoenix`) are wrapped.
//!
//! Shortcuts and the registry are read and written through PowerShell
//! (`WScript.Shell` for `.lnk` files); values travel in env vars, never spliced
//! into the script, so odd paths can't break the quoting.

// The pure helpers below are only called from the Windows code (and tests).
#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use anyhow::{Result, bail};

#[cfg(target_os = "linux")]
pub use crate::linux::{check_pac, install, installed, reapply, restart, uninstall};
#[cfg(target_os = "macos")]
pub use crate::macos::{check_pac, install, installed, reapply, restart, uninstall};

/// Our login entry's name in the Run key.
const RUN_NAME: &str = "Ferrocord";

/// Route the chosen Discord `channels` ("stable"/"canary"/"ptb") through
/// Ferrocord, restore any other channel's shortcuts, and (re)start the proxy.
#[cfg(windows)]
pub fn install(channels: &[String]) -> Result<()> {
    let stub = stub_path()?;
    if stub.components().any(|c| c.as_os_str() == "target") {
        tracing::warn!(
            "installing from a build folder ({}); `cargo clean` would break Discord's shortcuts. \
             Prefer `cargo install --path crates/ferrocord` first",
            stub.display()
        );
    }
    set_value(
        RUN_KEY,
        RUN_NAME,
        &format!("\"{}\" background", stub.display()),
    )?;
    let (wrapped, restored) = sync(Some(&stub), channels)?;
    tracing::info!("routed {wrapped} Discord shortcut(s) / startup entries, restored {restored}");
    // Restart the proxy so it runs this build and reads ReviveDeleted afresh.
    restart(&stub)?;
    // Last: once Windows routes Discord to us, Phoenix is offline without the
    // proxy, so a failure above must not leave this set.
    set_value(INTERNET_KEY, "AutoConfigURL", &pac_url())
}

/// Stop the running proxy, start one with `stub` and wait until it answers.
#[cfg(windows)]
pub fn restart(stub: &std::path::Path) -> Result<()> {
    use anyhow::Context;

    stop_running();
    std::thread::sleep(std::time::Duration::from_millis(300));
    std::process::Command::new(stub)
        .arg("background")
        .spawn()
        .context("starting the background proxy")?;
    // Up to 5s for the new proxy to answer.
    if !crate::owner::ferrocord_listening(crate::LISTEN, 25) {
        bail!(
            "the proxy didn't start listening on {}; see {} (is another program using the port?)",
            crate::LISTEN,
            ferrocord_core::ca::default_ca_dir()?
                .join("proxy.log")
                .display()
        );
    }
    Ok(())
}

#[cfg(windows)]
pub fn uninstall() -> Result<()> {
    let (_, restored) = sync(None, &[])?;
    tracing::info!("restored {restored} Discord shortcut(s) / startup entries");
    remove_value(RUN_KEY, RUN_NAME)?;
    // Only take the auto-config setting back if it's still ours.
    if get_value(INTERNET_KEY, "AutoConfigURL")?.is_some_and(|url| url == pac_url()) {
        remove_value(INTERNET_KEY, "AutoConfigURL")?;
    }
    stop_running();
    // The toast sender registered by `notify::toast`.
    powershell(
        r"Remove-Item -LiteralPath 'HKCU:\Software\Classes\AppUserModelId\Ferrocord' -Recurse -ErrorAction SilentlyContinue; exit 0",
        &[],
    )?;
    Ok(())
}

/// The PAC script's address, served by the proxy (see `pac_script` in main).
fn pac_url() -> String {
    format!("http://{}/proxy.pac", crate::LISTEN)
}

/// Refuse to replace someone else's proxy auto-config script (a work or school
/// script would break their network). `cmd_install` checks it before changing anything.
#[cfg(windows)]
pub fn check_pac() -> Result<()> {
    match get_value(INTERNET_KEY, "AutoConfigURL")? {
        Some(existing) if !existing.is_empty() && existing != pac_url() => bail!(
            "Windows already uses a proxy auto-config script ({existing}); Ferrocord won't \
             replace it. Remove it in Settings → Network & internet → Proxy, then rerun install"
        ),
        _ => Ok(()),
    }
}

/// Re-wrap anything Discord's updater replaced (run by `background` at login).
/// `channels` is what install saved; `None` (an install from before channels
/// were chosen) means every installed channel.
#[cfg(windows)]
pub fn reapply(channels: Option<&[String]>) -> Result<()> {
    let all: Vec<String>;
    let channels = match channels {
        Some(c) => c,
        None => {
            all = installed().iter().map(|c| (*c).to_owned()).collect();
            &all
        }
    };
    let (wrapped, restored) = sync(Some(&stub_path()?), channels)?;
    if wrapped + restored > 0 {
        tracing::info!("re-synced Discord shortcuts: {wrapped} routed, {restored} restored");
    }
    Ok(())
}

/// Channels installed under `%LOCALAPPDATA%` and set to the Phoenix build.
#[cfg(windows)]
pub fn installed() -> Vec<&'static str> {
    let local = local_appdata();
    crate::launch::CLIENTS
        .iter()
        .filter(|(_, dir, exe)| is_phoenix(&format!("{local}\\{dir}\\{exe}")))
        .map(|(channel, _, _)| *channel)
        .collect()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn install(_channels: &[String]) -> Result<()> {
    bail!("`ferrocord install` isn't supported on this system yet; use `ferrocord launch -- <cmd>`")
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn restart(_stub: &std::path::Path) -> Result<()> {
    bail!("restarting the proxy isn't supported on this system yet")
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn check_pac() -> Result<()> {
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn uninstall() -> Result<()> {
    bail!("`ferrocord uninstall` isn't supported on this system yet")
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn reapply(_channels: Option<&[String]>) -> Result<()> {
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn installed() -> Vec<&'static str> {
    Vec::new()
}

/// Stop the background proxy: every other `ferrocord.exe`, not this one.
#[cfg(windows)]
fn stop_running() {
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/FI", "IMAGENAME eq ferrocord.exe", "/FI"])
        .arg(format!("PID ne {}", std::process::id()))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// `ferrocordw.exe`, installed next to `ferrocord.exe`.
#[cfg(windows)]
fn stub_path() -> Result<std::path::PathBuf> {
    let stub = std::env::current_exe()?.with_file_name("ferrocordw.exe");
    if !stub.is_file() {
        bail!(
            "{} not found; build both binaries (`cargo install --path crates/ferrocord`)",
            stub.display()
        );
    }
    Ok(stub)
}

/// A Discord shortcut or a Run-key value, as PowerShell listed it.
enum Entry {
    Lnk {
        path: String,
        target: String,
        args: String,
        icon: String,
    },
    Run {
        name: String,
        value: String,
    },
}

/// One write [`sync`] makes: a shortcut's new target/arguments (and icon, if it
/// must change) or a Run value's new command line.
#[derive(Debug, PartialEq)]
enum Change {
    Lnk {
        path: String,
        target: String,
        args: String,
        icon: Option<String>,
    },
    Run {
        name: String,
        value: String,
    },
}

/// Make Discord's shortcuts and Run entries match `channels`: wrap the chosen
/// channels' entries (needs `stub`), restore every other wrapped one. Returns
/// (wrapped, restored); entries already in the right state are left alone.
#[cfg(windows)]
fn sync(stub: Option<&std::path::Path>, channels: &[String]) -> Result<(usize, usize)> {
    let local = local_appdata();
    let wanted = |target: &str| {
        discord_channel(target, &local).is_some_and(|c| channels.iter().any(|w| w == c))
            && is_phoenix(target)
    };
    let stub = stub.map(|s| s.display().to_string());
    let changes = plan(list()?, stub.as_deref(), wanted);
    let wrapped = changes.iter().filter(|(wrap, _)| *wrap).count();
    for (_, change) in &changes {
        match change {
            Change::Lnk {
                path,
                target,
                args,
                icon,
            } => write_lnk(path, target, args, icon.as_deref())?,
            Change::Run { name, value } => set_value(RUN_KEY, name, value)?,
        }
    }
    Ok((wrapped, changes.len() - wrapped))
}

/// The writes that make `entries` match `wanted`, each flagged `true` for a wrap
/// and `false` for a restore. `stub` is `ferrocordw.exe`; `None` only restores.
fn plan(
    entries: Vec<Entry>,
    stub: Option<&str>,
    wanted: impl Fn(&str) -> bool,
) -> Vec<(bool, Change)> {
    let mut changes = Vec::new();
    for entry in entries {
        match entry {
            Entry::Lnk {
                path,
                target,
                args,
                icon,
            } => {
                if is_stub(&target) {
                    if let Some((t, a)) = unwrap_args(&args)
                        && !wanted(t)
                    {
                        let (target, args) = (t.to_owned(), a.to_owned());
                        changes.push((
                            false,
                            Change::Lnk {
                                path,
                                target,
                                args,
                                icon: None,
                            },
                        ));
                    }
                } else if let Some(stub) = stub
                    && wanted(&target)
                {
                    // The shortcut's icon would become ferrocordw's (none); keep Discord's.
                    let icon =
                        (icon.is_empty() || icon.starts_with(',')).then(|| format!("{target},0"));
                    let args = wrap_args(&target, &args);
                    let target = stub.to_owned();
                    changes.push((
                        true,
                        Change::Lnk {
                            path,
                            target,
                            args,
                            icon,
                        },
                    ));
                }
            }
            Entry::Run { name, value } if name != RUN_NAME => {
                let (prog, rest) = first_token(&value);
                if is_stub(prog) {
                    if let Some(original) = rest.strip_prefix(LAUNCH_PREFIX)
                        && !wanted(first_token(original).0)
                    {
                        let value = original.to_owned();
                        changes.push((false, Change::Run { name, value }));
                    }
                } else if let Some(stub) = stub
                    && wanted(prog)
                {
                    let value = format!("\"{stub}\" {}", wrap_args_raw(&value));
                    changes.push((true, Change::Run { name, value }));
                }
            }
            Entry::Run { .. } => {}
        }
    }
    changes
}

/// What a wrapped command line starts with after the stub's path.
const LAUNCH_PREFIX: &str = "launch -- ";

/// Shortcut arguments that start `target args` through the proxy.
fn wrap_args(target: &str, args: &str) -> String {
    wrap_args_raw(&format!("\"{target}\" {args}"))
}

/// `launch -- <command line>`.
fn wrap_args_raw(cmdline: &str) -> String {
    format!("{LAUNCH_PREFIX}{cmdline}").trim_end().to_owned()
}

/// Undo [`wrap_args`]: the original target and arguments.
fn unwrap_args(args: &str) -> Option<(&str, &str)> {
    let (target, rest) = first_token(args.strip_prefix(LAUNCH_PREFIX)?);
    (!target.is_empty()).then_some((target, rest))
}

/// Split a command line into its program (unquoted) and the rest.
fn first_token(cmdline: &str) -> (&str, &str) {
    let s = cmdline.trim_start();
    let (prog, rest) = match s.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
        None => s.split_once(char::is_whitespace).unwrap_or((s, "")),
    };
    (prog, rest.trim_start())
}

fn is_stub(target: &str) -> bool {
    file_name(target).eq_ignore_ascii_case("ferrocordw.exe")
}

fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// The channel of a Discord client entry point:
/// `%LOCALAPPDATA%\\{Discord,DiscordCanary,DiscordPTB}\\` + that channel's stub
/// or `Update.exe`.
fn discord_channel(target: &str, local: &str) -> Option<&'static str> {
    let (dir, exe) = target.rsplit_once('\\')?;
    let (parent, folder) = dir.rsplit_once('\\')?;
    if local.is_empty() || !parent.eq_ignore_ascii_case(local.trim_end_matches('\\')) {
        return None;
    }
    crate::launch::CLIENTS
        .iter()
        .find(|(_, d, e)| {
            d.eq_ignore_ascii_case(folder)
                && (exe.eq_ignore_ascii_case(e) || exe.eq_ignore_ascii_case("Update.exe"))
        })
        .map(|(channel, _, _)| *channel)
}

/// The install next to `target` is set to the Phoenix distribution.
#[cfg(windows)]
fn is_phoenix(target: &str) -> bool {
    let settings = std::path::Path::new(target).with_file_name("launcher_settings.toml");
    std::fs::read_to_string(settings).is_ok_and(|s| s.contains("phoenix"))
}

#[cfg(windows)]
fn local_appdata() -> String {
    std::env::var("LOCALAPPDATA").unwrap_or_default()
}

/// Run a PowerShell script with `FC_*` env vars; returns its stdout (UTF-8).
#[cfg(windows)]
fn powershell(script: &str, env: &[(&str, &str)]) -> Result<String> {
    use anyhow::Context;
    let full = format!(
        "$ErrorActionPreference = 'Stop'; [Console]::OutputEncoding = [Text.Encoding]::UTF8; {script}"
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &full])
        .envs(env.iter().copied())
        .output()
        .context("running powershell")?;
    if !out.status.success() {
        bail!(
            "powershell failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU:\Software\Microsoft\Windows\CurrentVersion\Run";

/// Discord shortcuts and every Run-key value, one tab-separated line each.
#[cfg(windows)]
fn list() -> Result<Vec<Entry>> {
    let script = format!(
        r#"$sh = New-Object -ComObject WScript.Shell
$dirs = @(
  @([Environment]::GetFolderPath('Programs'), $true),
  @([Environment]::GetFolderPath('Desktop'), $false),
  @("$env:APPDATA\Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar", $false))
foreach ($d in $dirs) {{
  if ($d[0] -and (Test-Path $d[0])) {{
    Get-ChildItem -LiteralPath $d[0] -Recurse:$d[1] -Filter 'Discord*.lnk' | ForEach-Object {{
      $s = $sh.CreateShortcut($_.FullName)
      "lnk`t$($_.FullName)`t$($s.TargetPath)`t$($s.Arguments)`t$($s.IconLocation)"
    }}
  }}
}}
$run = Get-Item -LiteralPath '{RUN_KEY}'
foreach ($n in $run.GetValueNames()) {{ "run`t$n`t$($run.GetValue($n))" }}"#
    );
    Ok(powershell(&script, &[])?
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            match f.as_slice() {
                ["lnk", path, target, args, icon] => Some(Entry::Lnk {
                    path: (*path).to_owned(),
                    target: (*target).to_owned(),
                    args: (*args).to_owned(),
                    icon: (*icon).to_owned(),
                }),
                ["run", name, value] => Some(Entry::Run {
                    name: (*name).to_owned(),
                    value: (*value).to_owned(),
                }),
                _ => None,
            }
        })
        .collect())
}

#[cfg(windows)]
fn write_lnk(path: &str, target: &str, args: &str, icon: Option<&str>) -> Result<()> {
    powershell(
        "$s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:FC_LNK)
         $s.TargetPath = $env:FC_TARGET; $s.Arguments = $env:FC_ARGS
         if ($env:FC_ICON) { $s.IconLocation = $env:FC_ICON }
         $s.Save()",
        &[
            ("FC_LNK", path),
            ("FC_TARGET", target),
            ("FC_ARGS", args),
            ("FC_ICON", icon.unwrap_or("")),
        ],
    )?;
    Ok(())
}

/// Windows' per-user proxy settings (what Settings → Proxy edits).
#[cfg(windows)]
const INTERNET_KEY: &str = r"HKCU:\Software\Microsoft\Windows\CurrentVersion\Internet Settings";

/// A string value under `key`, or `None` if it isn't set.
#[cfg(windows)]
fn get_value(key: &str, name: &str) -> Result<Option<String>> {
    let out = powershell(
        "$v = (Get-Item -LiteralPath $env:FC_KEY).GetValue($env:FC_NAME)
         if ($null -ne $v) { \"=$v\" }",
        &[("FC_KEY", key), ("FC_NAME", name)],
    )?;
    Ok(out.trim_end().strip_prefix('=').map(str::to_owned))
}

#[cfg(windows)]
fn set_value(key: &str, name: &str, value: &str) -> Result<()> {
    powershell(
        "Set-ItemProperty -LiteralPath $env:FC_KEY -Name $env:FC_NAME -Value $env:FC_VALUE",
        &[("FC_KEY", key), ("FC_NAME", name), ("FC_VALUE", value)],
    )?;
    Ok(())
}

#[cfg(windows)]
fn remove_value(key: &str, name: &str) -> Result<()> {
    powershell(
        // `exit 0`: a suppressed error (value already gone) still makes -Command exit 1.
        "Remove-ItemProperty -LiteralPath $env:FC_KEY -Name $env:FC_NAME -ErrorAction SilentlyContinue; exit 0",
        &[("FC_KEY", key), ("FC_NAME", name)],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: &str = r"C:\Users\amy\AppData\Local";

    #[test]
    fn recognises_discord_clients_only() {
        for (t, channel) in [
            (
                r"C:\Users\amy\AppData\Local\DiscordCanary\DiscordCanary.exe",
                "canary",
            ),
            (r"C:\Users\amy\AppData\Local\Discord\Update.exe", "stable"),
            (
                r"c:\users\AMY\appdata\local\discordptb\DiscordPTB.exe",
                "ptb",
            ),
        ] {
            assert_eq!(discord_channel(t, LOCAL), Some(channel), "{t}");
        }
        for t in [
            r"C:\Users\amy\AppData\Local\Programs\DiscordBotClient\DiscordBotClient.exe",
            r"C:\Users\amy\AppData\Local\Discord\app-1.0.9273\Discord.exe", // versioned build, not the stub
            r"C:\Users\amy\AppData\Local\Discord\DiscordCanary.exe",        // wrong channel's exe
            r"D:\Discord\Discord.exe",
            "Discord.exe",
        ] {
            assert_eq!(discord_channel(t, LOCAL), None, "{t}");
        }
        assert_eq!(discord_channel(r"C:\Discord\Discord.exe", ""), None); // no LOCALAPPDATA
    }

    #[test]
    fn shortcut_wrap_round_trips() {
        let target = r"C:\Users\amy\AppData\Local\Discord\Discord.exe";
        let wrapped = wrap_args(target, "--processStart Discord.exe");
        assert_eq!(
            wrapped,
            r#"launch -- "C:\Users\amy\AppData\Local\Discord\Discord.exe" --processStart Discord.exe"#
        );
        assert_eq!(
            unwrap_args(&wrapped),
            Some((target, "--processStart Discord.exe"))
        );

        // No original arguments: no trailing space, and they come back empty.
        let bare = wrap_args(target, "");
        assert!(!bare.ends_with(' '));
        assert_eq!(unwrap_args(&bare), Some((target, "")));

        assert_eq!(unwrap_args("--processStart Discord.exe"), None); // not ours
    }

    #[test]
    fn run_entry_wrap_round_trips() {
        let original = r#""C:\Users\amy\AppData\Local\Discord\Update.exe" --processStart Discord.exe --process-start-args --start-minimized"#;
        let wrapped = format!("\"C:\\bin\\ferrocordw.exe\" {}", wrap_args_raw(original));
        let (prog, rest) = first_token(&wrapped);
        assert!(is_stub(prog));
        assert_eq!(rest.strip_prefix(LAUNCH_PREFIX), Some(original));
        assert_eq!(
            first_token(original).0,
            r"C:\Users\amy\AppData\Local\Discord\Update.exe"
        );
    }

    #[test]
    fn plan_wraps_wanted_restores_the_rest_and_skips_our_own() {
        let stub = r"C:\bin\ferrocordw.exe";
        let canary = r"C:\L\DiscordCanary\DiscordCanary.exe";
        let stable = r"C:\L\Discord\Update.exe";
        let lnk = |path: &str, target: &str, args: &str, icon: &str| Entry::Lnk {
            path: path.into(),
            target: target.into(),
            args: args.into(),
            icon: icon.into(),
        };
        let run = |name: &str, value: &str| Entry::Run {
            name: name.into(),
            value: value.into(),
        };
        let entries = || {
            vec![
                lnk("a.lnk", canary, "", ""),                            // wanted: wrap
                lnk("b.lnk", stub, &wrap_args(stable, "-x"), "i,0"),     // unwanted: restore
                lnk("c.lnk", stub, &wrap_args(canary, ""), "i,0"),       // already wrapped
                run(RUN_NAME, &format!("\"{stub}\" background")),        // ours: never touched
                run("Discord", &format!("\"{stable}\" --processStart")), // unwanted, unwrapped
                run("DiscordCanary", &format!("\"{canary}\" -m")),       // wanted: wrap
            ]
        };
        let wanted = |t: &str| t == canary;

        let changes = plan(entries(), Some(stub), wanted);
        assert_eq!(
            changes,
            vec![
                (
                    true,
                    Change::Lnk {
                        path: "a.lnk".into(),
                        target: stub.into(),
                        args: wrap_args(canary, ""),
                        icon: Some(format!("{canary},0")),
                    }
                ),
                (
                    false,
                    Change::Lnk {
                        path: "b.lnk".into(),
                        target: stable.into(),
                        args: "-x".into(),
                        icon: None,
                    }
                ),
                (
                    true,
                    Change::Run {
                        name: "DiscordCanary".into(),
                        value: format!("\"{stub}\" launch -- \"{canary}\" -m"),
                    }
                ),
            ]
        );

        // Uninstall (no stub, nothing wanted) only restores what we wrapped.
        let undo = plan(entries(), None, |_| false);
        assert_eq!(undo.len(), 2);
        assert!(undo.iter().all(|(wrap, _)| !wrap));
    }

    #[test]
    fn first_token_handles_quotes_and_bare_paths() {
        assert_eq!(first_token(r#""C:\a b\x.exe" -y"#), (r"C:\a b\x.exe", "-y"));
        assert_eq!(first_token(r"C:\x.exe -y  -z"), (r"C:\x.exe", "-y  -z"));
        assert_eq!(first_token("x.exe"), ("x.exe", ""));
        assert_eq!(first_token(r#""unterminated"#), ("unterminated", ""));
    }
}
