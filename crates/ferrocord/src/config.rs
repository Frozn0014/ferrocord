//! Plugin config (milestone 6): a TOML file saying which plugins are on, polled
//! every 2s for live reload. All plugins stay constructed; the config only gates
//! dispatch, so toggling one keeps its state (e.g. MessageLogger's cache).
//!
//! shortcut: enable/disable only, no per-plugin settings — no built-in plugin
//! has any yet; add a settings table when one does.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use serde::Deserialize;

/// `config.toml` next to the CA, e.g. `%APPDATA%\ferrocord\config.toml`.
pub fn default_path(ca_dir: &Path) -> PathBuf {
    ca_dir.join("config.toml")
}

#[derive(Deserialize, Default, PartialEq)]
pub struct Config {
    #[serde(default)]
    plugins: HashMap<String, bool>,
}

impl Config {
    /// A plugin runs unless the config lists it as `false`, so a missing file
    /// (or a plugin nobody listed) runs everything.
    pub fn enabled(&self, name: &str) -> bool {
        self.plugins.get(name).copied().unwrap_or(true)
    }
}

/// Read the config, or defaults if it's missing. A malformed file is an error.
fn read(path: &Path) -> anyhow::Result<Config> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(toml::from_str(&text)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e.into()),
    }
}

/// Load once at startup, warning (not failing) on a bad file.
pub fn load(path: &Path) -> Config {
    read(path).unwrap_or_else(|e| {
        tracing::warn!(
            "config {}: {e}; using defaults (all plugins on)",
            path.display()
        );
        Config::default()
    })
}

/// Poll the file every 2s and swap `shared` when it changes. A bad edit keeps
/// the last good config, so a typo can't silently disable protection.
pub fn watch(path: PathBuf, shared: Arc<RwLock<Config>>) {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(2));
        loop {
            timer.tick().await;
            let next = match read(&path) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("config reload {}: {e}; keeping current", path.display());
                    continue;
                }
            };
            if *shared.read() != next {
                *shared.write() = next;
                tracing::info!("config reloaded from {}", path.display());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_false_is_off_absent_is_on() {
        let cfg: Config = toml::from_str("[plugins]\nSilentTyping = false\n").unwrap();
        assert!(!cfg.enabled("SilentTyping")); // listed false → off
        assert!(cfg.enabled("NoTrack")); // absent → on
    }

    #[test]
    fn empty_config_runs_everything() {
        assert!(Config::default().enabled("anything"));
    }
}
