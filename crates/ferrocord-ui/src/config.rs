//! The proxy's plugin switches, read from and written to its `config.toml`.
//!
//! The proxy polls that file every two seconds and applies `[plugins]` on the
//! spot, so writing it is enough to turn a plugin on or off while Discord
//! runs, and it works whether or not the proxy link is up. Plain file handling
//! with no Windows calls, so it's tested on any platform.
//!
//! The theme (`theme`, `recolor`) lives in the same file under `[ui.theme]`;
//! [`update`] is the one way either writes it.

// Only the overlay's panel uses this; the tests use it everywhere.
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// Where the proxy keeps its config, without moving any of its files.
/// `FERROCORD_UI_CONFIG` points somewhere else, for trying the panel in the
/// testbed without touching the real file.
pub fn default_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("FERROCORD_UI_CONFIG") {
        return Some(path.into());
    }
    ferrocord_core::ca::current_ca_dir()
        .ok()
        .map(|dir| dir.join("config.toml"))
}

/// The switches as last read from the file.
pub struct Switches {
    path: PathBuf,
    /// Plugins the file lists, with their setting. A plugin it doesn't list
    /// is on.
    listed: toml::Table,
    /// What each server's `[servers.<id>]` lists, before `listed`.
    servers: toml::Table,
    /// The settings the menu edits, as it shows them: changes are written by
    /// [`Switches::commit`].
    pub settings: Settings,
    /// The settings as the file has them.
    saved: Settings,
    /// The file's modification time when it was read; `None` if missing.
    modified: Option<SystemTime>,
    /// Why the last read or write failed, for the panel to show.
    pub error: Option<String>,
}

impl Switches {
    pub fn load(path: PathBuf) -> Self {
        let mut switches = Switches {
            path,
            listed: toml::Table::new(),
            servers: toml::Table::new(),
            settings: Settings::default(),
            saved: Settings::default(),
            modified: None,
            error: None,
        };
        switches.reload();
        switches
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the proxy runs `name`: on unless the file says `false`, or for the
    /// opt-in ones off unless it says `true`, as the proxy reads it.
    pub fn enabled(&self, name: &str) -> bool {
        ferrocord_core::plugin_enabled(name, self.listed.get(name).and_then(toml::Value::as_bool))
    }

    /// Whether the proxy runs `name` in a server; `None` for outside one.
    pub fn enabled_in(&self, name: &str, server: Option<&str>) -> bool {
        ferrocord_core::plugin_enabled_in(
            name,
            self.listed.get(name).and_then(toml::Value::as_bool),
            server.and_then(|id| self.own(name, id)),
        )
    }

    /// Whether the proxy runs `name` anywhere: everywhere, or in some server.
    pub fn enabled_somewhere(&self, name: &str) -> bool {
        self.enabled(name) || on_in_a_server(&self.servers, name)
    }

    /// A server's own switch for `name`, if it has one.
    pub fn own(&self, name: &str, server: &str) -> Option<bool> {
        self.servers.get(server)?.get(name)?.as_bool()
    }

    /// Gives a server its own switch for `name`, or (`None`) takes it away.
    pub fn set_in(&mut self, name: &str, server: &str, on: Option<bool>) {
        let result = update(&self.path, |doc| {
            let servers = table(doc, "servers");
            match on {
                Some(on) => {
                    table(servers, server).insert(name.to_owned(), on.into());
                }
                None => {
                    let own = table(servers, server);
                    own.remove(name);
                    if own.is_empty() {
                        servers.remove(server);
                    }
                }
            }
            if servers.is_empty() {
                doc.remove("servers");
            }
        });
        match result {
            Ok(()) => {
                forget_features();
                self.reload();
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Writes the settings changed in the menu. For when nobody is typing in
    /// one: the proxy acts on what's written, and half a keyword matches too
    /// much. A value that makes no sense goes back to what it was.
    pub fn commit(&mut self) {
        if self.settings == self.saved {
            return;
        }
        let new = self.settings.tidied(&self.saved);
        if new == self.saved {
            self.settings = new;
            return;
        }
        match update(&self.path, |doc| new.write(&self.saved, doc)) {
            Ok(()) => {
                self.settings.clone_from(&new);
                self.saved = new;
                self.reload();
            }
            Err(e) => {
                self.settings.clone_from(&self.saved);
                self.error = Some(e);
            }
        }
    }

    /// Reads the file again if it changed since the last read, so an edit
    /// made elsewhere shows up. Waits while a setting is being edited.
    pub fn refresh(&mut self) {
        if self.settings == self.saved && modified(&self.path) != self.modified {
            self.reload();
        }
    }

    fn reload(&mut self) {
        self.modified = modified(&self.path);
        match read(&self.path) {
            Ok(doc) => {
                let section = |name: &str| match doc.get(name) {
                    Some(toml::Value::Table(t)) => t.clone(),
                    _ => toml::Table::new(),
                };
                self.listed = section("plugins");
                self.servers = section("servers");
                let settings = Settings::from_doc(&doc);
                // An edit under way stays.
                if self.settings == self.saved {
                    self.settings.clone_from(&settings);
                    self.saved = settings;
                }
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Turns `name` on or off by rewriting the file, keeping everything else
    /// in it. A file that doesn't parse is left alone.
    pub fn set(&mut self, name: &str, on: bool) {
        match set_plugin(&self.path, name, on) {
            Ok(()) => {
                self.listed.insert(name.to_owned(), on.into());
                forget_features();
                self.modified = modified(&self.path);
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }
}

/// Whether one of the `servers` tables turns `name` on.
fn on_in_a_server(servers: &toml::Table, name: &str) -> bool {
    ferrocord_core::PER_SERVER.contains(&name)
        && servers
            .values()
            .any(|own| own.get(name).and_then(toml::Value::as_bool) == Some(true))
}

/// The settings with fields in the menu, as its text fields hold them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// `[KeywordLogger] keywords`
    pub keywords: Vec<String>,
    /// `[TextReplace] rules`: what to find and what to put there.
    pub rules: Vec<(String, String)>,
    /// `[CustomIdle] idle_timeout`, in minutes.
    pub idle_timeout: String,
    /// `[CustomIdle] remain_in_idle`
    pub remain_in_idle: bool,
    /// `[quiet_hours]`
    pub quiet: bool,
    pub quiet_from: String,
    pub quiet_to: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings::from_doc(&toml::Table::new())
    }
}

impl Settings {
    fn from_doc(doc: &toml::Table) -> Self {
        let said = |table: &str, key: &str| doc.get(table).and_then(|t| t.get(key));
        let list = |table: &str, key: &str| {
            said(table, key)
                .and_then(toml::Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let time = |key: &str, default: &str| {
            said("quiet_hours", key)
                .and_then(toml::Value::as_str)
                // One that can't be read is shown as it is, in red: the proxy
                // has no quiet hours then.
                .map_or_else(
                    || default.to_owned(),
                    |time| tidy_time(time).unwrap_or_else(|| time.to_owned()),
                )
        };
        Settings {
            keywords: list("KeywordLogger", "keywords")
                .iter()
                .filter_map(|word| Some(word.as_str()?.to_owned()))
                .collect(),
            rules: list("TextReplace", "rules")
                .iter()
                .filter_map(|rule| {
                    let part = |key: &str| Some(rule.get(key)?.as_str()?.to_owned());
                    Some((part("find")?, part("replace")?))
                })
                .collect(),
            idle_timeout: said("CustomIdle", "idle_timeout")
                .and_then(toml::Value::as_integer)
                .and_then(|minutes| u32::try_from(minutes).ok())
                .unwrap_or(10)
                .to_string(),
            remain_in_idle: said("CustomIdle", "remain_in_idle").and_then(toml::Value::as_bool)
                != Some(false),
            quiet: said("quiet_hours", "enabled").and_then(toml::Value::as_bool) == Some(true),
            quiet_from: time("from", ferrocord_core::QUIET_FROM),
            quiet_to: time("to", ferrocord_core::QUIET_TO),
        }
    }

    /// The settings as they're worth writing: values that make no sense as in
    /// `saved`, and nothing blank or double in the lists.
    fn tidied(&self, saved: &Settings) -> Settings {
        let mut keywords: Vec<String> = Vec::new();
        for word in self.keywords.iter().map(|word| word.trim()) {
            let known = |k: &String| k.to_lowercase() == word.to_lowercase();
            if !word.is_empty() && !keywords.iter().any(known) {
                keywords.push(word.to_owned());
            }
        }
        let time = |new: &str, old: &String| tidy_time(new).unwrap_or_else(|| old.clone());
        Settings {
            keywords,
            // Spaces count here. A rule goes only by its button, so one left
            // with nothing to find gets that back.
            rules: self
                .rules
                .iter()
                .enumerate()
                .map(|(i, (find, replace))| match saved.rules.get(i) {
                    Some((old, _)) if find.is_empty() => (old.clone(), replace.clone()),
                    _ => (find.clone(), replace.clone()),
                })
                .filter(|(find, _)| !find.is_empty())
                .collect(),
            idle_timeout: idle_minutes(&self.idle_timeout)
                .map_or_else(|| saved.idle_timeout.clone(), |minutes| minutes.to_string()),
            remain_in_idle: self.remain_in_idle,
            quiet: self.quiet,
            quiet_from: time(&self.quiet_from, &saved.quiet_from),
            quiet_to: time(&self.quiet_to, &saved.quiet_to),
        }
    }

    /// Puts what differs from `saved` into the file's table.
    fn write(&self, saved: &Settings, doc: &mut toml::Table) {
        if self.keywords != saved.keywords {
            table(doc, "KeywordLogger").insert("keywords".into(), self.keywords.clone().into());
        }
        if self.rules != saved.rules {
            let rule = |(find, replace): &(String, String)| {
                let mut rule = toml::Table::new();
                rule.insert("find".into(), find.clone().into());
                rule.insert("replace".into(), replace.clone().into());
                toml::Value::Table(rule)
            };
            let rules: Vec<toml::Value> = self.rules.iter().map(rule).collect();
            table(doc, "TextReplace").insert("rules".into(), rules.into());
        }
        if self.idle_timeout != saved.idle_timeout
            && let Some(minutes) = idle_minutes(&self.idle_timeout)
        {
            table(doc, "CustomIdle").insert("idle_timeout".into(), i64::from(minutes).into());
        }
        if self.remain_in_idle != saved.remain_in_idle {
            table(doc, "CustomIdle").insert("remain_in_idle".into(), self.remain_in_idle.into());
        }
        let quiet = |s: &Settings| (s.quiet, s.quiet_from.clone(), s.quiet_to.clone());
        if quiet(self) != quiet(saved) {
            let hours = table(doc, "quiet_hours");
            hours.insert("enabled".into(), self.quiet.into());
            hours.insert("from".into(), self.quiet_from.clone().into());
            hours.insert("to".into(), self.quiet_to.clone().into());
        }
    }
}

/// `[CustomIdle] idle_timeout` as typed: whole minutes, 0 for never.
pub fn idle_minutes(text: &str) -> Option<u32> {
    text.trim().parse().ok()
}

/// A time of day as typed, written like `08:00`.
fn tidy_time(text: &str) -> Option<String> {
    let minutes = ferrocord_core::parse_time(text)?;
    Some(format!("{:02}:{:02}", minutes / 60, minutes % 60))
}

/// Which of the overlay's features show: those that belong to a plugin only
/// while it's on, the rest by their own switch under `[ui]`. Anything the
/// file doesn't say is on, as with plugins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Features {
    pub message_logger: bool,
    pub revive_deleted: bool,
    pub edit_history: bool,
    pub keyword_logger: bool,
    /// `[ui] member_counts`: the counts above the member list.
    pub member_counts: bool,
    /// `[ui] typing_button`: the SilentTyping switch in the message box.
    pub typing_button: bool,
    /// AlwaysTrust, for links and for downloads.
    pub trust_links: bool,
    pub trust_files: bool,
    pub call_timer: bool,
    /// `[CallTimer] format = "human"`: `1h 2m 3s` rather than `01:02:03`.
    pub call_time_human: bool,
    pub character_counter: bool,
    /// `[CharacterCounter] color_effects`
    pub counter_colors: bool,
    pub copy_emoji: bool,
    /// `[CopyEmojiMarkdown] copy_unicode`: standard emojis too.
    pub copy_unicode: bool,
    pub gif_paste: bool,
    /// `[update] check`: the proxy looks for a new version once a day. Off
    /// unless the file says otherwise.
    pub check_updates: bool,
}

/// The overlay's own switches: `[ui]` key, label and description, in menu
/// order.
pub const UI_SWITCHES: &[(&str, &str, &str)] = &[
    (
        "member_counts",
        "Member counts",
        "online, total and in-voice members above the member list",
    ),
    (
        "typing_button",
        "Typing button",
        "the SilentTyping switch in the message box",
    ),
];

impl Default for Features {
    fn default() -> Self {
        Features::from_doc(&toml::Table::new())
    }
}

impl Features {
    fn from_doc(doc: &toml::Table) -> Self {
        let said = |table: &str, key: &str| doc.get(table).and_then(|t| t.get(key));
        let on =
            |table: &str, key: &str| said(table, key).and_then(toml::Value::as_bool) != Some(false);
        let plugin = |name: &str| {
            let listed = said("plugins", name).and_then(toml::Value::as_bool);
            ferrocord_core::plugin_enabled(name, listed)
        };
        // Off everywhere but in some server is on for the overlay.
        let somewhere = |name: &str| {
            let servers = doc.get("servers").and_then(toml::Value::as_table);
            plugin(name) || servers.is_some_and(|servers| on_in_a_server(servers, name))
        };
        Features {
            message_logger: somewhere("MessageLogger"),
            revive_deleted: plugin("ReviveDeleted"),
            edit_history: plugin("EditHistory"),
            keyword_logger: somewhere("KeywordLogger"),
            member_counts: on("ui", "member_counts"),
            typing_button: on("ui", "typing_button"),
            trust_links: plugin("AlwaysTrust") && on("AlwaysTrust", "domain"),
            trust_files: plugin("AlwaysTrust") && on("AlwaysTrust", "file"),
            call_timer: plugin("CallTimer"),
            call_time_human: said("CallTimer", "format").and_then(toml::Value::as_str)
                == Some("human"),
            character_counter: plugin("CharacterCounter"),
            counter_colors: on("CharacterCounter", "color_effects"),
            copy_emoji: plugin("CopyEmojiMarkdown"),
            copy_unicode: on("CopyEmojiMarkdown", "copy_unicode"),
            gif_paste: plugin("GifPaste"),
            check_updates: said("update", "check").and_then(toml::Value::as_bool) == Some(true),
        }
    }

    /// One of [`UI_SWITCHES`] by its key.
    pub fn ui_switch(&self, key: &str) -> bool {
        match key {
            "member_counts" => self.member_counts,
            "typing_button" => self.typing_button,
            _ => true,
        }
    }

    /// The deleted and edited messages panel.
    pub fn logged_messages(&self) -> bool {
        self.message_logger
    }

    /// The pencils by "(edited)" that open a message's earlier versions.
    /// EditHistory keeps nothing without MessageLogger.
    pub fn edit_pencils(&self) -> bool {
        self.message_logger && self.edit_history
    }

    /// Deleted messages kept on screen: their red text and clear buttons.
    /// ReviveDeleted keeps nothing without MessageLogger.
    pub fn kept_deleted(&self) -> bool {
        self.message_logger && self.revive_deleted
    }
}

/// The file as last read for [`features`]: when it was checked, its
/// modification time then, and what it said.
static FEATURES: Mutex<Option<(std::time::Instant, Option<SystemTime>, Features)>> =
    Mutex::new(None);
/// How often [`features`] looks at the file again: it's asked every frame.
const FEATURES_CHECK: std::time::Duration = std::time::Duration::from_millis(500);

/// Which features show now, reread when the file changes. Everything is on
/// if the file is missing, can't be found or doesn't parse.
pub fn features() -> Features {
    let Some(path) = default_path() else {
        return Features::default();
    };
    let mut cached = FEATURES.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if let Some((checked, _, features)) = *cached
        && now.duration_since(checked) < FEATURES_CHECK
    {
        return features;
    }
    let stamp = modified(&path);
    let features = match *cached {
        Some((_, seen, features)) if seen == stamp => features,
        _ => read(&path)
            .map(|doc| Features::from_doc(&doc))
            .unwrap_or_default(),
    };
    *cached = Some((now, stamp, features));
    features
}

/// Turns one of the overlay's own switches on or off: `[ui] key = on`.
pub fn set_ui_switch(key: &str, on: bool) -> Result<(), String> {
    set_switch("ui", key, on)
}

/// Turns the proxy's daily check for a new version on or off.
pub fn set_check_updates(on: bool) -> Result<(), String> {
    set_switch("update", "check", on)
}

fn set_switch(section: &str, key: &str, on: bool) -> Result<(), String> {
    let path = default_path().ok_or("couldn't find Ferrocord's config folder")?;
    update(&path, |doc| {
        table(doc, section).insert(key.to_owned(), on.into());
    })?;
    forget_features();
    Ok(())
}

/// Makes the next [`features`] read the file, after a write.
pub fn forget_features() {
    *FEATURES.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The whole file as a table; a missing file is an empty one.
pub fn read(path: &Path) -> Result<toml::Table, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The table at `key` in `doc`, made (replacing anything else there) if
/// needed.
pub fn table<'a>(doc: &'a mut toml::Table, key: &str) -> &'a mut toml::Table {
    if !matches!(doc.get(key), Some(toml::Value::Table(_))) {
        doc.insert(key.into(), toml::Table::new().into());
    }
    match doc.get_mut(key) {
        Some(toml::Value::Table(t)) => t,
        _ => unreachable!("a table was put there above"),
    }
}

/// Sets `[plugins] name = on` in the file at `path`, creating it if needed.
fn set_plugin(path: &Path, name: &str, on: bool) -> Result<(), String> {
    update(path, |doc| {
        table(doc, "plugins").insert(name.to_owned(), on.into());
    })
}

/// Serialises every read-modify-write of the file: the panel's plugin
/// switches and the theme saver run on different threads.
static WRITING: Mutex<()> = Mutex::new(());

/// Reads the file at `path`, lets `edit` change it and writes it back,
/// creating it if needed. A file that doesn't parse is left alone.
pub fn update(path: &Path, edit: impl FnOnce(&mut toml::Table)) -> Result<(), String> {
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut doc = read(path)?;
    edit(&mut doc);
    let text = toml::to_string(&doc).map_err(|e| e.to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    // Write then rename, so the proxy never reads a half-written file, which
    // it would take as "every plugin on".
    let tmp = path.with_extension("toml.ui-tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ferrocord-ui-{tag}-{}.toml", std::process::id()))
    }

    #[test]
    fn missing_file_means_everything_on_and_set_creates_it() {
        let path = temp("missing");
        std::fs::remove_file(&path).ok();
        let mut s = Switches::load(path.clone());
        assert!(s.enabled("NoTrack") && s.error.is_none());
        s.set("NoTrack", false);
        assert!(!s.enabled("NoTrack"));
        let doc = read(&path).unwrap();
        assert_eq!(doc["plugins"]["NoTrack"].as_bool(), Some(false));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn set_keeps_other_settings() {
        let path = temp("keep");
        std::fs::write(
            &path,
            "[plugins]\nSilentTyping = false\n\n[KeywordLogger]\nkeywords = [\"rust\"]\n",
        )
        .unwrap();
        let mut s = Switches::load(path.clone());
        assert!(!s.enabled("SilentTyping") && s.enabled("NoTrack"));
        s.set("SilentTyping", true);
        let doc = read(&path).unwrap();
        assert_eq!(doc["plugins"]["SilentTyping"].as_bool(), Some(true));
        assert_eq!(doc["KeywordLogger"]["keywords"][0].as_str(), Some("rust"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn broken_file_is_reported_and_left_alone() {
        let path = temp("broken");
        std::fs::write(&path, "not [valid").unwrap();
        let mut s = Switches::load(path.clone());
        assert!(s.error.is_some());
        s.set("NoTrack", false);
        assert!(s.error.is_some());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not [valid");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn features_follow_their_plugins_and_switches() {
        assert_eq!(
            Features::default(),
            Features {
                message_logger: true,
                revive_deleted: true,
                edit_history: true,
                keyword_logger: true,
                member_counts: true,
                typing_button: true,
                trust_links: false,
                trust_files: false,
                call_timer: true,
                call_time_human: false,
                character_counter: true,
                counter_colors: true,
                copy_emoji: true,
                copy_unicode: true,
                gif_paste: true,
                check_updates: false,
            }
        );
        let doc: toml::Table = toml::from_str(
            "[plugins]\nMessageLogger = false\nKeywordLogger = false\n[ui]\nmember_counts = false\n",
        )
        .unwrap();
        let f = Features::from_doc(&doc);
        assert!(!f.logged_messages() && !f.kept_deleted() && !f.keyword_logger);
        assert!(!f.ui_switch("member_counts") && f.ui_switch("typing_button"));
        let doc: toml::Table = toml::from_str("[plugins]\nReviveDeleted = false\n").unwrap();
        let f = Features::from_doc(&doc);
        assert!(f.logged_messages() && !f.kept_deleted());
        let doc: toml::Table = toml::from_str("[plugins]\nEditHistory = false\n").unwrap();
        let f = Features::from_doc(&doc);
        assert!(f.logged_messages() && !f.edit_pencils() && f.kept_deleted());
    }

    #[test]
    fn settings_are_written_when_committed_and_only_what_changed() {
        let path = temp("settings");
        std::fs::write(
            &path,
            "[CustomIdle]\nidle_timeout = 5\n[TextReplace]\nrules = [{ find = \"a\", replace = \"b\" }]\n",
        )
        .unwrap();
        let mut s = Switches::load(path.clone());
        assert_eq!(s.settings.rules, [("a".to_owned(), "b".to_owned())]);
        assert_eq!(s.settings.idle_timeout, "5");
        s.settings.keywords = vec![" rust ".into(), "Rust".into(), " ".into(), "crab".into()];
        s.settings.rules.push((" x ".into(), String::new()));
        s.settings.rules.push((String::new(), "never".into()));
        s.settings.quiet = true;
        s.settings.quiet_from = "7".into();
        assert!(read(&path).unwrap().get("KeywordLogger").is_none());
        s.commit();
        assert_eq!(s.error, None);
        assert_eq!(s.settings.keywords, ["rust", "crab"]);
        let doc = read(&path).unwrap();
        assert_eq!(Settings::from_doc(&doc), s.settings);
        assert_eq!(doc["TextReplace"]["rules"][1]["find"].as_str(), Some(" x "));
        assert_eq!(s.settings.rules.len(), 2);
        assert_eq!(doc["quiet_hours"]["from"].as_str(), Some("07:00"));
        assert_eq!(doc["quiet_hours"]["to"].as_str(), Some("08:00"));
        assert!(doc["CustomIdle"].get("remain_in_idle").is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn settings_that_make_no_sense_go_back() {
        let path = temp("nonsense");
        std::fs::write(&path, "[CustomIdle]\nidle_timeout = 5\n").unwrap();
        let mut s = Switches::load(path.clone());
        s.settings.idle_timeout = "soon".into();
        s.settings.quiet_to = "25:00".into();
        s.commit();
        assert_eq!(s.settings.idle_timeout, "5");
        assert_eq!(s.settings.quiet_to, "08:00");
        // A rule keeps what it finds; only its button removes it.
        s.settings.rules = vec![("a".into(), "b".into())];
        s.commit();
        s.settings.rules[0] = (String::new(), "c".into());
        s.commit();
        assert_eq!(s.settings.rules, [("a".to_owned(), "c".to_owned())]);
        s.settings.rules.clear();
        s.commit();
        assert!(s.settings.rules.is_empty());
        // A time in the file that can't be read shows as it is.
        let doc = toml::from_str("[quiet_hours]\nenabled = true\nfrom = \"22.00\"\n").unwrap();
        assert_eq!(Settings::from_doc(&doc).quiet_from, "22.00");
        s.settings.idle_timeout = " 0 ".into();
        s.commit();
        let doc = read(&path).unwrap();
        assert_eq!(doc["CustomIdle"]["idle_timeout"].as_integer(), Some(0));
        assert!(doc.get("quiet_hours").is_none());
        // A file that can't be written to keeps the setting as it was.
        std::fs::write(&path, "not [valid").unwrap();
        s.settings.idle_timeout = "9".into();
        s.commit();
        assert_eq!(s.settings.idle_timeout, "0");
        assert!(s.error.is_some());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not [valid");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_server_can_have_its_own_switches() {
        let path = temp("servers");
        std::fs::write(&path, "[plugins]\nMessageLogger = false\n").unwrap();
        let mut s = Switches::load(path.clone());
        s.set_in("SilentTyping", "5", Some(false));
        s.set_in("MessageLogger", "5", Some(true));
        assert!(!s.enabled_in("SilentTyping", Some("5")) && s.enabled("SilentTyping"));
        assert!(s.enabled_in("SilentTyping", Some("6")) && s.enabled_in("SilentTyping", None));
        assert_eq!(s.own("SilentTyping", "5"), Some(false));
        // Logging in one server is enough for the panel to show.
        assert!(s.enabled_somewhere("MessageLogger") && !s.enabled("MessageLogger"));
        assert!(Features::from_doc(&read(&path).unwrap()).logged_messages());
        s.set_in("MessageLogger", "5", None);
        assert!(!s.enabled_somewhere("MessageLogger"));
        s.set_in("SilentTyping", "5", None);
        assert!(s.enabled_in("SilentTyping", Some("5")));
        assert!(read(&path).unwrap().get("servers").is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn trusting_is_opted_into_and_has_its_parts() {
        let doc: toml::Table = toml::from_str(
            "[plugins]\nAlwaysTrust = true\n[AlwaysTrust]\nfile = false\n[CallTimer]\nformat = \"human\"\n",
        )
        .unwrap();
        let f = Features::from_doc(&doc);
        assert!(f.trust_links && !f.trust_files && f.call_time_human);
        let path = temp("opt-in");
        std::fs::write(&path, "").unwrap();
        assert!(!Switches::load(path.clone()).enabled("AlwaysTrust"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn refresh_picks_up_outside_edits() {
        let path = temp("refresh");
        std::fs::write(&path, "[plugins]\nNoTrack = true\n").unwrap();
        let mut s = Switches::load(path.clone());
        assert!(s.enabled("NoTrack"));
        std::fs::write(&path, "[plugins]\nNoTrack = false\n").unwrap();
        // Make sure the modification time moves even on coarse clocks.
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        s.refresh();
        assert!(!s.enabled("NoTrack"));
        std::fs::remove_file(&path).ok();
    }
}
