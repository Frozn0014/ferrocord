//! Fetches avatars and role icons from Discord's CDN for the overlay
//! (MentionAvatars), over the proxy's own verified TLS.

// Only the overlay link asks for pictures, and that's Windows-only.
#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::Request;
use hyper::body::Bytes;
use hyper::header::{HOST, USER_AGENT};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

const CDN: &str = "cdn.discordapp.com";

/// Far more than a picture 64 pixels wide needs.
const MAX_IMAGE: usize = 512 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);

/// Whether `path` names a picture we fetch, and nothing else: it comes from
/// another process and goes into a request.
pub fn is_image(path: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let hash = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    match path.split('/').collect::<Vec<_>>()[..] {
        ["embed", "avatars", n] => digits(n),
        ["avatars" | "role-icons", id, image] => digits(id) && hash(image),
        _ => false,
    }
}

/// The PNG at `path` (see [`is_image`]).
pub async fn image(tls: Arc<ClientConfig>, path: &str) -> Result<Bytes> {
    if !is_image(path) {
        bail!("not a picture's path");
    }
    tokio::time::timeout(TIMEOUT, fetch(tls, path))
        .await
        .context("timed out")?
}

async fn fetch(tls: Arc<ClientConfig>, path: &str) -> Result<Bytes> {
    let tcp = TcpStream::connect((CDN, 443)).await?;
    let stream = TlsConnector::from(tls)
        .connect(ServerName::try_from(CDN)?, tcp)
        .await?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection);
    // The default avatars come in one size.
    let size = if path.starts_with("embed/") {
        ""
    } else {
        "?size=64"
    };
    let request = Request::get(format!("/{path}.png{size}"))
        .header(HOST, CDN)
        .header(USER_AGENT, "Ferrocord")
        .body(Empty::<Bytes>::new())?;
    let response = sender.send_request(request).await?;
    if !response.status().is_success() {
        bail!("HTTP {}", response.status());
    }
    match Limited::new(response.into_body(), MAX_IMAGE)
        .collect()
        .await
    {
        Ok(body) => Ok(body.to_bytes()),
        Err(e) => bail!("reading the picture: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_picture_paths_are_fetched() {
        assert!(is_image("avatars/9/a_0123abc"));
        assert!(is_image("role-icons/9/0123abc"));
        assert!(is_image("embed/avatars/3"));
        for path in [
            "",
            "avatars/9",
            "avatars/x/abc",
            "avatars/9/../../x",
            "avatars/9/a?b",
            "avatars/9/a\r\nX: y",
            "attachments/1/2",
            "embed/avatars/x",
        ] {
            assert!(!is_image(path), "{path}");
        }
    }
}
