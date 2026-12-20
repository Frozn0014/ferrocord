//! The proxy's end of the overlay link (see `ferrocord_core::link`).
//!
//! [`ClientState`] is what the proxy knows about the client beyond single
//! messages: the channel you're on, channel names, and the deleted and edited
//! messages MessageLogger saw. The REST and gateway paths feed it and the pipe
//! server reads it. There's one per process, [`client`], like the gateway's
//! `SEEN_READY`.

use std::collections::{HashMap, VecDeque};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ferrocord_core::link::{Change, Channel, Ghost, KeywordHit, Logged, ToUi};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::broadcast;

/// The overlay keeps at most this many deleted and edited messages.
const ENTRIES_CAP: usize = 1000;

/// Updates queued for a slow overlay before it falls behind and is sent the
/// whole backlog again instead.
const UPDATES_CAP: usize = 256;

static CLIENT: LazyLock<ClientState> = LazyLock::new(ClientState::new);

/// The process's client state.
pub fn client() -> &'static ClientState {
    &CLIENT
}

pub struct ClientState {
    inner: Mutex<Inner>,
    updates: broadcast::Sender<ToUi>,
    /// Overlays connected right now.
    overlays: AtomicUsize,
}

#[derive(Default)]
struct Inner {
    /// Oldest first, at most [`ENTRIES_CAP`].
    entries: VecDeque<Logged>,
    /// Deleted messages kept on screen, oldest first, at most [`ENTRIES_CAP`].
    ghosts: VecDeque<Ghost>,
    /// Messages with your keywords, oldest first, at most [`ENTRIES_CAP`].
    keywords: VecDeque<KeywordHit>,
    current: Option<String>,
    /// Display names by channel id.
    channels: HashMap<String, String>,
    /// Guild names by guild id.
    guilds: HashMap<String, String>,
}

impl ClientState {
    fn new() -> Self {
        ClientState {
            inner: Mutex::new(Inner::default()),
            updates: broadcast::channel(UPDATES_CAP).0,
            overlays: AtomicUsize::new(0),
        }
    }

    /// Whether an overlay is connected, which draws ghosts' text in red.
    pub fn overlay_connected(&self) -> bool {
        self.overlays.load(Ordering::Relaxed) > 0
    }

    /// ReviveDeleted kept a deleted message on screen.
    pub fn ghost(&self, channel_id: &str, message_id: &str) {
        let ghost = Ghost {
            channel_id: channel_id.to_owned(),
            message_id: message_id.to_owned(),
        };
        let mut inner = self.inner.lock();
        inner.ghosts.push_back(ghost.clone());
        if inner.ghosts.len() > ENTRIES_CAP {
            inner.ghosts.pop_front();
        }
        let _ = self.updates.send(ToUi::Ghost { ghost });
    }

    /// KeywordLogger found `keyword` in someone else's message.
    pub fn keyword(&self, channel_id: &str, message_id: &str, keyword: &str) {
        let hit = KeywordHit {
            channel_id: channel_id.to_owned(),
            message_id: message_id.to_owned(),
            keyword: keyword.to_owned(),
        };
        let mut inner = self.inner.lock();
        inner.keywords.push_back(hit.clone());
        if inner.keywords.len() > ENTRIES_CAP {
            inner.keywords.pop_front();
        }
        let _ = self.updates.send(ToUi::Keyword { hit });
    }

    /// Forgets the ghosts with these message ids and returns them, for the
    /// gateway to delete from the client's screen. The overlay always hears
    /// back, even when none were left, so it isn't left waiting.
    pub fn take_ghosts(&self, message_ids: &[String]) -> Vec<Ghost> {
        let mut inner = self.inner.lock();
        let (taken, kept): (Vec<Ghost>, Vec<Ghost>) = std::mem::take(&mut inner.ghosts)
            .into_iter()
            .partition(|g| message_ids.contains(&g.message_id));
        inner.ghosts = kept.into();
        drop(inner);
        let _ = self.updates.send(ToUi::GhostsCleared {
            message_ids: message_ids.to_vec(),
        });
        taken
    }

    /// A REST request the client made. Opening a channel loads its messages,
    /// and typing, sending and marking read happen in the channel on screen,
    /// so any of those says which channel you're on.
    pub fn on_request(&self, method: &str, path: &str) {
        let Some(id) = viewed_channel(method, path) else {
            return;
        };
        let mut inner = self.inner.lock();
        if inner.current.as_deref() == Some(id) {
            return;
        }
        inner.current = Some(id.to_owned());
        let channel = Some(inner.channel(id));
        // No overlay connected is not an error.
        let _ = self.updates.send(ToUi::Channel { channel });
    }

    /// A gateway dispatch from Discord, before any plugin sees it: learns the
    /// names of channels.
    pub fn on_gateway_event(&self, event: &str, data: &Value) {
        let mut inner = self.inner.lock();
        match event {
            "READY" => {
                let users: HashMap<&str, &str> = array(data, "users")
                    .filter_map(|u| Some((str_field(u, "id")?, user_name(u)?)))
                    .collect();
                for guild in array(data, "guilds") {
                    inner.learn_guild(guild);
                }
                for channel in array(data, "private_channels") {
                    inner.learn_private(channel, &users);
                }
            }
            "GUILD_CREATE" | "GUILD_UPDATE" => inner.learn_guild(data),
            "CHANNEL_CREATE" | "CHANNEL_UPDATE" | "THREAD_CREATE" | "THREAD_UPDATE" => {
                if data.get("guild_id").is_some() {
                    let guild = inner.guild_suffix(data);
                    inner.learn_guild_channel(data, guild.as_deref());
                } else {
                    inner.learn_private(data, &HashMap::new());
                }
            }
            _ => {}
        }
    }

    /// MessageLogger saw a message deleted or edited.
    pub fn logged(&self, channel_id: &str, message_id: &str, author: &str, change: Change) {
        let mut inner = self.inner.lock();
        let entry = Logged {
            ts: unix_millis(),
            channel: inner.channel(channel_id),
            message_id: message_id.to_owned(),
            author: author.to_owned(),
            change,
        };
        inner.entries.push_back(entry.clone());
        if inner.entries.len() > ENTRIES_CAP {
            inner.entries.pop_front();
        }
        let _ = self.updates.send(ToUi::Logged { entry });
    }

    /// Everything held now, and the updates that follow it, with nothing lost
    /// between the two.
    pub fn subscribe(&self) -> (ToUi, broadcast::Receiver<ToUi>) {
        let inner = self.inner.lock();
        let receiver = self.updates.subscribe();
        (inner.backlog(), receiver)
    }

    /// Everything held now, for an overlay that fell behind.
    pub fn backlog(&self) -> ToUi {
        self.inner.lock().backlog()
    }
}

impl Inner {
    fn channel(&self, id: &str) -> Channel {
        Channel {
            id: id.to_owned(),
            name: self.channels.get(id).cloned(),
        }
    }

    fn backlog(&self) -> ToUi {
        ToUi::Backlog {
            // Names learned after a message was logged fill in here.
            entries: self
                .entries
                .iter()
                .map(|e| {
                    let mut e = e.clone();
                    if e.channel.name.is_none() {
                        e.channel = self.channel(&e.channel.id);
                    }
                    e
                })
                .collect(),
            channel: self.current.as_deref().map(|id| self.channel(id)),
            ghosts: self.ghosts.iter().cloned().collect(),
            keywords: self.keywords.iter().cloned().collect(),
        }
    }

    /// A guild object, from READY or GUILD_CREATE. Phoenix's READY may keep
    /// the guild's own fields under `properties`.
    fn learn_guild(&mut self, guild: &Value) {
        let name = str_field(guild, "name")
            .or_else(|| guild.get("properties").and_then(|p| str_field(p, "name")));
        if let (Some(id), Some(name)) = (str_field(guild, "id"), name) {
            self.guilds.insert(id.to_owned(), name.to_owned());
        }
        let suffix = name.map(str::to_owned);
        for channel in array(guild, "channels").chain(array(guild, "threads")) {
            self.learn_guild_channel(channel, suffix.as_deref());
        }
    }

    /// The name of the guild a channel belongs to, if known.
    fn guild_suffix(&self, channel: &Value) -> Option<String> {
        let guild = str_field(channel, "guild_id")?;
        self.guilds.get(guild).cloned()
    }

    fn learn_guild_channel(&mut self, channel: &Value, guild: Option<&str>) {
        let (Some(id), Some(name)) = (str_field(channel, "id"), str_field(channel, "name")) else {
            return;
        };
        let shown = match guild {
            Some(guild) => format!("#{name} · {guild}"),
            None => format!("#{name}"),
        };
        self.channels.insert(id.to_owned(), shown);
    }

    /// A DM or group DM. Recipients come as objects (`recipients`) or, in
    /// READY, as ids (`recipient_ids`) to look up in `users`.
    fn learn_private(&mut self, channel: &Value, users: &HashMap<&str, &str>) {
        let Some(id) = str_field(channel, "id") else {
            return;
        };
        let mut names: Vec<&str> = array(channel, "recipients").filter_map(user_name).collect();
        names.extend(
            array(channel, "recipient_ids")
                .filter_map(Value::as_str)
                .filter_map(|id| users.get(id).copied()),
        );
        let shown = match str_field(channel, "name").filter(|n| !n.is_empty()) {
            Some(name) => name.to_owned(),
            None if names.is_empty() => return,
            None => names
                .iter()
                .map(|n| format!("@{n}"))
                .collect::<Vec<_>>()
                .join(", "),
        };
        self.channels.insert(id.to_owned(), shown);
    }
}

/// The channel a request shows you're looking at:
/// `GET …/channels/{id}/messages`, `POST …/channels/{id}/typing`,
/// `POST …/channels/{id}/messages` and `POST …/channels/{id}/messages/{m}/ack`.
fn viewed_channel<'a>(method: &str, path: &'a str) -> Option<&'a str> {
    let (_, rest) = path.split_once("/channels/")?;
    let mut parts = rest.split('/');
    let id = parts.next().filter(|id| is_snowflake(id))?;
    let tail: Vec<&str> = parts.collect();
    let viewing = match (method, tail.as_slice()) {
        ("GET", ["messages"]) => true,
        ("POST", ["typing"] | ["messages"]) => true,
        ("POST", ["messages", message, "ack"]) => is_snowflake(message),
        _ => false,
    };
    viewing.then_some(id)
}

fn is_snowflake(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn array<'a>(data: &'a Value, field: &str) -> impl Iterator<Item = &'a Value> {
    data.get(field)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn str_field<'a>(data: &'a Value, field: &str) -> Option<&'a str> {
    data.get(field).and_then(Value::as_str)
}

/// A user's display name, else their username.
fn user_name(user: &Value) -> Option<&str> {
    str_field(user, "global_name").or_else(|| str_field(user, "username"))
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The named pipe server. Only built on Windows, where the overlay runs.
#[cfg(windows)]
pub mod pipe {
    use std::time::Duration;

    use ferrocord_core::link::{self, MAX_LINE, PIPE_NAME, ToProxy, ToUi, VERSION};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use tokio::sync::broadcast::error::RecvError;

    use std::sync::atomic::Ordering;

    use super::ClientState;

    /// How long a connected overlay has to say hello.
    const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

    /// Accepts overlays for as long as the proxy runs. A failure here only
    /// costs the overlay its link; the proxy carries on.
    pub async fn serve(state: &'static ClientState) {
        serve_at(PIPE_NAME, state).await
    }

    async fn serve_at(name: &str, state: &'static ClientState) {
        let security = match UserOnly::new() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("overlay link off: {e}");
                return;
            }
        };
        let mut first = true;
        loop {
            let server = match security.create(name, first) {
                Ok(server) => server,
                // Someone else holds the name: don't talk to their pipe.
                Err(e) if first => {
                    tracing::warn!("overlay link off: creating {name}: {e}");
                    return;
                }
                Err(e) => {
                    tracing::warn!("overlay link: creating {name}: {e}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
            if first {
                tracing::info!("overlay link on {name}");
                first = false;
            }
            if let Err(e) = server.connect().await {
                tracing::debug!("overlay link: connect: {e}");
                continue;
            }
            tokio::spawn(async move {
                match talk(server, state).await {
                    Ok(()) => tracing::info!("overlay disconnected"),
                    Err(e) => tracing::info!("overlay disconnected: {e}"),
                }
            });
        }
    }

    /// One connected overlay, until it goes away.
    async fn talk(pipe: NamedPipeServer, state: &ClientState) -> std::io::Result<()> {
        let (read, mut write) = tokio::io::split(pipe);
        let mut read = BufReader::new(read);
        let mut line = String::new();
        tokio::time::timeout(
            HELLO_TIMEOUT,
            (&mut read).take(MAX_LINE as u64).read_line(&mut line),
        )
        .await
        .map_err(|_| std::io::Error::other("no hello"))??;
        match link::decode::<ToProxy>(&line) {
            Ok(ToProxy::Hello { version }) if version == VERSION => {}
            Ok(ToProxy::Hello { version }) => {
                return Err(std::io::Error::other(format!(
                    "overlay speaks version {version}, the proxy {VERSION}"
                )));
            }
            Ok(ToProxy::ClearGhosts { .. }) => return Err(std::io::Error::other("no hello")),
            Err(e) => return Err(std::io::Error::other(format!("bad hello: {e}"))),
        }
        tracing::info!("overlay connected");
        let _counted = Counted::new(state);
        send(&mut write, &ToUi::Hello { version: VERSION }).await?;
        let (backlog, mut updates) = state.subscribe();
        send(&mut write, &backlog).await?;
        // Reading a line can't be cut short safely, so it happens on a task
        // of its own, which hands each request over whole.
        let (requests_tx, mut requests) = tokio::sync::mpsc::channel(8);
        let reader = tokio::spawn(async move {
            loop {
                line.clear();
                let request = match (&mut read).take(MAX_LINE as u64).read_line(&mut line).await {
                    Ok(0) => return,
                    Ok(_) => link::decode::<ToProxy>(&line)
                        .map_err(|e| std::io::Error::other(format!("bad message: {e}"))),
                    Err(e) => Err(e),
                };
                let failed = request.is_err();
                if requests_tx.send(request).await.is_err() || failed {
                    return;
                }
            }
        });
        let _stop_reader = AbortOnDrop(reader);
        loop {
            tokio::select! {
                request = requests.recv() => match request {
                    // The overlay went away.
                    None => return Ok(()),
                    Some(Err(e)) => return Err(e),
                    Some(Ok(ToProxy::ClearGhosts { message_ids })) => {
                        let ghosts = state.take_ghosts(&message_ids);
                        tracing::info!("overlay cleared {} ghost(s)", ghosts.len());
                        crate::gateway::delete_ghosts(&ghosts);
                    }
                    Some(Ok(ToProxy::Hello { .. })) => {}
                },
                update = updates.recv() => match update {
                    Ok(message) => send(&mut write, &message).await?,
                    Err(RecvError::Lagged(_)) => send(&mut write, &state.backlog()).await?,
                    Err(RecvError::Closed) => return Ok(()),
                },
            }
        }
    }

    /// Stops a task when dropped.
    struct AbortOnDrop(tokio::task::JoinHandle<()>);

    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    /// Counts one connected overlay for as long as it's held.
    struct Counted<'a>(&'a ClientState);

    impl<'a> Counted<'a> {
        fn new(state: &'a ClientState) -> Self {
            state.overlays.fetch_add(1, Ordering::Relaxed);
            Counted(state)
        }
    }

    impl Drop for Counted<'_> {
        fn drop(&mut self) {
            self.0.overlays.fetch_sub(1, Ordering::Relaxed);
        }
    }

    async fn send(write: &mut (impl AsyncWriteExt + Unpin), message: &ToUi) -> std::io::Result<()> {
        let line = link::encode(message).map_err(std::io::Error::other)?;
        write.write_all(line.as_bytes()).await
    }

    /// A security descriptor that lets only the user running the proxy open
    /// the pipe: it carries message text, and the default would let every
    /// account on the machine read from it.
    struct UserOnly(windows_sys::Win32::Security::PSECURITY_DESCRIPTOR);

    // SAFETY: the descriptor is plain memory we own and only read after
    // creating it.
    unsafe impl Send for UserOnly {}
    unsafe impl Sync for UserOnly {}

    impl UserOnly {
        fn new() -> std::io::Result<Self> {
            use windows_sys::Win32::Security::Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            };
            let sid = current_user_sid()?;
            // Protected DACL with one entry: full access for this user.
            let sddl: Vec<u16> = format!("D:P(A;;GA;;;{sid})")
                .encode_utf16()
                .chain([0])
                .collect();
            let mut descriptor = std::ptr::null_mut();
            // SAFETY: `sddl` is NUL-terminated; the descriptor is freed in
            // `drop` with LocalFree, as the function asks.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(UserOnly(descriptor))
        }

        fn create(&self, name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
            use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
            let mut attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            };
            // SAFETY: `attributes` points at a valid SECURITY_ATTRIBUTES whose
            // descriptor lives as long as `self`; the call copies what it needs.
            unsafe {
                ServerOptions::new()
                    .first_pipe_instance(first)
                    .reject_remote_clients(true)
                    .create_with_security_attributes_raw(name, (&raw mut attributes).cast())
            }
        }
    }

    impl Drop for UserOnly {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe { windows_sys::Win32::Foundation::LocalFree(self.0) };
        }
    }

    /// The SID of the user this process runs as, like `S-1-5-21-…`.
    fn current_user_sid() -> std::io::Result<String> {
        use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
        use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
        use windows_sys::Win32::Security::{
            GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut token = std::ptr::null_mut();
        // SAFETY: the current-process pseudo handle needs no closing; the
        // token handle is closed below.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // TOKEN_USER plus the SID it points to; u64s keep it aligned.
        let mut buffer = [0u64; 32];
        let mut length = 0;
        // SAFETY: the buffer is valid for the size given.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer) as u32,
                &mut length,
            )
        };
        let error = std::io::Error::last_os_error();
        // SAFETY: opened above.
        unsafe { CloseHandle(token) };
        if ok == 0 {
            return Err(error);
        }
        // SAFETY: GetTokenInformation filled the buffer with a TOKEN_USER.
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut text = std::ptr::null_mut();
        // SAFETY: `sid` points into `buffer`, still alive; the string is
        // freed with LocalFree below.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a NUL-terminated wide string from the call above.
        let sid = unsafe {
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
        };
        // SAFETY: allocated by ConvertSidToStringSidW.
        unsafe { LocalFree(text.cast()) };
        Ok(sid)
    }

    #[cfg(test)]
    mod tests {
        use std::io::{BufRead, BufReader, Write};

        use ferrocord_core::link::{Change, Channel};

        use super::*;

        /// Opens the pipe like the overlay does, waiting for the server.
        fn open(name: &str) -> std::fs::File {
            for _ in 0..100 {
                if let Ok(pipe) = std::fs::File::options().read(true).write(true).open(name) {
                    return pipe;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("{name} never opened");
        }

        fn next(reader: &mut BufReader<std::fs::File>) -> ToUi {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            link::decode(&line).unwrap()
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn an_overlay_gets_hello_backlog_then_updates() {
            let name: &'static str =
                format!(r"\\.\pipe\ferrocord-ui-test-{}", std::process::id()).leak();
            let state: &'static ClientState = Box::leak(Box::new(ClientState::new()));
            state.logged(
                "1",
                "10",
                "ferris",
                Change::Deleted {
                    content: "old news".into(),
                },
            );
            tokio::spawn(serve_at(name, state));

            let messages = tokio::task::spawn_blocking(move || {
                let mut pipe = open(name);
                pipe.write_all(
                    link::encode(&ToProxy::Hello { version: VERSION })
                        .unwrap()
                        .as_bytes(),
                )
                .unwrap();
                let mut reader = BufReader::new(pipe);
                let hello = next(&mut reader);
                let backlog = next(&mut reader);
                // Updates after the backlog arrive as they happen.
                state.on_request("GET", "/api/v9/channels/1/messages");
                let channel = next(&mut reader);
                // A second overlay can connect while the first is still on.
                let mut second = open(name);
                second
                    .write_all(
                        link::encode(&ToProxy::Hello { version: 99 })
                            .unwrap()
                            .as_bytes(),
                    )
                    .unwrap();
                // A version it doesn't speak gets the pipe closed, no hello.
                let mut rest = String::new();
                let n = BufReader::new(second).read_line(&mut rest).unwrap_or(0);
                (hello, backlog, channel, n)
            })
            .await
            .unwrap();

            let (hello, backlog, channel, n) = messages;
            assert_eq!(hello, ToUi::Hello { version: VERSION });
            let ToUi::Backlog {
                entries,
                channel: None,
                ..
            } = backlog
            else {
                panic!("{backlog:?}");
            };
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].author, "ferris");
            assert_eq!(
                channel,
                ToUi::Channel {
                    channel: Some(Channel {
                        id: "1".into(),
                        name: None
                    })
                }
            );
            assert_eq!(n, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requests_that_show_the_open_channel() {
        let p = "/api/v9/channels/123";
        assert_eq!(viewed_channel("GET", &format!("{p}/messages")), Some("123"));
        assert_eq!(viewed_channel("POST", &format!("{p}/typing")), Some("123"));
        assert_eq!(
            viewed_channel("POST", &format!("{p}/messages")),
            Some("123")
        );
        assert_eq!(
            viewed_channel("POST", &format!("{p}/messages/456/ack")),
            Some("123")
        );
        assert_eq!(viewed_channel("PATCH", &format!("{p}/messages/456")), None);
        assert_eq!(viewed_channel("DELETE", &format!("{p}/messages/456")), None);
        assert_eq!(viewed_channel("GET", "/api/v9/channels/@me/messages"), None);
        assert_eq!(viewed_channel("GET", "/api/v9/users/@me"), None);
    }

    #[test]
    fn channel_changes_are_pushed_once() {
        let state = ClientState::new();
        let (_, mut updates) = state.subscribe();
        state.on_request("GET", "/api/v9/channels/1/messages");
        state.on_request("POST", "/api/v9/channels/1/typing");
        state.on_request("GET", "/api/v9/channels/2/messages");
        let ids: Vec<String> = std::iter::from_fn(|| updates.try_recv().ok())
            .map(|m| match m {
                ToUi::Channel { channel: Some(c) } => c.id,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(ids, ["1", "2"]);
    }

    #[test]
    fn names_come_from_ready_and_later_events() {
        let state = ClientState::new();
        state.on_gateway_event(
            "READY",
            &json!({
                "users": [{"id": "9", "username": "ferris", "global_name": "Ferris"}],
                "guilds": [{
                    "id": "100",
                    "properties": {"name": "Rust"},
                    "channels": [{"id": "1", "name": "general"}],
                }],
                "private_channels": [
                    {"id": "2", "recipient_ids": ["9"]},
                    {"id": "3", "name": "crabs", "recipient_ids": ["9"]},
                ],
            }),
        );
        state.on_gateway_event(
            "CHANNEL_CREATE",
            &json!({"id": "4", "guild_id": "100", "name": "help"}),
        );
        state.on_gateway_event(
            "CHANNEL_CREATE",
            &json!({"id": "5", "recipients": [{"id": "8", "username": "corro"}]}),
        );
        let inner = state.inner.lock();
        let name = |id: &str| inner.channel(id).name;
        assert_eq!(name("1").as_deref(), Some("#general · Rust"));
        assert_eq!(name("2").as_deref(), Some("@Ferris"));
        assert_eq!(name("3").as_deref(), Some("crabs"));
        assert_eq!(name("4").as_deref(), Some("#help · Rust"));
        assert_eq!(name("5").as_deref(), Some("@corro"));
        assert_eq!(name("6"), None);
    }

    #[test]
    fn backlog_is_capped_and_fills_in_names_learned_later() {
        let state = ClientState::new();
        for i in 0..ENTRIES_CAP + 5 {
            let change = Change::Deleted {
                content: i.to_string(),
            };
            state.logged("1", &i.to_string(), "ferris", change);
        }
        state.on_gateway_event(
            "GUILD_CREATE",
            &json!({"id": "100", "name": "Rust", "channels": [{"id": "1", "name": "general"}]}),
        );
        state.on_request("GET", "/api/v9/channels/1/messages");
        let ToUi::Backlog {
            entries, channel, ..
        } = state.backlog()
        else {
            panic!("not a backlog");
        };
        assert_eq!(entries.len(), ENTRIES_CAP);
        assert_eq!(entries[0].message_id, "5");
        assert_eq!(entries[0].channel.name.as_deref(), Some("#general · Rust"));
        assert_eq!(channel.map(|c| c.id).as_deref(), Some("1"));
    }

    #[test]
    fn ghosts_are_in_the_backlog_until_taken() {
        let state = ClientState::new();
        let mut updates = state.updates.subscribe();
        state.ghost("1", "10");
        state.ghost("1", "11");
        let ToUi::Backlog { ghosts, .. } = state.backlog() else {
            panic!()
        };
        let ids: Vec<&str> = ghosts.iter().map(|g| g.message_id.as_str()).collect();
        assert_eq!(ids, ["10", "11"]);
        let taken = state.take_ghosts(&["10".to_owned()]);
        // Only the one asked for; the other stays on screen.
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].message_id, "10");
        let ToUi::Backlog { ghosts, .. } = state.backlog() else {
            panic!()
        };
        let ids: Vec<&str> = ghosts.iter().map(|g| g.message_id.as_str()).collect();
        assert_eq!(ids, ["11"]);
        // The overlay heard of each ghost, then of the clearing.
        assert!(matches!(updates.try_recv(), Ok(ToUi::Ghost { .. })));
        assert!(matches!(updates.try_recv(), Ok(ToUi::Ghost { .. })));
        assert_eq!(
            updates.try_recv().ok(),
            Some(ToUi::GhostsCleared {
                message_ids: vec!["10".into()]
            })
        );
        assert!(!state.overlay_connected());
    }

    #[test]
    fn keyword_hits_are_in_the_backlog() {
        let state = ClientState::new();
        let mut updates = state.updates.subscribe();
        state.keyword("1", "10", "rust");
        let ToUi::Backlog { keywords, .. } = state.backlog() else {
            panic!()
        };
        assert_eq!(keywords.len(), 1);
        assert_eq!(keywords[0].message_id, "10");
        assert_eq!(keywords[0].keyword, "rust");
        assert!(matches!(updates.try_recv(), Ok(ToUi::Keyword { .. })));
    }
}
