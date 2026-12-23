//! The proxy's end of the overlay link (see `ferrocord_core::link`).
//!
//! [`ClientState`] is what the proxy knows about the client beyond single
//! messages: the channel you're on, channel names, and the deleted and edited
//! messages MessageLogger saw. The REST and gateway paths feed it and the pipe
//! server reads it. There's one per process, [`client`], like the gateway's
//! `SEEN_READY`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ferrocord_core::link::{
    Change, Channel, EmojiQuery, Ghost, GuildStats, KeywordHit, Logged, ToUi, Update,
};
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
    /// How many times "Exit idle" was clicked (CustomIdle).
    idle_exits: AtomicU64,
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
    /// The guild each guild channel and thread is in, by channel id.
    channel_guilds: HashMap<String, String>,
    /// Member counts by guild id.
    counts: HashMap<String, Counts>,
    /// The counts last sent for the guild you're in, so an unchanged one
    /// isn't sent again.
    sent_stats: Option<GuildStats>,
    /// Our own user id.
    self_id: Option<String>,
    /// The voice channel you're in, and since when in Unix milliseconds.
    call: Option<(String, u64)>,
    nitro: bool,
    /// CustomIdle keeps you idle until you say otherwise.
    idle: bool,
    /// Custom emojis by id: name, and whether it's animated.
    emojis: HashMap<String, (String, bool)>,
    /// A newer Ferrocord, if the daily check found one.
    update: Option<Update>,
}

/// What the proxy knows of a guild's members.
#[derive(Default)]
struct Counts {
    /// From the member list Discord sends while it's on screen.
    online: Option<u64>,
    /// From the guild object, kept up to date by joins and leaves.
    members: Option<u64>,
    /// The users in one of its voice channels.
    voice: HashSet<String>,
}

impl ClientState {
    fn new() -> Self {
        ClientState {
            inner: Mutex::new(Inner::default()),
            updates: broadcast::channel(UPDATES_CAP).0,
            overlays: AtomicUsize::new(0),
            idle_exits: AtomicU64::new(0),
        }
    }

    /// The server a channel is in. `None` for DMs, and for a channel the proxy
    /// hasn't seen a server for.
    fn server_of(&self, channel_id: &str) -> Option<String> {
        self.inner.lock().channel_guilds.get(channel_id).cloned()
    }

    /// A message from the client to Discord. When it opens a server's channel
    /// it subscribes to it (op 37), which says what server that's in.
    pub fn on_client_message(&self, op: u64, data: &Value) {
        let servers = data.get("subscriptions").and_then(Value::as_object);
        let Some(servers) = servers.filter(|_| op == 37) else {
            return;
        };
        let mut inner = self.inner.lock();
        for (server, subscribed) in servers {
            let channels = subscribed.get("channels").and_then(Value::as_object);
            for id in channels.into_iter().flat_map(|channels| channels.keys()) {
                inner.channel_guilds.insert(id.clone(), server.clone());
            }
        }
        self.push_stats(&mut inner);
    }

    /// Discord's answer to a request [`says_servers`] picked: learns the
    /// servers of the threads in it. The gateway says nothing about archived
    /// ones, and the client doesn't subscribe to them.
    pub fn on_response(&self, body: &Value) {
        let mut inner = self.inner.lock();
        inner.learn_places(body);
        self.push_stats(&mut inner);
    }

    /// The server a REST request to `/channels/{id}/…` is about.
    pub fn server_of_request(&self, path: &str) -> Option<String> {
        let (_, rest) = path.split_once("/channels/")?;
        self.server_of(rest.split('/').next()?)
    }

    /// The server a gateway event is from.
    pub fn server_of_event(&self, data: &Value) -> Option<String> {
        match str_field(data, "guild_id") {
            Some(guild) => Some(guild.to_owned()),
            None => self.server_of(str_field(data, "channel_id")?),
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

    /// How many times "Exit idle" was clicked so far.
    pub fn idle_exits(&self) -> u64 {
        self.idle_exits.load(Ordering::Relaxed)
    }

    /// "Exit idle" was clicked. The overlay always hears back.
    #[cfg_attr(target_os = "macos", allow(dead_code))] // no overlay there
    pub fn exit_idle(&self) {
        self.idle_exits.fetch_add(1, Ordering::Relaxed);
        self.set_idle_held(false);
    }

    /// CustomIdle keeps you idle until you say otherwise, or no longer.
    pub fn set_idle_held(&self, held: bool) {
        self.inner.lock().idle = held;
        let _ = self.updates.send(ToUi::Idle { held });
    }

    /// Answers with a custom emoji's markdown, if it's known.
    #[cfg_attr(target_os = "macos", allow(dead_code))] // no overlay there
    pub fn emoji(&self, emoji: EmojiQuery) {
        let markdown = self.inner.lock().emoji_markdown(&emoji);
        let _ = self.updates.send(ToUi::Emoji { emoji, markdown });
    }

    /// Forgets the ghosts with these message ids and returns them, for the
    /// gateway to delete from the client's screen. The overlay always hears
    /// back, even when none were left, so it isn't left waiting.
    #[cfg_attr(target_os = "macos", allow(dead_code))] // no overlay there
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
        self.push_stats(&mut inner);
    }

    /// The overlay read the channel on screen from the app. Always answered
    /// with the channel, which the asking connection waits for.
    #[cfg_attr(target_os = "macos", allow(dead_code))] // no overlay there
    pub fn viewing(&self, channel_id: &str) {
        if !is_snowflake(channel_id) {
            return;
        }
        let mut inner = self.inner.lock();
        inner.current = Some(channel_id.to_owned());
        let channel = Some(inner.channel(channel_id));
        let _ = self.updates.send(ToUi::Channel { channel });
        self.push_stats(&mut inner);
    }

    /// Sends the counts of the guild you're in, if they changed.
    fn push_stats(&self, inner: &mut Inner) {
        let stats = inner.stats();
        if stats != inner.sent_stats {
            inner.sent_stats = stats.clone();
            let _ = self.updates.send(ToUi::Stats { stats });
        }
    }

    /// A gateway dispatch from Discord, before any plugin sees it: learns the
    /// names of channels and the guilds' member counts.
    pub fn on_gateway_event(&self, event: &str, data: &Value) {
        let mut inner = self.inner.lock();
        self.account(&mut inner, event, data);
        match event {
            "GUILD_MEMBER_LIST_UPDATE" => {
                let Some(guild) = str_field(data, "guild_id") else {
                    return;
                };
                let counts = inner.counts.entry(guild.to_owned()).or_default();
                if let Some(online) = data.get("online_count").and_then(Value::as_u64) {
                    counts.online = Some(online);
                }
                // A channel only some can see has a list of its own, which
                // counts only them; the one everybody sees counts them all.
                if let Some(members) = data.get("member_count").and_then(Value::as_u64)
                    && (str_field(data, "id") == Some("everyone") || counts.members.is_none())
                {
                    counts.members = Some(members);
                }
            }
            "GUILD_MEMBER_ADD" | "GUILD_MEMBER_REMOVE" => {
                let Some(guild) = str_field(data, "guild_id") else {
                    return;
                };
                if let Some(members) = inner.counts.get_mut(guild).and_then(|c| c.members.as_mut())
                {
                    *members = if event == "GUILD_MEMBER_ADD" {
                        members.saturating_add(1)
                    } else {
                        members.saturating_sub(1)
                    };
                }
            }
            "VOICE_STATE_UPDATE" => {
                let Some(guild) = str_field(data, "guild_id") else {
                    return;
                };
                let counts = inner.counts.entry(guild.to_owned()).or_default();
                voice_state(&mut counts.voice, data);
            }
            // Phoenix sends voice states in batches too.
            "VOICE_STATE_UPDATE_BATCH" => {
                for state in array(data, "voice_states") {
                    if let Some(guild) = str_field(state, "guild_id") {
                        let counts = inner.counts.entry(guild.to_owned()).or_default();
                        voice_state(&mut counts.voice, state);
                    }
                }
            }
            _ => {}
        }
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
            // Phoenix's READY has guilds without their channels; it sends
            // INITIAL_GUILD, and GUILD_CREATE or CHANNEL_INFO when you open
            // one.
            "GUILD_CREATE" | "GUILD_UPDATE" | "INITIAL_GUILD" => inner.learn_guild(data),
            "CHANNEL_INFO" | "THREAD_LIST_SYNC" => {
                if let Some(guild) = str_field(data, "guild_id") {
                    let suffix = inner.guilds.get(guild).cloned();
                    for channel in array(data, "channels").chain(array(data, "threads")) {
                        inner.learn_guild_channel(channel, Some(guild), suffix.as_deref());
                    }
                }
            }
            "GUILD_EMOJIS_UPDATE" => inner.learn_emojis(data),
            // These say which guild a channel is in, for one whose guild
            // the proxy hasn't seen with its channels.
            "MESSAGE_CREATE" | "TYPING_START" => {
                if let (Some(channel), Some(guild)) =
                    (str_field(data, "channel_id"), str_field(data, "guild_id"))
                    && !inner.channel_guilds.contains_key(channel)
                {
                    inner
                        .channel_guilds
                        .insert(channel.to_owned(), guild.to_owned());
                }
            }
            "CHANNEL_CREATE" | "CHANNEL_UPDATE" | "THREAD_CREATE" | "THREAD_UPDATE" => {
                if data.get("guild_id").is_some() {
                    let guild = inner.guild_suffix(data);
                    inner.learn_guild_channel(data, None, guild.as_deref());
                } else {
                    inner.learn_private(data, &HashMap::new());
                }
            }
            _ => {}
        }
        if matches!(
            event,
            "READY"
                | "GUILD_CREATE"
                | "GUILD_UPDATE"
                | "INITIAL_GUILD"
                | "CHANNEL_INFO"
                | "THREAD_LIST_SYNC"
                | "CHANNEL_CREATE"
                | "THREAD_CREATE"
                | "MESSAGE_CREATE"
                | "TYPING_START"
                | "GUILD_MEMBER_LIST_UPDATE"
                | "GUILD_MEMBER_ADD"
                | "GUILD_MEMBER_REMOVE"
                | "VOICE_STATE_UPDATE"
                | "VOICE_STATE_UPDATE_BATCH"
        ) {
            self.push_stats(&mut inner);
        }
    }

    /// Learns who you are, whether you have Nitro and which call you're in.
    fn account(&self, inner: &mut Inner, event: &str, data: &Value) {
        let call = inner.call.clone();
        match event {
            "READY" => {
                let user = data.get("user").unwrap_or(&Value::Null);
                inner.self_id = str_field(user, "id").map(str::to_owned);
                self.set_nitro(inner, user);
                inner.call = None;
                for guild in array(data, "guilds") {
                    for state in array(guild, "voice_states") {
                        inner.own_voice(state);
                    }
                }
            }
            "USER_UPDATE" if str_field(data, "id") == inner.self_id.as_deref() => {
                self.set_nitro(inner, data);
            }
            "VOICE_STATE_UPDATE" => inner.own_voice(data),
            "VOICE_STATE_UPDATE_BATCH" => {
                for state in array(data, "voice_states") {
                    inner.own_voice(state);
                }
            }
            _ => {}
        }
        if inner.call != call {
            let since = inner.call.as_ref().map(|(_, since)| *since);
            let _ = self.updates.send(ToUi::Call { since });
        }
    }

    fn set_nitro(&self, inner: &mut Inner, user: &Value) {
        let Some(kind) = user.get("premium_type") else {
            return;
        };
        // 2 is full Nitro; Classic and Basic keep the shorter messages.
        let nitro = kind.as_u64() == Some(2);
        if inner.nitro != nitro {
            inner.nitro = nitro;
            let _ = self.updates.send(ToUi::Account { nitro });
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

    /// The newer Ferrocord the daily check found, if any.
    pub fn set_update(&self, update: Option<Update>) {
        let mut inner = self.inner.lock();
        if inner.update != update {
            inner.update.clone_from(&update);
            let _ = self.updates.send(ToUi::Update { update });
        }
    }

    /// Everything held now, and the updates that follow it, with nothing lost
    /// between the two.
    #[cfg_attr(target_os = "macos", allow(dead_code))] // no overlay there
    pub fn subscribe(&self) -> (ToUi, broadcast::Receiver<ToUi>) {
        let inner = self.inner.lock();
        let receiver = self.updates.subscribe();
        (inner.backlog(), receiver)
    }

    /// Everything held now, for an overlay that fell behind.
    #[cfg_attr(target_os = "macos", allow(dead_code))] // no overlay there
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

    #[cfg_attr(target_os = "macos", allow(dead_code))] // no overlay there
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
            stats: self.stats(),
            call: self.call.as_ref().map(|(_, since)| *since),
            nitro: self.nitro,
            idle: self.idle,
            update: self.update.clone(),
        }
    }

    /// Applies a voice state if it's yours: starts, moves or ends the call.
    fn own_voice(&mut self, state: &Value) {
        if self.self_id.is_none() || str_field(state, "user_id") != self.self_id.as_deref() {
            return;
        }
        let Some(channel) = str_field(state, "channel_id") else {
            self.call = None;
            return;
        };
        let connected = state.get("connected_at").and_then(connected_at);
        let running = self
            .call
            .as_ref()
            .filter(|(id, _)| id == channel)
            .map(|(_, since)| *since);
        let since = connected.or(running).unwrap_or_else(unix_millis);
        self.call = Some((channel.to_owned(), since));
    }

    /// The markdown of the emoji with this id, or the only one with this
    /// name.
    fn emoji_markdown(&self, emoji: &EmojiQuery) -> Option<String> {
        // Phoenix tells emojis of one name apart as `name~1`.
        let name = match emoji.name.rsplit_once('~') {
            Some((name, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => emoji.name.as_str(),
        };
        let (id, (name, animated)) = match &emoji.id {
            Some(id) => self.emojis.get_key_value(id)?,
            None => {
                let mut named = self.emojis.iter().filter(|(_, (n, _))| n == name);
                named.next().filter(|_| named.next().is_none())?
            }
        };
        let a = if *animated { "a" } else { "" };
        Some(format!("<{a}:{name}:{id}>"))
    }

    fn learn_emojis(&mut self, holder: &Value) {
        for emoji in array(holder, "emojis") {
            if let (Some(id), Some(name)) = (str_field(emoji, "id"), str_field(emoji, "name")) {
                let animated = emoji.get("animated").and_then(Value::as_bool) == Some(true);
                self.emojis
                    .insert(id.to_owned(), (name.to_owned(), animated));
            }
        }
    }

    /// The counts of the guild the channel you're on is in. `None` outside
    /// guilds, and in channels the proxy hasn't seen a guild for.
    fn stats(&self) -> Option<GuildStats> {
        let channel = self.current.as_deref()?;
        let guild = self.channel_guilds.get(channel)?;
        let counts = self.counts.get(guild);
        Some(GuildStats {
            guild_id: guild.clone(),
            name: self.guilds.get(guild).cloned(),
            online: counts.and_then(|c| c.online),
            members: counts.and_then(|c| c.members),
            voice: counts.map_or(0, |c| c.voice.len() as u64),
        })
    }

    /// A guild object, from READY or GUILD_CREATE. Phoenix's READY may keep
    /// the guild's own fields under `properties`.
    fn learn_guild(&mut self, guild: &Value) {
        let field = |name: &str| {
            guild
                .get(name)
                .or_else(|| guild.get("properties").and_then(|p| p.get(name)))
        };
        let name = field("name").and_then(Value::as_str);
        let id = str_field(guild, "id");
        if let (Some(id), Some(name)) = (id, name) {
            self.guilds.insert(id.to_owned(), name.to_owned());
        }
        if let Some(id) = id {
            let counts = self.counts.entry(id.to_owned()).or_default();
            if let Some(members) = field("member_count").and_then(Value::as_u64) {
                counts.members = Some(members);
            }
            // GUILD_UPDATE carries no voice states; the others carry them all.
            if let Some(states) = guild.get("voice_states").and_then(Value::as_array) {
                counts.voice.clear();
                for state in states {
                    voice_state(&mut counts.voice, state);
                }
            }
        }
        self.learn_emojis(guild);
        let suffix = name.map(str::to_owned);
        for channel in array(guild, "channels").chain(array(guild, "threads")) {
            self.learn_guild_channel(channel, id, suffix.as_deref());
        }
    }

    /// Finds what names a channel or thread along with its guild: a channel
    /// object, or a message's reference to a thread it started.
    fn learn_places(&mut self, value: &Value) {
        match value {
            Value::Object(fields) => {
                let id = match fields.contains_key("parent_id") {
                    true => str_field(value, "id"),
                    false => str_field(value, "channel_id"),
                };
                if let (Some(id), Some(guild)) = (id, str_field(value, "guild_id")) {
                    self.channel_guilds.insert(id.to_owned(), guild.to_owned());
                }
                fields.values().for_each(|value| self.learn_places(value));
            }
            Value::Array(values) => values.iter().for_each(|value| self.learn_places(value)),
            _ => {}
        }
    }

    /// The name of the guild a channel belongs to, if known.
    fn guild_suffix(&self, channel: &Value) -> Option<String> {
        let guild = str_field(channel, "guild_id")?;
        self.guilds.get(guild).cloned()
    }

    /// A channel or thread in the guild with id `guild_id` (else the one it
    /// names) and name `guild`.
    fn learn_guild_channel(
        &mut self,
        channel: &Value,
        guild_id: Option<&str>,
        guild: Option<&str>,
    ) {
        let Some(id) = str_field(channel, "id") else {
            return;
        };
        if let Some(guild_id) = guild_id.or_else(|| str_field(channel, "guild_id")) {
            self.channel_guilds
                .insert(id.to_owned(), guild_id.to_owned());
        }
        let Some(name) = str_field(channel, "name") else {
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

/// Whether the answer to a request can say what server a thread is in: a
/// channel, a list of messages or threads, a search, or a thread just made.
pub fn says_servers(method: &str, path: &str) -> bool {
    let Some((_, rest)) = path.split_once("/channels/") else {
        return method == "GET" && path.contains("/messages/search");
    };
    let parts: Vec<&str> = rest.split('/').collect();
    match (method, parts.as_slice()) {
        ("GET", [_] | [_, "messages"] | [_, "messages", "search", ..]) => true,
        ("GET", [_, rest @ ..]) => rest.contains(&"threads"),
        ("POST", [.., last]) => *last == "threads",
        _ => false,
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

/// Applies one voice state to the users in a guild's voice channels: in one
/// when it names a channel, out when its channel is null.
fn voice_state(voice: &mut HashSet<String>, state: &Value) {
    let user = str_field(state, "user_id").or_else(|| {
        state
            .get("member")
            .and_then(|m| m.get("user"))
            .and_then(|u| str_field(u, "id"))
    });
    let Some(user) = user else {
        return;
    };
    if str_field(state, "channel_id").is_some() {
        voice.insert(user.to_owned());
    } else {
        voice.remove(user);
    }
}

/// When a voice state says its user connected, in Unix milliseconds. Discord
/// gives seconds; anything too big for those is taken as milliseconds.
fn connected_at(value: &Value) -> Option<u64> {
    let at = value
        .as_u64()
        .or_else(|| value.as_f64().map(|f| f as u64))
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|&at| at > 0)?;
    Some(if at < 100_000_000_000 { at * 1000 } else { at })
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

/// The server overlays connect to: a named pipe on Windows, a Unix socket on
/// Linux.
#[cfg(any(windows, target_os = "linux"))]
pub mod pipe {
    use std::time::Duration;

    #[cfg(windows)]
    use ferrocord_core::link::PIPE_NAME;
    use ferrocord_core::link::{self, MAX_LINE, ToProxy, ToUi, VERSION};
    use tokio::io::{
        AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
    };
    #[cfg(windows)]
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use tokio::sync::broadcast::error::RecvError;

    use std::sync::atomic::Ordering;

    use super::ClientState;

    /// How long a connected overlay has to say hello.
    const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

    /// Accepts overlays for as long as the proxy runs. A failure here only
    /// costs the overlay its link; the proxy carries on.
    #[cfg(windows)]
    pub async fn serve(state: &'static ClientState) {
        serve_at(PIPE_NAME, state).await
    }

    /// Accepts overlays for as long as the proxy runs. A failure here only
    /// costs the overlay its link; the proxy carries on.
    #[cfg(target_os = "linux")]
    pub async fn serve(state: &'static ClientState) {
        match link::socket_path() {
            Some(path) => serve_at(&path, state).await,
            None => tracing::warn!("overlay link off: no folder for its socket"),
        }
    }

    #[cfg(target_os = "linux")]
    async fn serve_at(path: &std::path::Path, state: &'static ClientState) {
        let (listener, user) = match listen(path) {
            Ok(listening) => listening,
            Err(e) => {
                tracing::warn!("overlay link off: listening on {}: {e}", path.display());
                return;
            }
        };
        tracing::info!("overlay link on {}", path.display());
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    tracing::warn!("overlay link: accept: {e}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
            // It carries message text: only for the user running the proxy.
            if !stream.peer_cred().is_ok_and(|peer| peer.uid() == user) {
                tracing::warn!("overlay link: refused another user's program");
                continue;
            }
            tokio::spawn(converse(stream, state));
        }
    }

    /// Listens on a socket only this user can open. Also returns their id.
    #[cfg(target_os = "linux")]
    fn listen(path: &std::path::Path) -> std::io::Result<(tokio::net::UnixListener, u32)> {
        use std::io::ErrorKind;
        use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

        // A proxy that ended leaves its socket behind.
        match std::fs::symlink_metadata(path) {
            Ok(found) if !found.file_type().is_socket() => {
                return Err(std::io::Error::other("something else is there"));
            }
            Ok(_) if std::os::unix::net::UnixStream::connect(path).is_ok() => {
                return Err(ErrorKind::AddrInUse.into());
            }
            Ok(_) => std::fs::remove_file(path)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = tokio::net::UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        let user = std::fs::symlink_metadata(path)?.uid();
        Ok((listener, user))
    }

    #[cfg(windows)]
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
            tokio::spawn(converse(server, state));
        }
    }

    async fn converse(
        pipe: impl AsyncRead + AsyncWrite + Send + 'static,
        state: &'static ClientState,
    ) {
        match talk(pipe, state).await {
            Ok(()) => tracing::info!("overlay disconnected"),
            Err(e) => tracing::info!("overlay disconnected: {e}"),
        }
    }

    /// One connected overlay, until it goes away.
    async fn talk(
        pipe: impl AsyncRead + AsyncWrite + Send + 'static,
        state: &ClientState,
    ) -> std::io::Result<()> {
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
            Ok(_) => {
                return Err(std::io::Error::other("no hello"));
            }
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
                    Some(Ok(ToProxy::Viewing { channel_id })) => state.viewing(&channel_id),
                    Some(Ok(ToProxy::ExitIdle)) => state.exit_idle(),
                    Some(Ok(ToProxy::Emoji { emoji })) => state.emoji(emoji),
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
    #[cfg(windows)]
    struct UserOnly(windows_sys::Win32::Security::PSECURITY_DESCRIPTOR);

    // SAFETY: the descriptor is plain memory we own and only read after
    // creating it.
    #[cfg(windows)]
    unsafe impl Send for UserOnly {}
    #[cfg(windows)]
    unsafe impl Sync for UserOnly {}

    #[cfg(windows)]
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

    #[cfg(windows)]
    impl Drop for UserOnly {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe { windows_sys::Win32::Foundation::LocalFree(self.0) };
        }
    }

    /// The SID of the user this process runs as, like `S-1-5-21-…`.
    #[cfg(windows)]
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

        #[cfg(windows)]
        type Pipe = std::fs::File;
        #[cfg(unix)]
        type Pipe = std::os::unix::net::UnixStream;

        /// Opens the pipe like the overlay does, waiting for the server.
        fn open(name: &str) -> Pipe {
            for _ in 0..100 {
                #[cfg(windows)]
                let pipe = std::fs::File::options().read(true).write(true).open(name);
                #[cfg(unix)]
                let pipe = Pipe::connect(name);
                if let Ok(pipe) = pipe {
                    return pipe;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("{name} never opened");
        }

        fn next(reader: &mut BufReader<Pipe>) -> ToUi {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            link::decode(&line).unwrap()
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn an_overlay_gets_hello_backlog_then_updates() {
            #[cfg(windows)]
            let name = format!(r"\\.\pipe\ferrocord-ui-test-{}", std::process::id());
            #[cfg(unix)]
            let name = std::env::temp_dir()
                .join(format!("ferrocord-ui-test-{}.sock", std::process::id()))
                .to_string_lossy()
                .into_owned();
            let name: &'static str = name.leak();
            let state: &'static ClientState = Box::leak(Box::new(ClientState::new()));
            state.logged(
                "1",
                "10",
                "ferris",
                Change::Deleted {
                    content: "old news".into(),
                },
            );
            #[cfg(windows)]
            tokio::spawn(serve_at(name, state));
            #[cfg(unix)]
            tokio::spawn(serve_at(name.as_ref(), state));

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
            #[cfg(unix)]
            std::fs::remove_file(name).unwrap();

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

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn a_socket_left_behind_is_replaced_and_one_in_use_is_not() {
            use std::os::unix::fs::PermissionsExt;
            let path =
                std::env::temp_dir().join(format!("ferrocord-ui-left-{}.sock", std::process::id()));
            drop(listen(&path).unwrap());
            assert!(path.exists());
            let in_use = listen(&path).unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            assert!(listen(&path).is_err());
            drop(in_use);
            std::fs::remove_file(&path).unwrap();
            // Never someone's file.
            std::fs::write(&path, "x").unwrap();
            assert!(listen(&path).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"x");
            std::fs::remove_file(&path).unwrap();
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

    fn sent(updates: &mut broadcast::Receiver<ToUi>) -> Vec<ToUi> {
        std::iter::from_fn(|| updates.try_recv().ok()).collect()
    }

    #[test]
    fn the_call_timer_follows_your_own_voice_state() {
        let state = ClientState::new();
        state.on_gateway_event("READY", &json!({"user": {"id": "me", "premium_type": 2}}));
        let (_, mut updates) = state.subscribe();
        let voice = |user: &str, channel: Option<&str>, at: Value| {
            state.on_gateway_event(
                "VOICE_STATE_UPDATE",
                &json!({"user_id": user, "channel_id": channel, "connected_at": at}),
            );
        };
        // A call in a DM, which has no guild; then someone else, then muting.
        voice("me", Some("1"), 1_700_000_000.into());
        voice("them", Some("1"), 1_800_000_000.into());
        voice("me", Some("1"), Value::Null);
        assert_eq!(
            sent(&mut updates),
            [ToUi::Call {
                since: Some(1_700_000_000_000)
            }]
        );
        // Another channel starts over, by our own clock when Discord is silent.
        voice("me", Some("2"), Value::Null);
        let [ToUi::Call { since: Some(at) }] = sent(&mut updates)[..] else {
            panic!("no call");
        };
        assert!(at > 1_700_000_000_000);
        voice("me", None, Value::Null);
        assert_eq!(sent(&mut updates), [ToUi::Call { since: None }]);
        let ToUi::Backlog { nitro, call, .. } = state.backlog() else {
            panic!("no backlog");
        };
        assert!(nitro && call.is_none());
    }

    #[test]
    fn emojis_become_markdown_by_id_or_unique_name() {
        let state = ClientState::new();
        state.on_gateway_event(
            "READY",
            &json!({"guilds": [
                {"id": "100", "emojis": [
                    {"id": "1", "name": "crab"},
                    {"id": "2", "name": "spin", "animated": true},
                ]},
                {"id": "200", "emojis": [{"id": "3", "name": "crab"}]},
            ]}),
        );
        let markdown = |id: Option<&str>, name: &str| {
            state.inner.lock().emoji_markdown(&EmojiQuery {
                id: id.map(str::to_owned),
                name: name.to_owned(),
            })
        };
        assert_eq!(markdown(Some("3"), "crab~1").as_deref(), Some("<:crab:3>"));
        assert_eq!(markdown(None, "spin~2").as_deref(), Some("<a:spin:2>"));
        // Two are called that, and one isn't known.
        assert_eq!(markdown(None, "crab"), None);
        assert_eq!(markdown(Some("9"), "crab"), None);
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
    fn requests_and_events_are_traced_to_their_server() {
        let state = ClientState::new();
        let guild = json!({ "id": "100", "channels": [{"id": "1", "name": "general"}] });
        state.on_gateway_event("GUILD_CREATE", &guild);
        state.on_gateway_event(
            "THREAD_LIST_SYNC",
            &json!({ "guild_id": "100", "threads": [{"id": "2", "name": "help"}] }),
        );
        let request = |path: &str| state.server_of_request(path);
        assert_eq!(request("/api/v9/channels/1/typing").as_deref(), Some("100"));
        assert_eq!(
            request("/api/v9/channels/2/messages/5").as_deref(),
            Some("100")
        );
        assert_eq!(request("/api/v9/channels/9/typing"), None); // a DM
        assert_eq!(request("/api/v9/science"), None);
        let opened = json!({ "subscriptions": { "100": { "channels": { "3": [[0, 99]] } } } });
        state.on_client_message(3, &opened);
        assert_eq!(request("/api/v9/channels/3/typing"), None);
        state.on_client_message(37, &opened);
        assert_eq!(request("/api/v9/channels/3/typing").as_deref(), Some("100"));
        // Archived threads: the message that started one, and a list of them.
        assert!(says_servers("GET", "/api/v9/channels/1/messages"));
        for (method, path, says) in [
            ("GET", "/api/v9/channels/1", true),
            ("GET", "/api/v9/channels/1/threads/archived/public", true),
            (
                "GET",
                "/api/v9/channels/1/users/@me/threads/archived/private",
                true,
            ),
            ("GET", "/api/v9/guilds/1/messages/search", true),
            ("GET", "/api/v9/channels/1/application-command-index", false),
            ("GET", "/api/v9/users/@me", false),
            ("POST", "/api/v9/channels/1/threads", true),
            ("POST", "/api/v9/channels/1/messages/2/threads", true),
            ("POST", "/api/v9/channels/1/messages", false),
        ] {
            assert_eq!(says_servers(method, path), says, "{method} {path}");
        }
        state.on_response(&json!([
            { "id": "50", "channel_id": "1", "type": 18,
              "message_reference": { "channel_id": "4", "guild_id": "100" } },
            { "id": "51", "channel_id": "9" },
        ]));
        state.on_response(&json!({ "threads": [
            { "id": "5", "guild_id": "100", "parent_id": "1" },
        ] }));
        for thread in ["4", "5"] {
            let path = format!("/api/v9/channels/{thread}/typing");
            assert_eq!(request(&path).as_deref(), Some("100"));
        }
        assert_eq!(request("/api/v9/channels/9/typing"), None);
        let event = |data: Value| state.server_of_event(&data);
        assert_eq!(event(json!({ "guild_id": "7" })).as_deref(), Some("7"));
        assert_eq!(event(json!({ "channel_id": "1" })).as_deref(), Some("100"));
        assert_eq!(event(json!({ "channel_id": "9" })), None);
        assert_eq!(event(Value::Null), None);
    }

    #[test]
    fn member_counts_follow_the_guild_you_are_in() {
        let state = ClientState::new();
        let mut updates = state.updates.subscribe();
        state.on_gateway_event(
            "READY",
            &json!({
                "guilds": [{
                    "id": "100",
                    "properties": {"name": "Rust"},
                    "member_count": 50,
                    "channels": [{"id": "1", "name": "general"}],
                    "voice_states": [
                        {"user_id": "7", "channel_id": "3"},
                        {"user_id": "8", "channel_id": "3"},
                    ],
                }],
            }),
        );
        // Not in the guild yet: nothing to show.
        assert!(updates.try_recv().is_err());
        state.on_request("GET", "/api/v9/channels/1/messages");
        let stats = |online, members, voice| {
            Some(ToUi::Stats {
                stats: Some(GuildStats {
                    guild_id: "100".into(),
                    name: Some("Rust".into()),
                    online,
                    members,
                    voice,
                }),
            })
        };
        assert!(matches!(updates.try_recv(), Ok(ToUi::Channel { .. })));
        assert_eq!(updates.try_recv().ok(), stats(None, Some(50), 2));
        state.on_gateway_event(
            "GUILD_MEMBER_LIST_UPDATE",
            &json!({"guild_id": "100", "id": "everyone", "online_count": 12, "member_count": 51}),
        );
        assert_eq!(updates.try_recv().ok(), stats(Some(12), Some(51), 2));
        // A list for a private channel counts only who can see it.
        state.on_gateway_event(
            "GUILD_MEMBER_LIST_UPDATE",
            &json!({"guild_id": "100", "id": "123", "online_count": 3, "member_count": 4}),
        );
        assert_eq!(updates.try_recv().ok(), stats(Some(3), Some(51), 2));
        state.on_gateway_event("GUILD_MEMBER_REMOVE", &json!({"guild_id": "100"}));
        assert_eq!(updates.try_recv().ok(), stats(Some(3), Some(50), 2));
        state.on_gateway_event(
            "VOICE_STATE_UPDATE",
            &json!({"guild_id": "100", "user_id": "7", "channel_id": null}),
        );
        assert_eq!(updates.try_recv().ok(), stats(Some(3), Some(50), 1));
        // Unchanged counts aren't sent again.
        state.on_gateway_event(
            "VOICE_STATE_UPDATE",
            &json!({"guild_id": "100", "user_id": "8", "channel_id": "4"}),
        );
        assert!(updates.try_recv().is_err());
        // A DM is in no guild.
        state.on_request("GET", "/api/v9/channels/2/messages");
        assert!(matches!(updates.try_recv(), Ok(ToUi::Channel { .. })));
        assert_eq!(updates.try_recv().ok(), Some(ToUi::Stats { stats: None }));
        // Back to a cached channel: no request, but the overlay says so.
        state.viewing("1");
        assert!(matches!(
            updates.try_recv(),
            Ok(ToUi::Channel { channel: Some(c) }) if c.id == "1"
        ));
        assert_eq!(updates.try_recv().ok(), stats(Some(3), Some(50), 1));
        // Answered even when nothing changed, and junk is ignored.
        state.viewing("1");
        assert!(matches!(updates.try_recv(), Ok(ToUi::Channel { .. })));
        assert!(updates.try_recv().is_err());
        state.viewing("@me");
        assert!(updates.try_recv().is_err());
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
