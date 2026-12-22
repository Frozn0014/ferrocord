//! Built-in plugins.
//!
//! Request droppers return `Drop`: Discord answers the telemetry and typing
//! endpoints with `204 No Content`, which is exactly what `proxy_request` sends
//! for `Action::Drop`, so the client sees a normal success.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use ferrocord::{Action, Plugin};
use ferrocord_core::link::Change;
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};

use crate::config::Config;

/// What the installer and the overlay offer. It lives in `ferrocord-core` so
/// `ferrocord-ui` shows the same list. Keep in step with [`all`].
pub use ferrocord_core::CATALOG;

/// Every plugin registered in the running proxy, in dispatch order.
/// `revive` keeps deleted messages visible in the client (see [`MessageLogger`]);
/// `config` is the live config, for plugins with settings.
/// Logs are written in `dir`.
pub fn all(dir: &Path, revive: bool, config: Arc<RwLock<Config>>) -> Result<Vec<Box<dyn Plugin>>> {
    // Gateway dispatch stops at the first non-`Pass`, so plugins that only watch
    // events come before ones that rewrite the same events (IgnoreActivities
    // rewrites GUILD_CREATE, which RelationshipNotifier reads for names).
    // NoBlockedMessages drops blocked users' MESSAGE_CREATE before the loggers
    // see it. Request bodies go through every plugin in order: TextReplace
    // runs before ClearURLs so links it inserts get cleaned too.
    Ok(vec![
        Box::new(NoTrack),
        Box::new(SilentTyping),
        Box::new(NoReplyMention),
        Box::new(TextReplace {
            config: config.clone(),
        }),
        Box::new(ClearUrls),
        Box::new(NoBlockedMessages::default()),
        Box::new(HideOthersTyping::default()),
        // Only reads, so before MessageLogger, which rewrites messages.
        Box::new(MentionAvatars),
        Box::new(ILoveSpam),
        Box::new(DontRoundMyTimestamps::default()),
        Box::new(crate::idle::CustomIdle::new(config.clone())),
        // These work inside the app; the proxy only knows their names.
        Box::new(InOverlay("AlwaysTrust")),
        Box::new(InOverlay("CallTimer")),
        Box::new(InOverlay("CharacterCounter")),
        Box::new(InOverlay("CopyEmojiMarkdown")),
        Box::new(InOverlay("GifPaste")),
        Box::new(KeywordLogger::open(
            &dir.join("keywords.log"),
            config.clone(),
        )?),
        Box::new(RelationshipNotifier::open(&dir.join("relationships.log"))?),
        Box::new(FriendOnlineNotifier::default()),
        Box::new(MessageLogger::open(
            &dir.join("messages.log"),
            revive,
            config,
        )?),
        Box::new(IgnoreActivities),
    ])
}

/// Drop Discord's analytics/metrics requests (`/science`, `/metrics`).
/// Sentry crash reporting is a separate host we only tunnel, so it's untouched.
struct NoTrack;

impl Plugin for NoTrack {
    fn name(&self) -> &'static str {
        "NoTrack"
    }

    fn on_request(&self, _method: &str, path: &str) -> Action {
        // Match by suffix so it works across API versions (/api/v9, /api/v10, …).
        if path.ends_with("/science") || path.ends_with("/metrics") {
            Action::Drop
        } else {
            Action::Pass
        }
    }
}

/// Stop broadcasting the typing indicator by dropping the typing request
/// (`POST /api/v*/channels/{id}/typing`).
struct SilentTyping;

impl Plugin for SilentTyping {
    fn name(&self) -> &'static str {
        "SilentTyping"
    }

    fn on_request(&self, method: &str, path: &str) -> Action {
        if method == "POST" && path.ends_with("/typing") {
            Action::Drop
        } else {
            Action::Pass
        }
    }
}

/// Record deleted and edited messages to a private local log (JSON Lines).
///
/// `MESSAGE_DELETE` carries only the message id, and `MESSAGE_UPDATE` only the
/// new text, so we cache each `MESSAGE_CREATE` to recover what was lost. The
/// cache is capped so a long-running proxy can't grow without bound.
/// MESSAGE_DELETE_BULK (mod purges) is handled per id, like single deletes.
///
/// With `revive` on, a MESSAGE_DELETE we have cached content for is rewritten
/// into a MESSAGE_UPDATE (prefixed with a marker) instead of being forwarded, so
/// the client keeps showing the message. It's a ghost — gone server-side, so it
/// vanishes on reload and acting on it will error — but it stays on screen.
///
/// With `EditHistory` on (read live), an edit to someone else's cached message
/// is shown with its earlier versions as small text under the new one, unless
/// the overlay is connected: it shows them in a popup by "(edited)" instead.
struct MessageLogger {
    cache: Mutex<MessageCache>,
    log: JsonlLog,
    revive: bool,
    config: Arc<RwLock<Config>>,
    /// Our own user id, from `READY`. Own deletes aren't revived: the client
    /// removes them itself when its REST `DELETE` returns, so a ghost only flickers.
    self_id: Mutex<Option<String>>,
}

/// Most recent messages by id, with an insertion-order queue for eviction.
struct MessageCache {
    by_id: HashMap<String, Cached>,
    order: VecDeque<String>,
}

struct Cached {
    author: String,
    author_id: Option<String>,
    content: String,
    channel_id: String,
    /// Earlier versions, oldest first (at most [`EDITS_CAP`]), for EditHistory.
    edits: Vec<String>,
}

/// Keep at most this many messages cached (~a few MB of text).
const CACHE_CAP: usize = 10_000;

/// EditHistory shows at most this many earlier versions per message.
const EDITS_CAP: usize = 5;

impl MessageLogger {
    fn open(path: &Path, revive: bool, config: Arc<RwLock<Config>>) -> Result<Self> {
        Ok(Self {
            cache: Mutex::new(MessageCache {
                by_id: HashMap::new(),
                order: VecDeque::new(),
            }),
            log: JsonlLog::open(path)?,
            revive,
            config,
            self_id: Mutex::new(None),
        })
    }

    /// Log one deleted message and forget it. Returns the ghost MESSAGE_UPDATE
    /// to show in its place when revive is on and we know its text and channel
    /// (never for our own messages: the client removes those itself when its
    /// REST `DELETE` returns, so a ghost would only flicker).
    fn deleted(&self, id: &str, channel_hint: Option<&str>, bulk: bool) -> Option<Value> {
        let cached = self.cache.lock().by_id.remove(id);
        let channel = cached
            .as_ref()
            .map(|c| c.channel_id.clone())
            .or_else(|| channel_hint.map(str::to_owned));
        self.log.write(&json!({
            "ts": unix_millis(),
            "event": "delete",
            "bulk": bulk,
            "id": id,
            "channel_id": channel,
            "author": cached.as_ref().map(|c| c.author.clone()),
            "content": cached.as_ref().map(|c| c.content.clone()),
        }));
        let (c, channel) = (cached?, channel?);
        crate::link::client().logged(
            &channel,
            id,
            &c.author,
            Change::Deleted {
                content: c.content.clone(),
            },
        );
        let ours = c.author_id.is_some() && c.author_id == *self.self_id.lock();
        (self.revive && !ours).then(|| {
            let link = crate::link::client();
            link.ghost(&channel, id);
            json!({
                "id": id,
                "channel_id": channel,
                "content": ghost_text(&c.content, link.overlay_connected()),
            })
        })
    }

    fn remember(&self, data: &Value) {
        let Some(id) = str_field(data, "id") else {
            return;
        };
        let cached = Cached {
            author: author_of(data),
            author_id: data
                .get("author")
                .and_then(|a| str_field(a, "id"))
                .map(str::to_owned),
            content: str_field(data, "content").unwrap_or_default().to_owned(),
            channel_id: str_field(data, "channel_id").unwrap_or_default().to_owned(),
            edits: Vec::new(),
        };
        let mut cache = self.cache.lock();
        // A fresh id joins the eviction queue; an update (same id) just overwrites.
        if cache.by_id.insert(id.to_owned(), cached).is_none() {
            cache.order.push_back(id.to_owned());
            if cache.order.len() > CACHE_CAP
                && let Some(old) = cache.order.pop_front()
            {
                cache.by_id.remove(&old);
            }
        }
    }
}

impl Plugin for MessageLogger {
    fn name(&self) -> &'static str {
        "MessageLogger"
    }

    fn on_gateway_event(&self, event: &str, data: &Value) -> Action {
        match event {
            "READY" => *self.self_id.lock() = ready_user_id(data),
            "MESSAGE_CREATE" => self.remember(data),
            "MESSAGE_UPDATE" => {
                // Partial updates (e.g. embeds resolving) carry no `content`; skip.
                if let (Some(new), Some(id)) = (str_field(data, "content"), str_field(data, "id")) {
                    // With the overlay connected the text stays as written, and
                    // the overlay shows the earlier versions by "(edited)".
                    let history = self.config.read().enabled("EditHistory")
                        && !crate::link::client().overlay_connected();
                    let self_id = self.self_id.lock().clone();
                    // An update may carry only some fields (Discord docs), so for a
                    // cached message change just the text and keep its author.
                    let known = self.cache.lock().by_id.get_mut(id).map(|c| {
                        let old = std::mem::replace(&mut c.content, new.to_owned());
                        if old != new {
                            c.edits.push(old.clone());
                            if c.edits.len() > EDITS_CAP {
                                c.edits.remove(0);
                            }
                        }
                        // Not on our own messages: the client edits from the text
                        // it shows, so the history would end up in the edit box.
                        let ours = c.author_id.is_some() && c.author_id == self_id;
                        let shown = (history && !ours && !c.edits.is_empty())
                            .then(|| with_history(new, &c.edits));
                        (old, c.author.clone(), shown)
                    });
                    if known.is_none() {
                        self.remember(data);
                    }
                    let (old, author, shown) = match known {
                        Some((old, author, shown)) => (Some(old), Some(author), shown),
                        None => (None, None, None),
                    };
                    // Link previews and pins resend the same text: not an edit.
                    if old.as_deref() != Some(new) {
                        // The overlay only shows edits whose old text it knows.
                        if let (Some(old), Some(author), Some(channel)) =
                            (&old, &author, str_field(data, "channel_id"))
                        {
                            crate::link::client().logged(
                                channel,
                                id,
                                author,
                                Change::Edited {
                                    old: old.clone(),
                                    new: new.to_owned(),
                                },
                            );
                        }
                        self.log.write(&json!({
                            "ts": unix_millis(),
                            "event": "edit",
                            "id": id,
                            "channel_id": str_field(data, "channel_id"),
                            "author": author.unwrap_or_else(|| author_of(data)),
                            "old": old,
                            "new": new,
                        }));
                    }
                    // Also on same-text updates, or they'd wipe the history shown.
                    if let Some(content) = shown {
                        let mut data = data.clone();
                        data["content"] = Value::String(content);
                        return Action::Replace(data);
                    }
                }
            }
            "MESSAGE_DELETE" => {
                // Keep it on screen by turning the delete into an edit.
                if let Some(ghost) = str_field(data, "id")
                    .and_then(|id| self.deleted(id, str_field(data, "channel_id"), false))
                {
                    return Action::ReplaceEvents(vec![("MESSAGE_UPDATE".to_owned(), ghost)]);
                }
            }
            "MESSAGE_DELETE_BULK" => {
                let ids = data.get("ids").and_then(Value::as_array);
                let channel = str_field(data, "channel_id");
                let mut ghosts = Vec::new();
                let mut gone = Vec::new();
                for id in ids.into_iter().flatten().filter_map(Value::as_str) {
                    match self.deleted(id, channel, true) {
                        Some(ghost) => ghosts.push(("MESSAGE_UPDATE".to_owned(), ghost)),
                        None => gone.push(id),
                    }
                }
                // One update per revived message; the rest are still deleted.
                if !ghosts.is_empty() {
                    if !gone.is_empty() {
                        let mut rest = data.clone();
                        rest["ids"] = json!(gone);
                        ghosts.push(("MESSAGE_DELETE_BULK".to_owned(), rest));
                    }
                    return Action::ReplaceEvents(ghosts);
                }
            }
            _ => {}
        }
        // Otherwise the logger never alters live traffic.
        Action::Pass
    }
}

/// What a ghost (a deleted message kept on screen) says. With the overlay
/// connected it's the message as it was, and the overlay draws its text in
/// red; markdown has no colour of its own. Without one, a marker in front
/// shows it was deleted.
fn ghost_text(content: &str, overlay: bool) -> String {
    if overlay {
        content.to_owned()
    } else {
        format!("🗑️🔴 [DELETED] {content}")
    }
}

/// `new` followed by each earlier version as a `-# ✏️ …` subtext line, oldest first.
fn with_history(new: &str, edits: &[String]) -> String {
    let mut out = new.to_owned();
    for old in edits {
        // Subtext covers one line, so fold multi-line versions onto it.
        let old = old.replace('\n', " ");
        out.push_str("\n-# ✏️ ");
        out.push_str(if old.trim().is_empty() {
            "(empty)"
        } else {
            &old
        });
    }
    out
}

/// True for the endpoint that sends a message: `POST /channels/{id}/messages`.
fn is_message_send(method: &str, path: &str) -> bool {
    method == "POST" && path.contains("/channels/") && path.ends_with("/messages")
}

/// Replies stop pinging the person you reply to, like turning the client's
/// "@ ON" toggle off every time.
struct NoReplyMention;

impl Plugin for NoReplyMention {
    fn name(&self) -> &'static str {
        "NoReplyMention"
    }

    fn on_request_body(&self, method: &str, path: &str, body: &mut Value) {
        let Some(msg) = body.as_object_mut() else {
            return;
        };
        if !is_message_send(method, path) || !msg.contains_key("message_reference") {
            return;
        }
        match msg
            .get_mut("allowed_mentions")
            .and_then(Value::as_object_mut)
        {
            Some(mentions) => {
                mentions.insert("replied_user".into(), false.into());
            }
            // With no `allowed_mentions` Discord parses every mention. Once we
            // send one, `parse` must list them all or @mentions stop pinging.
            None => {
                msg.insert(
                    "allowed_mentions".into(),
                    json!({"parse": ["users", "roles", "everyone"], "replied_user": false}),
                );
            }
        }
    }
}

/// Strip tracking parameters (`utm_*`, `fbclid`, YouTube/Spotify `si`, …) from
/// links in messages you send or edit.
struct ClearUrls;

impl Plugin for ClearUrls {
    fn name(&self) -> &'static str {
        "ClearURLs"
    }

    fn on_request_body(&self, method: &str, path: &str, body: &mut Value) {
        if !is_send_or_edit(method, path) {
            return;
        }
        if let Some(content) = body.get_mut("content")
            && let Some(text) = content.as_str()
        {
            let cleaned = clean_urls(text);
            if cleaned != text {
                *content = Value::String(cleaned);
            }
        }
    }
}

/// True for sending (`POST …/messages`) or editing (`PATCH …/messages/{id}`) a message.
fn is_send_or_edit(method: &str, path: &str) -> bool {
    matches!(method, "POST" | "PATCH") && path.contains("/channels/") && path.contains("/messages")
}

/// Replace text in messages you send or edit, by the `[TextReplace] rules` in
/// the config (plain text, applied in order, read live).
struct TextReplace {
    config: Arc<RwLock<Config>>,
}

impl Plugin for TextReplace {
    fn name(&self) -> &'static str {
        "TextReplace"
    }

    fn on_request_body(&self, method: &str, path: &str, body: &mut Value) {
        if !is_send_or_edit(method, path) {
            return;
        }
        let Some(content) = body.get_mut("content") else {
            return;
        };
        let Some(text) = content.as_str() else {
            return;
        };
        let mut out = text.to_owned();
        for rule in self.config.read().replacements() {
            if !rule.find.is_empty() {
                out = out.replace(&rule.find, &rule.replace);
            }
        }
        if out != text {
            *content = Value::String(out);
        }
    }
}

/// Hide new messages from people you blocked (relationship type 2), instead of
/// the client's "blocked message" row, and strip them from the history the
/// client loads over REST (`GET …/channels/{id}/messages`) on open or reload.
#[derive(Default)]
struct NoBlockedMessages {
    blocked: Mutex<HashSet<String>>,
}

impl Plugin for NoBlockedMessages {
    fn name(&self) -> &'static str {
        "NoBlockedMessages"
    }

    fn on_gateway_event(&self, event: &str, data: &Value) -> Action {
        let kind = data.get("type").and_then(Value::as_u64);
        match event {
            "READY" => {
                *self.blocked.lock() = relationships(data)
                    .filter(|r| r.get("type").and_then(Value::as_u64) == Some(2))
                    .filter_map(|r| str_field(r, "id").map(str::to_owned))
                    .collect();
            }
            // Blocking a friend arrives as an ADD of type 2; unblocking as a REMOVE.
            "RELATIONSHIP_ADD" | "RELATIONSHIP_UPDATE" => {
                if let Some(id) = str_field(data, "id") {
                    let mut blocked = self.blocked.lock();
                    if kind == Some(2) {
                        blocked.insert(id.to_owned());
                    } else {
                        blocked.remove(id);
                    }
                }
            }
            "RELATIONSHIP_REMOVE" => {
                if let Some(id) = str_field(data, "id") {
                    self.blocked.lock().remove(id);
                }
            }
            "MESSAGE_CREATE" => {
                let author = data.get("author").and_then(|a| str_field(a, "id"));
                if author.is_some_and(|id| self.blocked.lock().contains(id)) {
                    return Action::Drop;
                }
            }
            _ => {}
        }
        Action::Pass
    }

    fn wants_response(&self, method: &str, path: &str) -> bool {
        method == "GET" && path.contains("/channels/") && path.ends_with("/messages")
    }

    // A short page makes the client think it reached the channel's start and
    // stop loading, so ask Discord for the maximum and trim back after filtering.
    // shortcut: a 100-message window that is nearly all blocked still comes back
    // short; page past it if that bites.
    fn on_request_query(&self, method: &str, path: &str, query: &mut String) {
        if !self.wants_response(method, path)
            || !scrolls_back(query)
            || self.blocked.lock().is_empty()
        {
            return;
        }
        let mut parts: Vec<&str> = query
            .split('&')
            .filter(|p| !p.is_empty() && !p.starts_with("limit="))
            .collect();
        parts.push("limit=100");
        *query = parts.join("&");
    }

    fn on_response_body(&self, _method: &str, _path: &str, query: &str, body: &mut Value) {
        let blocked = self.blocked.lock();
        if let Some(messages) = body.as_array_mut() {
            let before = messages.len();
            messages.retain(|m| {
                let author = m.get("author").and_then(|a| str_field(a, "id"));
                !author.is_some_and(|id| blocked.contains(id))
            });
            if scrolls_back(query) {
                // Newest first, so this keeps the page right below the client's cursor.
                let limit = query_param(query, "limit")
                    .and_then(|l| l.parse().ok())
                    .unwrap_or(50); // Discord's default
                messages.truncate(limit);
            }
            tracing::debug!(
                "NoBlockedMessages: history {before} → {} ({} blocked users)",
                messages.len(),
                blocked.len()
            );
        } else {
            tracing::debug!("NoBlockedMessages: history response isn't a list");
        }
    }
}

/// A history request for the latest messages or those `before` an id. `around`
/// and `after` windows sit elsewhere, so a bigger limit would shift them.
fn scrolls_back(query: &str) -> bool {
    query_param(query, "around").is_none() && query_param(query, "after").is_none()
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .find_map(|p| p.strip_prefix(key)?.strip_prefix('='))
}

/// Hide the "X is typing…" indicator for everyone else.
#[derive(Default)]
struct HideOthersTyping {
    self_id: Mutex<Option<String>>,
}

impl Plugin for HideOthersTyping {
    fn name(&self) -> &'static str {
        "HideOthersTyping"
    }

    fn on_gateway_event(&self, event: &str, data: &Value) -> Action {
        match event {
            "READY" => *self.self_id.lock() = ready_user_id(data),
            "TYPING_START" => {
                let user = str_field(data, "user_id");
                if !(user.is_some() && user == self.self_id.lock().as_deref()) {
                    return Action::Drop;
                }
            }
            _ => {}
        }
        Action::Pass
    }
}

/// Run [`clean_url`] on every http(s) link in `text`, leaving the rest as is.
/// Only slices at indices `find` returned, so multi-byte text can't panic.
fn clean_urls(text: &str) -> String {
    text.split_inclusive(char::is_whitespace)
        .map(|piece| {
            let word = piece.trim_end_matches(char::is_whitespace);
            let start = word
                .find("http://")
                .into_iter()
                .chain(word.find("https://"))
                .min();
            let Some(i) = start else {
                return piece.to_owned();
            };
            // A link ends at `>` (`<url>` suppresses embeds) or `)` (markdown).
            let rest = &word[i..];
            let end = rest.find(['>', ')']).unwrap_or(rest.len());
            // Sentence punctuation after a link isn't part of it.
            let end = rest[..end]
                .trim_end_matches(['.', ',', '!', '?', ';', ':'])
                .len();
            format!(
                "{}{}{}",
                &word[..i],
                clean_url(&rest[..end]),
                &piece[i + end..]
            )
        })
        .collect()
}

/// Drop tracking query parameters from one URL, keeping the rest and the fragment.
fn clean_url(url: &str) -> String {
    let (base, fragment) = url
        .split_once('#')
        .map_or((url, None), |(b, f)| (b, Some(f)));
    let Some((path, query)) = base.split_once('?') else {
        return url.to_owned();
    };
    let host = path
        .split_once("://")
        .and_then(|(_, rest)| rest.split('/').next())
        .unwrap_or("")
        .to_ascii_lowercase();
    let kept: Vec<&str> = query
        .split('&')
        .filter(|param| !is_tracking_param(&host, param.split('=').next().unwrap_or("")))
        .collect();
    let mut out = path.to_owned();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

fn is_tracking_param(host: &str, key: &str) -> bool {
    const ANYWHERE: &[&str] = &[
        "fbclid", "gclid", "dclid", "gbraid", "wbraid", "msclkid", "yclid", "igshid", "igsh",
        "mc_cid", "mc_eid", "_hsenc", "_hsmi", "ref_src",
    ];
    // `si` is a share-tracking id on these hosts, but may be meaningful elsewhere.
    const SI_HOSTS: &[&str] = &["youtube.com", "youtu.be", "spotify.com"];
    key.starts_with("utm_")
        || ANYWHERE.contains(&key)
        || (key == "si"
            && SI_HOSTS
                .iter()
                .any(|d| host == *d || host.ends_with(&format!(".{d}"))))
}

/// Log messages that contain any word from `[KeywordLogger] keywords` in the
/// config (case-insensitive) to `keywords.log`. Your own messages are skipped.
struct KeywordLogger {
    log: JsonlLog,
    config: Arc<RwLock<Config>>,
    self_id: Mutex<Option<String>>,
    last_toast: Mutex<Option<Instant>>,
}

/// At most one keyword toast per this gap, so a spammed keyword can't spawn a
/// flood of PowerShell processes. Every match is still logged.
const TOAST_GAP: Duration = Duration::from_secs(3);

impl KeywordLogger {
    fn open(path: &Path, config: Arc<RwLock<Config>>) -> Result<Self> {
        Ok(Self {
            log: JsonlLog::open(path)?,
            config,
            self_id: Mutex::new(None),
            last_toast: Mutex::new(None),
        })
    }
}

impl Plugin for KeywordLogger {
    fn name(&self) -> &'static str {
        "KeywordLogger"
    }

    fn on_gateway_event(&self, event: &str, data: &Value) -> Action {
        match event {
            "READY" => *self.self_id.lock() = ready_user_id(data),
            "MESSAGE_CREATE" => {
                let author_id = data.get("author").and_then(|a| str_field(a, "id"));
                let Some(content) = str_field(data, "content") else {
                    return Action::Pass;
                };
                if author_id.is_some() && author_id == self.self_id.lock().as_deref() {
                    return Action::Pass;
                }
                let lower = content.to_lowercase();
                let hit = self
                    .config
                    .read()
                    .keywords()
                    .iter()
                    .find(|k| !k.is_empty() && contains_word(&lower, &k.to_lowercase()))
                    .cloned();
                if let Some(keyword) = hit {
                    if let (Some(channel), Some(id)) =
                        (str_field(data, "channel_id"), str_field(data, "id"))
                    {
                        crate::link::client().keyword(channel, id, &keyword);
                    }
                    let mut last = self.last_toast.lock();
                    if last.is_none_or(|t| t.elapsed() >= TOAST_GAP) {
                        *last = Some(Instant::now());
                        let link = crate::notify::message_link(
                            str_field(data, "guild_id"),
                            str_field(data, "channel_id").unwrap_or_default(),
                            str_field(data, "id").unwrap_or_default(),
                        );
                        crate::notify::toast(
                            &format!("\u{201c}{keyword}\u{201d} from {}", author_of(data)),
                            content,
                            &link,
                        );
                    }
                    drop(last);
                    self.log.write(&json!({
                        "ts": unix_millis(),
                        "keyword": keyword,
                        "id": str_field(data, "id"),
                        "channel_id": str_field(data, "channel_id"),
                        "guild_id": str_field(data, "guild_id"),
                        "author": author_of(data),
                        "content": content,
                    }));
                }
            }
            _ => {}
        }
        Action::Pass
    }
}

/// `needle` occurs in `hay` with no letter or digit right before or after it,
/// so the keyword `art` doesn't fire on "start". Slices only at match indices.
fn contains_word(hay: &str, needle: &str) -> bool {
    hay.match_indices(needle).any(|(i, m)| {
        let before = hay[..i].chars().next_back();
        let after = hay[i + m.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// Notice when a friend removes you or you lose a server (kick, ban, deletion),
/// logging it to `relationships.log`, the console and a Windows toast. Removals you made yourself
/// are spotted from your own REST `DELETE` and logged with `by_you: true`.
struct RelationshipNotifier {
    log: JsonlLog,
    /// Display names by user or guild id (snowflakes don't collide), since the
    /// remove events carry only the id.
    names: Mutex<HashMap<String, String>>,
    /// Ids we just removed ourselves, and when, so the matching event isn't reported.
    by_you: Mutex<HashMap<String, Instant>>,
}

/// Our own DELETE explains a removal event only this soon after it; an older
/// one (e.g. a request that failed) must not hide a later real removal.
const BY_YOU_WINDOW: Duration = Duration::from_secs(60);

impl RelationshipNotifier {
    fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            log: JsonlLog::open(path)?,
            names: Mutex::new(HashMap::new()),
            by_you: Mutex::new(HashMap::new()),
        })
    }

    fn learn_user(&self, id: Option<&str>, user: Option<&Value>) {
        let name = user.and_then(display_name);
        if let (Some(id), Some(name)) = (id.or_else(|| user.and_then(|u| str_field(u, "id"))), name)
        {
            self.names.lock().insert(id.to_owned(), name.to_owned());
        }
    }

    fn learn_guild(&self, guild: &Value) {
        // Newer READY/GUILD_CREATE payloads nest the name under `properties`.
        let name = str_field(guild, "name")
            .or_else(|| guild.get("properties").and_then(|p| str_field(p, "name")));
        if let (Some(id), Some(name)) = (str_field(guild, "id"), name) {
            self.names.lock().insert(id.to_owned(), name.to_owned());
        }
    }

    fn removed(&self, kind: &str, id: &str, extra: Value) {
        let by_you = self
            .by_you
            .lock()
            .remove(id)
            .is_some_and(|t| t.elapsed() < BY_YOU_WINDOW);
        let name = self.names.lock().get(id).cloned();
        let mut entry =
            json!({"ts": unix_millis(), "event": kind, "id": id, "name": name, "by_you": by_you});
        if let (Some(e), Value::Object(more)) = (entry.as_object_mut(), extra) {
            e.extend(more);
        }
        self.log.write(&entry);
        if !by_you {
            let who = name.as_deref().unwrap_or(id);
            let notice = match (kind, entry["type"].as_str()) {
                ("relationship_remove", Some("friend")) => Some((
                    "Friend removed",
                    format!("{who} is no longer your friend"),
                    format!("discord://-/users/{id}"),
                )),
                ("guild_remove", _) => Some((
                    "Server removed",
                    format!("Removed from server {who}"),
                    "discord://-/channels/@me".to_owned(),
                )),
                _ => None,
            };
            if let Some((title, text, url)) = notice {
                tracing::info!("RelationshipNotifier: {text}");
                // shortcut: no rate limit (removals are rare); add one like KeywordLogger's if they burst.
                crate::notify::toast(title, &text, &url);
            }
        }
    }
}

impl Plugin for RelationshipNotifier {
    fn name(&self) -> &'static str {
        "RelationshipNotifier"
    }

    fn on_request(&self, method: &str, path: &str) -> Action {
        if method == "DELETE" {
            let id = ["/users/@me/relationships/", "/users/@me/guilds/"]
                .iter()
                .find_map(|prefix| {
                    path.split_once(prefix)
                        .map(|(_, id)| id.trim_end_matches('/'))
                });
            if let Some(id) = id.filter(|id| !id.is_empty() && !id.contains('/')) {
                self.by_you.lock().insert(id.to_owned(), Instant::now());
            }
        }
        Action::Pass
    }

    fn on_gateway_event(&self, event: &str, data: &Value) -> Action {
        let list = |key| {
            data.get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        };
        match event {
            "READY" => {
                for user in list("users") {
                    self.learn_user(None, Some(user));
                }
                for rel in list("relationships") {
                    self.learn_user(str_field(rel, "id"), rel.get("user"));
                }
                for guild in list("guilds") {
                    self.learn_guild(guild);
                }
            }
            "RELATIONSHIP_ADD" => self.learn_user(str_field(data, "id"), data.get("user")),
            "GUILD_CREATE" => self.learn_guild(data),
            "RELATIONSHIP_REMOVE" => {
                if let Some(id) = str_field(data, "id") {
                    let kind = match data.get("type").and_then(Value::as_u64) {
                        Some(1) => json!("friend"),
                        Some(2) => json!("blocked"),
                        Some(3) => json!("incoming_request"),
                        Some(4) => json!("outgoing_request"),
                        other => json!(other),
                    };
                    self.removed("relationship_remove", id, json!({"type": kind}));
                }
            }
            // `unavailable: true` is an outage, not a removal.
            "GUILD_DELETE" if data.get("unavailable") != Some(&Value::Bool(true)) => {
                if let Some(id) = str_field(data, "id") {
                    self.removed("guild_remove", id, json!({}));
                }
            }
            _ => {}
        }
        Action::Pass
    }
}

/// A Windows toast (and console line) when a friend goes from offline to online,
/// idle or do-not-disturb. Friends appearing as invisible count as offline.
#[derive(Default)]
struct FriendOnlineNotifier {
    state: Mutex<FriendState>,
    last_toast: Mutex<Option<Instant>>,
}

#[derive(Default)]
struct FriendState {
    /// Friend ids and display names.
    friends: HashMap<String, String>,
    /// Friends currently not offline.
    online: HashSet<String>,
    /// Whether the login presences (READY_SUPPLEMENTAL) have arrived. Before
    /// that we can't tell "just came online" from "was already online".
    seeded: bool,
}

impl FriendOnlineNotifier {
    /// Record `id`'s new status; true if a friend just came online.
    fn update(&self, id: &str, status: &str) -> bool {
        let mut s = self.state.lock();
        if !s.friends.contains_key(id) {
            return false;
        }
        if status == "offline" {
            s.online.remove(id);
            false
        } else {
            s.online.insert(id.to_owned()) && s.seeded
        }
    }
}

impl Plugin for FriendOnlineNotifier {
    fn name(&self) -> &'static str {
        "FriendOnlineNotifier"
    }

    fn on_gateway_event(&self, event: &str, data: &Value) -> Action {
        match event {
            "READY" => {
                let users: HashMap<&str, &Value> = data
                    .get("users")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|u| Some((str_field(u, "id")?, u)))
                    .collect();
                let friends = relationships(data)
                    .filter(|r| r.get("type").and_then(Value::as_u64) == Some(1))
                    .filter_map(|r| {
                        let id = str_field(r, "id")?;
                        let user = r.get("user").or_else(|| users.get(id).copied());
                        let name = user.and_then(display_name).unwrap_or(id);
                        Some((id.to_owned(), name.to_owned()))
                    })
                    .collect();
                // A new session: presences come again in READY_SUPPLEMENTAL.
                *self.state.lock() = FriendState {
                    friends,
                    ..FriendState::default()
                };
            }
            "READY_SUPPLEMENTAL" => {
                let friends = data
                    .get("merged_presences")
                    .and_then(|p| p.get("friends"))
                    .and_then(Value::as_array);
                for p in friends.into_iter().flatten() {
                    if let (Some(id), Some(status)) =
                        (str_field(p, "user_id"), str_field(p, "status"))
                    {
                        self.update(id, status);
                    }
                }
                self.state.lock().seeded = true;
            }
            "RELATIONSHIP_ADD" if data.get("type").and_then(Value::as_u64) == Some(1) => {
                if let Some(id) = str_field(data, "id") {
                    let name = data.get("user").and_then(display_name).unwrap_or(id);
                    self.state
                        .lock()
                        .friends
                        .insert(id.to_owned(), name.to_owned());
                }
            }
            "RELATIONSHIP_REMOVE" => {
                if let Some(id) = str_field(data, "id") {
                    let mut s = self.state.lock();
                    s.friends.remove(id);
                    s.online.remove(id);
                }
            }
            "PRESENCE_UPDATE" => {
                let id = data.get("user").and_then(|u| str_field(u, "id"));
                if let (Some(id), Some(status)) = (id, str_field(data, "status"))
                    && self.update(id, status)
                {
                    let name = self
                        .state
                        .lock()
                        .friends
                        .get(id)
                        .cloned()
                        .unwrap_or_default();
                    tracing::info!("FriendOnlineNotifier: {name} is online");
                    let mut last = self.last_toast.lock();
                    if last.is_none_or(|t| t.elapsed() >= TOAST_GAP) {
                        *last = Some(Instant::now());
                        crate::notify::toast(
                            "Friend online",
                            &format!("{name} is {}", status_label(status)),
                            &format!("discord://-/users/{id}"),
                        );
                    }
                }
            }
            _ => {}
        }
        Action::Pass
    }
}

fn status_label(status: &str) -> &str {
    match status {
        "idle" => "online (idle)",
        "dnd" => "online (do not disturb)",
        _ => "online",
    }
}

/// The `relationships` list of a `READY` payload.
fn relationships(data: &Value) -> impl Iterator<Item = &Value> {
    data.get("relationships")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// A user's display name, else their username.
fn display_name(user: &Value) -> Option<&str> {
    str_field(user, "global_name").or_else(|| str_field(user, "username"))
}

/// Hide what other people are playing or listening to. Custom statuses
/// (activity type 4) stay. Covers live updates, the friend/guild presences
/// sent after login (READY_SUPPLEMENTAL), guild member presences and the
/// member list sidebar.
struct IgnoreActivities;

impl Plugin for IgnoreActivities {
    fn name(&self) -> &'static str {
        "IgnoreActivities"
    }

    fn on_gateway_event(&self, event: &str, data: &Value) -> Action {
        if !matches!(
            event,
            "PRESENCE_UPDATE"
                | "READY_SUPPLEMENTAL"
                | "GUILD_CREATE"
                // the member list sidebar (lazy guild subscriptions)
                | "GUILD_MEMBER_LIST_UPDATE"
                | "GUILD_MEMBERS_CHUNK"
                | "PRESENCES_REPLACE"
        ) {
            return Action::Pass;
        }
        // Look before cloning: these payloads can be megabytes.
        if !has_activities(data) {
            return Action::Pass;
        }
        let mut data = data.clone();
        strip_activities(&mut data);
        Action::Replace(data)
    }
}

/// Custom statuses (activity type 4) are kept.
fn is_custom_status(activity: &Value) -> bool {
    activity.get("type").and_then(Value::as_u64) == Some(4)
}

/// Any `activities` array in `v` holds something other than a custom status.
fn has_activities(v: &Value) -> bool {
    match v {
        Value::Object(map) => map.iter().any(|(key, child)| match child {
            Value::Array(list) if key == "activities" => list.iter().any(|a| !is_custom_status(a)),
            _ => has_activities(child),
        }),
        Value::Array(items) => items.iter().any(has_activities),
        _ => false,
    }
}

/// Remove every non-custom-status activity from any `activities` array in `v`.
fn strip_activities(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                match child {
                    Value::Array(list) if key == "activities" => list.retain(is_custom_status),
                    _ => strip_activities(child),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(strip_activities),
        _ => {}
    }
}

/// A plugin the overlay carries out (`ferrocord-ui`), which reads the same
/// config. What it needs from Discord comes over the link.
struct InOverlay(&'static str);

impl Plugin for InOverlay {
    fn name(&self) -> &'static str {
        self.0
    }
}

/// Whether a REST response holds messages: a channel's, a search's or pins.
fn lists_messages(method: &str, path: &str) -> bool {
    method == "GET"
        && (path.ends_with("/messages")
            || path.ends_with("/messages/search")
            || path.ends_with("/pins"))
}

/// Tells the overlay who each message mentions, so it can draw their avatars.
struct MentionAvatars;

impl MentionAvatars {
    /// Messages may be nested: search results come in lists of lists.
    fn read(value: &Value) {
        match value {
            Value::Array(items) => items.iter().for_each(Self::read),
            Value::Object(fields) if fields.contains_key("mentions") => {
                crate::link::client().mentions(value);
            }
            Value::Object(fields) => ["messages", "items", "message"]
                .iter()
                .filter_map(|f| fields.get(*f))
                .for_each(Self::read),
            _ => {}
        }
    }
}

impl Plugin for MentionAvatars {
    fn name(&self) -> &'static str {
        "MentionAvatars"
    }

    fn on_gateway_event(&self, event: &str, data: &Value) -> Action {
        if matches!(event, "MESSAGE_CREATE" | "MESSAGE_UPDATE") {
            Self::read(data);
        }
        Action::Pass
    }

    fn wants_response(&self, method: &str, path: &str) -> bool {
        lists_messages(method, path)
    }

    fn on_response_body(&self, _method: &str, _path: &str, _query: &str, body: &mut Value) {
        Self::read(body);
    }
}

/// Takes the "likely spammer" flag off everyone, so the client doesn't fold
/// their messages away.
struct ILoveSpam;

/// The user flag Discord sets on accounts it takes for spammers.
const SPAMMER: u64 = 1 << 20;

/// Clears [`SPAMMER`] on every user in `value`. Messages, channels and
/// members have a `flags` too, with other meanings; only users have a
/// `username`.
fn clear_spammers(value: &mut Value) -> bool {
    let mut changed = false;
    match value {
        Value::Array(items) => {
            for item in items {
                changed |= clear_spammers(item);
            }
        }
        Value::Object(fields) => {
            if fields.contains_key("username") {
                for name in ["flags", "public_flags"] {
                    if let Some(flags) = fields.get_mut(name)
                        && let Some(bits) = flags.as_u64().filter(|b| b & SPAMMER != 0)
                    {
                        *flags = (bits & !SPAMMER).into();
                        changed = true;
                    }
                }
            }
            for field in fields.values_mut() {
                changed |= clear_spammers(field);
            }
        }
        _ => {}
    }
    changed
}

impl Plugin for ILoveSpam {
    fn name(&self) -> &'static str {
        "iLoveSpam"
    }

    fn on_gateway_data(&self, _event: &str, data: &mut Value) -> bool {
        clear_spammers(data)
    }

    fn wants_response(&self, method: &str, path: &str) -> bool {
        lists_messages(method, path)
    }

    fn on_response_body(&self, _method: &str, _path: &str, _query: &str, body: &mut Value) {
        clear_spammers(body);
    }
}

/// Rounds the relative times in messages (`<t:…:R>`) down: 7.6 years ago is
/// "7 years ago", not "8 years ago".
///
/// The client rounds and words these itself, so one it would round up is
/// replaced by the right words. That loses its hover date and it no longer
/// counts on, so only those are replaced, and only from a day up, where the
/// words stay right for hours. The words are English. Your own messages are
/// left alone, or the words would end up in them when you edit one.
#[derive(Default)]
struct DontRoundMyTimestamps {
    self_id: Mutex<Option<String>>,
}

/// How the client words a stretch of time, with moment.js's steps and a
/// choice of rounding, and whether it's a day or more.
fn time_in_words(seconds: u64, round: fn(f64) -> f64) -> (String, bool) {
    let seconds = seconds as f64;
    let days = seconds / 86_400.0;
    // The average month and year of the Gregorian calendar.
    let (d, mo, y) = (
        round(days),
        round(days / 30.436_875),
        round(days / 365.242_5),
    );
    let (m, h) = (round(seconds / 60.0), round(seconds / 3600.0));
    let long = h >= 22.0;
    let words = if seconds < 45.0 {
        "a few seconds".to_owned()
    } else if m <= 1.0 {
        "a minute".to_owned()
    } else if m < 45.0 {
        format!("{m} minutes")
    } else if h <= 1.0 {
        "an hour".to_owned()
    } else if h < 22.0 {
        format!("{h} hours")
    } else if d <= 1.0 {
        "a day".to_owned()
    } else if d < 26.0 {
        format!("{d} days")
    } else if mo <= 1.0 {
        "a month".to_owned()
    } else if mo < 11.0 {
        format!("{mo} months")
    } else if y <= 1.0 {
        "a year".to_owned()
    } else {
        format!("{y} years")
    };
    (words, long)
}

/// `at` as words rounded down, if the client would round it up. Both are Unix
/// seconds.
fn rounded_down(at: i64, now: i64) -> Option<String> {
    let apart = at.abs_diff(now);
    let (down, long) = time_in_words(apart, f64::floor);
    let (nearest, _) = time_in_words(apart, f64::round);
    (long && down != nearest).then(|| {
        if at > now {
            format!("in {down}")
        } else {
            format!("{down} ago")
        }
    })
}

/// `text` with its relative times rounded down; `None` if none change. Code
/// shows timestamps as they're written, so it's left alone.
fn round_down_times(text: &str, now: i64) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut ticks = 0;
    let mut changed = false;
    while let Some((before, after)) = rest.split_once("<t:") {
        out.push_str(before);
        ticks += before.matches('`').count();
        let words = after.split_once('>').and_then(|(tag, tail)| {
            let at = tag.strip_suffix(":R")?.parse().ok()?;
            Some((rounded_down(at, now)?, tail))
        });
        match words {
            Some((words, tail)) if ticks % 2 == 0 => {
                out.push_str(&words);
                rest = tail;
                changed = true;
            }
            _ => {
                out.push_str("<t:");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    changed.then_some(out)
}

impl DontRoundMyTimestamps {
    /// Edits the messages in `value`, leaving yours alone.
    fn edit(&self, value: &mut Value) -> bool {
        // Without knowing who you are, any message could be yours.
        let Some(me) = self.self_id.lock().clone() else {
            return false;
        };
        let now = i64::try_from(unix_millis() / 1000).unwrap_or(i64::MAX);
        edit_messages(value, &me, now)
    }
}

fn edit_messages(value: &mut Value, me: &str, now: i64) -> bool {
    let mut changed = false;
    match value {
        Value::Array(items) => {
            for item in items {
                changed |= edit_messages(item, me, now);
            }
        }
        Value::Object(fields) => {
            let author = fields.get("author").and_then(|a| str_field(a, "id"));
            if author.is_some_and(|id| id != me)
                && let Some(Value::String(text)) = fields.get_mut("content")
                && let Some(new) = round_down_times(text, now)
            {
                *text = new;
                changed = true;
            }
            // A reply's original, search results and pins.
            for name in ["referenced_message", "messages", "items", "message"] {
                if let Some(inner) = fields.get_mut(name) {
                    changed |= edit_messages(inner, me, now);
                }
            }
        }
        _ => {}
    }
    changed
}

impl Plugin for DontRoundMyTimestamps {
    fn name(&self) -> &'static str {
        "DontRoundMyTimestamps"
    }

    fn on_gateway_event(&self, event: &str, data: &Value) -> Action {
        if event == "READY" {
            // Without the English words this has nothing right to say.
            let english = data
                .get("user")
                .and_then(|user| str_field(user, "locale"))
                .is_none_or(|locale| locale.starts_with("en"));
            *self.self_id.lock() = ready_user_id(data).filter(|_| english);
        }
        Action::Pass
    }

    fn on_gateway_data(&self, event: &str, data: &mut Value) -> bool {
        matches!(event, "MESSAGE_CREATE" | "MESSAGE_UPDATE") && self.edit(data)
    }

    fn wants_response(&self, method: &str, path: &str) -> bool {
        lists_messages(method, path)
    }

    fn on_response_body(&self, _method: &str, _path: &str, _query: &str, body: &mut Value) {
        self.edit(body);
    }
}

/// Our own user id, from a `READY` payload.
fn ready_user_id(data: &Value) -> Option<String> {
    data.get("user")
        .and_then(|u| str_field(u, "id"))
        .map(str::to_owned)
}

/// A private, append-only JSON Lines file, rotated at startup when large.
struct JsonlLog(Mutex<File>);

impl JsonlLog {
    fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating log dir {}", parent.display()))?;
        }
        rotate_if_large(path, LOG_CAP_BYTES);
        let file =
            open_private_append(path).with_context(|| format!("opening log {}", path.display()))?;
        Ok(Self(Mutex::new(file)))
    }

    /// Write one record. A failed write must never kill the proxy.
    fn write(&self, entry: &Value) {
        let mut line = entry.to_string();
        line.push('\n');
        if let Err(e) = self.0.lock().write_all(line.as_bytes()) {
            tracing::warn!("log write failed: {e}");
        }
    }
}

/// `data["field"]` as a string, if present and a string.
fn str_field<'a>(data: &'a Value, field: &str) -> Option<&'a str> {
    data.get(field).and_then(Value::as_str)
}

/// A human-readable author: username, else the author id, else "unknown".
fn author_of(data: &Value) -> String {
    let author = data.get("author");
    author
        .and_then(|a| str_field(a, "username"))
        .or_else(|| author.and_then(|a| str_field(a, "id")))
        .unwrap_or("unknown")
        .to_owned()
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Rotate `messages.log` past this size (keeps one old file, so ≤ ~2× on disk).
const LOG_CAP_BYTES: u64 = 10 * 1024 * 1024;

/// If the log is over `cap`, move it to `<name>.1` (replacing an older one) so a
/// fresh log starts. The moved file keeps its private permissions.
/// shortcut: checked once at startup; a single session can still grow past it.
fn rotate_if_large(path: &Path, cap: u64) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > cap) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        if let Err(e) = std::fs::rename(path, &old) {
            tracing::warn!("rotating {}: {e}", path.display());
        }
    }
}

/// Open a file for append, creating it 0600 on Unix (Ashcord bug #3: message
/// content must stay private). On Windows the per-user config dir is already
/// ACL-private.
fn open_private_append(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> Arc<RwLock<Config>> {
        Arc::new(RwLock::new(Config::default()))
    }

    fn config_from(toml: &str) -> Arc<RwLock<Config>> {
        Arc::new(RwLock::new(toml::from_str(toml).unwrap()))
    }

    #[test]
    fn edit_history_shows_earlier_versions_on_others_messages_only() {
        let path = temp_log("history");
        let logger = MessageLogger::open(&path, false, test_config()).unwrap();
        logger.on_gateway_event("READY", &json(r#"{"user":{"id":"me"}}"#));
        let msg = |id: &str, author: &str, text: &str| {
            json(&format!(
                r#"{{"id":"{id}","channel_id":"c","content":"{text}","author":{{"id":"{author}","username":"x"}}}}"#
            ))
        };
        logger.on_gateway_event("MESSAGE_CREATE", &msg("1", "them", "one"));
        logger.on_gateway_event("MESSAGE_UPDATE", &msg("1", "them", "two"));
        let Action::Replace(d) =
            logger.on_gateway_event("MESSAGE_UPDATE", &msg("1", "them", r"three\nlines"))
        else {
            panic!("an edit to someone else's message should show its history");
        };
        assert_eq!(d["content"], "three\nlines\n-# ✏️ one\n-# ✏️ two");
        // A same-text update (embed resolving) keeps the history on screen.
        assert!(matches!(
            logger.on_gateway_event("MESSAGE_UPDATE", &msg("1", "them", r"three\nlines")),
            Action::Replace(_)
        ));
        // Our own messages are left alone, or the history lands in the edit box.
        logger.on_gateway_event("MESSAGE_CREATE", &msg("2", "me", "a"));
        assert!(matches!(
            logger.on_gateway_event("MESSAGE_UPDATE", &msg("2", "me", "b")),
            Action::Pass
        ));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn edit_history_off_passes_edits_through() {
        let path = temp_log("history-off");
        let config = config_from("[plugins]\nEditHistory = false\n");
        let logger = MessageLogger::open(&path, false, config).unwrap();
        let create = r#"{"id":"1","channel_id":"c","content":"a","author":{"id":"them"}}"#;
        logger.on_gateway_event("MESSAGE_CREATE", &json(create));
        let update = r#"{"id":"1","channel_id":"c","content":"b","author":{"id":"them"}}"#;
        assert!(matches!(
            logger.on_gateway_event("MESSAGE_UPDATE", &json(update)),
            Action::Pass
        ));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn edit_history_keeps_the_last_few_versions() {
        let edits: Vec<String> = (0..EDITS_CAP).map(|i| i.to_string()).collect();
        assert_eq!(with_history("new", &[]), "new");
        assert_eq!(with_history("n", &["".into()]), "n\n-# ✏️ (empty)");
        // The overlay colours a ghost itself; without it a marker shows instead.
        assert_eq!(ghost_text("hi", true), "hi");
        assert_eq!(ghost_text("hi", false), "🗑️🔴 [DELETED] hi");
        assert_eq!(
            with_history("n", &edits).matches("-# ✏️").count(),
            EDITS_CAP
        );
    }

    #[test]
    fn text_replace_applies_rules_in_order_to_sends_and_edits() {
        let plugin = TextReplace {
            config: config_from(
                r#"[TextReplace]
                rules = [{ find = "{{shrug}}", replace = "¯\\_(ツ)_/¯" }, { find = "ツ", replace = "ツ!" }, { find = "", replace = "x" }]"#,
            ),
        };
        let mut body = json(r#"{"content":"well {{shrug}}"}"#);
        plugin.on_request_body("POST", "/api/v9/channels/1/messages", &mut body);
        assert_eq!(body["content"], "well ¯\\_(ツ!)_/¯");
        let mut edit = json(r#"{"content":"{{shrug}}"}"#);
        plugin.on_request_body("PATCH", "/api/v9/channels/1/messages/2", &mut edit);
        assert_eq!(edit["content"], "¯\\_(ツ!)_/¯");
        // Other endpoints are untouched.
        let mut other = json(r#"{"content":"{{shrug}}"}"#);
        plugin.on_request_body("PATCH", "/api/v9/users/@me", &mut other);
        assert_eq!(other["content"], "{{shrug}}");
    }

    #[test]
    fn no_blocked_messages_drops_only_blocked_authors() {
        let p = NoBlockedMessages::default();
        p.on_gateway_event(
            "READY",
            &json(r#"{"relationships":[{"id":"b","type":2},{"id":"f","type":1}]}"#),
        );
        let from = |id: &str| json(&format!(r#"{{"id":"m","author":{{"id":"{id}"}}}}"#));
        assert!(matches!(
            p.on_gateway_event("MESSAGE_CREATE", &from("b")),
            Action::Drop
        ));
        assert!(matches!(
            p.on_gateway_event("MESSAGE_CREATE", &from("f")),
            Action::Pass
        ));
        // Blocking a friend, then unblocking.
        p.on_gateway_event("RELATIONSHIP_ADD", &json(r#"{"id":"f","type":2}"#));
        assert!(matches!(
            p.on_gateway_event("MESSAGE_CREATE", &from("f")),
            Action::Drop
        ));
        p.on_gateway_event("RELATIONSHIP_REMOVE", &json(r#"{"id":"f","type":2}"#));
        assert!(matches!(
            p.on_gateway_event("MESSAGE_CREATE", &from("f")),
            Action::Pass
        ));
    }

    #[test]
    fn no_blocked_messages_filters_history() {
        let p = NoBlockedMessages::default();
        p.on_gateway_event("READY", &json(r#"{"relationships":[{"id":"b","type":2}]}"#));
        let path = "/api/v9/channels/1/messages";
        assert!(p.wants_response("GET", path));
        assert!(!p.wants_response("POST", path));
        assert!(!p.wants_response("GET", "/api/v9/channels/1/messages/2"));
        let mut history =
            json(r#"[{"id":"1","author":{"id":"b"}},{"id":"2","author":{"id":"f"}}]"#);
        p.on_response_body("GET", path, "", &mut history);
        assert_eq!(history, json(r#"[{"id":"2","author":{"id":"f"}}]"#));
    }

    #[test]
    fn no_blocked_messages_keeps_pages_full() {
        let p = NoBlockedMessages::default();
        let path = "/api/v9/channels/1/messages";
        let widened = |q: &str| {
            let mut q = q.to_owned();
            p.on_request_query("GET", path, &mut q);
            q
        };
        // Nobody blocked: leave the request alone.
        assert_eq!(widened("limit=10"), "limit=10");
        p.on_gateway_event("READY", &json(r#"{"relationships":[{"id":"b","type":2}]}"#));
        assert_eq!(widened("limit=10"), "limit=100");
        assert_eq!(widened("before=5&limit=10"), "before=5&limit=100");
        assert_eq!(widened(""), "limit=100");
        assert_eq!(widened("around=5&limit=10"), "around=5&limit=10");
        assert_eq!(widened("after=5&limit=10"), "after=5&limit=10");

        // 3 newest are blocked; the client asked for 2 and gets the next 2.
        let mut history = json(
            r#"[{"id":"9","author":{"id":"b"}},{"id":"8","author":{"id":"b"}},
                {"id":"7","author":{"id":"b"}},{"id":"6","author":{"id":"f"}},
                {"id":"5","author":{"id":"f"}},{"id":"4","author":{"id":"f"}}]"#,
        );
        p.on_response_body("GET", path, "before=10&limit=2", &mut history);
        assert_eq!(
            history,
            json(r#"[{"id":"6","author":{"id":"f"}},{"id":"5","author":{"id":"f"}}]"#)
        );
    }

    #[test]
    fn hide_others_typing_keeps_only_our_own() {
        let p = HideOthersTyping::default();
        let typing = |id: &str| json(&format!(r#"{{"user_id":"{id}","channel_id":"c"}}"#));
        // Before READY we don't know who we are: hide everyone.
        assert!(matches!(
            p.on_gateway_event("TYPING_START", &typing("me")),
            Action::Drop
        ));
        p.on_gateway_event("READY", &json(r#"{"user":{"id":"me"}}"#));
        assert!(matches!(
            p.on_gateway_event("TYPING_START", &typing("me")),
            Action::Pass
        ));
        assert!(matches!(
            p.on_gateway_event("TYPING_START", &typing("you")),
            Action::Drop
        ));
    }

    // Through `update`, not PRESENCE_UPDATE, so tests don't pop real toasts.
    #[test]
    fn friend_online_fires_only_on_offline_to_online_after_login() {
        let p = FriendOnlineNotifier::default();
        p.on_gateway_event(
            "READY",
            &json(
                r#"{"relationships":[{"id":"a","type":1},{"id":"b","type":1},{"id":"x","type":2}],
                    "users":[{"id":"a","username":"alice"}]}"#,
            ),
        );
        assert_eq!(p.state.lock().friends["a"], "alice");
        assert_eq!(p.state.lock().friends["b"], "b"); // no name known: the id
        // Before the login presences arrive, nothing fires.
        assert!(!p.update("b", "online"));
        p.on_gateway_event(
            "READY_SUPPLEMENTAL",
            &json(r#"{"merged_presences":{"friends":[{"user_id":"a","status":"online"}]}}"#),
        );
        assert!(!p.update("a", "idle")); // already online
        assert!(!p.update("x", "online")); // not a friend
        assert!(!p.update("b", "offline"));
        assert!(p.update("b", "dnd")); // came online
        assert!(!p.update("b", "online")); // still online
    }

    #[test]
    fn notrack_drops_telemetry_only() {
        assert!(matches!(
            NoTrack.on_request("POST", "/api/v9/science"),
            Action::Drop
        ));
        assert!(matches!(
            NoTrack.on_request("POST", "/api/v10/metrics"),
            Action::Drop
        ));
        assert!(matches!(
            NoTrack.on_request("GET", "/api/v9/users/@me"),
            Action::Pass
        ));
    }

    #[test]
    fn silenttyping_drops_only_the_typing_broadcast() {
        assert!(matches!(
            SilentTyping.on_request("POST", "/api/v9/channels/123/typing"),
            Action::Drop
        ));
        // Only the POST broadcasts typing; leave other methods on that path alone.
        assert!(matches!(
            SilentTyping.on_request("GET", "/api/v9/channels/123/typing"),
            Action::Pass
        ));
        assert!(matches!(
            SilentTyping.on_request("POST", "/api/v9/channels/123/messages"),
            Action::Pass
        ));
    }

    fn json(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    fn temp_log(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "ferrocord-msglog-{tag}-{}-{}.log",
            std::process::id(),
            unix_millis()
        ))
    }

    #[test]
    fn logs_deleted_content_from_the_cache() {
        let path = temp_log("delete");
        let logger = MessageLogger::open(&path, false, test_config()).unwrap();
        logger.on_gateway_event(
            "MESSAGE_CREATE",
            &json(r#"{"id":"1","channel_id":"c","content":"secret","author":{"username":"ben"}}"#),
        );
        logger.on_gateway_event("MESSAGE_DELETE", &json(r#"{"id":"1","channel_id":"c"}"#));

        let line = std::fs::read_to_string(&path).unwrap();
        let entry = json(line.trim());
        assert_eq!(entry["event"], "delete");
        assert_eq!(entry["content"], "secret");
        assert_eq!(entry["author"], "ben");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn revive_rewrites_delete_into_a_marked_edit() {
        let path = temp_log("revive");
        let logger = MessageLogger::open(&path, true, test_config()).unwrap();
        logger.on_gateway_event(
            "MESSAGE_CREATE",
            &json(r#"{"id":"9","channel_id":"c","content":"oops","author":{"username":"ben"}}"#),
        );
        let action = logger.on_gateway_event("MESSAGE_DELETE", &json(r#"{"id":"9"}"#));

        let Action::ReplaceEvents(mut events) = action else {
            panic!("expected the delete to be rewritten");
        };
        let (t, d) = events.remove(0);
        assert_eq!(t, "MESSAGE_UPDATE");
        assert_eq!(d["id"], "9");
        assert_eq!(d["channel_id"], "c"); // recovered from the cache, not the delete
        assert_eq!(d["content"], "🗑️🔴 [DELETED] oops"); // no overlay in tests

        // Without a cached original we can't resurrect, so it passes through.
        assert!(matches!(
            logger.on_gateway_event("MESSAGE_DELETE", &json(r#"{"id":"unknown"}"#)),
            Action::Pass
        ));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn revive_skips_our_own_messages() {
        let path = temp_log("revive-self");
        let logger = MessageLogger::open(&path, true, test_config()).unwrap();
        logger.on_gateway_event("READY", &json(r#"{"user":{"id":"me","username":"ben"}}"#));
        logger.on_gateway_event(
            "MESSAGE_CREATE",
            &json(r#"{"id":"5","channel_id":"c","content":"mine","author":{"id":"me"}}"#),
        );
        logger.on_gateway_event(
            "MESSAGE_CREATE",
            &json(r#"{"id":"6","channel_id":"c","content":"theirs","author":{"id":"them"}}"#),
        );

        assert!(matches!(
            logger.on_gateway_event("MESSAGE_DELETE", &json(r#"{"id":"5"}"#)),
            Action::Pass
        ));
        assert!(matches!(
            logger.on_gateway_event("MESSAGE_DELETE", &json(r#"{"id":"6"}"#)),
            Action::ReplaceEvents(_)
        ));
        // Our own delete is still logged.
        let log = std::fs::read_to_string(&path).unwrap();
        assert_eq!(json(log.lines().next().unwrap())["content"], "mine");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn cache_evicts_oldest_past_the_cap() {
        let path = temp_log("evict");
        let logger = MessageLogger::open(&path, false, test_config()).unwrap();
        for i in 0..=CACHE_CAP {
            logger.remember(&json(&format!(r#"{{"id":"{i}","content":"m"}}"#)));
        }
        // Re-seeing a cached id (an edit) must not grow the queue or evict.
        logger.remember(&json(r#"{"id":"5","content":"edited"}"#));

        let cache = logger.cache.lock();
        assert_eq!(cache.by_id.len(), CACHE_CAP);
        assert_eq!(cache.order.len(), CACHE_CAP);
        assert!(!cache.by_id.contains_key("0")); // oldest evicted
        assert!(cache.by_id.contains_key(&CACHE_CAP.to_string())); // newest kept
        assert_eq!(cache.by_id["5"].content, "edited");
        drop(cache);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn partial_edit_keeps_the_cached_author() {
        let path = temp_log("partial");
        let logger = MessageLogger::open(&path, true, test_config()).unwrap();
        logger.on_gateway_event("READY", &json(r#"{"user":{"id":"me"}}"#));
        logger.on_gateway_event(
            "MESSAGE_CREATE",
            &json(r#"{"id":"3","channel_id":"c","content":"a","author":{"id":"me","username":"ben"}}"#),
        );
        // An update with no author/channel must not blank them in the cache.
        logger.on_gateway_event("MESSAGE_UPDATE", &json(r#"{"id":"3","content":"b"}"#));

        let log = std::fs::read_to_string(&path).unwrap();
        let edit = json(log.lines().next_back().unwrap());
        assert_eq!(edit["author"], "ben");
        assert_eq!(edit["old"], "a");
        // Still recognised as ours, so the delete isn't revived.
        assert!(matches!(
            logger.on_gateway_event("MESSAGE_DELETE", &json(r#"{"id":"3"}"#)),
            Action::Pass
        ));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn big_log_is_rotated_once() {
        let path = temp_log("rotate");
        let old = std::path::PathBuf::from(format!("{}.1", path.display()));
        std::fs::write(&path, "x".repeat(20)).unwrap();

        rotate_if_large(&path, 100); // under the cap: left alone
        assert!(path.exists() && !old.exists());
        rotate_if_large(&path, 10); // over: moved aside
        assert!(!path.exists());
        assert_eq!(std::fs::read_to_string(&old).unwrap().len(), 20);
        rotate_if_large(&path, 10); // missing file: no-op, no panic

        std::fs::remove_file(&old).ok();
    }

    #[test]
    fn bulk_delete_logs_each_and_revives_what_it_can() {
        let path = temp_log("bulk");
        let logger = MessageLogger::open(&path, true, test_config()).unwrap();
        logger.on_gateway_event(
            "MESSAGE_CREATE",
            &json(r#"{"id":"1","channel_id":"c","content":"spam","author":{"id":"x"}}"#),
        );
        let action = logger.on_gateway_event(
            "MESSAGE_DELETE_BULK",
            &json(r#"{"ids":["1","2"],"channel_id":"c","guild_id":"g"}"#),
        );

        let Action::ReplaceEvents(events) = action else {
            panic!("expected the bulk delete to be split");
        };
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, "MESSAGE_UPDATE");
        assert_eq!(events[0].1["content"], "🗑️🔴 [DELETED] spam");
        // The uncached id is still deleted, keeping the rest of the payload.
        assert_eq!(events[1].0, "MESSAGE_DELETE_BULK");
        assert_eq!(
            events[1].1,
            json(r#"{"ids":["2"],"channel_id":"c","guild_id":"g"}"#)
        );

        let log = std::fs::read_to_string(&path).unwrap();
        let entries: Vec<Value> = log.lines().map(json).collect();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e["bulk"] == true));
        assert_eq!(entries[0]["content"], "spam");
        assert_eq!(entries[1]["content"], Value::Null);

        // Nothing cached → nothing to revive → passes through.
        assert!(matches!(
            logger.on_gateway_event(
                "MESSAGE_DELETE_BULK",
                &json(r#"{"ids":["3"],"channel_id":"c"}"#)
            ),
            Action::Pass
        ));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn no_reply_mention_only_touches_replies() {
        let send = "/api/v9/channels/1/messages";
        let mut reply = json(r#"{"content":"hi","message_reference":{"message_id":"9"}}"#);
        NoReplyMention.on_request_body("POST", send, &mut reply);
        assert_eq!(reply["allowed_mentions"]["replied_user"], false);
        assert_eq!(
            reply["allowed_mentions"]["parse"],
            json(r#"["users","roles","everyone"]"#)
        );

        // An existing allowed_mentions keeps its other rules.
        let mut reply = json(
            r#"{"message_reference":{},"allowed_mentions":{"parse":["users"],"replied_user":true}}"#,
        );
        NoReplyMention.on_request_body("POST", send, &mut reply);
        assert_eq!(
            reply["allowed_mentions"],
            json(r#"{"parse":["users"],"replied_user":false}"#)
        );

        let mut plain = json(r#"{"content":"hi"}"#);
        NoReplyMention.on_request_body("POST", send, &mut plain);
        assert_eq!(plain, json(r#"{"content":"hi"}"#));
        let mut not_object = json("[1]");
        NoReplyMention.on_request_body("POST", send, &mut not_object); // must not panic
    }

    #[test]
    fn clear_urls_strips_tracking_only() {
        assert_eq!(
            clean_urls("look https://ex.com/a?utm_source=x&id=5#top\u{a0}ok"),
            "look https://ex.com/a?id=5#top\u{a0}ok"
        );
        assert_eq!(
            clean_urls("<https://youtu.be/abc?si=TRACK> and https://other.com/?si=keep"),
            "<https://youtu.be/abc> and https://other.com/?si=keep"
        );
        assert_eq!(
            clean_urls("[x](https://www.spotify.com/t?si=1&fbclid=2)\nno link é"),
            "[x](https://www.spotify.com/t)\nno link é"
        );
        assert_eq!(clean_urls("https://ex.com/plain"), "https://ex.com/plain");
        // Punctuation after a link stays in the sentence.
        assert_eq!(
            clean_urls("see https://a.com/?utm_source=tw, ok. https://b.com/?id=1&gclid=2."),
            "see https://a.com/, ok. https://b.com/?id=1."
        );

        let mut body = json(r#"{"content":"https://a.com/?gclid=1"}"#);
        ClearUrls.on_request_body("PATCH", "/api/v9/channels/1/messages/2", &mut body);
        assert_eq!(body["content"], "https://a.com/");
    }

    #[test]
    fn keyword_logger_logs_matches_from_others() {
        let path = temp_log("keywords");
        let cfg: Config = toml::from_str("[KeywordLogger]\nkeywords = [\"Rust\", \"\"]\n").unwrap();
        let logger = KeywordLogger::open(&path, Arc::new(RwLock::new(cfg))).unwrap();
        logger.on_gateway_event("READY", &json(r#"{"user":{"id":"me"}}"#));
        let msg = |author: &str, content: &str| {
            json(&format!(
                r#"{{"id":"1","channel_id":"c","content":"{content}","author":{{"id":"{author}","username":"{author}"}}}}"#
            ))
        };
        logger.on_gateway_event("MESSAGE_CREATE", &msg("them", "I love RUST"));
        logger.on_gateway_event("MESSAGE_CREATE", &msg("me", "rust rust"));
        logger.on_gateway_event("MESSAGE_CREATE", &msg("them", "nothing here"));
        logger.on_gateway_event("MESSAGE_CREATE", &msg("them", "trusty rusted"));

        let log = std::fs::read_to_string(&path).unwrap();
        let entries: Vec<Value> = log.lines().map(json).collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["keyword"], "Rust");
        assert_eq!(entries[0]["author"], "them");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn keywords_match_whole_words_only() {
        assert!(contains_word("i love rust!", "rust"));
        assert!(contains_word("rust", "rust"));
        assert!(contains_word("é rust é", "rust"));
        assert!(contains_word("ferro cord, ok", "ferro cord"));
        assert!(!contains_word("trust me", "rust"));
        assert!(!contains_word("rusty", "rust"));
        assert!(contains_word("rusty rust", "rust")); // a later match counts
    }

    #[test]
    fn stale_own_delete_does_not_hide_a_later_removal() {
        let path = temp_log("relationships-stale");
        let n = RelationshipNotifier::open(&path).unwrap();
        // Our DELETE long ago (it failed); the friend removes us now.
        if let Some(old) = Instant::now().checked_sub(BY_YOU_WINDOW * 2) {
            n.by_you.lock().insert("u1".into(), old);
        }
        n.on_gateway_event("RELATIONSHIP_REMOVE", &json(r#"{"id":"u1","type":1}"#));
        let log = std::fs::read_to_string(&path).unwrap();
        assert_eq!(json(log.trim())["by_you"], false);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn relationship_notifier_names_removals_and_spots_our_own() {
        let path = temp_log("relationships");
        let n = RelationshipNotifier::open(&path).unwrap();
        n.on_gateway_event(
            "READY",
            &json(r#"{"users":[{"id":"u1","username":"amy"}],
                      "relationships":[{"id":"u1","type":1},{"id":"u2","type":1,"user":{"id":"u2","username":"bo"}}],
                      "guilds":[{"id":"g1","properties":{"name":"Rustaceans"}}]}"#),
        );
        n.on_gateway_event("RELATIONSHIP_REMOVE", &json(r#"{"id":"u1","type":1}"#));
        n.on_request("DELETE", "/api/v9/users/@me/relationships/u2");
        n.on_gateway_event("RELATIONSHIP_REMOVE", &json(r#"{"id":"u2","type":1}"#));
        n.on_gateway_event("GUILD_DELETE", &json(r#"{"id":"g1","unavailable":true}"#)); // outage: ignored
        n.on_gateway_event("GUILD_DELETE", &json(r#"{"id":"g1"}"#));

        let log = std::fs::read_to_string(&path).unwrap();
        let e: Vec<Value> = log.lines().map(json).collect();
        assert_eq!(e.len(), 3);
        assert_eq!(
            (&e[0]["name"], &e[0]["type"], &e[0]["by_you"]),
            (&json(r#""amy""#), &json(r#""friend""#), &json("false"))
        );
        assert_eq!(
            (&e[1]["name"], &e[1]["by_you"]),
            (&json(r#""bo""#), &json("true"))
        );
        assert_eq!(
            (&e[2]["event"], &e[2]["name"]),
            (&json(r#""guild_remove""#), &json(r#""Rustaceans""#))
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn ignore_activities_keeps_custom_status() {
        let presence = json(
            r#"{"user":{"id":"1"},"activities":[{"type":0,"name":"Game"},{"type":4,"state":"hi"}]}"#,
        );
        let Action::Replace(d) = IgnoreActivities.on_gateway_event("PRESENCE_UPDATE", &presence)
        else {
            panic!("expected the game to be stripped");
        };
        assert_eq!(d["activities"], json(r#"[{"type":4,"state":"hi"}]"#));

        // Nested presences (READY_SUPPLEMENTAL) are stripped too.
        let supp = json(r#"{"merged_presences":{"friends":[{"activities":[{"type":2}]}]}}"#);
        let Action::Replace(d) = IgnoreActivities.on_gateway_event("READY_SUPPLEMENTAL", &supp)
        else {
            panic!("expected nested activities to be stripped");
        };
        assert_eq!(
            d["merged_presences"]["friends"][0]["activities"],
            json("[]")
        );

        let list = json(
            r#"{"ops":[{"op":"SYNC","items":[{"member":{"presence":{"activities":[{"type":0},{"type":4}]}}}]}]}"#,
        );
        let Action::Replace(d) =
            IgnoreActivities.on_gateway_event("GUILD_MEMBER_LIST_UPDATE", &list)
        else {
            panic!("expected member list activities to be stripped");
        };
        assert_eq!(
            d["ops"][0]["items"][0]["member"]["presence"]["activities"],
            json(r#"[{"type":4}]"#)
        );

        // Nothing to strip, or an unrelated event → untouched.
        assert!(matches!(
            IgnoreActivities.on_gateway_event("PRESENCE_UPDATE", &json(r#"{"activities":[]}"#)),
            Action::Pass
        ));
        for only_status in [
            r#"{"activities":[{"type":4,"state":"hi"}]}"#,
            r#"{"merged_presences":{"friends":[{"activities":[{"type":4}]}]}}"#,
        ] {
            assert!(matches!(
                IgnoreActivities.on_gateway_event("PRESENCE_UPDATE", &json(only_status)),
                Action::Pass
            ));
        }
        assert!(matches!(
            IgnoreActivities.on_gateway_event("MESSAGE_CREATE", &presence),
            Action::Pass
        ));
    }

    #[test]
    fn spammer_flag_goes_from_users_only() {
        let bit = SPAMMER;
        let mut message = json(&format!(
            r#"{{"id":"1","flags":{bit},
                "author":{{"username":"a","public_flags":{},"flags":{bit}}},
                "mentions":[{{"username":"b","public_flags":64}}]}}"#,
            bit | 64
        ));
        assert!(ILoveSpam.on_gateway_data("MESSAGE_CREATE", &mut message));
        assert_eq!(message["author"]["public_flags"], 64);
        assert_eq!(message["author"]["flags"], 0);
        assert_eq!(message["flags"], bit); // a message's flags mean other things
        assert!(!ILoveSpam.on_gateway_data("MESSAGE_CREATE", &mut message));
    }

    #[test]
    fn long_times_round_down() {
        const DAY: i64 = 86_400;
        const YEAR: i64 = 31_556_952;
        let now = 2_000_000_000;
        let ago = |s: i64| rounded_down(now - s, now);
        assert_eq!(ago(YEAR * 76 / 10).as_deref(), Some("7 years ago"));
        assert_eq!(ago(DAY * 19 / 10).as_deref(), Some("a day ago"));
        assert_eq!(
            rounded_down(now + DAY * 36 / 10, now).as_deref(),
            Some("in 3 days")
        );
        // Right already, so the client may word it and count on.
        assert_eq!(ago(YEAR * 72 / 10), None);
        assert_eq!(ago(DAY * 3), None);
        // Too short to stay right for long.
        assert_eq!(ago(3600 * 27 / 10), None);
        // The whole range is fine: anyone can write any number.
        assert!(rounded_down(i64::MIN, i64::MAX).is_some());
    }

    #[test]
    fn only_rounded_up_times_in_text_change() {
        let now = 2_000_000_000;
        let old = now - 86_400 * 19 / 10;
        let text = format!("é <t:{old}:R> <t:{old}:D> <t:{now}:R> `<t:{old}:R>` <t:x:R> <t:");
        assert_eq!(
            round_down_times(&text, now).as_deref(),
            Some(format!("é a day ago <t:{old}:D> <t:{now}:R> `<t:{old}:R>` <t:x:R> <t:").as_str())
        );
        assert_eq!(round_down_times("plain", now), None);
    }

    #[test]
    fn your_own_timestamps_stay() {
        let old = 1_000_000_000 + 86_400 * 200;
        let now = 1_000_000_000 + 86_400 * (200 + 365 * 7 + 220);
        let list = json(&format!(
            r#"[{{"author":{{"id":"me"}},"content":"<t:{old}:R>",
                "referenced_message":{{"author":{{"id":"x"}},"content":"<t:{old}:R>"}}}}]"#
        ));
        let mut edited = list.clone();
        assert!(edit_messages(&mut edited, "me", now));
        assert_eq!(edited[0]["content"], list[0]["content"]);
        assert_eq!(edited[0]["referenced_message"]["content"], "7 years ago");
        // Before READY nobody is known to be you.
        let mut early = list.clone();
        DontRoundMyTimestamps::default().on_response_body("GET", "", "", &mut early);
        assert_eq!(early, list);
        // Nor is anything reworded in a client that isn't in English.
        for (locale, changes) in [("de", false), ("en-GB", true)] {
            let plugin = DontRoundMyTimestamps::default();
            let ready = format!(r#"{{"user":{{"id":"me","locale":"{locale}"}}}}"#);
            plugin.on_gateway_event("READY", &json(&ready));
            let old = unix_millis() / 1000 - 86_400 * 19 / 10;
            let mut message = json(&format!(
                r#"{{"author":{{"id":"x"}},"content":"<t:{old}:R>"}}"#
            ));
            assert_eq!(
                plugin.on_gateway_data("MESSAGE_CREATE", &mut message),
                changes
            );
        }
    }

    /// The installer saves on/off under CATALOG's names; a plugin missing from
    /// it would ignore an unticked box (absent means on).
    #[test]
    fn every_plugin_is_in_the_installer_catalog() {
        let dir = std::env::temp_dir().join(format!("ferrocord-all-{}", std::process::id()));
        let plugins = all(&dir, false, Arc::new(RwLock::new(Config::default()))).unwrap();
        let listed: Vec<_> = CATALOG.iter().flat_map(|c| c.plugins).collect();
        for p in &plugins {
            assert!(
                listed.iter().any(|(n, _)| *n == p.name()),
                "{} missing from CATALOG",
                p.name()
            );
        }
        // Every catalog entry is a plugin, except the ReviveDeleted and EditHistory switches.
        assert_eq!(listed.len(), plugins.len() + 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unchanged_text_is_not_logged_as_an_edit() {
        let path = temp_log("same");
        let logger = MessageLogger::open(&path, false, test_config()).unwrap();
        let msg = r#"{"id":"4","channel_id":"c","content":"see https://a.com","author":{"username":"ben"}}"#;
        logger.on_gateway_event("MESSAGE_CREATE", &json(msg));
        logger.on_gateway_event("MESSAGE_UPDATE", &json(msg)); // embed resolved
        assert!(
            std::fs::read_to_string(&path)
                .unwrap_or_default()
                .is_empty()
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn logs_old_and_new_on_edit() {
        let path = temp_log("edit");
        let logger = MessageLogger::open(&path, false, test_config()).unwrap();
        logger.on_gateway_event(
            "MESSAGE_CREATE",
            &json(r#"{"id":"2","channel_id":"c","content":"before","author":{"username":"ben"}}"#),
        );
        logger.on_gateway_event(
            "MESSAGE_UPDATE",
            &json(r#"{"id":"2","channel_id":"c","content":"after","author":{"username":"ben"}}"#),
        );

        let log = std::fs::read_to_string(&path).unwrap();
        let edit = json(log.lines().next_back().unwrap());
        assert_eq!(edit["event"], "edit");
        assert_eq!(edit["old"], "before");
        assert_eq!(edit["new"], "after");
        std::fs::remove_file(&path).ok();
    }
}
