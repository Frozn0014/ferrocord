//! Install/remove the local CA in the OS trust store.
//!
//! Windows only for now, via `certutil` against the current user's "Root"
//! (Trusted Root Certification Authorities) store — no admin rights needed.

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

#[cfg(not(windows))]
pub fn install(cert_path: &Path) -> Result<()> {
    bail!(
        "`ferrocord trust` is only implemented on Windows. Import this CA (\"{CA_COMMON_NAME}\") into your trust store manually: {}",
        cert_path.display()
    );
}

#[cfg(not(windows))]
pub fn uninstall() -> Result<()> {
    bail!(
        "`ferrocord untrust` is only implemented on Windows. Remove the \"{CA_COMMON_NAME}\" certificate from your trust store manually."
    );
}
