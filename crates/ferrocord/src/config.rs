//! Plugin config (milestone 6): a TOML file saying which plugins are on, polled
//! every 2s for live reload. All plugins stay constructed; the config only gates
//! dispatch, so toggling one keeps its state (e.g. MessageLogger's cache).
//!
//! Plugins with settings get their own table named after the plugin, e.g.
//! `[KeywordLogger] keywords = ["ferrocord"]`; they read it live through the
//! shared config, so edits apply without a restart.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use serde::Deserialize;

/// `config.toml` next to the CA, e.g. `%APPDATA%\ferrocord\config.toml`.
pub fn default_path(ca_dir: &Path) -> PathBuf {
    ca_dir.join("config.toml")
}

#[derive(Deserialize, Default, PartialEq)]
pub struct Config {
    #[serde(default)]
    plugins: HashMap<String, bool>,
    #[serde(default, rename = "KeywordLogger")]
    keyword_logger: KeywordLoggerSettings,
    #[serde(default, rename = "TextReplace")]
    text_replace: TextReplaceSettings,
    #[serde(default, rename = "CustomIdle")]
    custom_idle: CustomIdleSettings,
    #[serde(default)]
    install: InstallSettings,
    #[serde(default)]
    ui: UiSettings,
    #[serde(default)]
    update: UpdateSettings,
    /// `[servers.<id>]`: plugin switches for one server, before `[plugins]`.
    #[serde(default)]
    servers: HashMap<String, HashMap<String, bool>>,
    #[serde(default)]
    quiet_hours: QuietHours,
}

/// `[quiet_hours]`: when Ferrocord shows no notifications, on the PC's clock.
#[derive(Deserialize, PartialEq)]
#[serde(default)]
struct QuietHours {
    enabled: bool,
    /// `22:00`
    from: String,
    /// `08:00`; earlier than `from` to go past midnight.
    to: String,
}

impl Default for QuietHours {
    fn default() -> Self {
        QuietHours {
            enabled: false,
            from: ferrocord_core::QUIET_FROM.to_owned(),
            to: ferrocord_core::QUIET_TO.to_owned(),
        }
    }
}

/// `[update]`.
#[derive(Deserialize, Default, PartialEq)]
struct UpdateSettings {
    /// Ask GitHub once a day for a new version. Only if this says so: nobody
    /// who hasn't been asked gets it.
    check: Option<bool>,
}

/// `[ui]`. The overlay keeps its own keys here too, so `enabled` may be absent.
#[derive(Deserialize, PartialEq)]
#[serde(default)]
struct UiSettings {
    enabled: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// `[install]`: what `ferrocord install` set up, re-applied at each login.
#[derive(Deserialize, Default, PartialEq)]
struct InstallSettings {
    /// Discord channels whose shortcuts go through Ferrocord.
    channels: Option<Vec<String>>,
}

#[derive(Deserialize, Default, PartialEq)]
struct KeywordLoggerSettings {
    #[serde(default)]
    keywords: Vec<String>,
}

/// `[CustomIdle]`: when you go idle.
#[derive(Deserialize, PartialEq)]
#[serde(default)]
struct CustomIdleSettings {
    /// Minutes without using the PC; 0 for never.
    idle_timeout: u32,
    /// Stay idle on coming back until you say otherwise.
    remain_in_idle: bool,
}

impl Default for CustomIdleSettings {
    fn default() -> Self {
        CustomIdleSettings {
            idle_timeout: 10,
            remain_in_idle: true,
        }
    }
}

/// `[TextReplace] rules = [{ find = "{{shrug}}", replace = "¯\\_(ツ)_/¯" }]`.
#[derive(Deserialize, Default, PartialEq)]
struct TextReplaceSettings {
    #[serde(default)]
    rules: Vec<Replacement>,
}

/// One TextReplace rule: every `find` in a message you send becomes `replace`.
#[derive(Deserialize, Default, PartialEq)]
pub struct Replacement {
    pub find: String,
    pub replace: String,
}

impl Config {
    /// A plugin runs unless the config lists it as `false`, so a missing file
    /// (or a plugin nobody listed) runs everything but the opt-in ones
    /// ([`ferrocord_core::OPT_IN`]).
    pub fn enabled(&self, name: &str) -> bool {
        ferrocord_core::plugin_enabled(name, self.plugins.get(name).copied())
    }

    /// Whether a plugin runs in a server, which may have a switch of its own
    /// for it. `None`: a DM, or not about a server at all.
    pub fn enabled_in(&self, name: &str, server: Option<&str>) -> bool {
        let own = server.and_then(|id| self.servers.get(id)?.get(name).copied());
        ferrocord_core::plugin_enabled_in(name, self.plugins.get(name).copied(), own)
    }

    /// Whether any server has settings of its own.
    pub fn has_servers(&self) -> bool {
        !self.servers.is_empty()
    }

    /// Whether it's quiet hours at `minute` of the day. From the first time up
    /// to the second, past midnight if that's earlier; never if they're the
    /// same or one can't be read.
    pub fn quiet_at(&self, minute: u16) -> bool {
        let time = ferrocord_core::parse_time;
        let quiet = &self.quiet_hours;
        let (true, Some(from), Some(to)) = (quiet.enabled, time(&quiet.from), time(&quiet.to))
        else {
            return false;
        };
        if from <= to {
            (from..to).contains(&minute)
        } else {
            minute >= from || minute < to
        }
    }

    /// Says so if a time in `[quiet_hours]` can't be read. Not an error: that
    /// would throw out the rest of the config with it.
    fn check_quiet_hours(&self) {
        for time in [&self.quiet_hours.from, &self.quiet_hours.to] {
            if ferrocord_core::parse_time(time).is_none() {
                tracing::warn!("[quiet_hours]: {time:?} isn't a time like 22:00; ignoring them");
            }
        }
    }

    /// Whether the config lists the plugin as `true`: the installer's preselection,
    /// so a fresh install starts with no plugins ticked.
    pub fn chosen(&self, name: &str) -> bool {
        self.plugins.get(name) == Some(&true)
    }

    /// Words KeywordLogger watches for (matched case-insensitively).
    pub fn keywords(&self) -> &[String] {
        &self.keyword_logger.keywords
    }

    /// TextReplace's rules, applied in order.
    pub fn replacements(&self) -> &[Replacement] {
        &self.text_replace.rules
    }

    /// How long the PC goes unused before CustomIdle makes you idle; `None`
    /// for never.
    pub fn idle_timeout(&self) -> Option<Duration> {
        let minutes = self.custom_idle.idle_timeout;
        (minutes > 0).then(|| Duration::from_secs(u64::from(minutes) * 60))
    }

    /// Whether CustomIdle keeps you idle until you say otherwise.
    pub fn remain_in_idle(&self) -> bool {
        self.custom_idle.remain_in_idle
    }

    /// Channels chosen at install (`None` before the first interactive install).
    pub fn channels(&self) -> Option<&[String]> {
        self.install.channels.as_deref()
    }

    /// Whether to look for a new version once a day; `None` if never asked,
    /// which means no.
    pub fn check_updates(&self) -> Option<bool> {
        self.update.check
    }

    /// Whether to load the overlay: on unless `[ui] enabled = false`.
    pub fn ui_enabled(&self) -> bool {
        self.ui.enabled
    }
}

/// The installer's answers, written into `config.toml`.
pub struct Choices<'a> {
    pub channels: &'a [String],
    pub plugins: &'a [(&'a str, bool)],
    pub keywords: Option<&'a [String]>,
    pub check_updates: bool,
}

/// Merge `choices` into the config file, keeping every other key. A malformed
/// file is an error rather than overwritten. The running proxy picks the
/// change up through `watch`.
/// shortcut: rewriting drops comments in config.toml; switch to `toml_edit` if
/// people start keeping hand-written notes there.
pub fn save(path: &Path, choices: &Choices) -> anyhow::Result<()> {
    let mut doc: toml::Table = match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e.into()),
    };
    let plugins = table(&mut doc, "plugins");
    for (name, on) in choices.plugins {
        plugins.insert((*name).to_owned(), (*on).into());
    }
    table(&mut doc, "install").insert("channels".into(), choices.channels.to_vec().into());
    if let Some(words) = choices.keywords {
        table(&mut doc, "KeywordLogger").insert("keywords".into(), words.to_vec().into());
    }
    table(&mut doc, "update").insert("check".into(), choices.check_updates.into());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Write then rename, so `watch` never reads a half-written (or empty, which
    // parses as "all defaults") file.
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, toml::to_string(&doc)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

/// `doc[name]` as a table, replacing anything else found there.
fn table<'a>(doc: &'a mut toml::Table, name: &str) -> &'a mut toml::Table {
    if !matches!(doc.get(name), Some(toml::Value::Table(_))) {
        doc.insert(name.to_owned(), toml::Table::new().into());
    }
    match doc.get_mut(name) {
        Some(toml::Value::Table(t)) => t,
        _ => unreachable!("inserted a table just above"),
    }
}

/// Read the config, or defaults if it's missing. A malformed file is an error.
fn read(path: &Path) -> anyhow::Result<Config> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(toml::from_str(&text)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e.into()),
    }
}

/// Load once at startup, warning (not failing) on a bad file.
pub fn load(path: &Path) -> Config {
    let config = read(path).unwrap_or_else(|e| {
        tracing::warn!(
            "config {}: {e}; using defaults (all plugins and the overlay on)",
            path.display()
        );
        Config::default()
    });
    config.check_quiet_hours();
    config
}

/// Poll the file every 2s and swap `shared` when it changes. A bad edit keeps
/// the last good config, so a typo can't silently disable protection.
pub fn watch(path: PathBuf, shared: Arc<RwLock<Config>>) {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(2));
        loop {
            timer.tick().await;
            let next = match read(&path) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("config reload {}: {e}; keeping current", path.display());
                    continue;
                }
            };
            if *shared.read() != next {
                next.check_quiet_hours();
                *shared.write() = next;
                tracing::info!("config reloaded from {}", path.display());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_false_is_off_absent_is_on() {
        let cfg: Config = toml::from_str("[plugins]\nSilentTyping = false\n").unwrap();
        assert!(!cfg.enabled("SilentTyping")); // listed false → off
        assert!(cfg.enabled("NoTrack")); // absent → on
        // The installer ticks only plugins listed true.
        let cfg: Config =
            toml::from_str("[plugins]\nNoTrack = true\nSilentTyping = false\n").unwrap();
        assert!(cfg.chosen("NoTrack"));
        assert!(!cfg.chosen("SilentTyping") && !cfg.chosen("ClearURLs"));
    }

    #[test]
    fn reads_keyword_settings_table() {
        let cfg: Config =
            toml::from_str("[plugins]\nNoTrack = true\n\n[KeywordLogger]\nkeywords = [\"rust\"]\n")
                .unwrap();
        assert_eq!(cfg.keywords(), ["rust"]);
        assert!(Config::default().keywords().is_empty());
    }

    #[test]
    fn save_merges_choices_and_keeps_other_keys() {
        let path = std::env::temp_dir().join(format!("ferrocord-cfg-{}.toml", std::process::id()));
        std::fs::write(
            &path,
            "[plugins]\nNoTrack = false\nOther = true\n\n[custom]\nx = 1\n",
        )
        .unwrap();
        let channels = vec!["canary".to_owned()];
        let words = vec!["rust".to_owned()];
        save(
            &path,
            &Choices {
                channels: &channels,
                plugins: &[("NoTrack", true), ("SilentTyping", false)],
                keywords: Some(&words),
                check_updates: true,
            },
        )
        .unwrap();

        let cfg = read(&path).unwrap();
        assert!(cfg.enabled("NoTrack") && !cfg.enabled("SilentTyping") && cfg.enabled("Other"));
        assert_eq!(cfg.channels(), Some(&channels[..]));
        assert_eq!(cfg.keywords(), ["rust"]);
        assert_eq!(cfg.check_updates(), Some(true));
        let raw: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["custom"]["x"].as_integer(), Some(1)); // untouched

        std::fs::write(&path, "not [valid").unwrap();
        assert!(
            save(
                &path,
                &Choices {
                    channels: &channels,
                    plugins: &[],
                    keywords: None,
                    check_updates: false,
                }
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not [valid"); // not clobbered
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn empty_config_runs_everything() {
        assert!(Config::default().enabled("anything"));
        assert!(Config::default().ui_enabled());
    }

    #[test]
    fn updates_are_checked_only_if_the_config_says_so() {
        let check = |text: &str| toml::from_str::<Config>(text).unwrap().check_updates();
        assert_eq!(check(""), None); // upgraded from before the question existed
        assert_eq!(check("[update]\ncheck = false\n"), Some(false));
        assert_eq!(check("[update]\ncheck = true\n"), Some(true));
    }

    #[test]
    fn overlay_is_on_unless_turned_off() {
        let on = |text: &str| toml::from_str::<Config>(text).unwrap().ui_enabled();
        assert!(on(""));
        // The overlay's menu writes its own switches without `enabled`.
        assert!(on("[ui]\nmember_counts = false\n"));
        assert!(!on("[ui]\nenabled = false\n"));
    }

    #[test]
    fn servers_override_the_plugin_switches() {
        let cfg: Config = toml::from_str(
            "[plugins]\nSilentTyping = false\n[servers.5]\nSilentTyping = true\nNoTrack = false\n",
        )
        .unwrap();
        assert!(cfg.enabled_in("SilentTyping", Some("5")));
        assert!(!cfg.enabled_in("SilentTyping", Some("6")));
        assert!(!cfg.enabled_in("SilentTyping", None));
        assert!(cfg.enabled_in("NoTrack", Some("5"))); // not one for servers
    }

    #[test]
    fn quiet_hours_can_go_past_midnight() {
        let quiet = |text: &str, hour: u16| {
            let text = format!("[quiet_hours]\n{text}\n");
            toml::from_str::<Config>(&text).unwrap().quiet_at(hour * 60)
        };
        assert!(!quiet("", 23)); // off unless turned on
        let night = "enabled = true"; // 22:00 to 08:00
        assert!(quiet(night, 22) && quiet(night, 0) && quiet(night, 7));
        assert!(!quiet(night, 8) && !quiet(night, 21));
        let day = "enabled = true\nfrom = \"9:00\"\nto = \"17:00\"";
        assert!(quiet(day, 9) && quiet(day, 16) && !quiet(day, 17) && !quiet(day, 8));
        assert!(!quiet("enabled = true\nfrom = \"8:00\"\nto = \"8:00\"", 8));
        assert!(!quiet("enabled = true\nfrom = \"late\"", 23));
    }

    #[test]
    fn opt_in_plugins_wait_to_be_listed() {
        assert!(!Config::default().enabled("AlwaysTrust"));
        let cfg: Config = toml::from_str("[plugins]\nAlwaysTrust = true\n").unwrap();
        assert!(cfg.enabled("AlwaysTrust"));
    }

    #[test]
    fn idle_settings_default_to_discords_ten_minutes() {
        let ten = Some(Duration::from_secs(600));
        assert_eq!(Config::default().idle_timeout(), ten);
        assert!(Config::default().remain_in_idle());
        let cfg: Config = toml::from_str("[CustomIdle]\nremain_in_idle = false\n").unwrap();
        assert_eq!((cfg.idle_timeout(), cfg.remain_in_idle()), (ten, false));
        let cfg: Config = toml::from_str("[CustomIdle]\nidle_timeout = 0\n").unwrap();
        assert_eq!(cfg.idle_timeout(), None);
    }
}
