pub mod ca;
pub mod gateway;
pub mod link;

/// Subject common name of the local CA. Shared so `untrust` can match the cert
/// the CA was issued with.
pub const CA_COMMON_NAME: &str = "Ferrocord Local CA";

/// Discord hosts the proxy intercepts. Also the permitted DNS subtrees in the
/// CA's name constraints: an RFC 5280 dNSName constraint of `discord.com` also
/// covers its subdomains (e.g. `gateway.discord.gg`).
pub const DISCORD_DOMAINS: &[&str] = &[
    "discord.com",
    "discord.gg",
    "discordapp.com",
    "discordapp.net",
    "discord.media",
];

/// Plugins of one kind, listed together under a heading.
pub struct Category {
    pub name: &'static str,
    /// Each plugin's `name()` with a short description, in menu order.
    pub plugins: &'static [(&'static str, &'static str)],
}

impl Category {
    /// The plugins a search finds, in menu order: those with every word of
    /// `query` somewhere in their name, description or category, ignoring
    /// case. A blank query finds them all.
    pub fn search(&self, query: &str) -> Vec<(&'static str, &'static str)> {
        let query = query.to_lowercase();
        self.plugins
            .iter()
            .copied()
            .filter(|(name, description)| {
                let text = format!("{name}\n{description}\n{}", self.name).to_lowercase();
                query.split_whitespace().all(|word| text.contains(word))
            })
            .collect()
    }
}

/// What the installer and the overlay offer, in menu order: every plugin,
/// plus the `ReviveDeleted` and `EditHistory` switches. Keep in step with
/// the proxy's `plugins::all`.
pub const CATALOG: &[Category] = &[
    Category {
        name: "Privacy",
        plugins: &[
            ("NoTrack", "block Discord's analytics and telemetry"),
            ("SilentTyping", "don't show others when you're typing"),
            ("ClearURLs", "strip tracking parameters from links you send"),
        ],
    },
    Category {
        name: "Sending messages",
        plugins: &[
            (
                "NoReplyMention",
                "replies don't ping the person you reply to",
            ),
            (
                "TextReplace",
                "replace text in messages you send ([TextReplace] rules)",
            ),
            (
                "CharacterCounter",
                "count the characters in the message box (needs the overlay)",
            ),
            (
                "CopyEmojiMarkdown",
                "copy emojis as markdown from the emoji picker (needs the overlay)",
            ),
            (
                "GifPaste",
                "picking a GIF puts its link in the message box (needs the overlay)",
            ),
        ],
    },
    Category {
        name: "Deleted & edited messages",
        plugins: &[
            ("MessageLogger", "log deleted and edited messages"),
            (
                "ReviveDeleted",
                "keep deleted messages visible (needs MessageLogger)",
            ),
            (
                "EditHistory",
                "show the old text under edited messages (needs MessageLogger)",
            ),
        ],
    },
    Category {
        name: "Reading messages",
        plugins: &[
            (
                "DontRoundMyTimestamps",
                "round relative times down: 7.6 years ago is 7, not 8",
            ),
            ("iLoveSpam", "don't hide messages from likely spammers"),
            (
                "AlwaysTrust",
                "skip the warnings for untrusted links and risky downloads (needs the overlay)",
            ),
        ],
    },
    Category {
        name: "Less clutter",
        plugins: &[
            ("NoBlockedMessages", "hide messages from people you blocked"),
            ("HideOthersTyping", "don't show when others are typing"),
            (
                "IgnoreActivities",
                "hide what other people are playing or listening to",
            ),
        ],
    },
    Category {
        name: "Alerts",
        plugins: &[
            ("KeywordLogger", "log messages that mention your keywords"),
            (
                "RelationshipNotifier",
                "log when friends remove you or you lose a server",
            ),
            (
                "FriendOnlineNotifier",
                "notify you when a friend comes online",
            ),
        ],
    },
    Category {
        name: "Calls & status",
        plugins: &[
            (
                "CallTimer",
                "show how long you've been in a call (needs the overlay)",
            ),
            (
                "CustomIdle",
                "choose when you go idle ([CustomIdle] idle_timeout)",
            ),
        ],
    },
];

/// Plugins that stay off until the config lists them as `true`, unlike the
/// rest, which run unless listed as `false`. For ones nobody should get just
/// by updating: AlwaysTrust takes a security warning away, and
/// DontRoundMyTimestamps changes text in other people's messages.
pub const OPT_IN: &[&str] = &["AlwaysTrust", "DontRoundMyTimestamps"];

/// Whether a plugin runs, from what the config says about it. Both the proxy
/// and the overlay ask this, so they agree.
pub fn plugin_enabled(name: &str, listed: Option<bool>) -> bool {
    listed.unwrap_or_else(|| !OPT_IN.contains(&name))
}

/// Plugins that can be switched for one server (`[servers.<id>]`), in menu
/// order. The proxy asks about the server only for `on_request`,
/// `on_request_body` and `on_gateway_event`, so a plugin with other hooks
/// needs more than a line here.
pub const PER_SERVER: &[&str] = &[
    "SilentTyping",
    "ClearURLs",
    "NoReplyMention",
    "TextReplace",
    "MessageLogger",
    "HideOthersTyping",
    "KeywordLogger",
];

/// [`plugin_enabled`] in a server, from what the config says about the plugin
/// there and everywhere.
pub fn plugin_enabled_in(name: &str, listed: Option<bool>, in_server: Option<bool>) -> bool {
    let own = in_server.filter(|_| PER_SERVER.contains(&name));
    plugin_enabled(name, own.or(listed))
}

/// Quiet hours for someone who turns them on without saying when.
pub const QUIET_FROM: &str = "22:00";
pub const QUIET_TO: &str = "08:00";

/// A time of day such as `22:00`, `7:30` or `22`, in minutes since midnight.
pub fn parse_time(text: &str) -> Option<u16> {
    let (hours, minutes) = text.trim().split_once(':').unwrap_or((text.trim(), "00"));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if !matches!(hours.len(), 1 | 2) || minutes.len() != 2 || !digits(hours) || !digits(minutes) {
        return None;
    }
    let (hours, minutes): (u16, u16) = (hours.parse().ok()?, minutes.parse().ok()?);
    (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(query: &str) -> Vec<&'static str> {
        CATALOG
            .iter()
            .flat_map(|c| c.search(query))
            .map(|(name, _)| name)
            .collect()
    }

    #[test]
    fn search_looks_at_names_descriptions_and_categories() {
        assert_eq!(found("cleaRURL"), ["ClearURLs"]);
        assert_eq!(found("telemetry"), ["NoTrack"]);
        assert_eq!(found("privacy"), ["NoTrack", "SilentTyping", "ClearURLs"]);
        // Every word has to match, in any order.
        assert_eq!(found(" others  silent "), ["SilentTyping"]);
        assert!(found("silent nonsense").is_empty());
    }

    #[test]
    fn a_server_overrides_only_plugins_that_work_per_server() {
        assert!(!plugin_enabled_in("SilentTyping", Some(true), Some(false)));
        assert!(plugin_enabled_in("SilentTyping", Some(false), Some(true)));
        assert!(!plugin_enabled_in("SilentTyping", Some(false), None));
        assert!(plugin_enabled_in("NoTrack", None, Some(false)));
        let known = found("");
        assert!(PER_SERVER.iter().all(|name| known.contains(name)));
    }

    #[test]
    fn times_of_day_are_read() {
        assert_eq!(parse_time("22:00"), Some(22 * 60));
        assert_eq!(parse_time(" 7:30 "), Some(7 * 60 + 30));
        assert_eq!(parse_time("8"), Some(8 * 60));
        assert_eq!(parse_time("00:00"), Some(0));
        for bad in [
            "", ":", "24:00", "12:60", "7:5", "+7:30", "7pm", "123", "é:00",
        ] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
        assert!(parse_time(QUIET_FROM).is_some() && parse_time(QUIET_TO).is_some());
    }

    #[test]
    fn a_blank_search_finds_each_plugin_once() {
        let mut names = found("  ");
        assert_eq!(
            names.len(),
            CATALOG.iter().map(|c| c.plugins.len()).sum::<usize>()
        );
        let listed = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), listed);
    }
}
