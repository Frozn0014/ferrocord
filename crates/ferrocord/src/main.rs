mod config;
mod gateway;
mod idle;
mod install;
mod launch;
mod link;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "macos", test))]
mod macos;
mod notify;
mod owner;
mod picker;
mod plugins;
mod setup;
mod trust;
mod update;

use std::sync::Arc;

use anyhow::Context;
use ferrocord::{Action, Plugin, first_action};
use ferrocord_core::DISCORD_DOMAINS;
use ferrocord_core::ca::{CertAuthority, Leaf, default_ca_dir};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1::SendRequest;
use hyper::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, TRANSFER_ENCODING,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use parking_lot::RwLock;
use serde_json::Value;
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

/// Where the proxy listens, and the address clients are pointed at. An
/// uncommon port, so dev servers (often on 8080) don't clash with it.
const LISTEN: &str = "127.0.0.1:47380";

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
        // No color codes when ferrocordw sends output to a log file.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();

    match std::env::args().nth(1).as_deref() {
        // Double-clicked from Explorer: set up rather than run a bare proxy window.
        None if opened_by_double_click() => {
            let result = cmd_install();
            if let Err(e) = &result {
                eprintln!("\nError: {e:#}");
            }
            println!("\nPress Enter to close.");
            let _ = std::io::stdin().read_line(&mut String::new());
            std::process::exit(i32::from(result.is_err()));
        }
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
            let cfg = config::load(&config::default_path(&default_ca_dir()?));
            // Holding Shift skips the overlay for this launch.
            #[cfg(windows)]
            let skip =
                unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x10) }
                    < 0;
            #[cfg(not(windows))]
            let skip = false;
            // The overlay must go into the build that draws the window, not
            // the launcher stub that starts it and exits.
            let wanted = cfg.ui_enabled() && !skip;
            let overlay = wanted && launch::overlay_available();
            if wanted
                && !overlay
                && let Some(library) = launch::OVERLAY
            {
                tracing::warn!(
                    "{library} isn't beside {}; starting without the UI overlay",
                    if cfg!(windows) {
                        "ferrocord.exe"
                    } else {
                        "ferrocord"
                    }
                );
            }
            let mut cmd = launch::command(&rest, LISTEN, channel.as_deref(), overlay)?;
            #[cfg(not(target_os = "linux"))]
            let overlay = overlay && launch::is_phoenix(&cmd);
            // Here the client can be a script that starts Phoenix, and the
            // overlay stays idle in anything else.
            #[cfg(target_os = "linux")]
            let overlay = overlay
                && launch::preload_overlay(&mut cmd)
                    .inspect_err(|e| tracing::warn!("starting without the UI overlay: {e:#}"))
                    .is_ok();
            cmd.env("FERROCORD_UI_ENABLED", if overlay { "1" } else { "0" });
            #[cfg(target_os = "linux")]
            {
                cmd.env("SSL_CERT_FILE", linux::ca_bundle()?);
                // Discord or a package update may have rewritten its desktop
                // entries. That mustn't keep Discord from opening.
                if let Err(e) = install::reapply(cfg.channels()) {
                    tracing::warn!("re-wrapping Discord's desktop entries: {e:#}");
                }
            }
            run_proxy(Some(cmd)).await
        }
        Some("background") => {
            // Started hidden at login by `install`: re-wrap any Discord shortcut
            // its updater replaced, alongside serving, so PowerShell's slow start
            // doesn't keep the proxy (and Phoenix) offline. A failed re-wrap
            // mustn't stop the proxy.
            let saved = config::load(&config::default_path(&default_ca_dir()?));
            let channels = saved.channels().map(<[String]>::to_vec);
            tokio::task::spawn_blocking(move || {
                if let Err(e) = install::reapply(channels.as_deref()) {
                    tracing::warn!("re-wrapping Discord shortcuts: {e:#}");
                }
            });
            run_proxy(None).await
        }
        Some("install") => cmd_install(),
        Some("uninstall") => {
            install::uninstall()?;
            if cfg!(target_os = "linux") {
                return Ok(()); // the CA was never in a system store
            }
            cmd_untrust()
        }
        Some("update") => update::run().await,
        Some("trust") => cmd_trust(),
        Some("untrust") => cmd_untrust(),
        Some("version" | "-V" | "--version") => {
            // `ferrocord update` reads this from the version it's about to install.
            println!("ferrocord {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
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

fn cmd_install() -> anyhow::Result<()> {
    // Before anything changes (config, CA), refuse to replace someone else's PAC.
    install::check_pac()?;
    let cfg_path = config::default_path(&default_ca_dir()?);
    let Some(channels) = setup::run(&cfg_path, &install::installed())? else {
        println!("Cancelled; nothing was changed.");
        return Ok(());
    };
    if cfg!(target_os = "linux") {
        install::install(&channels)?;
        println!(
            "\nDone. Fully quit Discord (tray icon → Quit) and open it again from your app menu. \
             Started any other way, such as by typing `discord` in a terminal, it runs without Ferrocord."
        );
        return Ok(());
    }
    cmd_trust()?;
    install::install(&channels)?;
    println!(
        "\nDone. Ferrocord starts when you log in. Fully quit Discord ({}) \
         and open it again so it picks up the new proxy setting.",
        if cfg!(target_os = "macos") {
            "Cmd+Q"
        } else {
            "tray icon → Quit"
        }
    );
    Ok(())
}

/// True when Explorer started us: Windows then makes a console just for this
/// process, while a terminal's console is shared with the shell. The stdin check
/// keeps `ferrocordw` (hidden console, stdin null) from ever landing here.
#[cfg(windows)]
fn opened_by_double_click() -> bool {
    use std::io::IsTerminal;
    let mut pids = [0u32; 2];
    // SAFETY: the buffer is valid for `pids.len()` entries.
    let attached =
        unsafe { windows_sys::Win32::System::Console::GetConsoleProcessList(pids.as_mut_ptr(), 2) };
    attached == 1 && std::io::stdin().is_terminal()
}

#[cfg(not(windows))]
fn opened_by_double_click() -> bool {
    false
}

fn print_usage() {
    eprintln!(
        "ferrocord — local HTTPS proxy for Discord\n\n\
         USAGE:\n  \
         ferrocord                 run the proxy on 127.0.0.1:47380\n  \
         ferrocord launch [canary] run the proxy and start Discord through it\n  \
         \x20                      (channel: stable|canary|ptb, or `-- <cmd>`)\n  \
         ferrocord install         pick apps and plugins, then route Discord through\n  \
         \x20                      Ferrocord whenever you open it\n  \
         ferrocord uninstall       undo `install`\n  \
         ferrocord update          replace this copy with the newest release\n  \
         ferrocord trust           install the local CA into your trust store\n  \
         ferrocord untrust         remove the local CA from your trust store\n  \
         ferrocord --version       print the version"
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
    // Bind first: if a proxy (e.g. the one `install` starts at login) already
    // holds the port, `launch` just starts the client pointed at it, but only
    // if the holder is `ferrocord.exe`: anything else would get Discord's traffic.
    let listener = match TcpListener::bind(LISTEN).await {
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && launch.is_some() => {
            if !owner::ferrocord_listening(LISTEN, 1) {
                anyhow::bail!(
                    "{LISTEN} is in use by a program that isn't Ferrocord; not starting Discord \
                     through it. Close that program (`{}` shows its PID)",
                    if cfg!(windows) {
                        "netstat -ano | findstr 47380"
                    } else {
                        "lsof -i :47380"
                    }
                );
            }
            if let Some(cmd) = launch {
                tracing::info!(
                    "proxy already running on {LISTEN}; starting {:?}",
                    cmd.get_program()
                );
                start_client(cmd)?;
            }
            return Ok(());
        }
        r => r.with_context(|| format!("listening on {LISTEN}"))?,
    };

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
    tokio::spawn(update::watch(cfg.clone()));

    let plugins = plugins::all(&ca_dir, revive, cfg.clone())?;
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

    // The overlay inside Discord talks to the proxy over a pipe or socket.
    #[cfg(any(windows, target_os = "linux"))]
    tokio::spawn(link::pipe::serve(link::client()));

    tracing::info!(
        "ferrocord {} listening on {LISTEN} (Ctrl+C to stop)",
        env!("CARGO_PKG_VERSION")
    );

    if let Some(cmd) = launch {
        start_client(cmd)?;
    }

    tokio::select! {
        r = accept_loop(&listener, &shared) => r?,
        // shortcut: Ctrl+C stops accepting and exits, cutting in-flight tunnels;
        // add graceful drain if abrupt disconnects become a problem.
        _ = ctrl_c() => tracing::info!("shutting down"),
    }
    Ok(())
}

/// Ctrl+C. Run hidden (no console) the handler may fail to register; then wait
/// forever rather than shutting down at once.
async fn ctrl_c() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Start the Discord client for `launch`. The proxy doesn't follow the process we
/// spawn: a channel stub (e.g. `DiscordCanary.exe`) only starts the real build and
/// exits, and Phoenix goes offline without a proxy, so serving stops only on Ctrl+C.
fn start_client(cmd: std::process::Command) -> anyhow::Result<()> {
    tracing::info!("starting client: {:?}", cmd.get_program());
    // On Linux the environment loads the overlay; there's nothing to inject.
    let enabled = cfg!(windows)
        && cmd
            .get_envs()
            .any(|(k, v)| k == "FERROCORD_UI_ENABLED" && v.is_some_and(|x| x == "1"));
    let mut cmd = cmd;
    if enabled {
        // A failed load ends the client before it has run, so start it again
        // plain: an overlay problem mustn't keep Discord from opening.
        let plain = launch::copy(&cmd);
        match launch::start(cmd) {
            Ok(()) => return Ok(()),
            Err(e) => {
                tracing::warn!("loading the UI overlay: {e:#}; starting Discord without it");
                cmd = plain;
            }
        }
    }
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut cmd = tokio::process::Command::from(cmd);
    // Linux Phoenix logs to its output, which from a desktop entry is our
    // launch.log. Keep Discord's own log out of it.
    #[cfg(target_os = "linux")]
    if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
    }
    let mut child = cmd.spawn().context("starting the Discord client")?;
    tokio::spawn(async move {
        if let Ok(status) = child.wait().await {
            tracing::info!("client process exited ({status}); proxy still running");
        }
    });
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
    // Closed without a byte: `launch` probing who holds the port. Not an error.
    let Some((header, leftover)) = read_connect_header(&mut client).await? else {
        return Ok(());
    };
    if is_pac_request(&header) {
        let body = pac_script();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ns-proxy-autoconfig\r\n\
             Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        client.write_all(resp.as_bytes()).await?;
        return Ok(());
    }
    let target = parse_connect_target(&header)
        .ok_or_else(|| anyhow::anyhow!("not a CONNECT request"))?
        .to_string();

    let host = host_of(&target);
    // Only REST and gateway traffic reaches plugins; decrypting the rest (CDN,
    // voice) gains nothing and would cost the client HTTP/2 (we offer no ALPN).
    if !is_discord_host(&target) || !(is_gateway_host(host) || is_rest_host(host)) {
        tracing::debug!("passthrough → {target}");
        passthrough(client, &target, leftover).await
    } else if let Some(channel) =
        // Can take a moment: on macOS it runs `lsof`.
        tokio::task::block_in_place(|| unchosen_client(&client, &shared.config))
    {
        tracing::info!("passthrough ({channel} not chosen at install) → {target}");
        passthrough(client, &target, leftover).await
    } else {
        tracing::info!("intercept → {target}");
        intercept(client, &target, leftover, &shared).await
    }
}

/// The channel of a Discord client that install didn't choose, whose traffic
/// we tunnel untouched. `None` (intercept) when no channels are saved or the
/// program isn't a recognised Discord install (e.g. curl, a custom `launch`).
fn unchosen_client(client: &TcpStream, config: &RwLock<config::Config>) -> Option<&'static str> {
    let chosen = config.read().channels()?.to_vec();
    let channel = owner::channel_of(client.peer_addr().ok()?, client.local_addr().ok()?)?;
    (!chosen.iter().any(|c| c == channel)).then_some(channel)
}

/// Raw CONNECT tunnel: shuttle encrypted bytes untouched (non-Discord hosts,
/// and Discord clients of channels not chosen at install).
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
/// minted leaf and open our own verified TLS to Discord. Gateway hosts go to the
/// WebSocket proxy; REST hosts are spoken to in HTTP/1.1, each request run
/// through the plugins.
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
    let tls_client = acceptor.accept(client).await?;

    let upstream_tcp = TcpStream::connect(target)
        .await
        .with_context(|| format!("connecting upstream to {target}"))?;
    let sni = ServerName::try_from(host.to_string()).context("invalid SNI host")?;
    let connector = TlsConnector::from(shared.upstream.clone());
    let tls_upstream = connector.connect(sni, upstream_tcp).await?;

    // Gateway hosts are WebSockets we parse; the rest (REST hosts, see `handle`)
    // speak HTTP.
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

    // One HTTP/1.1 client connection to Discord; its request sender is shared
    // across every request we serve on this client connection.
    let (sender, upstream_conn) =
        hyper::client::conn::http1::handshake(TokioIo::new(tls_upstream)).await?;
    let sender: Arc<Mutex<SendRequest<ProxyBody>>> = Arc::new(Mutex::new(sender));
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
    sender: Arc<Mutex<SendRequest<ProxyBody>>>,
) -> Result<Response<ProxyBody>, BoxError> {
    let method = req.method().as_str().to_owned();
    let path = req.uri().path().to_owned();
    tracing::debug!("rest {method} {}", loggable_path(&path));
    link::client().on_request(&method, &path);
    let server = link::client().server_of_request(&path);
    let server = server.as_deref();

    match decide(&plugins, &config, server, &method, &path) {
        // ReplaceEvents is gateway-only; on REST it never arises, so forward.
        Action::Pass | Action::ReplaceEvents(_) => {
            let mut req = req;
            let wants = wants_response(&plugins, &config, &method, &path);
            if wants {
                // So the reply comes back as plain JSON we can edit.
                req.headers_mut().remove(ACCEPT_ENCODING);
            }
            let original_query = req.uri().query().unwrap_or("").to_owned();
            let mut query = original_query.clone();
            for p in plugins.iter().filter(|p| config.read().enabled(p.name())) {
                p.on_request_query(&method, &path, &mut query);
            }
            if query != original_query {
                *req.uri_mut() = format!("{path}?{query}").parse()?;
            }
            let req = rewrite_body(req, &plugins, &config, server, &method, &path).await?;
            // http1 serves one request at a time; the lock serializes sends and
            // drops once the response head arrives (the body streams after).
            let resp = {
                let mut sender = sender.lock().await;
                // send_request errors if the connection is still finishing the last response.
                sender.ready().await?;
                sender.send_request(req).await?
            };
            if wants {
                return rewrite_response(resp, &plugins, &config, &method, &path, &original_query)
                    .await;
            }
            Ok(resp.map(|b| b.map_err(|e| Box::new(e) as BoxError).boxed()))
        }
        Action::Drop => {
            tracing::debug!("drop {method} {}", loggable_path(&path));
            Ok(canned(StatusCode::NO_CONTENT, Bytes::new()))
        }
        Action::Replace(value) => {
            tracing::debug!("replace {method} {}", loggable_path(&path));
            Ok(canned(
                StatusCode::OK,
                Bytes::from(serde_json::to_vec(&value)?),
            ))
        }
    }
}

/// First enabled plugin to return something other than `Pass` wins; none → `Pass`.
/// `server` is the one the request is about, which may have its own switches.
fn decide(
    plugins: &[Box<dyn Plugin>],
    config: &RwLock<config::Config>,
    server: Option<&str>,
    method: &str,
    path: &str,
) -> Action {
    // Lock per check, not across plugin calls (see gateway::dispatch).
    first_action(
        plugins,
        |n| config.read().enabled_in(n, server),
        |p| p.on_request(method, path),
    )
}

/// JSON bodies up to this size are offered to `on_request_body`; anything else
/// (uploads, multipart) streams through untouched.
const MAX_JSON_BODY: u64 = 1 << 20;

/// Buffer a small JSON request body, let every enabled plugin edit it, and
/// forward the result. Unchanged or unparseable bodies go out byte-for-byte.
/// shortcut: needs a Content-Length; a chunked JSON body passes unedited.
async fn rewrite_body(
    req: Request<Incoming>,
    plugins: &[Box<dyn Plugin>],
    config: &RwLock<config::Config>,
    server: Option<&str>,
    method: &str,
    path: &str,
) -> Result<Request<ProxyBody>, BoxError> {
    let header = |name| req.headers().get(name).and_then(|v| v.to_str().ok());
    let is_json = header(CONTENT_TYPE).is_some_and(|ct| ct.starts_with("application/json"));
    let small = header(CONTENT_LENGTH)
        .and_then(|n| n.parse::<u64>().ok())
        .is_some_and(|n| n <= MAX_JSON_BODY);
    if !(is_json && small) {
        return Ok(req.map(|b| b.map_err(|e| Box::new(e) as BoxError).boxed()));
    }

    let (mut parts, body) = req.into_parts();
    let mut bytes = body.collect().await?.to_bytes();
    if let Ok(original) = serde_json::from_slice::<Value>(&bytes) {
        let mut value = original.clone();
        apply_body_plugins(plugins, config, server, method, path, &mut value);
        if value != original {
            tracing::debug!("rewrote body of {method} {}", loggable_path(path));
            bytes = Bytes::from(serde_json::to_vec(&value)?);
            parts.headers.insert(CONTENT_LENGTH, bytes.len().into());
        }
    }
    Ok(Request::from_parts(
        parts,
        Full::new(bytes).map_err(|e| match e {}).boxed(),
    ))
}

/// Every enabled plugin edits the body in turn (unlike `decide`, no winner).
fn apply_body_plugins(
    plugins: &[Box<dyn Plugin>],
    config: &RwLock<config::Config>,
    server: Option<&str>,
    method: &str,
    path: &str,
    body: &mut Value,
) {
    // Lock per check, not across plugin calls (see gateway::dispatch).
    for p in plugins
        .iter()
        .filter(|p| config.read().enabled_in(p.name(), server))
    {
        p.on_request_body(method, path, body);
    }
}

/// Whether to read the response: a plugin wants it, or it can say what server a
/// thread is in and some server has settings of its own.
fn wants_response(
    plugins: &[Box<dyn Plugin>],
    config: &RwLock<config::Config>,
    method: &str,
    path: &str,
) -> bool {
    (config.read().has_servers() && link::says_servers(method, path))
        || plugins
            .iter()
            .any(|p| config.read().enabled(p.name()) && p.wants_response(method, path))
}

/// Buffer a JSON response, let every enabled plugin that asked for it edit it,
/// and send the result on. Anything not plain JSON streams through untouched.
/// shortcut: buffers without a size cap; fine for the message lists plugins ask
/// for (≤100 messages), add one if a plugin ever wants big responses.
async fn rewrite_response<B>(
    resp: Response<B>,
    plugins: &[Box<dyn Plugin>],
    config: &RwLock<config::Config>,
    method: &str,
    path: &str,
    query: &str,
) -> Result<Response<ProxyBody>, BoxError>
where
    B: hyper::body::Body<Data = Bytes> + Send + Sync + 'static,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let is_json = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"));
    if !is_json || resp.headers().contains_key(CONTENT_ENCODING) {
        return Ok(resp.map(|b| b.map_err(|e| Box::new(e) as BoxError).boxed()));
    }

    let (mut parts, body) = resp.into_parts();
    let mut bytes = body.collect().await?.to_bytes();
    if let Ok(original) = serde_json::from_slice::<Value>(&bytes) {
        if link::says_servers(method, path) {
            link::client().on_response(&original);
        }
        let mut value = original.clone();
        for p in plugins
            .iter()
            .filter(|p| config.read().enabled(p.name()) && p.wants_response(method, path))
        {
            p.on_response_body(method, path, query, &mut value);
        }
        if value != original {
            tracing::debug!("rewrote response of {method} {}", loggable_path(path));
            bytes = Bytes::from(serde_json::to_vec(&value)?);
        }
    }
    // The body is whole now: a fixed length replaces any chunked framing.
    parts.headers.remove(TRANSFER_ENCODING);
    parts.headers.insert(CONTENT_LENGTH, bytes.len().into());
    Ok(Response::from_parts(
        parts,
        Full::new(bytes).map_err(|e| match e {}).boxed(),
    ))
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
/// and any bytes that arrived after it; `None` if the peer closed before
/// sending anything.
async fn read_connect_header(client: &mut TcpStream) -> anyhow::Result<Option<(String, Vec<u8>)>> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let header = String::from_utf8_lossy(&buf[..pos]).into_owned();
            let leftover = buf[pos + 4..].to_vec();
            return Ok(Some((header, leftover)));
        }
        if buf.len() > 16 * 1024 {
            anyhow::bail!("CONNECT header too large");
        }
        let n = client.read(&mut tmp).await?;
        if n == 0 && buf.is_empty() {
            return Ok(None);
        }
        if n == 0 {
            anyhow::bail!("connection closed before CONNECT header completed");
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// `GET /proxy.pac`: Windows fetching our proxy auto-config script.
fn is_pac_request(header: &str) -> bool {
    header
        .lines()
        .next()
        .is_some_and(|l| l.starts_with("GET /proxy.pac ") || l.starts_with("GET /proxy.pac?"))
}

/// Proxy auto-config (PAC) script: send only Discord's hosts through us and
/// everything else direct. With the proxy down the PAC can't be fetched: other
/// apps then go direct, but Phoenix stays offline (it doesn't fall back).
fn pac_script() -> String {
    let tests: Vec<String> = DISCORD_DOMAINS
        .iter()
        .map(|d| format!("host == \"{d}\" || dnsDomainIs(host, \".{d}\")"))
        .collect();
    format!(
        "function FindProxyForURL(url, host) {{\n  host = host.toLowerCase();\n  \
         if ({}) return \"PROXY {LISTEN}; DIRECT\";\n  return \"DIRECT\";\n}}\n",
        tests.join(" ||\n      ")
    )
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

    /// A client trusting only our CA completes a TLS handshake with a minted leaf,
    /// so the CA's settings (key usage, path length, name constraints) pass webpki.
    #[tokio::test]
    async fn minted_leaf_passes_tls_verification() {
        use tokio_rustls::rustls::pki_types::{ServerName, pem::PemObject};

        let dir = std::env::temp_dir().join(format!("ferrocord-tls-test-{}", std::process::id()));
        let ca = CertAuthority::load_or_create(&dir).unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let leaf = ca.leaf_for("discord.com").unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config(provider.clone(), &leaf).unwrap()));

        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_file(dir.join("ca-cert.pem")).unwrap())
            .unwrap();
        let client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client));

        let (c, s) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move { acceptor.accept(s).await.map(|_| ()) });
        let name = ServerName::try_from("discord.com").unwrap();
        // Kept open until the server finishes, or it sees a broken pipe.
        let _client = connector
            .connect(name, c)
            .await
            .expect("client rejected the minted leaf");
        server.await.unwrap().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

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
    fn pac_routes_every_discord_domain_and_defaults_direct() {
        assert!(is_pac_request(
            "GET /proxy.pac HTTP/1.1\r\nHost: 127.0.0.1:47380"
        ));
        assert!(!is_pac_request("CONNECT discord.com:443 HTTP/1.1"));
        assert!(!is_pac_request("GET /proxy.pacx HTTP/1.1"));
        let pac = pac_script();
        for d in DISCORD_DOMAINS {
            assert!(pac.contains(&format!("dnsDomainIs(host, \".{d}\")")), "{d}");
        }
        assert!(pac.contains("\"PROXY 127.0.0.1:47380; DIRECT\""));
        assert!(pac.trim_end().ends_with("return \"DIRECT\";\n}"));
    }

    #[tokio::test]
    async fn connect_header_reader_handles_probe_split_and_cut_off() {
        async fn read(sent: &'static [u8]) -> anyhow::Result<Option<(String, Vec<u8>)>> {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let writer = tokio::spawn(async move {
                let mut s = TcpStream::connect(addr).await.unwrap();
                tokio::io::AsyncWriteExt::write_all(&mut s, sent)
                    .await
                    .unwrap();
            });
            let (mut client, _) = listener.accept().await?;
            writer.await?;
            read_connect_header(&mut client).await
        }
        // `launch`'s port probe connects and closes without a byte: not an error.
        assert!(read(b"").await.unwrap().is_none());
        let (header, rest) = read(b"CONNECT discord.com:443 HTTP/1.1\r\n\r\nTLS")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(header, "CONNECT discord.com:443 HTTP/1.1");
        assert_eq!(rest, b"TLS");
        assert!(read(b"CONNECT discord.com:443").await.is_err());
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
            decide(&plugins, &on, None, "POST", "/api/v9/science"),
            Action::Drop
        ));
        assert!(matches!(
            decide(&plugins, &on, None, "GET", "/api/v9/users/@me"),
            Action::Pass
        ));
        assert!(matches!(
            decide(&[], &on, None, "GET", "/anything"),
            Action::Pass
        ));
    }

    struct Tag(&'static str);
    impl Plugin for Tag {
        fn name(&self) -> &'static str {
            self.0
        }
        fn on_request_body(&self, _method: &str, _path: &str, body: &mut Value) {
            body[self.0] = true.into();
        }
    }

    #[test]
    fn every_enabled_plugin_edits_the_body() {
        let plugins: Vec<Box<dyn Plugin>> =
            vec![Box::new(Tag("a")), Box::new(Tag("b")), Box::new(Tag("c"))];
        let cfg = RwLock::new(toml::from_str::<config::Config>("[plugins]\nb = false\n").unwrap());
        let mut body = serde_json::json!({});
        apply_body_plugins(&plugins, &cfg, None, "POST", "/x", &mut body);
        assert_eq!(body, serde_json::json!({"a": true, "c": true}));
    }

    #[test]
    fn a_server_has_its_own_switches() {
        let config: config::Config = toml::from_str(
            "[plugins]\nTextReplace = true\nSilentTyping = false\n\
             [TextReplace]\nrules = [{ find = \"a\", replace = \"b\" }]\n\
             [servers.5]\nSilentTyping = true\nTextReplace = false\n",
        )
        .unwrap();
        let config = Arc::new(RwLock::new(config));
        let dir = std::env::temp_dir().join(format!("ferrocord-servers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plugins = plugins::all(&dir, true, config.clone()).unwrap();
        let sent = |server| {
            let mut body = serde_json::json!({ "content": "a" });
            let path = "/api/v9/channels/1/messages";
            apply_body_plugins(&plugins, &config, server, "POST", path, &mut body);
            body["content"].as_str().unwrap().to_owned()
        };
        let typing = |server| {
            let path = "/api/v9/channels/1/typing";
            matches!(
                decide(&plugins, &config, server, "POST", path),
                Action::Drop
            )
        };
        assert!(typing(Some("5")) && !typing(Some("6")) && !typing(None));
        assert_eq!((sent(Some("5")), sent(None)), ("a".into(), "b".into()));
        drop(plugins);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_list_of_threads_says_what_server_they_are_in() {
        let path = "/api/v9/channels/8800/threads/archived/public";
        let config = |text: &str| RwLock::new(toml::from_str::<config::Config>(text).unwrap());
        let config = config("[servers.880]\nSilentTyping = true\n");
        assert!(wants_response(&[], &config, "GET", path));
        // Without settings for a server, nobody needs to know.
        let none = RwLock::new(config::Config::default());
        assert!(!wants_response(&[], &none, "GET", path));

        let body = r#"{"threads":[{"id":"8801","guild_id":"880","parent_id":"8800"}]}"#;
        let resp = Response::builder()
            .header(CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body)))
            .unwrap();
        let server = || link::client().server_of_request("/api/v9/channels/8801/typing");
        assert_eq!(server(), None);
        let resp = rewrite_response(resp, &[], &config, "GET", path, "")
            .await
            .unwrap();
        assert_eq!(server().as_deref(), Some("880"));
        let sent = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(sent, body);
    }

    #[test]
    fn disabled_plugin_is_skipped() {
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(DropScience)];
        let off = RwLock::new(
            toml::from_str::<config::Config>("[plugins]\ndrop-science = false\n").unwrap(),
        );
        assert!(matches!(
            decide(&plugins, &off, None, "POST", "/api/v9/science"),
            Action::Pass
        ));
    }
}
