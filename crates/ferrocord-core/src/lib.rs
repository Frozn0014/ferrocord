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
    (
        "AlwaysTrust",
        "skip the warnings for untrusted links and risky downloads (needs the overlay)",
    ),
    (
        "CallTimer",
        "show how long you've been in a call (needs the overlay)",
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
        "CustomIdle",
        "choose when you go idle ([CustomIdle] idle_timeout)",
    ),
    (
        "DontRoundMyTimestamps",
        "round relative times down: 7.6 years ago is 7, not 8",
    ),
    (
        "GifPaste",
        "picking a GIF puts its link in the message box (needs the overlay)",
    ),
    ("iLoveSpam", "don't hide messages from likely spammers"),
    (
        "MentionAvatars",
        "show avatars and role icons in mentions (needs the overlay)",
    ),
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
