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

/// What the installer and the overlay offer, in menu order: each plugin's
/// `name()` with a short description, plus the `ReviveDeleted` and
/// `EditHistory` switches. Keep in step with the proxy's `plugins::all`.
pub const CATALOG: &[(&str, &str)] = &[
    ("NoTrack", "block Discord's analytics and telemetry"),
    ("SilentTyping", "don't show others when you're typing"),
    (
        "NoReplyMention",
        "replies don't ping the person you reply to",
    ),
    ("ClearURLs", "strip tracking parameters from links you send"),
    (
        "TextReplace",
        "replace text in messages you send ([TextReplace] rules)",
    ),
    ("MessageLogger", "log deleted and edited messages"),
    (
        "ReviveDeleted",
        "keep deleted messages visible (needs MessageLogger)",
    ),
    (
        "EditHistory",
        "show the old text under edited messages (needs MessageLogger)",
    ),
    ("NoBlockedMessages", "hide messages from people you blocked"),
    ("HideOthersTyping", "don't show when others are typing"),
    ("KeywordLogger", "log messages that mention your keywords"),
    (
        "RelationshipNotifier",
        "log when friends remove you or you lose a server",
    ),
    (
        "FriendOnlineNotifier",
        "notify you when a friend comes online",
    ),
    (
        "IgnoreActivities",
        "hide what other people are playing or listening to",
    ),
];
