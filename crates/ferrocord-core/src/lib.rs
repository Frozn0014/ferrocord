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
];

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
