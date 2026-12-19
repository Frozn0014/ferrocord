//! The overlay's end of the proxy link (see `ferrocord_core::link`).
//!
//! A thread of its own connects to the proxy's pipe, keeps what it sends in a
//! [`History`] the panel reads, and asks every window to redraw when something
//! changes. While the proxy isn't running it tries again every two seconds,
//! so starting or restarting the proxy needs nothing from the overlay.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ferrocord_core::link::{self, MAX_LINE, PIPE_NAME, ToProxy, ToUi, VERSION};

use crate::history::History;
use crate::log::log;

/// How long to wait before trying the pipe again.
const RETRY: Duration = Duration::from_secs(2);

struct Linked {
    connected: bool,
    history: History,
}

static LINKED: Mutex<Linked> = Mutex::new(Linked {
    connected: false,
    history: History::new(),
});

/// Runs `f` on what the proxy sent, and whether it's connected now.
pub fn with<R>(f: impl FnOnce(&History, bool) -> R) -> Option<R> {
    let linked = LINKED.lock().ok()?;
    Some(f(&linked.history, linked.connected))
}

/// Starts the link thread, once.
pub fn start() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if !STARTED.swap(true, Ordering::Relaxed) {
        std::thread::spawn(run);
    }
}

fn run() {
    // Logged only when it changes, not on every retry.
    let mut last_error = String::new();
    loop {
        match File::options().read(true).write(true).open(PIPE_NAME) {
            Ok(pipe) => {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| talk(pipe)));
                set_connected(false);
                match result {
                    Ok(Ok(())) => log!("proxy link closed"),
                    Ok(Err(e)) => log!("proxy link lost: {e}"),
                    Err(_) => {
                        log!("proxy link panicked; stopping it");
                        return;
                    }
                }
                last_error.clear();
            }
            Err(e) => {
                let e = e.to_string();
                if e != last_error {
                    log!("proxy link not available yet: {e}");
                    last_error = e;
                }
            }
        }
        std::thread::sleep(RETRY);
    }
}

/// One connection, until the proxy goes away.
fn talk(mut pipe: File) -> std::io::Result<()> {
    let hello =
        link::encode(&ToProxy::Hello { version: VERSION }).map_err(std::io::Error::other)?;
    pipe.write_all(hello.as_bytes())?;
    let mut reader = BufReader::new(pipe);
    let mut line = String::new();
    match read(&mut reader, &mut line)? {
        ToUi::Hello { version } if version == VERSION => {}
        ToUi::Hello { version } => {
            return Err(std::io::Error::other(format!(
                "the proxy speaks version {version}, the overlay {VERSION}"
            )));
        }
        other => return Err(std::io::Error::other(format!("expected hello: {other:?}"))),
    }
    log!("proxy link connected");
    set_connected(true);
    loop {
        let message = read(&mut reader, &mut line)?;
        if let Ok(mut linked) = LINKED.lock() {
            linked.history.apply(message);
        }
        crate::window::wake_all();
    }
}

/// Reads one message. A line that doesn't parse is an error: the two ends
/// share their types, so it means a broken peer.
fn read(reader: &mut BufReader<File>, line: &mut String) -> std::io::Result<ToUi> {
    line.clear();
    let n = reader.by_ref().take(MAX_LINE as u64).read_line(line)?;
    if n == 0 {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    if !line.ends_with('\n') {
        return Err(std::io::Error::other("line too long"));
    }
    link::decode(line).map_err(std::io::Error::other)
}

fn set_connected(connected: bool) {
    if let Ok(mut linked) = LINKED.lock() {
        linked.connected = connected;
    }
    crate::window::wake_all();
}
