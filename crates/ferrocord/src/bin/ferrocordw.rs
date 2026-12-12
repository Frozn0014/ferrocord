//! `ferrocordw`: a windowless front for `ferrocord.exe`, used by the Discord
//! shortcuts and the login entry that `ferrocord install` sets up.
//!
//! `ferrocord.exe` is a console program, so starting it from a shortcut would
//! flash a terminal. This stub is a GUI-subsystem program (no console of its
//! own) that starts `ferrocord.exe` next to it with the same arguments and no
//! window, sends its output to `<config>/ferrocord/<launch|proxy>.log`, and exits.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::fs::File;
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
    // Truncated each start; holds proxy logs, which never include message content.
    if let Some(path) = &log_path
        && let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_ok()
        && let Ok(out) = File::create(path)
        && let Ok(err) = out.try_clone()
    {
        cmd.stdout(out).stderr(err);
    }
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
