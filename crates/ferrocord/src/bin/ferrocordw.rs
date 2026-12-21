//! `ferrocordw`: a windowless front for `ferrocord.exe`, used by the Discord
//! shortcuts and the login entry that `ferrocord install` sets up.
//!
//! `ferrocord.exe` is a console program, so starting it from a shortcut would
//! flash a terminal. This stub is a GUI-subsystem program (no console of its
//! own) that starts `ferrocord.exe` next to it with the same arguments and no
//! window, sends its output to `<config>/ferrocord/<launch|proxy>.log`, and exits.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::fs::OpenOptions;
use std::process::{Command, Stdio};

use ferrocord_core::ca::default_ca_dir;

fn main() {
    let Ok(me) = std::env::current_exe() else {
        return;
    };
    let real = me.with_file_name(if cfg!(windows) {
        "ferrocord.exe"
    } else {
        "ferrocord"
    });
    let args: Vec<_> = std::env::args_os().skip(1).collect();

    let log_name = match args.first().and_then(|a| a.to_str()) {
        Some("launch") => "launch.log",
        _ => "proxy.log",
    };
    let log_path = default_ca_dir().ok().map(|d| d.join(log_name));

    let mut cmd = Command::new(&real);
    cmd.args(&args).stdin(Stdio::null());
    // Holds proxy logs, which never include message content. proxy.log is
    // truncated each start; launch.log is appended to, since an earlier `launch`
    // may still be the running proxy writing to it (reset once over 1 MB).
    let append = appends(
        log_name,
        log_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len()),
    );
    if let Some(path) = &log_path
        && let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_ok()
        && let Ok(out) = OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(path)
        && let Ok(err) = out.try_clone()
    {
        cmd.stdout(out).stderr(err);
    }
    // Its own process group, so Ctrl+C or closing the terminal `install` ran in
    // doesn't stop the proxy.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    // No window to report to, so a failure to start goes in the log.
    if let Err(e) = cmd.spawn()
        && let Some(path) = &log_path
    {
        let _ = std::fs::write(
            path,
            format!("ferrocordw: starting {}: {e}\n", real.display()),
        );
    }
}

/// Whether to append to the log (`len` is its current size, if it exists)
/// rather than start it afresh.
fn appends(log_name: &str, len: Option<u64>) -> bool {
    log_name == "launch.log" && len.is_some_and(|l| l < 1 << 20)
}

#[cfg(test)]
mod tests {
    use super::appends;

    #[test]
    fn launch_log_appends_until_1mb_proxy_log_never() {
        assert!(appends("launch.log", Some(10)));
        assert!(!appends("launch.log", Some(1 << 20)));
        assert!(!appends("launch.log", None));
        assert!(!appends("proxy.log", Some(10)));
    }
}
