pub mod ca;
pub mod gateway;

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
