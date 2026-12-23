//! `ferrocord install` / `uninstall` on Linux. No root needed, and nothing
//! system-wide changes.
//!
//! Phoenix on Linux (checked on 2.0.102057) takes its proxy from `HTTPS_PROXY`
//! and its trusted CAs from `SSL_CERT_FILE`, so `launch` routes just the Discord
//! it starts. All install has to do is make Discord's desktop entries start
//! `ferrocordw launch -- <original command>`:
//!
//! - A package's entry (`/usr/share/applications`) is left alone. A wrapped copy
//!   in `~/.local/share/applications` takes its place, since a user's entry wins
//!   over a system one of the same name. Uninstall deletes the copy.
//! - An entry the user already has there, and Discord's own autostart entry, are
//!   wrapped in place. The original command stays inside the wrapped one, so
//!   uninstall restores it exactly.
//!
//! There is no login entry: `launch` starts the proxy when Discord opens, and a
//! Discord started any other way connects directly.
//!
//! shortcut: Flatpak and Snap aren't wrapped; their sandboxes hide the CA bundle.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use ferrocord_core::ca::{CertAuthority, default_ca_dir};

/// Discord channels: (name, folder under `~/.config`, program names). The first
/// program is the package's command, the second the tarball's and the build's.
const CLIENTS: [(&str, &str, [&str; 2]); 3] = [
    ("stable", "discord", ["discord", "Discord"]),
    (
        "canary",
        "discordcanary",
        ["discord-canary", "DiscordCanary"],
    ),
    ("ptb", "discordptb", ["discord-ptb", "DiscordPTB"]),
];

/// Marks a desktop entry as our copy of a system one, which uninstall deletes.
const COPY_MARK: &str = "X-Ferrocord=copy";

/// What a wrapped command line has between `ferrocordw` and the original.
const LAUNCH_PREFIX: &str = "launch -- ";

/// Route the chosen Discord `channels` through Ferrocord, restore any other
/// channel's entries, and (re)start the proxy.
pub fn install(channels: &[String]) -> Result<()> {
    let stub = stub_path()?;
    if stub.components().any(|c| c.as_os_str() == "target") {
        tracing::warn!(
            "installing from a build folder ({}); `cargo clean` would break Discord's menu entry. \
             Prefer `cargo install --path crates/ferrocord` first",
            stub.display()
        );
    }
    ca_bundle()?;
    // Restart the proxy so it runs this build and reads ReviveDeleted afresh.
    // Before the entries change, so a failure here leaves Discord as it was.
    restart(&stub)?;
    let (wrapped, restored) = Dirs::from_env()?.sync(Some(&stub), channels)?;
    tracing::info!("routed {wrapped} Discord desktop entries, restored {restored}");
    Ok(())
}

/// Stop the running proxy, start one with `stub` and wait until it answers.
pub fn restart(stub: &Path) -> Result<()> {
    stop_running();
    std::thread::sleep(std::time::Duration::from_millis(300));
    Command::new(stub)
        .arg("background")
        .status()
        .context("starting the background proxy")?;
    // Up to 5s for the new proxy to answer.
    if !crate::owner::ferrocord_listening(crate::LISTEN, 25) {
        bail!(
            "the proxy didn't start listening on {}; see {} (is another program using the port?)",
            crate::LISTEN,
            default_ca_dir()?.join("proxy.log").display()
        );
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let (_, restored) = Dirs::from_env()?.sync(None, &[])?;
    tracing::info!("restored {restored} Discord desktop entries");
    stop_running();
    match std::fs::remove_file(bundle_path()?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).context("removing the CA bundle")
        }
        _ => Ok(()),
    }
}

/// Nothing to check: install doesn't touch the desktop's proxy settings.
pub fn check_pac() -> Result<()> {
    Ok(())
}

/// Re-wrap entries that Discord or a package update rewrote. Does nothing
/// unless Ferrocord is installed: `launch` works without `install`, and must
/// not undo an `uninstall`. `channels` is what install saved.
pub fn reapply(channels: Option<&[String]>) -> Result<()> {
    let dirs = Dirs::from_env()?;
    let Some(channels) = channels else {
        return Ok(());
    };
    if !dirs.any_wrapped() {
        return Ok(());
    }
    let (wrapped, restored) = dirs.sync(Some(&stub_path()?), channels)?;
    if wrapped + restored > 0 {
        tracing::info!("re-synced Discord desktop entries: {wrapped} routed, {restored} restored");
    }
    Ok(())
}

/// Channels set to the Phoenix build that have a desktop entry to wrap.
pub fn installed() -> Vec<&'static str> {
    Dirs::from_env().map(|d| d.installed()).unwrap_or_default()
}

/// The command that starts `channel`, or the first channel found: its launcher
/// on `PATH`, or else the Phoenix build that launcher installed.
pub fn detect(channel: Option<&str>) -> Result<Command> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let config = Dirs::from_env()?.config;
    CLIENTS
        .iter()
        .filter(|(name, _, _)| channel.is_none_or(|want| want == *name))
        .find_map(|(_, folder, programs)| {
            std::env::split_paths(&path)
                .filter(|dir| !dir.starts_with("/snap"))
                .flat_map(|dir| programs.map(|p| dir.join(p)))
                .find(|p| p.is_file())
                .or_else(|| crate::launch::phoenix_build(&config.join(folder), programs[1]))
        })
        .map(Command::new)
        .with_context(|| {
            format!(
                "no {}Discord found on PATH or in {}; pass the command: \
                 ferrocord launch -- /path/to/discord",
                channel.map(|c| format!("{c} ")).unwrap_or_default(),
                config.display()
            )
        })
}

/// The file `SSL_CERT_FILE` points Discord at: the system's CAs plus ours,
/// because the variable replaces the system's list. Written afresh each time,
/// so it follows the system's updates.
pub fn ca_bundle() -> Result<PathBuf> {
    let dir = default_ca_dir()?;
    CertAuthority::load_or_create(&dir)?;
    let ours = std::fs::read_to_string(dir.join("ca-cert.pem"))?;
    let path = bundle_path()?;
    // A list the user chose themselves comes first, unless it's ours (a
    // `launch` from something `launch` started).
    let system = std::env::var_os("SSL_CERT_FILE")
        .map(PathBuf::from)
        .filter(|p| *p != path)
        .into_iter()
        .chain(SYSTEM_BUNDLES.map(PathBuf::from))
        .find_map(|p| std::fs::read_to_string(p).ok())
        .context("no system CA list found; install your distribution's ca-certificates package")?;
    // Renamed into place, so a Discord that is starting never reads half a file.
    let partial = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&partial, format!("{}\n{ours}", system.trim_end()))?;
    std::fs::rename(&partial, &path)?;
    Ok(path)
}

/// Where distributions keep their CA list.
const SYSTEM_BUNDLES: [&str; 5] = [
    "/etc/ssl/certs/ca-certificates.crt", // Debian, Ubuntu, Arch, Gentoo
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem", // Fedora, RHEL
    "/etc/pki/tls/certs/ca-bundle.crt",   // older Fedora, RHEL
    "/etc/ssl/ca-bundle.pem",             // openSUSE
    "/etc/ssl/cert.pem",                  // Alpine
];

fn bundle_path() -> Result<PathBuf> {
    Ok(default_ca_dir()?.join("ca-bundle.pem"))
}

/// Stop the background proxy: every other `ferrocord` of this user, not this one.
fn stop_running() {
    let me = std::process::id();
    let others: Vec<String> = crate::owner::processes()
        .filter(|&pid| pid != me && crate::owner::runs_ferrocord(pid))
        .map(|pid| pid.to_string())
        .collect();
    if !others.is_empty()
        && let Err(e) = Command::new("kill").args(&others).status()
    {
        tracing::warn!("stopping the running proxy: {e}");
    }
}

/// `ferrocordw`, installed next to `ferrocord`.
fn stub_path() -> Result<PathBuf> {
    let stub = std::env::current_exe()?.with_file_name("ferrocordw");
    if !stub.is_file() {
        bail!(
            "{} not found; build both binaries (`cargo install --path crates/ferrocord`)",
            stub.display()
        );
    }
    Ok(stub)
}

/// The XDG base directories that matter here.
struct Dirs {
    /// `~/.config`
    config: PathBuf,
    /// `~/.local/share`
    data: PathBuf,
    /// `/usr/local/share`, `/usr/share`, …, most important first.
    system: Vec<PathBuf>,
}

impl Dirs {
    fn from_env() -> Result<Self> {
        let home = std::env::home_dir().context("no home directory")?;
        // The spec says to ignore relative paths.
        let var = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let system = std::env::var("XDG_DATA_DIRS")
            .ok()
            .filter(|dirs| !dirs.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        Ok(Self {
            config: var("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
            data: var("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share")),
            system: std::env::split_paths(&system)
                .filter(|p| p.is_absolute())
                .collect(),
        })
    }

    fn installed(&self) -> Vec<&'static str> {
        let entries: Vec<&str> = self
            .names()
            .iter()
            .filter_map(|name| {
                let text = read(&self.user_entry(name)).or_else(|| self.system_entry(name))?;
                self.entry_channel(&text)
            })
            .collect();
        CLIENTS
            .iter()
            .map(|(channel, _, _)| *channel)
            .filter(|c| entries.contains(c) && self.is_phoenix(c))
            .collect()
    }

    /// The channel's launcher is set to start Phoenix rather than Electron.
    fn is_phoenix(&self, channel: &str) -> bool {
        CLIENTS
            .iter()
            .find(|(name, _, _)| *name == channel)
            .is_some_and(|(_, folder, _)| crate::launch::starts_phoenix(&self.config.join(folder)))
    }

    fn user_entry(&self, name: &str) -> PathBuf {
        self.data.join("applications").join(name)
    }

    fn system_entry(&self, name: &str) -> Option<String> {
        self.system
            .iter()
            .find_map(|dir| read(&dir.join("applications").join(name)))
    }

    /// File names of every desktop entry in the applications folders.
    fn names(&self) -> BTreeSet<String> {
        std::iter::once(&self.data)
            .chain(&self.system)
            .flat_map(|dir| desktop_files(&dir.join("applications")))
            .collect()
    }

    fn any_wrapped(&self) -> bool {
        [
            self.data.join("applications"),
            self.config.join("autostart"),
        ]
        .iter()
        .flat_map(|dir| desktop_files(dir).into_iter().map(|name| dir.join(name)))
        .filter_map(|path| read(&path))
        .any(|text| unwrap_entry(&text) != text)
    }

    /// Make Discord's desktop entries match `channels`: wrap the chosen
    /// channels' (needs `stub`), restore every other. Returns (wrapped,
    /// restored); entries already in the right state are left alone.
    fn sync(&self, stub: Option<&Path>, channels: &[String]) -> Result<(usize, usize)> {
        let stub = stub.map(quote_exec).transpose()?;
        // The stub, if this entry should be wrapped with it.
        let wrap_with = |text: &str| {
            let channel = self.entry_channel(text)?;
            let wanted = channels.iter().any(|c| c == channel) && self.is_phoenix(channel);
            stub.as_deref().filter(|_| wanted)
        };
        let (mut wrapped, mut restored) = (0, 0);

        for name in self.names() {
            let path = self.user_entry(&name);
            let user = read(&path);
            let ours = user
                .as_deref()
                .is_some_and(|text| text.lines().any(|l| l == COPY_MARK));
            if user.is_some() && !ours {
                match self.sync_in_place(&path, &wrap_with)? {
                    Some(true) => wrapped += 1,
                    Some(false) => restored += 1,
                    None => {}
                }
                continue;
            }
            // Ours to create, refresh from the system's entry, or delete.
            let copy = self.system_entry(&name).and_then(|text| {
                let stub = wrap_with(&text)?;
                Some(mark_copy(&self.wrap_entry(&text, stub)))
            });
            match copy {
                Some(copy) if user.as_deref() != Some(&copy) => {
                    write(&path, &copy)?;
                    wrapped += 1;
                }
                None if ours => {
                    std::fs::remove_file(&path)
                        .with_context(|| format!("removing {}", path.display()))?;
                    restored += 1;
                }
                _ => {}
            }
        }

        // Discord's "open at login" entry.
        let autostart = self.config.join("autostart");
        for name in desktop_files(&autostart) {
            match self.sync_in_place(&autostart.join(name), &wrap_with)? {
                Some(true) => wrapped += 1,
                Some(false) => restored += 1,
                None => {}
            }
        }
        Ok((wrapped, restored))
    }

    /// Wrap or restore the entry at `path` itself. `Some(true)` if it was
    /// wrapped, `Some(false)` if restored, `None` if it was already right.
    fn sync_in_place<'a>(
        &self,
        path: &Path,
        wrap_with: &impl Fn(&str) -> Option<&'a str>,
    ) -> Result<Option<bool>> {
        let Some(text) = read(path) else {
            return Ok(None);
        };
        let original = unwrap_entry(&text);
        let stub = wrap_with(&original);
        let new = match stub {
            Some(stub) => self.wrap_entry(&original, stub),
            None => original,
        };
        if new == text {
            return Ok(None);
        }
        write(path, &new)?;
        Ok(Some(stub.is_some()))
    }

    /// The channel a desktop entry starts, wrapped or not.
    fn entry_channel(&self, text: &str) -> Option<&'static str> {
        unwrap_entry(text)
            .lines()
            .filter_map(exec_value)
            .find_map(|exec| self.program_channel(first_token(exec).0))
    }

    /// The channel of a Discord program: one of its commands by name, or
    /// anything in the folder its launcher installs builds to.
    fn program_channel(&self, program: &str) -> Option<&'static str> {
        let path = Path::new(program);
        if path.starts_with("/snap") {
            return None;
        }
        let name = path.file_name()?.to_str()?;
        CLIENTS
            .iter()
            .find(|(_, folder, programs)| {
                programs.contains(&name) || path.starts_with(self.config.join(folder))
            })
            .map(|(channel, _, _)| *channel)
    }

    /// `text` with every Discord command in it (the entry's own and those of
    /// its right-click actions) started through `stub`.
    fn wrap_entry(&self, text: &str, stub: &str) -> String {
        map_exec(text, |exec| {
            self.program_channel(first_token(exec).0)?;
            Some(format!("{stub} {LAUNCH_PREFIX}{exec}"))
        })
    }
}

/// Undo [`Dirs::wrap_entry`].
fn unwrap_entry(text: &str) -> String {
    map_exec(text, |exec| {
        let (program, rest) = first_token(exec);
        let ours = Path::new(program).file_name()? == "ferrocordw";
        rest.strip_prefix(LAUNCH_PREFIX)
            .filter(|_| ours)
            .map(str::to_owned)
    })
}

/// `text` with each `Exec` value replaced by what `f` makes of it (`None` keeps
/// it). Every other byte stays as it was.
fn map_exec(text: &str, f: impl Fn(&str) -> Option<String>) -> String {
    text.split_inclusive('\n')
        .map(|line| match exec_value(line) {
            Some(exec) => match f(exec) {
                Some(new) => line.replacen(exec, &new, 1),
                None => line.to_owned(),
            },
            None => line.to_owned(),
        })
        .collect()
}

/// The command in an `Exec=` line of a desktop entry.
fn exec_value(line: &str) -> Option<&str> {
    let value = line
        .strip_prefix("Exec")?
        .trim_start()
        .strip_prefix('=')?
        .trim();
    (!value.is_empty()).then_some(value)
}

/// Split a command line into its program (unquoted) and the rest.
fn first_token(exec: &str) -> (&str, &str) {
    let (program, rest) = match exec.strip_prefix('"') {
        Some(quoted) => {
            // The file's string type halves backslashes before the quoting rules
            // see them, so only a multiple of four leaves the quote unescaped.
            let mut backslashes = 0;
            let end = quoted.find(|c| {
                let closes = c == '"' && backslashes % 4 == 0;
                backslashes = if c == '\\' { backslashes + 1 } else { 0 };
                closes
            });
            end.and_then(|end| Some((quoted.get(..end)?, quoted.get(end + 1..)?)))
                .unwrap_or((quoted, ""))
        }
        None => exec.split_once(char::is_whitespace).unwrap_or((exec, "")),
    };
    (program, rest.trim_start())
}

/// `path` as the program of an `Exec` line, quoted if it has to be.
fn quote_exec(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .filter(|p| !p.contains(char::is_control))
        .with_context(|| format!("can't put {} in a desktop entry", path.display()))?;
    let plain = |c: char| c.is_alphanumeric() || "/._-+".contains(c);
    if path.chars().all(plain) {
        return Ok(path.to_owned());
    }
    let mut quoted = String::from("\"");
    for c in path.chars() {
        match c {
            // Escaped once for the quotes, and again as the file's string type.
            '\\' => quoted.push_str(r"\\\\"),
            '"' | '`' | '$' => {
                quoted.push_str(r"\\");
                quoted.push(c);
            }
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

/// Add [`COPY_MARK`] to the entry's main group.
fn mark_copy(text: &str) -> String {
    text.replacen(
        "[Desktop Entry]",
        &format!("[Desktop Entry]\n{COPY_MARK}"),
        1,
    )
}

/// A file's text, or `None` if it's missing or isn't text.
fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn write(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// The names of the `.desktop` files directly in `dir`.
fn desktop_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(".desktop"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As shipped in Discord's own `.deb` (1.0.2596).
    const CANARY: &str = "[Desktop Entry]\nName=Discord Canary\n\
        Exec=/usr/bin/discord-canary --url -- %u\nIcon=discord-canary\n\
        MimeType=x-scheme-handler/discord;\n";

    struct Sandbox(PathBuf, Dirs);

    impl Sandbox {
        fn new(tag: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("ferrocord-linux-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let dirs = Dirs {
                config: root.join("config"),
                data: root.join("data"),
                system: vec![root.join("local"), root.join("usr")],
            };
            Self(root, dirs)
        }

        fn put(&self, path: &str, text: &str) -> PathBuf {
            let path = self.0.join(path);
            write(&path, text).unwrap();
            path
        }

        fn phoenix(&self, folder: &str) {
            self.put(
                &format!("config/{folder}/launcher_settings.toml"),
                "distribution = \"phoenix\"\n",
            );
        }

        fn sync(&self, stub: Option<&str>, channels: &[&str]) -> (usize, usize) {
            let channels: Vec<String> = channels.iter().map(|c| (*c).to_owned()).collect();
            self.1.sync(stub.map(Path::new), &channels).unwrap()
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn system_entry_gets_a_wrapped_copy_that_uninstall_deletes() {
        let s = Sandbox::new("copy");
        let system = s.put("usr/applications/discord-canary.desktop", CANARY);
        s.phoenix("discordcanary");
        assert_eq!(s.1.installed(), ["canary"]);
        assert!(!s.1.any_wrapped());

        assert_eq!(s.sync(Some("/opt/fc/ferrocordw"), &["canary"]), (1, 0));
        let copy = s.0.join("data/applications/discord-canary.desktop");
        let text = read(&copy).unwrap();
        assert!(
            text.contains(
                "\nExec=/opt/fc/ferrocordw launch -- /usr/bin/discord-canary --url -- %u\n"
            )
        );
        assert!(text.contains("\nMimeType=x-scheme-handler/discord;\n"));
        assert_eq!(read(&system).unwrap(), CANARY, "the package's file is kept");
        assert!(s.1.any_wrapped());
        assert_eq!(s.1.installed(), ["canary"], "still found once wrapped");

        // Already right, then a moved Ferrocord, then a package update.
        assert_eq!(s.sync(Some("/opt/fc/ferrocordw"), &["canary"]), (0, 0));
        assert_eq!(s.sync(Some("/new/ferrocordw"), &["canary"]), (1, 0));
        s.put(
            "usr/applications/discord-canary.desktop",
            &CANARY.replace("Name=", "Name=New "),
        );
        assert_eq!(s.sync(Some("/new/ferrocordw"), &["canary"]), (1, 0));
        let text = read(&copy).unwrap();
        assert!(text.contains("Name=New Discord") && text.contains("Exec=/new/ferrocordw launch"));

        assert_eq!(s.sync(None, &[]), (0, 1));
        assert!(!copy.exists());
        assert!(!s.1.any_wrapped());
    }

    #[test]
    fn copy_goes_when_discord_is_removed() {
        let s = Sandbox::new("removed");
        let system = s.put("usr/applications/discord-canary.desktop", CANARY);
        s.phoenix("discordcanary");
        s.sync(Some("/fc/ferrocordw"), &["canary"]);
        std::fs::remove_file(system).unwrap();
        assert_eq!(s.sync(Some("/fc/ferrocordw"), &["canary"]), (0, 1));
        assert!(
            !s.0.join("data/applications/discord-canary.desktop")
                .exists()
        );
    }

    #[test]
    fn user_and_autostart_entries_are_wrapped_in_place_and_restored_exactly() {
        let s = Sandbox::new("inplace");
        // CRLF, spacing, a second command and no final newline must all survive.
        let user = "[Desktop Entry]\r\nExec = \"/opt/my apps/Discord\" --foo\r\n\
            [Desktop Action Quiet]\r\nExec=/usr/bin/discord --start-minimized\r\n\
            [Desktop Action Site]\r\nExec=xdg-open https://discord.com";
        let auto = "[Desktop Entry]\nExec=/usr/bin/discord --start-minimized\n";
        let user_path = s.put("data/applications/my-discord.desktop", user);
        let auto_path = s.put("config/autostart/discord.desktop", auto);
        s.phoenix("discord");

        assert_eq!(s.sync(Some("/fc/ferrocordw"), &["stable"]), (2, 0));
        let text = read(&user_path).unwrap();
        assert!(
            text.contains("Exec = /fc/ferrocordw launch -- \"/opt/my apps/Discord\" --foo\r\n")
        );
        assert!(text.contains("Exec=/fc/ferrocordw launch -- /usr/bin/discord --start"));
        assert!(text.ends_with("Exec=xdg-open https://discord.com"));
        assert!(
            read(&auto_path)
                .unwrap()
                .contains("ferrocordw launch -- /usr/bin/discord")
        );

        assert_eq!(s.sync(None, &[]), (0, 2));
        assert_eq!(read(&user_path).unwrap(), user);
        assert_eq!(read(&auto_path).unwrap(), auto);
    }

    #[test]
    fn only_chosen_phoenix_channels_are_wrapped() {
        let s = Sandbox::new("chosen");
        s.put("usr/applications/discord-canary.desktop", CANARY);
        s.put(
            "usr/applications/discord.desktop",
            &CANARY.replace("discord-canary", "discord"),
        );
        s.put(
            "usr/applications/discord-ptb.desktop",
            &CANARY.replace("discord-canary", "discord-ptb"),
        );
        s.phoenix("discordcanary");
        s.phoenix("discord");
        s.put(
            "config/discordptb/launcher_settings.toml",
            "phoenix_retry = \"requested\"\ndistribution = \"app\"\n",
        );
        assert_eq!(s.1.installed(), ["stable", "canary"]);

        let copy = |name: &str| s.0.join("data/applications").join(name).exists();
        s.sync(Some("/fc/ferrocordw"), &["stable", "canary", "ptb"]);
        assert!(copy("discord.desktop") && copy("discord-canary.desktop"));
        assert!(!copy("discord-ptb.desktop"), "Electron isn't wrapped");

        assert_eq!(s.sync(Some("/fc/ferrocordw"), &["canary"]), (0, 1));
        assert!(!copy("discord.desktop") && copy("discord-canary.desktop"));
    }

    #[test]
    fn recognises_discord_programs_only() {
        let s = Sandbox::new("programs");
        let build = s.0.join("config/discordcanary/phoenix-2.0.1/DiscordCanary");
        for (program, channel) in [
            ("/usr/bin/discord", Some("stable")),
            ("Discord", Some("stable")), // NixOS
            ("/opt/DiscordPTB/DiscordPTB", Some("ptb")),
            (build.to_str().unwrap(), Some("canary")),
            ("/snap/bin/discord", None),
            ("/usr/bin/flatpak", None),
            ("/usr/bin/discord-screenaudio", None),
            ("", None),
        ] {
            assert_eq!(s.1.program_channel(program), channel, "{program}");
        }
    }

    #[test]
    fn stub_paths_are_quoted_for_exec_lines() {
        let q = |p: &str| quote_exec(Path::new(p)).unwrap();
        assert_eq!(q("/home/amy/.cargo/bin/ferrocordw"), {
            "/home/amy/.cargo/bin/ferrocordw"
        });
        assert_eq!(q("/a b/ferrocordw"), "\"/a b/ferrocordw\"");
        assert_eq!(q("/100%/$x/ferrocordw"), r#""/100%%/\\$x/ferrocordw""#);
        assert!(quote_exec(Path::new("/a\nExec=evil/ferrocordw")).is_err());

        // Still recognised as ours when quoted, even with a quote in the path.
        for path in ["/a b/ferrocordw", "/a\"b/ferrocordw", r"/a\b\/ferrocordw"] {
            let line = format!("Exec={} launch -- discord %u\n", q(path));
            assert_eq!(unwrap_entry(&line), "Exec=discord %u\n");
        }
    }
}
