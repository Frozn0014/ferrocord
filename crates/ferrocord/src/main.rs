mod config;
mod gateway;
mod launch;
mod plugins;
mod trust;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use ferrocord::{Action, Plugin, first_action};
use ferrocord_core::DISCORD_DOMAINS;
use ferrocord_core::ca::{CertAuthority, Leaf, default_ca_dir};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1::SendRequest;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use parking_lot::RwLock;
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName,
};
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type ProxyBody = BoxBody<Bytes, BoxError>;

/// Where the proxy listens, and the address clients are pointed at.
const LISTEN: &str = "127.0.0.1:8080";

/// Shared across every connection: the signing CA, the crypto provider, the
/// upstream TLS config, and the registered plugins.
struct Shared {
    ca: CertAuthority,
    provider: Arc<CryptoProvider>,
    upstream: Arc<ClientConfig>,
    plugins: Arc<Vec<Box<dyn Plugin>>>,
    config: Arc<RwLock<config::Config>>,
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
        None => run_proxy(None).await,
        Some("launch") => {
            // `launch -- <cmd>` is an explicit client command; a lone
            // `stable`/`canary`/`ptb` picks a channel to auto-detect; bare
            // `launch` takes the first client found.
            let mut rest: Vec<String> = std::env::args().skip(2).collect();
            let channel = match rest.first().map(String::as_str) {
                Some("--") => {
                    rest.remove(0);
                    None
                }
                Some(c @ ("stable" | "canary" | "ptb")) if rest.len() == 1 => {
                    let c = c.to_string();
                    rest.clear();
                    Some(c)
                }
                _ => None,
            };
            let cmd = launch::command(&rest, LISTEN, channel.as_deref())?;
            run_proxy(Some(cmd)).await
        }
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
         ferrocord                 run the proxy on 127.0.0.1:8080\n  \
         ferrocord launch [canary] run the proxy and start Discord through it\n  \
         \x20                      (channel: stable|canary|ptb, or `-- <cmd>`)\n  \
         ferrocord trust           install the local CA into your trust store\n  \
         ferrocord untrust         remove the local CA from your trust store"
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

async fn run_proxy(launch: Option<std::process::Command>) -> anyhow::Result<()> {
    // ring is the crypto provider (matches rcgen). shortcut: ring has no
    // post-quantum key exchange (hence the deprecation); fine for a local proxy.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let ca_dir = default_ca_dir()?;
    let ca = CertAuthority::load_or_create(&ca_dir)?;
    let upstream = Arc::new(upstream_config(provider.clone())?);

    // Live-reloadable on/off switches, keyed by plugin name.
    let cfg_path = config::default_path(&ca_dir);
    tracing::info!("plugin config: {}", cfg_path.display());
    let cfg = Arc::new(RwLock::new(config::load(&cfg_path)));
    // `ReviveDeleted` (default on) keeps deleted messages visible; read once at
    // startup, so changing it needs a restart (plugin on/off is still live).
    let revive = cfg.read().enabled("ReviveDeleted");
    config::watch(cfg_path, cfg.clone());

    let plugins = plugins::all(revive)?;
    tracing::info!(
        "loaded plugins: {}",
        plugins
            .iter()
            .map(|p| p.name())
            .collect::<Vec<_>>()
            .join(", ")
    );

    let shared = Arc::new(Shared {
        ca,
        provider,
        upstream,
        plugins: Arc::new(plugins),
        config: cfg,
    });

    let listener = TcpListener::bind(LISTEN).await?;
    tracing::info!("ferrocord listening on {LISTEN} (Ctrl+C to stop)");

    if let Some(cmd) = launch {
        return serve_with_client(&listener, &shared, cmd).await;
    }

    tokio::select! {
        r = accept_loop(&listener, &shared) => r?,
        // shortcut: Ctrl+C stops accepting and exits, cutting in-flight tunnels;
        // add graceful drain if abrupt disconnects become a problem.
        _ = tokio::signal::ctrl_c() => tracing::info!("shutting down"),
    }
    Ok(())
}

/// Serve while a Discord client we started runs. The launcher stub (e.g.
/// `DiscordCanary.exe`) hands off to the real build and exits within seconds, so
/// an early child exit means the client is still starting — keep serving until
/// Ctrl+C rather than quitting.
async fn serve_with_client(
    listener: &TcpListener,
    shared: &Arc<Shared>,
    cmd: std::process::Command,
) -> anyhow::Result<()> {
    tracing::info!("starting client: {:?}", cmd.get_program());
    let started = Instant::now();
    let mut child = tokio::process::Command::from(cmd)
        .spawn()
        .context("starting the Discord client")?;

    tokio::select! {
        r = accept_loop(listener, shared) => return r,
        status = child.wait() => {
            let status = status?;
            if started.elapsed() < Duration::from_secs(15) {
                tracing::info!("launcher exited ({status}); still serving (Ctrl+C to stop)");
                let _ = tokio::signal::ctrl_c().await;
            } else {
                tracing::info!("client exited ({status})");
            }
        }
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
/// minted leaf and open our own verified TLS to Discord. For the REST API host we
/// then speak HTTP/1.1 and run each request through the plugins; every other host
/// is shuttled byte-for-byte as before.
/// shortcut: HTTP/1.1 only — we advertise no ALPN, so the client won't pick h2;
/// add an h2 path if Discord ever refuses to fall back.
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

    let upstream_tcp = TcpStream::connect(target)
        .await
        .with_context(|| format!("connecting upstream to {target}"))?;
    let sni = ServerName::try_from(host.to_string()).context("invalid SNI host")?;
    let connector = TlsConnector::from(shared.upstream.clone());
    let mut tls_upstream = connector.connect(sni, upstream_tcp).await?;

    // Gateway hosts are WebSockets we parse; REST hosts speak HTTP; other hosts
    // (voice, CDN) are shuttled byte-for-byte.
    if is_gateway_host(host) {
        tracing::info!("gateway ws → {host}");
        return gateway::proxy(
            tls_client,
            tls_upstream,
            host,
            shared.plugins.clone(),
            shared.config.clone(),
        )
        .await;
    }
    if !is_rest_host(host) {
        copy_bidirectional(&mut tls_client, &mut tls_upstream).await?;
        return Ok(());
    }

    // One HTTP/1.1 client connection to Discord; its request sender is shared
    // across every request we serve on this client connection.
    let (sender, upstream_conn) =
        hyper::client::conn::http1::handshake(TokioIo::new(tls_upstream)).await?;
    let sender: Arc<Mutex<SendRequest<Incoming>>> = Arc::new(Mutex::new(sender));
    let plugins = shared.plugins.clone();
    let config = shared.config.clone();

    let service =
        service_fn(move |req| proxy_request(req, plugins.clone(), config.clone(), sender.clone()));
    let client_conn = http1::Builder::new().serve_connection(TokioIo::new(tls_client), service);
    tokio::pin!(client_conn);
    tokio::select! {
        r = client_conn.as_mut() => r?,
        r = upstream_conn => {
            // Discord closed its side (e.g. idle keep-alive). Close the client's
            // too, so its next request opens a fresh connection instead of
            // failing on this dead one.
            if let Err(e) = r {
                tracing::debug!("upstream connection closed: {e}");
            }
            client_conn.as_mut().graceful_shutdown();
            client_conn.await?;
        }
    }
    Ok(())
}

/// Run one decrypted REST request through the plugins, then forward it upstream
/// (or answer it ourselves when a plugin drops or replaces it).
async fn proxy_request(
    req: Request<Incoming>,
    plugins: Arc<Vec<Box<dyn Plugin>>>,
    config: Arc<RwLock<config::Config>>,
    sender: Arc<Mutex<SendRequest<Incoming>>>,
) -> Result<Response<ProxyBody>, BoxError> {
    let method = req.method().as_str().to_owned();
    let path = req.uri().path().to_owned();
    tracing::debug!("rest {method} {}", loggable_path(&path));

    match decide(&plugins, &config, &method, &path) {
        // ReplaceEvent is gateway-only; on REST it never arises, so forward.
        Action::Pass | Action::ReplaceEvent { .. } => {
            // http1 serves one request at a time; the lock serializes sends and
            // drops once the response head arrives (the body streams after).
            let resp = sender.lock().await.send_request(req).await?;
            Ok(resp.map(|b| b.map_err(|e| Box::new(e) as BoxError).boxed()))
        }
        Action::Drop => {
            tracing::debug!("drop {method} {path}");
            Ok(canned(StatusCode::NO_CONTENT, Bytes::new()))
        }
        Action::Replace(value) => {
            tracing::debug!("replace {method} {path}");
            Ok(canned(
                StatusCode::OK,
                Bytes::from(serde_json::to_vec(&value)?),
            ))
        }
    }
}

/// First enabled plugin to return something other than `Pass` wins; none → `Pass`.
fn decide(
    plugins: &[Box<dyn Plugin>],
    config: &RwLock<config::Config>,
    method: &str,
    path: &str,
) -> Action {
    let cfg = config.read();
    first_action(plugins, |n| cfg.enabled(n), |p| p.on_request(method, path))
}

/// A response we generate ourselves instead of forwarding one from Discord.
fn canned(status: StatusCode, body: Bytes) -> Response<ProxyBody> {
    // `Full`'s error is `Infallible`, so this closure is never actually called.
    let mut resp = Response::new(Full::new(body).map_err(|e| match e {}).boxed());
    *resp.status_mut() = status;
    resp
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

/// Gateway hosts: the main `gateway.discord.gg` plus the regional nodes READY's
/// `resume_gateway_url` sends clients to on resume (`gateway-us-east1-b.discord.gg`).
fn is_gateway_host(host: &str) -> bool {
    host.starts_with("gateway") && host.ends_with(".discord.gg")
}

/// A REST path safe to log: webhook URLs carry their secret token after the id
/// (`/webhooks/{id}/{token}`), so drop everything past the id.
fn loggable_path(path: &str) -> &str {
    let Some(i) = path.find("/webhooks/") else {
        return path;
    };
    let id_start = i + "/webhooks/".len();
    match path[id_start..].find('/') {
        Some(j) => &path[..id_start + j],
        None => path,
    }
}

/// Hosts whose traffic is REST we run through `on_request`. Canary/PTB clients
/// call their own (canary.discord.com etc.).
fn is_rest_host(host: &str) -> bool {
    matches!(
        host,
        "discord.com" | "canary.discord.com" | "ptb.discord.com"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rest_hosts_include_canary_and_ptb_only() {
        for h in ["discord.com", "canary.discord.com", "ptb.discord.com"] {
            assert!(is_rest_host(h), "{h}");
        }
        for h in ["gateway.discord.gg", "cdn.discordapp.com", "discord.media"] {
            assert!(!is_rest_host(h), "{h}");
        }
    }

    #[test]
    fn gateway_hosts_include_resume_nodes() {
        assert!(is_gateway_host("gateway.discord.gg"));
        assert!(is_gateway_host("gateway-us-east1-b.discord.gg"));
        assert!(!is_gateway_host("discord.gg"));
        assert!(!is_gateway_host("gateway.discord.gg.evil.com"));
    }

    #[test]
    fn webhook_tokens_are_kept_out_of_logs() {
        assert_eq!(
            loggable_path("/api/v9/webhooks/123/s3cret/messages/1"),
            "/api/v9/webhooks/123"
        );
        assert_eq!(
            loggable_path("/api/v9/webhooks/123"),
            "/api/v9/webhooks/123"
        );
        assert_eq!(
            loggable_path("/api/v9/channels/1/typing"),
            "/api/v9/channels/1/typing"
        );
    }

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

    struct DropScience;
    impl Plugin for DropScience {
        fn name(&self) -> &'static str {
            "drop-science"
        }
        fn on_request(&self, _method: &str, path: &str) -> Action {
            if path == "/api/v9/science" {
                Action::Drop
            } else {
                Action::Pass
            }
        }
    }

    #[test]
    fn dispatch_drops_matching_path_and_passes_the_rest() {
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(DropScience)];
        let on = RwLock::new(config::Config::default());
        assert!(matches!(
            decide(&plugins, &on, "POST", "/api/v9/science"),
            Action::Drop
        ));
        assert!(matches!(
            decide(&plugins, &on, "GET", "/api/v9/users/@me"),
            Action::Pass
        ));
        assert!(matches!(decide(&[], &on, "GET", "/anything"), Action::Pass));
    }

    #[test]
    fn disabled_plugin_is_skipped() {
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(DropScience)];
        let off = RwLock::new(
            toml::from_str::<config::Config>("[plugins]\ndrop-science = false\n").unwrap(),
        );
        assert!(matches!(
            decide(&plugins, &off, "POST", "/api/v9/science"),
            Action::Pass
        ));
    }
}
