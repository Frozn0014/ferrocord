//! Per-install root CA and on-demand leaf certificates for TLS interception.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    NameConstraints, date_time_ymd,
};

use crate::{CA_COMMON_NAME, DISCORD_DOMAINS};

/// A minted leaf certificate (DER) and its private key (PKCS#8 DER), ready to
/// hand to rustls.
pub struct Leaf {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
}

/// The local signing CA plus a per-host cache of minted leaves.
pub struct CertAuthority {
    issuer: Issuer<'static, KeyPair>,
    cache: Mutex<HashMap<String, Arc<Leaf>>>,
}

impl CertAuthority {
    /// Load the CA from `dir`, or generate and persist one on first run.
    /// Files: `ca-cert.pem` (public, importable into the OS store) and
    /// `ca-key.pem` (private key, written 0600 on Unix).
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating CA dir {}", dir.display()))?;
        let cert_path = dir.join("ca-cert.pem");
        let key_path = dir.join("ca-key.pem");

        let (ca_cert_pem, key) = if cert_path.exists() && key_path.exists() {
            let pem = std::fs::read_to_string(&cert_path)?;
            let key = KeyPair::from_pem(&std::fs::read_to_string(&key_path)?)?;
            (pem, key)
        } else {
            let key = KeyPair::generate()?;
            let cert = root_params().self_signed(&key)?;
            let pem = cert.pem();
            write_private(&key_path, &key.serialize_pem())?;
            std::fs::write(&cert_path, &pem)?;
            (pem, key)
        };

        let issuer = Issuer::from_ca_cert_pem(&ca_cert_pem, key)?;
        Ok(Self {
            issuer,
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// A leaf certificate valid for `host`, signed by the CA. Minted once per
    /// host and cached.
    pub fn leaf_for(&self, host: &str) -> Result<Arc<Leaf>> {
        if let Some(leaf) = self.cache.lock().get(host) {
            return Ok(leaf.clone());
        }

        let key = KeyPair::generate()?;
        let mut p = CertificateParams::new(vec![host.to_string()])?;
        p.distinguished_name.push(DnType::CommonName, host);
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        // A year from now: macOS refuses TLS certificates that last over 825 days.
        // A day's slack at the start, for clocks that get set back.
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        let now = date_time_ymd(1970, 1, 1) + SystemTime::now().duration_since(UNIX_EPOCH)?;
        p.not_before = now - DAY;
        p.not_after = now + 365 * DAY;
        let cert = p.signed_by(&key, &self.issuer)?;

        let leaf = Arc::new(Leaf {
            cert_der: cert.der().to_vec(),
            key_der: key.serialize_der(),
        });
        self.cache.lock().insert(host.to_string(), leaf.clone());
        Ok(leaf)
    }
}

/// Default CA directory: the user's *local* config dir + `ferrocord`
/// (`%LOCALAPPDATA%` on Windows, so the CA key and message logs never roam to a
/// profile server). Older installs used the roaming dir and are moved over.
pub fn default_ca_dir() -> Result<PathBuf> {
    let local = dirs::config_local_dir().context("no config directory for this platform")?;
    let roaming = dirs::config_dir().context("no config directory for this platform")?;
    Ok(migrated(
        &roaming.join("ferrocord"),
        &local.join("ferrocord"),
    ))
}

/// The directory [`default_ca_dir`] would use, without moving anything: the
/// roaming one while it still holds the CA and the local one doesn't. For
/// readers outside the proxy, such as the overlay inside Discord, which
/// shouldn't move the proxy's files.
pub fn current_ca_dir() -> Result<PathBuf> {
    let local = dirs::config_local_dir().context("no config directory for this platform")?;
    let roaming = dirs::config_dir().context("no config directory for this platform")?;
    let (old, new) = (roaming.join("ferrocord"), local.join("ferrocord"));
    let has_ca = |dir: &Path| dir.join("ca-key.pem").exists();
    Ok(if !has_ca(&new) && has_ca(&old) {
        old
    } else {
        new
    })
}

/// `new`, after moving `old` there if only `old` exists. If the move fails (a
/// running proxy still holds its log files open), keep using `old` so the
/// trusted CA and config stay in use; a later start retries.
fn migrated(old: &Path, new: &Path) -> PathBuf {
    let has_ca = |dir: &Path| dir.join("ca-key.pem").exists();
    if old == new || has_ca(new) || !has_ca(old) {
        return new.to_path_buf();
    }
    if let Some(parent) = new.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Another process (login starts two) may move it first, so the key decides, not our rename.
    let _ = std::fs::rename(old, new);
    if has_ca(new) { new } else { old }.to_path_buf()
}

/// The root CA's settings. It does one job, signing the leaves `leaf_for` mints:
/// no intermediate CAs below it (path length 0), and no key usage beyond
/// certificate signing. What it may sign for is limited by [`discord_only`].
fn root_params() -> CertificateParams {
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, CA_COMMON_NAME);

    let mut params = CertificateParams::default();
    params.distinguished_name = name;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.name_constraints = Some(discord_only());
    params.not_before = date_time_ymd(2025, 1, 1);
    params.not_after = date_time_ymd(2045, 1, 1);
    params
}

/// Name constraints: Discord's DNS names only. Every IP address is excluded too,
/// since a DNS-only constraint says nothing about IP SANs, which would leave the
/// CA able to sign for any IP literal (Ashcord bug #1).
fn discord_only() -> NameConstraints {
    let every_v4 = CidrSubnet::from_v4_prefix([0; 4], 0);
    let every_v6 = CidrSubnet::from_v6_prefix([0; 16], 0);
    NameConstraints {
        permitted_subtrees: DISCORD_DOMAINS
            .iter()
            .map(|domain| GeneralSubtree::DnsName(domain.to_string()))
            .collect(),
        excluded_subtrees: [every_v4, every_v6]
            .into_iter()
            .map(GeneralSubtree::IpAddress)
            .collect(),
    }
}

/// Write a secret file, 0600 on Unix.
fn write_private(path: &Path, contents: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(contents.as_bytes())?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "ferrocord-test-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn ca_is_name_constrained_and_excludes_all_ips() {
        let p = root_params();
        assert!(matches!(p.is_ca, IsCa::Ca(_)));
        let nc = p.name_constraints.unwrap();
        assert_eq!(nc.permitted_subtrees.len(), DISCORD_DOMAINS.len());
        // Both IPv4 and IPv6 "everything" ranges must be excluded.
        assert!(nc.excluded_subtrees.contains(&GeneralSubtree::IpAddress(
            CidrSubnet::from_v4_prefix([0, 0, 0, 0], 0)
        )));
        assert!(nc.excluded_subtrees.contains(&GeneralSubtree::IpAddress(
            CidrSubnet::from_v6_prefix([0u8; 16], 0)
        )));
    }

    #[test]
    fn persists_and_reloads_same_ca() {
        let dir = temp_dir("persist");
        let pem = || std::fs::read_to_string(dir.join("ca-cert.pem")).unwrap();
        CertAuthority::load_or_create(&dir).unwrap();
        let pem1 = pem();
        CertAuthority::load_or_create(&dir).unwrap();
        let pem2 = pem();
        assert!(pem1.starts_with("-----BEGIN CERTIFICATE-----"));
        assert_eq!(pem1, pem2, "reload must reuse the persisted CA");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn roaming_dir_moves_to_local_once() {
        let base = temp_dir("migrate");
        let (old, new) = (base.join("roaming"), base.join("local").join("ferrocord"));
        assert_eq!(migrated(&old, &new), new); // nothing to move
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("ca-key.pem"), "k").unwrap();
        assert_eq!(migrated(&old, &new), new);
        assert!(!old.exists() && new.join("ca-key.pem").exists());
        std::fs::create_dir_all(&old).unwrap(); // a stale old dir never wins over new
        assert_eq!(migrated(&old, &new), new);
        // Moved by another process between our check and our rename: use new.
        std::fs::write(old.join("ca-key.pem"), "stale").unwrap();
        assert_eq!(migrated(&old, &new), new);
        std::fs::remove_dir_all(&base).ok();

        // A new folder without a CA (e.g. the exe unzipped there) can't take the
        // move, so the old CA stays in use instead of minting an untrusted one.
        let base = temp_dir("migrate-busy");
        let (old, new) = (base.join("roaming"), base.join("local"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("ca-key.pem"), "k").unwrap();
        std::fs::write(new.join("ferrocord.exe"), "").unwrap();
        assert_eq!(migrated(&old, &new), old);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn leaves_are_minted_once_per_host() {
        let dir = temp_dir("leaf");
        let ca = CertAuthority::load_or_create(&dir).unwrap();
        let a1 = ca.leaf_for("discord.com").unwrap();
        let a2 = ca.leaf_for("discord.com").unwrap();
        let b = ca.leaf_for("gateway.discord.gg").unwrap();
        assert!(Arc::ptr_eq(&a1, &a2), "same host must hit the cache");
        assert!(!Arc::ptr_eq(&a1, &b));
        assert!(!a1.cert_der.is_empty() && !a1.key_der.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
