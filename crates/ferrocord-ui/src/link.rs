//! The overlay's end of the proxy link (see `ferrocord_core::link`).
//!
//! A thread of its own connects to the proxy's pipe, keeps what it sends in a
//! [`History`] the panel reads, and asks every window to redraw when something
//! changes. While the proxy isn't running it tries again every two seconds,
//! so starting or restarting the proxy needs nothing from the overlay.

use std::io::{BufRead, BufReader, Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ferrocord_core::link::{self, EmojiQuery, MAX_LINE, ToProxy, ToUi, VERSION};

use crate::history::History;
use crate::log::log;

/// The connection: a named pipe on Windows, a socket elsewhere.
#[cfg(windows)]
type Pipe = std::fs::File;
#[cfg(unix)]
type Pipe = std::os::unix::net::UnixStream;

/// How long to keep trying while the proxy takes another connection.
#[cfg(windows)]
const BUSY: Duration = Duration::from_secs(1);

#[cfg(windows)]
fn connect() -> std::io::Result<Pipe> {
    /// `ERROR_PIPE_BUSY`: someone else just took the pipe, and the proxy
    /// hasn't made the next one yet.
    const PIPE_BUSY: i32 = 231;
    let end = Instant::now() + BUSY;
    loop {
        match Pipe::options().read(true).write(true).open(link::PIPE_NAME) {
            Err(e) if e.raw_os_error() == Some(PIPE_BUSY) && Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(5));
            }
            result => return result,
        }
    }
}

#[cfg(unix)]
fn connect() -> std::io::Result<Pipe> {
    let path = link::socket_path()
        .ok_or_else(|| std::io::Error::other("no folder for the proxy's socket"))?;
    Pipe::connect(path)
}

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

/// Asks the proxy to take one ghost (a deleted message kept on screen) off
/// the screen. The link thread's connection is busy reading, and reads and
/// writes on one pipe handle wait for each other, so this makes a short
/// connection of its own, on a thread of its own: it waits until the proxy
/// says it's done, so the proxy isn't cut off mid-reply.
pub fn clear_ghost(message_id: String) {
    clear_ghosts(vec![message_id]);
}

/// The same for several ghosts at once.
pub fn clear_ghosts(message_ids: Vec<String>) {
    let Some(last) = message_ids.last().cloned() else {
        return;
    };
    std::thread::spawn(move || {
        let result = request(
            &ToProxy::ClearGhosts { message_ids },
            |reply| matches!(reply, ToUi::GhostsCleared { message_ids } if message_ids.contains(&last)),
        );
        match result {
            Ok(()) => log!("cleared a deleted message kept on screen"),
            Err(e) => log!("couldn't clear a deleted message kept on screen: {e}"),
        }
    });
}

/// How long before asking the proxy about the same channel again, while it
/// hasn't taken it in.
const VIEWING_RETRY: Duration = Duration::from_secs(3);

/// Tells the proxy which channel is on screen, if it thinks otherwise:
/// Phoenix shows a channel it has cached without a word to Discord. Like
/// [`clear_ghosts`], on a short connection and a thread of its own.
pub fn viewing(channel_id: &str) {
    static ASKED: Mutex<Option<(String, Instant)>> = Mutex::new(None);
    let known = with(|history, connected| {
        !connected || history.channel.as_ref().is_some_and(|c| c.id == channel_id)
    });
    if known != Some(false) {
        return;
    }
    let Ok(mut asked) = ASKED.lock() else { return };
    if asked
        .as_ref()
        .is_some_and(|(id, at)| id == channel_id && at.elapsed() < VIEWING_RETRY)
    {
        return;
    }
    *asked = Some((channel_id.to_owned(), Instant::now()));
    let channel_id = channel_id.to_owned();
    std::thread::spawn(move || {
        let id = channel_id.clone();
        let result = request(
            &ToProxy::Viewing { channel_id },
            |reply| matches!(reply, ToUi::Channel { channel: Some(c) } if c.id == id),
        );
        if let Err(e) = result {
            log!("couldn't tell the proxy which channel is on screen: {e}");
        }
    });
}

/// Goes back online, for CustomIdle's "Exit idle".
pub fn exit_idle() {
    std::thread::spawn(|| {
        if let Err(e) = request(&ToProxy::ExitIdle, |reply| {
            matches!(reply, ToUi::Idle { .. })
        }) {
            log!("couldn't go back online: {e}");
        }
    });
}

/// A custom emoji's markdown, if the proxy knows it. Waits for the answer.
pub fn emoji_markdown(emoji: &EmojiQuery) -> std::io::Result<Option<String>> {
    let mut answer = None;
    request(
        &ToProxy::Emoji {
            emoji: emoji.clone(),
        },
        |reply| match reply {
            ToUi::Emoji { emoji: e, markdown } if e == emoji => {
                answer = markdown.clone();
                true
            }
            _ => false,
        },
    )?;
    Ok(answer)
}

/// The PNG at `path` on Discord's CDN, fetched by the proxy. Waits for it.
pub fn image(path: &str) -> Option<Vec<u8>> {
    let mut answer = None;
    let result = request(
        &ToProxy::Image {
            path: path.to_owned(),
        },
        |reply| match reply {
            ToUi::Image { path: p, png } if p == path => {
                answer = png.as_deref().and_then(from_hex);
                true
            }
            _ => false,
        },
    );
    if let Err(e) = result {
        log!("couldn't get an avatar: {e}");
    }
    answer
}

fn from_hex(hex: &str) -> Option<Vec<u8>> {
    let digit = |b: u8| (b as char).to_digit(16);
    hex.as_bytes()
        .chunks(2)
        .map(|pair| {
            let [high, low] = pair else { return None };
            Some((digit(*high)? * 16 + digit(*low)?) as u8)
        })
        .collect()
}

/// Sends one request on a short connection of its own, and reads until
/// `done` says the proxy has answered it, so the proxy isn't cut off
/// mid-reply.
fn request(message: &ToProxy, mut done: impl FnMut(&ToUi) -> bool) -> std::io::Result<()> {
    let mut pipe = connect()?;
    let hello =
        link::encode(&ToProxy::Hello { version: VERSION }).map_err(std::io::Error::other)?;
    pipe.write_all(hello.as_bytes())?;
    let mut reader = BufReader::new(pipe.try_clone()?);
    let mut line = String::new();
    // Its hello, then its backlog; after those it reads requests.
    read(&mut reader, &mut line)?;
    read(&mut reader, &mut line)?;
    let request = link::encode(message).map_err(std::io::Error::other)?;
    pipe.write_all(request.as_bytes())?;
    while !done(&read(&mut reader, &mut line)?) {}
    Ok(())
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
        match connect() {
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
fn talk(mut pipe: Pipe) -> std::io::Result<()> {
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
fn read(reader: &mut BufReader<Pipe>, line: &mut String) -> std::io::Result<ToUi> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_reads_back() {
        assert_eq!(from_hex("89504e47"), Some(vec![0x89, 0x50, 0x4e, 0x47]));
        assert_eq!(from_hex("895"), None);
        assert_eq!(from_hex("zz"), None);
    }
}
