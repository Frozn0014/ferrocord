//! `ferrocord install` / `uninstall` on macOS, after `trust` has put the CA in
//! the login keychain. The same idea as on Windows:
//!
//! 1. A LaunchAgent runs `ferrocord background` at login and restarts it if it
//!    stops, so the proxy is up however Discord is opened. Nothing about Discord
//!    itself changes: no wrapped app, and its Dock icon keeps working.
//! 2. Every network service's automatic proxy configuration points at the PAC
//!    script the proxy serves, which sends only Discord's hosts through it. macOS
//!    may ask for an administrator's password.
//!
//! Projects that run Phoenix on macOS disagree on whether it reads `HTTPS_PROXY`,
//! so nothing here relies on it.

// Also built for tests elsewhere, where only the pure helpers are used.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ferrocord_core::ca::default_ca_dir;

/// Discord channels: (name, folder in `~/Library/Application Support`, app).
const CLIENTS: [(&str, &str, &str); 3] = [
    ("stable", "discord", "Discord.app"),
    ("canary", "discordcanary", "Discord Canary.app"),
    ("ptb", "discordptb", "Discord PTB.app"),
];

/// The LaunchAgent's name, and its file's.
const LABEL: &str = "io.github.frozn0014.ferrocord";

const NETWORKSETUP: &str = "/usr/sbin/networksetup";

/// (Re)start the proxy as a login agent, then route Discord's hosts to it.
/// Which `channels` are intercepted is decided per connection, from the config.
pub fn install(_channels: &[String]) -> Result<()> {
    let exe = std::env::current_exe()?;
    if exe.components().any(|c| c.as_os_str() == "target") {
        tracing::warn!(
            "installing from a build folder ({}); `cargo clean` would stop the proxy from starting. \
             Prefer `cargo install --path crates/ferrocord` first",
            exe.display()
        );
    }
    let log = default_ca_dir()?.join("proxy.log");
    let plist = plist_path()?;
    if let Some(dir) = plist.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&plist, agent_plist(&exe, &log)?)
        .with_context(|| format!("writing {}", plist.display()))?;
    // Restart the proxy so it runs this build and reads ReviveDeleted afresh.
    restart(&exe)?;
    // Last, so a failure above leaves the network settings alone.
    let commands: Vec<_> = services()?
        .into_iter()
        .filter(|service| !auto_proxy(service).is_ok_and(|p| p.is_ours()))
        .flat_map(|service| {
            [
                ["-setautoproxyurl".into(), service.clone(), pac_url()],
                ["-setautoproxystate".into(), service, "on".into()],
            ]
        })
        .collect();
    network_setup(&commands, |p| p.is_ours())
}

/// Stop the running proxy, start it again and wait until it answers. The login
/// agent starts it, or `program` itself without one (`ferrocord` run by hand).
pub fn restart(program: &Path) -> Result<()> {
    let plist = plist_path()?;
    stop_agent()?;
    stop_running()?;
    if plist.is_file() {
        start_agent(&plist)?;
    } else {
        Command::new(program)
            .arg("background")
            .spawn()
            .context("starting the background proxy")?;
    }
    // Up to 10s for the new proxy to answer; launchd can take a while.
    if !crate::owner::ferrocord_listening(crate::LISTEN, 50) {
        bail!(
            "the proxy didn't start listening on {}; see {} (is another program using the port?)",
            crate::LISTEN,
            default_ca_dir()?.join("proxy.log").display()
        );
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    refuse_root()?;
    // First: if this is cancelled, the proxy must keep serving what's routed to it.
    let ours: Vec<String> = services()?
        .into_iter()
        .filter(|service| auto_proxy(service).is_ok_and(|p| p.is_ours()))
        .collect();
    let commands: Vec<_> = ours
        .into_iter()
        .map(|service| ["-setautoproxystate".into(), service, "off".into()])
        .collect();
    network_setup(&commands, |p| !p.is_ours())?;
    stop_agent()?;
    match std::fs::remove_file(plist_path()?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).context("removing the login agent");
        }
        _ => {}
    }
    stop_running()
}

/// Refuse to replace someone else's proxy auto-config script (a work or school
/// script would break their network). `cmd_install` checks it before changing anything.
pub fn check_pac() -> Result<()> {
    refuse_root()?;
    for service in services()? {
        let proxy = auto_proxy(&service)?;
        if proxy.enabled && !proxy.is_ours() {
            bail!(
                "{service} already uses an automatic proxy configuration ({}); Ferrocord won't \
                 replace it. Turn it off in System Settings → Network → {service} → Details → \
                 Proxies, then rerun install",
                proxy.url
            );
        }
    }
    Ok(())
}

/// Run by `background` at login. Discord isn't changed, so there's nothing to
/// re-wrap; but launchd only ever appends to the log, so start it afresh here
/// once it's over 1 MB.
pub fn reapply(_channels: Option<&[String]>) -> Result<()> {
    let log = default_ca_dir()?.join("proxy.log");
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > 1 << 20) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&log)?
            .set_len(0)?;
    }
    Ok(())
}

/// Channels whose launcher is set to start Phoenix rather than Electron.
pub fn installed() -> Vec<&'static str> {
    let Some(home) = std::env::home_dir() else {
        return Vec::new();
    };
    let support = home.join("Library/Application Support");
    CLIENTS
        .iter()
        .filter(|(_, folder, _)| crate::launch::starts_phoenix(&support.join(folder)))
        .map(|(channel, _, _)| *channel)
        .collect()
}

/// The command that opens `channel`'s app, or the first one found. It goes
/// through `open`, as from the Dock, so macOS treats Discord as its own app
/// (for microphone and other permissions) and not as part of Ferrocord.
pub fn detect(channel: Option<&str>, proxy: &str) -> Result<Command> {
    let folders: Vec<PathBuf> = std::iter::once(PathBuf::from("/Applications"))
        .chain(std::env::home_dir().map(|home| home.join("Applications")))
        .collect();
    let app = CLIENTS
        .iter()
        .filter(|(name, _, _)| channel.is_none_or(|want| want == *name))
        .flat_map(|(_, _, app)| folders.iter().map(move |dir| dir.join(app)))
        .find(|app| app.is_dir())
        .with_context(|| {
            format!(
                "no {}Discord found in the Applications folders; pass the command: \
                 ferrocord launch -- /path/to/discord",
                channel.map(|c| format!("{c} ")).unwrap_or_default()
            )
        })?;
    let mut cmd = Command::new("/usr/bin/open");
    // `open` doesn't hand its own environment on.
    cmd.arg("--env")
        .arg(format!("HTTPS_PROXY={proxy}"))
        .arg("-a")
        .arg(app);
    Ok(cmd)
}

/// The channel an executable belongs to: anything in one of Discord's apps, or
/// in the folder its launcher installs builds to.
pub fn channel_from_path(exe: &str) -> Option<&'static str> {
    let (_, in_support) = exe
        .split_once("/Library/Application Support/")
        .unwrap_or(("", ""));
    CLIENTS
        .iter()
        .find(|(_, folder, app)| {
            in_support.split('/').next() == Some(folder) || exe.split('/').any(|part| part == *app)
        })
        .map(|(channel, _, _)| *channel)
}

/// The process whose TCP socket `lsof` calls `name`: `ip:port` for a listener,
/// `ip:port->ip:port` for its own end of a connection.
pub fn socket_owner(name: &str) -> Option<u32> {
    let near_end = name.split("->").next()?;
    let out = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-Fpn", &format!("-iTCP@{near_end}")])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse_lsof(&String::from_utf8_lossy(&out.stdout), name)
}

/// `lsof -Fpn` prints a `p<pid>` line per process, then an `n<name>` line for
/// each of its sockets.
fn parse_lsof(out: &str, name: &str) -> Option<u32> {
    let mut pid = None;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse().ok();
        } else if line.strip_prefix('n') == Some(name) {
            return pid;
        }
    }
    None
}

/// The executable process `pid` runs.
pub fn exe_of(pid: u32) -> Option<String> {
    let path = run("/bin/ps", &["-ww", "-o", "comm=", "-p", &pid.to_string()]).ok()?;
    Some(path.trim().to_owned()).filter(|p| !p.is_empty())
}

/// Run a system tool and return what it prints.
fn run(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {program}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        bail!(
            "{program} {}: {} {}",
            args.first().unwrap_or(&""),
            stdout.trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(stdout)
}

fn uid() -> Result<String> {
    Ok(run("/usr/bin/id", &["-u"])?.trim().to_owned())
}

/// With `sudo`, the agent, CA and settings would all be root's, not the user's.
fn refuse_root() -> Result<()> {
    if uid()? == "0" {
        bail!("run this without sudo; macOS asks for your password when it's needed");
    }
    Ok(())
}

// ---- login agent ----

fn plist_path() -> Result<PathBuf> {
    Ok(std::env::home_dir()
        .context("no home directory")?
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist")))
}

/// The LaunchAgent: run `exe background` at login, and again if it ever stops.
fn agent_plist(exe: &Path, log: &Path) -> Result<String> {
    let text = |path: &Path| -> Result<String> {
        let path = path
            .to_str()
            .with_context(|| format!("{} isn't valid text", path.display()))?;
        Ok(path
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;"))
    };
    let (exe, log) = (text(exe)?, text(log)?);
    // Interactive: without it macOS may slow the proxy down as a background job.
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>background</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<true/>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#
    ))
}

fn start_agent(plist: &Path) -> Result<()> {
    let domain = format!("gui/{}", uid()?);
    let plist = plist.to_str().context("the home folder isn't valid text")?;
    // launchd refuses while it's still taking down the agent we just stopped.
    let mut tries = 10;
    loop {
        match run("/bin/launchctl", &["bootstrap", &domain, plist]) {
            Ok(_) => return Ok(()),
            Err(e) if tries == 0 => return Err(e).context("starting the login agent"),
            Err(_) => tries -= 1,
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Stop the agent, if it's loaded.
fn stop_agent() -> Result<()> {
    let agent = format!("gui/{}/{LABEL}", uid()?);
    if run("/bin/launchctl", &["print", &agent]).is_ok() {
        run("/bin/launchctl", &["bootout", &agent]).context("stopping the login agent")?;
    }
    Ok(())
}

/// Stop proxies started by hand: every other `ferrocord` of this user.
fn stop_running() -> Result<()> {
    let me = std::process::id().to_string();
    // Fails when there are none.
    let pids = run("/usr/bin/pgrep", &["-x", "-U", &uid()?, "ferrocord"]).unwrap_or_default();
    for pid in pids.lines().filter(|pid| *pid != me) {
        // It may have just exited by itself.
        let _ = run("/bin/kill", &[pid]);
    }
    Ok(())
}

// ---- automatic proxy configuration ----

/// The PAC script's address, served by the proxy (see `pac_script` in main).
fn pac_url() -> String {
    format!("http://{}/proxy.pac", crate::LISTEN)
}

/// A network service's automatic proxy configuration.
#[derive(Debug, PartialEq)]
struct AutoProxy {
    url: String,
    enabled: bool,
}

impl AutoProxy {
    fn parse(out: &str) -> Self {
        let field = |name: &str| {
            out.lines()
                .find_map(|line| line.strip_prefix(name))
                .unwrap_or_default()
                .trim()
        };
        Self {
            url: field("URL:").to_owned(),
            enabled: field("Enabled:") == "Yes",
        }
    }

    fn is_ours(&self) -> bool {
        self.enabled && self.url == pac_url()
    }
}

fn auto_proxy(service: &str) -> Result<AutoProxy> {
    Ok(AutoProxy::parse(&run(
        NETWORKSETUP,
        &["-getautoproxyurl", service],
    )?))
}

/// The enabled network services (Wi-Fi, Ethernet, …).
fn services() -> Result<Vec<String>> {
    Ok(parse_services(&run(
        NETWORKSETUP,
        &["-listallnetworkservices"],
    )?))
}

/// After a line of explanation, one service per line; `*` marks a disabled one.
fn parse_services(out: &str) -> Vec<String> {
    out.lines()
        .skip(1)
        .filter(|line| !line.is_empty() && !line.starts_with('*'))
        .map(str::to_owned)
        .collect()
}

/// Run `networksetup` with each of `commands` (option, service, value), then
/// check that every service they name is `done`. An administrator can usually
/// change these settings directly; if not, ask for a password, once for all.
fn network_setup(commands: &[[String; 3]], done: impl Fn(&AutoProxy) -> bool) -> Result<()> {
    // It can report success without having changed anything, so look.
    let all_done = || {
        commands
            .iter()
            .all(|[_, service, _]| auto_proxy(service).is_ok_and(|p| done(&p)))
    };
    for command in commands {
        let _ = run(NETWORKSETUP, &command.each_ref().map(String::as_str));
    }
    if all_done() {
        return Ok(());
    }
    let script = commands
        .iter()
        .map(|command| {
            let args: Vec<String> = command.iter().map(|arg| shell_quote(arg)).collect();
            format!("{NETWORKSETUP} {}", args.join(" "))
        })
        .collect::<Vec<_>>()
        .join(" && ");
    println!("macOS will ask for your password to change the network's proxy settings.");
    run(
        "/usr/bin/osascript",
        &[
            "-e",
            "on run argv",
            "-e",
            "do shell script (item 1 of argv) with administrator privileges",
            "-e",
            "end run",
            &script,
        ],
    )
    .context("changing the network's proxy settings")?;
    if !all_done() {
        bail!("macOS didn't apply the network's proxy settings");
    }
    Ok(())
}

fn shell_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_executables_to_channels() {
        for (exe, channel) in [
            (
                "/Applications/Discord.app/Contents/MacOS/Discord",
                Some("stable"),
            ),
            (
                "/Users/amy/Library/Application Support/discordcanary/phoenix-2.0.1/Discord Canary.app/Contents/MacOS/Discord Canary",
                Some("canary"),
            ),
            (
                "/Users/amy/Library/Application Support/discordptb/phoenix-2.0.1/x",
                Some("ptb"),
            ),
            (
                "/Users/amy/Library/Application Support/discord-other/x",
                None,
            ),
            ("/Applications/Safari.app/Contents/MacOS/Safari", None),
            ("/Applications/My Discord.app/Contents/MacOS/x", None),
            ("", None),
        ] {
            assert_eq!(channel_from_path(exe), channel, "{exe}");
        }
    }

    #[test]
    fn finds_the_right_end_of_a_connection() {
        let out = "p71\nf9\nn127.0.0.1:47380\nf12\nn127.0.0.1:47380->127.0.0.1:51000\n\
                   p90\nf30\nn127.0.0.1:51000->127.0.0.1:47380\n";
        assert_eq!(parse_lsof(out, "127.0.0.1:47380"), Some(71));
        assert_eq!(
            parse_lsof(out, "127.0.0.1:51000->127.0.0.1:47380"),
            Some(90)
        );
        assert_eq!(parse_lsof(out, "127.0.0.1:5100"), None);
        assert_eq!(parse_lsof("", "127.0.0.1:47380"), None);
    }

    #[test]
    fn reads_network_settings() {
        assert_eq!(
            parse_services(
                "An asterisk (*) denotes that a network service is disabled.\n\
                 Wi-Fi\n*Thunderbolt Bridge\nAmy's iPhone\n"
            ),
            ["Wi-Fi", "Amy's iPhone"]
        );
        let unset = AutoProxy::parse("URL: (null)\nEnabled: No\n");
        assert!(!unset.enabled && !unset.is_ours());
        let url = pac_url();
        assert!(AutoProxy::parse(&format!("URL: {url}\nEnabled: Yes\n")).is_ours());
        // As uninstall leaves it.
        assert!(!AutoProxy::parse(&format!("URL: {url}\nEnabled: No\n")).is_ours());
        assert!(!AutoProxy::parse("URL: http://work/x.pac\nEnabled: Yes\n").is_ours());
    }

    #[test]
    fn quotes_for_the_shell_and_the_agent_file() {
        assert_eq!(shell_quote("Amy's iPhone"), r"'Amy'\''s iPhone'");
        let plist = agent_plist(Path::new("/a & b/ferrocord"), Path::new("/log")).unwrap();
        assert!(plist.contains("<string>/a &amp; b/ferrocord</string>"));
    }

    /// Against the real tools; changes nothing.
    #[cfg(target_os = "macos")]
    #[test]
    fn reads_this_mac() {
        for service in services().unwrap() {
            auto_proxy(&service).unwrap();
        }
        let path = std::env::temp_dir().join(format!("{LABEL}-{}.plist", std::process::id()));
        std::fs::write(
            &path,
            agent_plist(Path::new("/a & b/x"), Path::new("/log")).unwrap(),
        )
        .unwrap();
        let lint = run("/usr/bin/plutil", &["-lint", path.to_str().unwrap()]);
        let _ = std::fs::remove_file(&path);
        lint.unwrap();
        let exe = exe_of(std::process::id()).unwrap();
        assert_eq!(
            Path::new(&exe).file_name(),
            std::env::current_exe().unwrap().file_name()
        );
    }
}
