//! Which Discord channel opened a proxy connection. The PAC sends every app's
//! Discord traffic to us, so to honour the channels chosen at install we look
//! up the process that owns the client's end of the socket (Windows TCP table,
//! `lsof` on macOS) and map its exe path to a channel. Linux has no PAC: only the
//! Discord that `launch` starts comes to us.

use std::net::SocketAddr;

/// The channel ("stable"/"canary"/"ptb") of the program connected from `peer`
/// to our listener at `local`. `None` if it isn't a Discord client under
/// `%LOCALAPPDATA%`, or the lookup fails.
#[cfg(not(target_os = "macos"))]
pub fn channel_of(peer: SocketAddr, local: SocketAddr) -> Option<&'static str> {
    let exe = exe_of(owner_pid(peer, local)?)?;
    channel_from_path(&exe, &std::env::var("LOCALAPPDATA").ok()?)
}

/// The channel of the program connected from `peer` to our listener at `local`.
/// `None` if it isn't Discord, or the lookup fails.
#[cfg(target_os = "macos")]
pub fn channel_of(peer: SocketAddr, local: SocketAddr) -> Option<&'static str> {
    let pid = crate::macos::socket_owner(&format!("{peer}->{local}"))?;
    crate::macos::channel_from_path(&crate::macos::exe_of(pid)?)
}

/// Whether the program at the far end of our connection `local → remote` is a
/// `ferrocord.exe`, i.e. the busy port is held by Ferrocord. Checks the file name
/// only, so a `cargo run` build and the installed one both count.
pub fn is_ferrocord(local: SocketAddr, remote: SocketAddr) -> bool {
    #[cfg(target_os = "linux")]
    return {
        let _ = local;
        listener_pid(remote).is_some_and(runs_ferrocord)
    };
    #[cfg(target_os = "macos")]
    return {
        let _ = local;
        crate::macos::socket_owner(&remote.to_string())
            .and_then(crate::macos::exe_of)
            .is_some_and(|exe| exe.rsplit('/').next() == Some("ferrocord"))
    };
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    return {
        let _ = (local, remote);
        true // shortcut: no owner lookup here; add one if install is ported.
    };
    #[cfg(windows)]
    // The holder's accepted socket is the row whose local end is `remote`.
    owner_pid(remote, local)
        .and_then(exe_of)
        .is_some_and(|exe| is_ferrocord_exe(&exe))
}

/// Whether a `ferrocord.exe` answers on `addr`, trying up to `tries` times
/// 200ms apart (a just-started proxy may not be listening yet).
pub fn ferrocord_listening(addr: &str, tries: u32) -> bool {
    for i in 0..tries {
        if let Ok(stream) = std::net::TcpStream::connect(addr)
            && let (Ok(local), Ok(remote)) = (stream.local_addr(), stream.peer_addr())
        {
            return is_ferrocord(local, remote);
        }
        if i + 1 < tries {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    false
}

#[cfg_attr(not(windows), allow(dead_code))]
fn is_ferrocord_exe(path: &str) -> bool {
    path.rsplit(['\\', '/'])
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("ferrocord.exe"))
}

/// `%LOCALAPPDATA%\<channel folder>\...` → that channel (any exe below it:
/// the stub, `phoenix-2.0.x\…`, `app-1.0.x\…`).
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn channel_from_path(exe: &str, local: &str) -> Option<&'static str> {
    let local = local.trim_end_matches('\\');
    // `get` instead of slicing: never panic on a multi-byte boundary.
    let head = exe.get(..local.len())?;
    if local.is_empty() || !head.eq_ignore_ascii_case(local) {
        return None;
    }
    // A file must sit below the folder, so `...\Local\Discord` alone is no match.
    let (folder, _) = exe
        .get(local.len()..)?
        .strip_prefix('\\')?
        .split_once('\\')?;
    crate::launch::CLIENTS
        .iter()
        .find(|(_, dir, _)| dir.eq_ignore_ascii_case(folder))
        .map(|(channel, _, _)| *channel)
}

/// PID owning the IPv4 TCP connection whose local end is `peer` and remote end
/// is `local` (our listener). The proxy only listens on 127.0.0.1.
#[cfg(windows)]
fn owner_pid(peer: SocketAddr, local: SocketAddr) -> Option<u32> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, TCP_TABLE_OWNER_PID_ALL,
    };
    use windows_sys::Win32::Networking::WinSock::AF_INET;

    let (SocketAddr::V4(peer), SocketAddr::V4(local)) = (peer, local) else {
        return None;
    };
    // u32 elements keep the table 4-byte aligned. Layout: entry count, then rows
    // of 6 u32s (state, local addr, local port, remote addr, remote port, pid).
    let mut buf: Vec<u32> = Vec::new();
    let mut size = 0u32;
    for _ in 0..4 {
        let ptr = if buf.is_empty() {
            std::ptr::null_mut()
        } else {
            buf.as_mut_ptr().cast()
        };
        // SAFETY: `ptr` is null or points to `size` writable bytes.
        let ret = unsafe {
            GetExtendedTcpTable(
                ptr,
                &mut size,
                0,
                AF_INET.into(),
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if ret == NO_ERROR && !buf.is_empty() {
            let count = *buf.first()? as usize;
            let addr = |a: u32| std::net::Ipv4Addr::from(a.to_ne_bytes());
            let port = |p: u32| u16::from_be(p as u16);
            return buf
                .get(1..)?
                .as_chunks::<6>()
                .0
                .iter()
                .take(count)
                .find(|r| {
                    addr(r[1]) == *peer.ip()
                        && port(r[2]) == peer.port()
                        && addr(r[3]) == *local.ip()
                        && port(r[4]) == local.port()
                })
                .map(|r| r[5]);
        }
        if ret != ERROR_INSUFFICIENT_BUFFER && ret != NO_ERROR {
            return None;
        }
        // The table can grow between calls; leave some room.
        buf.resize((size as usize).div_ceil(4) + 64, 0);
        size = (buf.len() * 4) as u32;
    }
    None
}

/// Full exe path of process `pid`.
#[cfg(windows)]
fn exe_of(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    // SAFETY: the handle is checked for null and always closed; `len` is the
    // buffer's capacity in u16s and comes back as the length written.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        (ok != 0).then(|| String::from_utf16_lossy(buf.get(..len as usize).unwrap_or(&[])))
    }
}

/// The process listening on `addr`. `None` if nothing is, or if it belongs to
/// another user, whose processes we can't look into.
#[cfg(target_os = "linux")]
fn listener_pid(addr: SocketAddr) -> Option<u32> {
    let table = std::fs::read_to_string("/proc/net/tcp").ok()?;
    let socket = format!("socket:[{}]", listener_inode(&table, addr)?);
    processes().find(|pid| {
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|to| to.as_os_str() == &*socket))
    })
}

/// The inode of the socket listening on `addr`, from the text of `/proc/net/tcp`.
#[cfg(target_os = "linux")]
fn listener_inode(table: &str, addr: SocketAddr) -> Option<&str> {
    let SocketAddr::V4(addr) = addr else {
        return None;
    };
    // The address is printed as the number it is in memory, the port as itself.
    let ip = u32::from_ne_bytes(addr.ip().octets());
    let want = format!("{ip:08X}:{:04X}", addr.port());
    const LISTEN: &str = "0A";
    table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        (*f.get(1)? == want && *f.get(3)? == LISTEN)
            .then(|| f.get(9).copied())
            .flatten()
    })
}

/// Every process ID.
#[cfg(target_os = "linux")]
pub fn processes() -> impl Iterator<Item = u32> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
}

/// Whether process `pid` is one of this user's and runs `ferrocord`.
#[cfg(target_os = "linux")]
pub fn runs_ferrocord(pid: u32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|exe| Some(exe.file_name()?.to_str()?.to_owned()))
        // The kernel's suffix once an upgrade has replaced the file.
        .is_some_and(|name| name.strip_suffix(" (deleted)").unwrap_or(&name) == "ferrocord")
}

#[cfg(not(any(windows, target_os = "macos")))]
fn owner_pid(_peer: SocketAddr, _local: SocketAddr) -> Option<u32> {
    None
}

#[cfg(not(any(windows, target_os = "macos")))]
fn exe_of(_pid: u32) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: &str = r"C:\Users\amy\AppData\Local";

    #[test]
    fn maps_exe_paths_to_channels() {
        for (exe, want) in [
            (
                r"C:\Users\amy\AppData\Local\DiscordCanary\phoenix-2.0.101493\DiscordCanary.exe",
                Some("canary"),
            ),
            (
                r"c:\users\AMY\appdata\local\Discord\app-1.0.9\Discord.exe",
                Some("stable"),
            ),
            (
                r"C:\Users\amy\AppData\Local\DiscordPTB\DiscordPTB.exe",
                Some("ptb"),
            ),
            (r"C:\Users\amy\AppData\Local\DiscordBotClient\x.exe", None), // not a channel folder
            (r"C:\Users\amy\AppData\Local\Discord", None),                // no file below it
            (r"C:\Program Files\Discord\Discord.exe", None),              // outside LOCALAPPDATA
            ("C:\\Üsers\\Discord.exe", None),                             // multi-byte, no panic
        ] {
            assert_eq!(channel_from_path(exe, LOCAL), want, "{exe}");
        }
        assert_eq!(channel_from_path(r"C:\x\Discord\a.exe", ""), None);
    }

    #[test]
    fn recognises_ferrocord_exe() {
        assert!(is_ferrocord_exe(r"C:\Users\amy\.cargo\bin\ferrocord.exe"));
        assert!(is_ferrocord_exe(
            r"C:\Dev\ferrocord\target\debug\FERROCORD.EXE"
        ));
        assert!(!is_ferrocord_exe(r"C:\tools\node.exe"));
        assert!(!is_ferrocord_exe(r"C:\tools\not-ferrocord.exe"));
    }

    /// A real loopback connection is found in the TCP table as ours.
    #[cfg(windows)]
    #[test]
    fn finds_own_process_for_loopback_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_side, peer) = listener.accept().unwrap();
        let pid = owner_pid(peer, server_side.local_addr().unwrap());
        assert_eq!(pid, Some(std::process::id()));
        assert!(exe_of(std::process::id()).is_some_and(|p| p.ends_with(".exe")));
        // The other direction, as `is_ferrocord` asks it: who holds the listener?
        let held_by = owner_pid(listener.local_addr().unwrap(), client.local_addr().unwrap());
        assert_eq!(held_by, Some(std::process::id()));
        // The test binary isn't named ferrocord.exe, so it doesn't count.
        assert!(!is_ferrocord(
            client.local_addr().unwrap(),
            listener.local_addr().unwrap()
        ));
        drop(client);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_the_process_listening_on_a_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        assert_eq!(listener_pid(addr), Some(std::process::id()));
        drop(listener);
        assert_eq!(listener_pid(addr), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn finds_own_process_for_loopback_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(addr).unwrap();
        let peer = client.local_addr().unwrap();
        let me = Some(std::process::id());
        assert_eq!(crate::macos::socket_owner(&addr.to_string()), me);
        assert_eq!(crate::macos::socket_owner(&format!("{peer}->{addr}")), me);
        assert_eq!(channel_of(peer, addr), None);
    }

    /// Another program (the test runner) holds the port: not our proxy, so
    /// install must not set the PAC and launch must not use it.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn port_held_by_another_program_is_not_our_proxy() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        assert!(!ferrocord_listening(&addr, 3));
    }
}
