//! Built-in plugins (milestone 5).
//!
//! Each returns `Drop` for the request it suppresses. Discord answers both the
//! telemetry and typing endpoints with `204 No Content`, which is exactly what
//! `proxy_request` sends for `Action::Drop`, so the client sees a normal success.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use ferrocord::{Action, Plugin};
use ferrocord_core::ca::default_ca_dir;
use parking_lot::Mutex;
use serde_json::{Value, json};

/// Every plugin registered in the running proxy, in dispatch order.
/// `revive` keeps deleted messages visible in the client (see [`MessageLogger`]).
pub fn all(revive: bool) -> Result<Vec<Box<dyn Plugin>>> {
    let log = default_ca_dir()?.join("messages.log");
    Ok(vec![
        Box::new(NoTrack),
        Box::new(SilentTyping),
        Box::new(MessageLogger::open(&log, revive)?),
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
/// shortcut: MESSAGE_DELETE_BULK (mod purges) isn't logged; add it if needed.
///
/// With `revive` on, a MESSAGE_DELETE we have cached content for is rewritten
/// into a MESSAGE_UPDATE (prefixed with a marker) instead of being forwarded, so
/// the client keeps showing the message. It's a ghost — gone server-side, so it
/// vanishes on reload and acting on it will error — but it stays on screen.
struct MessageLogger {
    cache: Mutex<MessageCache>,
    log: Mutex<File>,
    revive: bool,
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
}

/// Keep at most this many messages cached (~a few MB of text).
const CACHE_CAP: usize = 10_000;

impl MessageLogger {
    fn open(path: &Path, revive: bool) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating log dir {}", parent.display()))?;
        }
        rotate_if_large(path, LOG_CAP_BYTES);
        let log = open_private_append(path)
            .with_context(|| format!("opening message log {}", path.display()))?;
        Ok(Self {
            cache: Mutex::new(MessageCache {
                by_id: HashMap::new(),
                order: VecDeque::new(),
            }),
            log: Mutex::new(log),
            revive,
            self_id: Mutex::new(None),
        })
    }

    /// Write one JSON Lines record. A failed write must never kill the proxy.
    fn write(&self, entry: &Value) {
        let mut line = entry.to_string();
        line.push('\n');
        if let Err(e) = self.log.lock().write_all(line.as_bytes()) {
            tracing::warn!("message log write failed: {e}");
        }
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
            "READY" => {
                *self.self_id.lock() = data
                    .get("user")
                    .and_then(|u| str_field(u, "id"))
                    .map(str::to_owned);
            }
            "MESSAGE_CREATE" => self.remember(data),
            "MESSAGE_UPDATE" => {
                // Partial updates (e.g. embeds resolving) carry no `content`; skip.
                if let (Some(new), Some(id)) = (str_field(data, "content"), str_field(data, "id")) {
                    // An update may carry only some fields (Discord docs), so for a
                    // cached message change just the text and keep its author.
                    let known = self.cache.lock().by_id.get_mut(id).map(|c| {
                        let old = std::mem::replace(&mut c.content, new.to_owned());
                        (old, c.author.clone())
                    });
                    if known.is_none() {
                        self.remember(data);
                    }
                    let (old, author) = known.unzip();
                    self.write(&json!({
                        "ts": unix_millis(),
                        "event": "edit",
                        "id": id,
                        "channel_id": str_field(data, "channel_id"),
                        "author": author.unwrap_or_else(|| author_of(data)),
                        "old": old,
                        "new": new,
                    }));
                }
            }
            "MESSAGE_DELETE" => {
                if let Some(id) = str_field(data, "id") {
                    let cached = self.cache.lock().by_id.remove(id);
                    let channel = cached
                        .as_ref()
                        .map(|c| c.channel_id.clone())
                        .or_else(|| str_field(data, "channel_id").map(str::to_owned));
                    self.write(&json!({
                        "ts": unix_millis(),
                        "event": "delete",
                        "id": id,
                        "channel_id": channel,
                        "author": cached.as_ref().map(|c| c.author.clone()),
                        "content": cached.as_ref().map(|c| c.content.clone()),
                    }));
                    // Keep it on screen by turning the delete into an edit — but
                    // only when we know the original text and its channel, and it isn't ours.
                    if let (true, Some(c), Some(channel)) = (self.revive, &cached, channel)
                        && (c.author_id.is_none() || c.author_id != *self.self_id.lock())
                    {
                        return Action::ReplaceEvent {
                            t: "MESSAGE_UPDATE".to_owned(),
                            d: json!({
                                "id": id,
                                "channel_id": channel,
                                "content": format!("🗑️ [deleted] {}", c.content),
                            }),
                        };
                    }
                }
            }
            _ => {}
        }
        // Otherwise the logger never alters live traffic.
        Action::Pass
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
        let logger = MessageLogger::open(&path, false).unwrap();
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
        let logger = MessageLogger::open(&path, true).unwrap();
        logger.on_gateway_event(
            "MESSAGE_CREATE",
            &json(r#"{"id":"9","channel_id":"c","content":"oops","author":{"username":"ben"}}"#),
        );
        let action = logger.on_gateway_event("MESSAGE_DELETE", &json(r#"{"id":"9"}"#));

        let Action::ReplaceEvent { t, d } = action else {
            panic!("expected the delete to be rewritten");
        };
        assert_eq!(t, "MESSAGE_UPDATE");
        assert_eq!(d["id"], "9");
        assert_eq!(d["channel_id"], "c"); // recovered from the cache, not the delete
        assert_eq!(d["content"], "🗑️ [deleted] oops");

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
        let logger = MessageLogger::open(&path, true).unwrap();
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
            Action::ReplaceEvent { .. }
        ));
        // Our own delete is still logged.
        let log = std::fs::read_to_string(&path).unwrap();
        assert_eq!(json(log.lines().next().unwrap())["content"], "mine");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn cache_evicts_oldest_past_the_cap() {
        let path = temp_log("evict");
        let logger = MessageLogger::open(&path, false).unwrap();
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
        let logger = MessageLogger::open(&path, true).unwrap();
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
    fn logs_old_and_new_on_edit() {
        let path = temp_log("edit");
        let logger = MessageLogger::open(&path, false).unwrap();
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
