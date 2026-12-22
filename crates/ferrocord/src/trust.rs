//! Install/remove the local CA in the OS trust store.
//!
//! On Windows via `certutil`, in the current user's "Root" (Trusted Root
//! Certification Authorities) store; no admin rights needed. On macOS via
//! `security`, in the login keychain, trusted for TLS only; macOS asks for the
//! user's password.

use std::path::Path;

use anyhow::{Result, bail};
use ferrocord_core::CA_COMMON_NAME;

#[cfg(windows)]
pub fn install(cert_path: &Path) -> Result<()> {
    run_certutil(&["-user", "-f", "-addstore", "Root"], Some(cert_path))
}

#[cfg(windows)]
pub fn uninstall() -> Result<()> {
    run_certutil(&["-user", "-delstore", "Root", CA_COMMON_NAME], None)
}

#[cfg(windows)]
fn run_certutil(args: &[&str], cert_path: Option<&Path>) -> Result<()> {
    use anyhow::Context;
    use std::process::Command;
    let mut cmd = Command::new("certutil");
    cmd.args(args);
    if let Some(p) = cert_path {
        cmd.arg(p);
    }
    let status = cmd.status().context("running certutil (is it on PATH?)")?;
    if !status.success() {
        bail!("certutil exited with {status}");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
const SECURITY: &str = "/usr/bin/security";

#[cfg(target_os = "macos")]
fn login_keychain() -> Result<std::path::PathBuf> {
    use anyhow::Context;
    Ok(std::env::home_dir()
        .context("no home directory")?
        .join("Library/Keychains/login.keychain-db"))
}

#[cfg(target_os = "macos")]
pub fn install(cert_path: &Path) -> Result<()> {
    use anyhow::Context;
    // Don't ask for the password again on a reinstall.
    if is_trusted(cert_path, None) {
        return Ok(());
    }
    let status = std::process::Command::new(SECURITY)
        .args(["add-trusted-cert", "-r", "trustRoot", "-p", "ssl", "-k"])
        .arg(login_keychain()?)
        .arg(cert_path)
        .status()
        .context("running security")?;
    // A cancelled password can leave the certificate there but not trusted.
    if !status.success() || !is_trusted(cert_path, None) {
        bail!("macOS didn't trust the Ferrocord certificate (was the password dialog cancelled?)");
    }
    Ok(())
}

/// Whether macOS accepts `cert` for TLS: by its trust settings, or if `root` is
/// given, as signed by that.
#[cfg(target_os = "macos")]
fn is_trusted(cert: &Path, root: Option<&Path>) -> bool {
    let mut cmd = std::process::Command::new(SECURITY);
    // -L: no network. -l: `cert` may be a CA itself.
    cmd.args(["verify-cert", "-L", "-l", "-p", "ssl", "-c"])
        .arg(cert);
    if let Some(root) = root {
        cmd.arg("-r").arg(root);
    }
    cmd.output().is_ok_and(|out| out.status.success())
}

#[cfg(target_os = "macos")]
pub fn uninstall() -> Result<()> {
    use anyhow::Context;
    let keychain = login_keychain()?;
    let security = |args: &[&str]| {
        std::process::Command::new(SECURITY)
            .args(args)
            .arg(&keychain)
            .output()
            .context("running security")
    };
    // One at a time, as there could be an older CA of ours too. -t: its trust
    // setting goes with it.
    while security(&["find-certificate", "-c", CA_COMMON_NAME])?
        .status
        .success()
    {
        let out = security(&["delete-certificate", "-c", CA_COMMON_NAME, "-t"])?;
        if !out.status.success() {
            bail!(
                "macOS didn't remove the Ferrocord certificate: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }
    Ok(())
}

/// Linux never needs this: `launch` hands Discord the CA through `SSL_CERT_FILE`.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn install(cert_path: &Path) -> Result<()> {
    bail!(
        "`ferrocord trust` is only implemented on Windows and macOS. `ferrocord install` doesn't need it on Linux. For other programs, import this CA (\"{CA_COMMON_NAME}\") into your trust store manually: {}",
        cert_path.display()
    );
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn uninstall() -> Result<()> {
    bail!(
        "`ferrocord untrust` is only implemented on Windows and macOS. Remove the \"{CA_COMMON_NAME}\" certificate from your trust store manually."
    );
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// Apple has rules of its own for TLS certificates (how long they last, what
    /// they may be used for), even under a CA the user trusts. Changes no settings.
    #[test]
    fn macos_accepts_our_certificates() {
        let dir = std::env::temp_dir().join(format!("ferrocord-trust-{}", std::process::id()));
        let ca = ferrocord_core::ca::CertAuthority::load_or_create(&dir).unwrap();
        let leaf = dir.join("leaf.der");
        std::fs::write(&leaf, &ca.leaf_for("gateway.discord.gg").unwrap().cert_der).unwrap();
        let root = dir.join("ca-cert.pem");
        let (with_root, alone) = (is_trusted(&leaf, Some(&root)), is_trusted(&root, None));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(with_root, "a leaf is accepted under our CA");
        assert!(!alone, "a CA nobody trusted isn't");
    }
}
