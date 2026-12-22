//! Accessibility for Discord alone.
//!
//! Phoenix describes its controls over AT-SPI only while the desktop says
//! accessibility is on (`IsEnabled` of `org.a11y.Status`, on the service
//! `org.a11y.Bus`). That switch is one for the whole desktop, is saved, and
//! makes every other app do the same work, so the overlay leaves it alone.
//! Instead Phoenix's session bus connections go through a relay in this
//! process. The relay passes everything on untouched but one name: where the
//! app asks for `org.a11y.Bus` it gets a service of ours, which says
//! accessibility is on and otherwise answers with what the real one says.
//!
//! The app then registers on the real accessibility bus, as it would if the
//! switch were on, and `anchor` reads it there.

use std::ffi::{CStr, CString};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

use crate::log::log;

/// The service the app asks for. Ours has a name as long, so swapping them
/// changes no lengths in a message.
const REAL: &[u8; 12] = b"org.a11y.Bus";
/// What comes before that name in a message's header where it's the interface
/// called: field 2, a string of 12 bytes. (Little-endian, as every client on
/// a machine we run on sends.)
const INTERFACE: &[u8; 8] = b"\x02\x01s\0\x0c\0\0\0";
const PATH: &str = "/org/a11y/bus";

/// How long the app's first connection waits for our service to be ready.
const READY_WAIT: Duration = Duration::from_secs(3);
/// How long bytes that may be the start of a name are held back for the rest.
const HOLD_MS: i32 = 5;

/// The relay's address, for the app.
static RELAY: OnceLock<CString> = OnceLock::new();
/// The session bus's own.
static BUS: OnceLock<String> = OnceLock::new();
/// Our service's name once it's up, or that it couldn't be.
static SERVICE: Mutex<Option<Option<[u8; 12]>>> = Mutex::new(None);
static READY: Condvar = Condvar::new();

/// The address the app should use for the session bus, if there's a relay.
pub fn relay_address() -> Option<&'static CStr> {
    RELAY.get().map(CString::as_c_str)
}

/// The accessibility bus's address, from the real service.
pub async fn accessibility_bus() -> zbus::Result<String> {
    let bus = connect().await?;
    bus.call_method(
        Some("org.a11y.Bus"),
        PATH,
        Some("org.a11y.Bus"),
        "GetAddress",
        &(),
    )
    .await?
    .body()
    .deserialize()
}

async fn connect() -> zbus::Result<zbus::Connection> {
    let address = BUS
        .get()
        .ok_or_else(|| zbus::Error::Failure("no session bus".into()))?;
    zbus::connection::Builder::address(address.as_str())
        .build()
        .await
}

/// Starts the relay and the service. Without a session bus we understand,
/// the app keeps its own, and there are no docked buttons.
pub fn start() {
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().or_else(|| {
        let dir = std::env::var("XDG_RUNTIME_DIR").ok()?;
        Some(format!("unix:path={dir}/bus"))
    });
    let Some((address, target)) = address.and_then(|a| {
        let target = socket(&a)?;
        Some((a, target))
    }) else {
        log!("no session bus the overlay can relay, so no docked buttons");
        return;
    };
    // In the abstract namespace: no file to leave behind. Anyone may connect
    // to such a socket, so `serve` turns other processes away.
    let name = format!("ferrocord-bus-{}", std::process::id());
    let listener =
        SocketAddr::from_abstract_name(&name).and_then(|local| UnixListener::bind_addr(&local));
    let listener = match listener {
        Ok(listener) => listener,
        Err(e) => {
            log!("couldn't start the session bus relay, so no docked buttons: {e}");
            return;
        }
    };
    let _ = BUS.set(address);
    if let Ok(relay) = CString::new(format!("unix:abstract={name}")) {
        let _ = RELAY.set(relay);
    }
    spawn("ferrocord-bus", move || serve(&listener, &target));
    spawn("ferrocord-a11y", || {
        let result = zbus::block_on(service());
        if let Err(e) = result {
            log!("couldn't switch accessibility on for Discord, so no docked buttons: {e}");
        }
        ready(None);
    });
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        log!("couldn't start {name}: {e}");
    }
}

/// The socket in a D-Bus address, if it has one we can relay to.
fn socket(address: &str) -> Option<SocketAddr> {
    address.split(';').find_map(|one| {
        let keys = one.strip_prefix("unix:")?;
        keys.split(',').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            // Percent-escapes only stand for unusual characters.
            if value.contains('%') {
                return None;
            }
            match key {
                "path" => SocketAddr::from_pathname(value).ok(),
                "abstract" => SocketAddr::from_abstract_name(value).ok(),
                _ => None,
            }
        })
    })
}

/// Says how our service turned out; only the first word counts.
fn ready(name: Option<[u8; 12]>) {
    if let Ok(mut service) = SERVICE.lock() {
        service.get_or_insert(name);
        READY.notify_all();
    }
}

/// Our service's name, once it's up. `None` if it isn't.
fn service_name() -> Option<[u8; 12]> {
    let service = SERVICE.lock().ok()?;
    let (service, _) = READY
        .wait_timeout_while(service, READY_WAIT, |s| s.is_none())
        .ok()?;
    (*service).flatten()
}

struct Address(String);

#[zbus::interface(name = "org.a11y.Bus")]
impl Address {
    fn get_address(&self) -> String {
        self.0.clone()
    }
}

struct Status {
    screen_reader: bool,
}

#[zbus::interface(name = "org.a11y.Status")]
impl Status {
    #[zbus(property)]
    fn is_enabled(&self) -> bool {
        true
    }

    /// Whether a screen reader runs, as the desktop says: the app may act
    /// differently for one.
    #[zbus(property)]
    fn screen_reader_enabled(&self) -> bool {
        self.screen_reader
    }
}

/// Runs our stand-in for `org.a11y.Bus` for as long as the app does.
async fn service() -> zbus::Result<()> {
    let address = accessibility_bus().await?;
    let bus = connect().await?;
    let screen_reader = screen_reader(&bus).await;
    bus.object_server().at(PATH, Address(address)).await?;
    bus.object_server()
        .at(PATH, Status { screen_reader })
        .await?;
    let name = format!("org.f{}.Bus", base36(std::process::id()));
    bus.request_name(name.as_str()).await?;
    let mut bytes = [0; 12];
    bytes.copy_from_slice(name.as_bytes());
    log!("accessibility is on for Discord only");
    ready(Some(bytes));
    std::future::pending::<()>().await;
    Ok(())
}

async fn screen_reader(bus: &zbus::Connection) -> bool {
    let reply = bus
        .call_method(
            Some("org.a11y.Bus"),
            PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.Status", "ScreenReaderEnabled"),
        )
        .await;
    reply
        .ok()
        .and_then(|r| r.body().deserialize::<zbus::OwnedVariant>().ok())
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

/// The number's last three base 36 digits.
fn base36(n: u32) -> String {
    [n / 36 / 36, n / 36, n]
        .iter()
        .filter_map(|d| char::from_digit(d % 36, 36))
        .collect()
}

fn serve(listener: &UnixListener, target: &SocketAddr) {
    for client in listener.incoming() {
        let Ok(client) = client else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if peer(&client) != Some(std::process::id()) {
            continue;
        }
        let target = target.clone();
        spawn("ferrocord-relay", move || {
            let name = service_name();
            match UnixStream::connect_addr(&target) {
                Ok(server) => relay(&client, &server, name),
                Err(e) => log!("couldn't reach the session bus: {e}"),
            }
        });
    }
}

/// The process at the socket's other end.
fn peer(socket: &UnixStream) -> Option<u32> {
    let mut who = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut size = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the buffer is valid for the size given.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut who).cast(),
            &mut size,
        )
    };
    (result == 0).then_some(who.pid as u32)
}

/// Passes bytes and file descriptors both ways until either side closes.
fn relay(client: &UnixStream, server: &UnixStream, name: Option<[u8; 12]>) {
    let mut renamer = name.map(Renamer::new);
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let held = renamer.as_ref().is_some_and(|r| !r.held.is_empty());
        let mut fds = [client, server].map(|s| libc::pollfd {
            fd: s.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        // SAFETY: the array is valid for its length.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, if held { HOLD_MS } else { -1 }) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if n == 0 {
            // Nothing followed, so it wasn't the start of the name.
            let rest = renamer.as_mut().map(|r| std::mem::take(&mut r.held));
            if send(server.as_raw_fd(), &rest.unwrap_or_default(), &[]).is_err() {
                return;
            }
            continue;
        }
        if fds[0].revents != 0 {
            let Ok((n, passed)) = receive(client.as_raw_fd(), &mut buffer) else {
                return;
            };
            if n == 0 {
                return;
            }
            let sent = match &mut renamer {
                Some(renamer) => {
                    let out = renamer.pass(&buffer[..n]);
                    // Descriptors need a byte to go with.
                    let out = if out.is_empty() && !passed.is_empty() {
                        std::mem::take(&mut renamer.held)
                    } else {
                        out
                    };
                    send(server.as_raw_fd(), &out, &passed)
                }
                None => send(server.as_raw_fd(), &buffer[..n], &passed),
            };
            if sent.is_err() {
                return;
            }
        }
        if fds[1].revents != 0 {
            match receive(server.as_raw_fd(), &mut buffer) {
                Ok((n, passed)) if n > 0 => {
                    if send(client.as_raw_fd(), &buffer[..n], &passed).is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    }
}

/// Swaps [`REAL`] for our service's name in what the app sends, also where
/// it's split between two reads.
struct Renamer {
    to: [u8; 12],
    /// The last bytes sent on, to tell what the next ones are.
    before: Vec<u8>,
    /// The end of the last read, if it may be the start of the name.
    held: Vec<u8>,
}

impl Renamer {
    fn new(to: [u8; 12]) -> Self {
        Renamer {
            to,
            before: Vec::new(),
            held: Vec::new(),
        }
    }

    /// What to send on, now that `bytes` came in.
    fn pass(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = std::mem::take(&mut self.before);
        let sent = out.len();
        out.append(&mut self.held);
        out.extend_from_slice(bytes);
        let mut at = sent;
        while at + REAL.len() <= out.len() {
            if out[at..].starts_with(REAL) {
                // The service's interface has the same name, and keeps it.
                if !out[..at].ends_with(INTERFACE) {
                    out[at..at + REAL.len()].copy_from_slice(&self.to);
                }
                at += REAL.len();
            } else {
                at += 1;
            }
        }
        let split = (1..REAL.len())
            .rev()
            .find(|&n| out.len() - sent >= n && out.ends_with(&REAL[..n]));
        if let Some(n) = split {
            self.held = out.split_off(out.len() - n);
        }
        self.before = out[out.len().saturating_sub(INTERFACE.len())..].to_vec();
        out.split_off(sent)
    }
}

/// The most descriptors one message may carry on a Unix socket.
const MAX_FDS: usize = 253;
const CONTROL: usize = 1040;

#[repr(align(8))]
struct Control([u8; CONTROL]);

fn receive(fd: RawFd, buffer: &mut [u8]) -> std::io::Result<(usize, Vec<OwnedFd>)> {
    let mut control = Control([0; CONTROL]);
    let mut iov = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    // SAFETY: a zeroed `msghdr` is valid and empty.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.0.as_mut_ptr().cast();
    message.msg_controllen = CONTROL as _;
    let n = loop {
        // SAFETY: the message points at the buffers above.
        let n = unsafe { libc::recvmsg(fd, &mut message, libc::MSG_CMSG_CLOEXEC) };
        if n >= 0 {
            break n as usize;
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != ErrorKind::Interrupted {
            return Err(e);
        }
    };
    let mut fds = Vec::new();
    // SAFETY: the kernel filled the control buffer; the macros walk it, and
    // each descriptor in it is new and ours.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&message);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let bytes = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let data = libc::CMSG_DATA(c).cast::<RawFd>();
                for i in 0..bytes / size_of::<RawFd>() {
                    fds.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                }
            }
            c = libc::CMSG_NXTHDR(&message, c);
        }
    }
    Ok((n, fds))
}

fn send(fd: RawFd, mut bytes: &[u8], fds: &[OwnedFd]) -> std::io::Result<()> {
    let mut fds = &fds[..fds.len().min(MAX_FDS)];
    while !bytes.is_empty() {
        let mut control = Control([0; CONTROL]);
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr().cast_mut().cast(),
            iov_len: bytes.len(),
        };
        // SAFETY: a zeroed `msghdr` is valid and empty.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        if !fds.is_empty() {
            let size = size_of_val(fds) as u32;
            message.msg_control = control.0.as_mut_ptr().cast();
            // SAFETY: the control buffer has room for `MAX_FDS` descriptors.
            unsafe {
                message.msg_controllen = libc::CMSG_SPACE(size) as _;
                let c = libc::CMSG_FIRSTHDR(&message);
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = libc::SCM_RIGHTS;
                (*c).cmsg_len = libc::CMSG_LEN(size) as _;
                let data = libc::CMSG_DATA(c).cast::<RawFd>();
                for (i, f) in fds.iter().enumerate() {
                    data.add(i).write_unaligned(f.as_raw_fd());
                }
            }
        }
        // SAFETY: the message points at the buffers above, only read.
        let n = unsafe { libc::sendmsg(fd, &message, libc::MSG_NOSIGNAL) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        bytes = &bytes[n as usize..];
        // They went with the first byte.
        fds = &[];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn the_name_is_swapped_wherever_reads_split_it() {
        let to = *b"org.fabc.Bus";
        let text = b"..org.a11y.Bus..org.a11y.Status..org.a11y.Bus";
        let want = b"..org.fabc.Bus..org.a11y.Status..org.fabc.Bus";
        for split in 0..=text.len() {
            let mut r = Renamer::new(to);
            let mut out = r.pass(&text[..split]);
            out.extend(r.pass(&text[split..]));
            assert!(r.held.is_empty());
            assert_eq!(out, want, "split at {split}");
        }
        // The interface keeps its name; the destination doesn't.
        let text = b"\x02\x01s\0\x0c\0\0\0org.a11y.Bus\0\x06\x01s\0\x0c\0\0\0org.a11y.Bus";
        let want = b"\x02\x01s\0\x0c\0\0\0org.a11y.Bus\0\x06\x01s\0\x0c\0\0\0org.fabc.Bus";
        for split in 0..=text.len() {
            let mut r = Renamer::new(to);
            let mut out = r.pass(&text[..split]);
            out.extend(r.pass(&text[split..]));
            assert_eq!(out, want, "split at {split}");
        }
        // Held back until it's clear, never lost.
        let mut r = Renamer::new(to);
        assert_eq!(r.pass(b"xorg.a"), b"x");
        assert_eq!(r.pass(b"!"), b"org.a!");
    }

    #[test]
    fn service_names_are_as_long_as_the_real_one() {
        for pid in [0, 35, 36, 51_043, u32::MAX] {
            assert_eq!(format!("org.f{}.Bus", base36(pid)).len(), REAL.len());
        }
    }

    #[test]
    fn addresses_with_a_socket_are_understood() {
        let path = socket("unix:path=/run/user/1000/bus,guid=ab").unwrap();
        assert_eq!(
            path.as_pathname().unwrap().to_str(),
            Some("/run/user/1000/bus")
        );
        assert!(socket("tcp:host=x;unix:abstract=/tmp/dbus-1").is_some());
        assert!(socket("tcp:host=localhost,port=1").is_none());
        assert!(socket("unix:path=/a%20b").is_none());
    }

    #[test]
    fn bytes_and_descriptors_go_through_both_ways() {
        let (app, client) = UnixStream::pair().unwrap();
        let (server, bus) = UnixStream::pair().unwrap();
        let relay = std::thread::spawn(move || relay(&client, &server, Some(*b"org.fabc.Bus")));
        let (mut kept, passed) = UnixStream::pair().unwrap();
        send(app.as_raw_fd(), b"to org.a11y.Bus o", &[passed.into()]).unwrap();
        let mut buffer = [0; 64];
        let (n, fds) = receive(bus.as_raw_fd(), &mut buffer).unwrap();
        assert_eq!(&buffer[..n], b"to org.fabc.Bus ");
        // The "o" follows once nothing else does.
        let (n, _) = receive(bus.as_raw_fd(), &mut buffer).unwrap();
        assert_eq!(&buffer[..n], b"o");
        let mut got = UnixStream::from(fds.into_iter().next().unwrap());
        got.write_all(b"hi").unwrap();
        let mut hi = [0; 2];
        kept.read_exact(&mut hi).unwrap();
        assert_eq!(&hi, b"hi");
        // Untouched on the way back.
        (&bus).write_all(b"org.a11y.Bus").unwrap();
        let (n, _) = receive(app.as_raw_fd(), &mut buffer).unwrap();
        assert_eq!(&buffer[..n], b"org.a11y.Bus");
        drop(app);
        relay.join().unwrap();
    }
}
