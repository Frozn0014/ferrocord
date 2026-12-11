mod trust;

use std::sync::Arc;

use anyhow::Context;
use ferrocord_core::DISCORD_DOMAINS;
use ferrocord_core::ca::{CertAuthority, Leaf, default_ca_dir};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName,
};
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;

/// Shared across every connection: the signing CA, the crypto provider, and the
/// upstream TLS config.
struct Shared {
    ca: CertAuthority,
    provider: Arc<CryptoProvider>,
    upstream: Arc<ClientConfig>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .init();

    match std::env::args().nth(1).as_deref() {
        None => run_proxy().await,
        Some("trust") => cmd_trust(),
        Some("untrust") => cmd_untrust(),
        Some("help" | "-h" | "--help") => {
            print_usage();
            Ok(())
        }
        Some(other) => {
            eprintln!("unknown command: {other}\n");
            print_usage();
            std::process::exit(2);
        }
    }
}

fn print_usage() {
    eprintln!(
        "ferrocord — local HTTPS proxy for Discord\n\n\
         USAGE:\n  \
         ferrocord            run the proxy on 127.0.0.1:8080\n  \
         ferrocord trust      install the local CA into your trust store\n  \
         ferrocord untrust    remove the local CA from your trust store"
    );
}

/// Ensure the CA exists, then install its cert into the OS trust store.
fn cmd_trust() -> anyhow::Result<()> {
    let dir = default_ca_dir()?;
    CertAuthority::load_or_create(&dir)?;
    let cert = dir.join("ca-cert.pem");
    trust::install(&cert)?;
    tracing::info!("installed the Ferrocord CA ({})", cert.display());
    Ok(())
}

fn cmd_untrust() -> anyhow::Result<()> {
    trust::uninstall()?;
    tracing::info!("removed the Ferrocord CA from the trust store");
    Ok(())
}

async fn run_proxy() -> anyhow::Result<()> {
    // ring is the crypto provider (matches rcgen). shortcut: ring has no
    // post-quantum key exchange (hence the deprecation); fine for a local proxy.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let ca = CertAuthority::load_or_create(&default_ca_dir()?)?;
    let upstream = Arc::new(upstream_config(provider.clone())?);
    let shared = Arc::new(Shared {
        ca,
        provider,
        upstream,
    });

    let listener = TcpListener::bind("127.0.0.1:8080").await?;
    tracing::info!("ferrocord listening on 127.0.0.1:8080 (Ctrl+C to stop)");

    tokio::select! {
        r = accept_loop(&listener, &shared) => r?,
        // shortcut: Ctrl+C stops accepting and exits, cutting in-flight tunnels;
        // add graceful drain if abrupt disconnects become a problem.
        _ = tokio::signal::ctrl_c() => tracing::info!("shutting down"),
    }
    Ok(())
}

async fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) -> anyhow::Result<()> {
    loop {
        let (client, _) = listener.accept().await?;
        let shared = shared.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(client, shared).await {
                tracing::warn!("connection error: {e}");
            }
        });
    }
}

async fn handle(mut client: TcpStream, shared: Arc<Shared>) -> anyhow::Result<()> {
    let (header, leftover) = read_connect_header(&mut client).await?;
    let target = parse_connect_target(&header)
        .ok_or_else(|| anyhow::anyhow!("not a CONNECT request"))?
        .to_string();

    if is_discord_host(&target) {
        tracing::info!("intercept → {target}");
        intercept(client, &target, leftover, &shared).await
    } else {
        tracing::debug!("passthrough → {target}");
        passthrough(client, &target, leftover).await
    }
}

/// Raw CONNECT tunnel: shuttle encrypted bytes untouched (non-Discord hosts).
async fn passthrough(mut client: TcpStream, target: &str, leftover: Vec<u8>) -> anyhow::Result<()> {
    let mut upstream = TcpStream::connect(target).await?;
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    // Any bytes read past the header belong upstream (normally none: the client
    // waits for our 200 before sending data).
    if !leftover.is_empty() {
        upstream.write_all(&leftover).await?;
    }
    copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}

/// Man-in-the-middle a Discord TLS connection: terminate the client's TLS with a
/// minted leaf, open our own verified TLS to Discord, and shuttle the decrypted
/// bytes between them. Milestone 3 will parse the plaintext flowing through.
async fn intercept(
    mut client: TcpStream,
    target: &str,
    leftover: Vec<u8>,
    shared: &Shared,
) -> anyhow::Result<()> {
    // shortcut: CONNECT clients wait for our 200 before the ClientHello, so
    // nothing is buffered yet. If some client ever sends early, those bytes
    // would be lost to the TLS acceptor, so fail closed; add a replaying reader
    // if this ever trips.
    if !leftover.is_empty() {
        anyhow::bail!("unexpected {} bytes before TLS ClientHello", leftover.len());
    }
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;

    let host = host_of(target);
    let leaf = shared.ca.leaf_for(host)?;
    let acceptor = TlsAcceptor::from(Arc::new(server_config(shared.provider.clone(), &leaf)?));
    let mut tls_client = acceptor.accept(client).await?;

    let upstream_tcp = TcpStream::connect(target).await?;
    let sni = ServerName::try_from(host.to_string()).context("invalid SNI host")?;
    let connector = TlsConnector::from(shared.upstream.clone());
    let mut tls_upstream = connector.connect(sni, upstream_tcp).await?;

    copy_bidirectional(&mut tls_client, &mut tls_upstream).await?;
    Ok(())
}

/// TLS client config for the real Discord servers, trusting the Mozilla roots.
fn upstream_config(provider: Arc<CryptoProvider>) -> anyhow::Result<ClientConfig> {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// Per-connection TLS server config presenting the minted leaf to the client.
/// shortcut: rebuilds the ServerConfig each connection; cache one per host if
/// handshakes ever show up on a profile.
fn server_config(provider: Arc<CryptoProvider>, leaf: &Leaf) -> anyhow::Result<ServerConfig> {
    let certs = vec![CertificateDer::from(leaf.cert_der.clone())];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf.key_der.clone()));
    Ok(ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?)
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

/// `host:port` → `host`.
fn host_of(target: &str) -> &str {
    target.rsplit_once(':').map_or(target, |(h, _)| h)
}

/// True if the tunnel target is one of Discord's hosts.
fn is_discord_host(target: &str) -> bool {
    let host = host_of(target);
    DISCORD_DOMAINS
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
