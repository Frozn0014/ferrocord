//! A small append-only log at `%LOCALAPPDATA%\ferrocord\ui.log`, or
//! `~/.config/ferrocord/ui.log` on Linux. The host app
//! has no console, and the proxy link that would carry logs comes later.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static FILE: Mutex<Option<File>> = Mutex::new(None);

#[cfg(windows)]
fn dir() -> Option<std::path::PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(std::path::Path::new(&local).join("ferrocord"))
}

#[cfg(not(windows))]
fn dir() -> Option<std::path::PathBuf> {
    ferrocord_core::ca::current_ca_dir().ok()
}

pub fn write(message: &str) {
    // The tests would write in the real one.
    if cfg!(test) {
        return;
    }
    let Ok(mut file) = FILE.lock() else { return };
    if file.is_none() {
        let Some(dir) = dir() else { return };
        let _ = std::fs::create_dir_all(&dir);
        *file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("ui.log"))
            .ok();
    }
    if let Some(file) = file.as_mut() {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(file, "{secs} [pid {}] {message}", std::process::id());
    }
}

macro_rules! log {
    ($($arg:tt)*) => { $crate::log::write(&format!($($arg)*)) };
}
pub(crate) use log;
