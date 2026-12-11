use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;

/// Hosts we care about. For now everything is tunnelled untouched; milestone 2
/// will intercept TLS only for these, so the allowlist already lives here.
const DISCORD_SUFFIXES: &[&str] = &[
    "discord.com",
    "discord.gg",
    "discordapp.com",
    "discordapp.net",
    "discord.media",
];

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .init();

    let listener = TcpListener::bind("127.0.0.1:8080").await?;
    tracing::info!("ferrocord listening on 127.0.0.1:8080 (Ctrl+C to stop)");

    tokio::select! {
        r = accept_loop(&listener) => r?,
        // shortcut: Ctrl+C stops accepting and exits, cutting in-flight tunnels;
        // add graceful drain if abrupt disconnects become a problem.
        _ = tokio::signal::ctrl_c() => tracing::info!("shutting down"),
    }
    Ok(())
}

async fn accept_loop(listener: &TcpListener) -> anyhow::Result<()> {
    loop {
        let (client, _) = listener.accept().await?;
        tokio::spawn(async move {
            if let Err(e) = handle(client).await {
                tracing::warn!("connection error: {e}");
            }
        });
    }
}

async fn handle(mut client: TcpStream) -> anyhow::Result<()> {
    let (header, leftover) = read_connect_header(&mut client).await?;
    let target = parse_connect_target(&header)
        .ok_or_else(|| anyhow::anyhow!("not a CONNECT request"))?
        .to_string();

    if is_discord_host(&target) {
        tracing::info!("tunnel → {target} (discord)");
    } else {
        tracing::debug!("tunnel → {target} (passthrough)");
    }

    let mut upstream = TcpStream::connect(&target).await?;
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    // Any bytes read past the header belong to the upstream (normally none: the
    // client waits for our 200 before sending TLS data).
    if !leftover.is_empty() {
        upstream.write_all(&leftover).await?;
    }

    // Blindly shuttle bytes both ways (TLS stays encrypted until milestone 2).
    copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}

/// Read until the end of the HTTP header (`\r\n\r\n`). Returns the header text
/// and any bytes that arrived after it.
async fn read_connect_header(client: &mut TcpStream) -> anyhow::Result<(String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let header = String::from_utf8_lossy(&buf[..pos]).into_owned();
            let leftover = buf[pos + 4..].to_vec();
            return Ok((header, leftover));
        }
        if buf.len() > 16 * 1024 {
            anyhow::bail!("CONNECT header too large");
        }
        let n = client.read(&mut tmp).await?;
        if n == 0 {
            anyhow::bail!("connection closed before CONNECT header completed");
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// Extract `host:port` from a `CONNECT host:port HTTP/1.1` request line.
fn parse_connect_target(header: &str) -> Option<&str> {
    header
        .lines()
        .next()?
        .strip_prefix("CONNECT ")?
        .split_whitespace()
        .next()
}

/// True if the tunnel target is one of Discord's hosts.
fn is_discord_host(target: &str) -> bool {
    let host = target.rsplit_once(':').map_or(target, |(h, _)| h);
    DISCORD_SUFFIXES
        .iter()
        .any(|s| host == *s || host.ends_with(&format!(".{s}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_target_and_ignores_rest() {
        let header = "CONNECT discord.com:443 HTTP/1.1\r\nHost: discord.com:443";
        assert_eq!(parse_connect_target(header), Some("discord.com:443"));
        assert_eq!(parse_connect_target("GET / HTTP/1.1"), None);
    }

    #[test]
    fn matches_discord_hosts_only() {
        assert!(is_discord_host("discord.com:443"));
        assert!(is_discord_host("gateway.discord.gg:443"));
        assert!(is_discord_host("cdn.discordapp.net:443"));
        assert!(!is_discord_host("evil-discord.com:443"));
        assert!(!is_discord_host("example.com:443"));
    }
}
