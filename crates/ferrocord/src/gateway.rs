//! Gateway (WebSocket) proxy.
//!
//! Terminates the client's gateway WebSocket, opens our own to Discord with the
//! same query (version/encoding/compression), and pumps messages both ways.
//! Discord→client dispatch events run through `on_gateway_event`, then
//! `on_gateway_data`; client→Discord messages through each plugin's
//! `client_session`.
//!
//! shortcut: only `encoding=json` (plain, `zlib-stream` or `zstd-stream`) is
//! decoded; `encoding=etf` is forwarded byte-for-byte without dispatch. Add an
//! ETF codec if a target client defaults to it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use ferrocord::{Action, ClientSession, Plugin, first_action};
use ferrocord_core::gateway::{ZlibDeflater, ZlibInflater, ZstdDeflater, ZstdInflater};
use futures_util::{SinkExt, StreamExt};
use parking_lot::RwLock;

use crate::config::Config;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::{accept_hdr_async, client_async};

/// Proxy one gateway WebSocket connection to its close.
pub async fn proxy<C, U>(
    client: C,
    upstream: U,
    host: &str,
    plugins: Arc<Vec<Box<dyn Plugin>>>,
    config: Arc<RwLock<Config>>,
) -> Result<()>
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    // Capture the client's request target so the upstream negotiates identically.
    let target = Arc::new(Mutex::new(String::from("/")));
    let captured = target.clone();
    let client_ws = accept_hdr_async(client, move |req: &Request, resp: Response| {
        if let Ok(mut t) = captured.lock() {
            *t = req.uri().to_string();
        }
        Ok::<_, ErrorResponse>(resp)
    })
    .await?;

    let target = target
        .lock()
        .map(|t| t.clone())
        .unwrap_or_else(|_| "/".into());
    let (upstream_ws, _resp) = client_async(format!("wss://{host}{target}"), upstream).await?;

    // Only json is decoded for dispatch; everything else rides through verbatim,
    // which is correct because both legs negotiated the same transport.
    let json = !target.contains("encoding=etf");
    // The query names the encoding (json/etf) and compression (zlib/zstd).
    tracing::info!("gateway query: {target} (json dispatch: {json})");

    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut upstream_tx, mut upstream_rx) = upstream_ws.split();
    // Compressed binary frames use whichever transport the query negotiated.
    let mut codec = if target.contains("compress=zstd-stream") {
        Codec::Zstd(ZstdInflater::new()?, ZstdDeflater::new()?)
    } else {
        Codec::Zlib(ZlibInflater::new(), ZlibDeflater::new())
    };
    let compressed = target.contains("compress=");
    // The latest sequence number Discord sent, which our own events reuse.
    let mut seq = None;
    let mut injected = injector().subscribe();
    let mut sessions = Sessions::new(&plugins, config.clone());
    let mut tick = tokio::time::interval(POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            msg = upstream_rx.next() => {
                let Some(msg) = msg else { break };
                match msg? {
                    m @ (Message::Text(_) | Message::Binary(_)) if json => {
                        for out in process_discord(&mut codec, m, &plugins, &config, &mut sessions, &mut seq)? {
                            client_tx.send(out).await?;
                        }
                    }
                    m @ Message::Close(_) => {
                        let _ = client_tx.send(m).await;
                        break;
                    }
                    other => client_tx.send(other).await?,
                }
            }
            msg = client_rx.next() => {
                let Some(msg) = msg else { break };
                let msg = msg?;
                // A session from before this proxy started: plugins never saw its
                // READY (your id, names). Refuse the resume so the client logs in
                // afresh; Discord hasn't heard from it yet, so IDENTIFY follows here.
                if json && !SEEN_READY.load(Ordering::Relaxed) && is_resume(&msg) {
                    tracing::info!("refusing a resume from before this proxy started");
                    client_tx.send(reencode(&mut codec, br#"{"op":9,"d":false}"#, compressed)?).await?;
                    continue;
                }
                let msg = if json { sessions.on_client_message(msg) } else { msg };
                let close = msg.is_close();
                upstream_tx.send(msg).await?;
                if close {
                    break;
                }
            }
            // Once Discord has sent an event there's a session to speak in.
            _ = tick.tick(), if json && seq.is_some() => {
                for message in sessions.poll() {
                    upstream_tx.send(message).await?;
                }
            }
            events = injected.recv() => {
                // Before the first event there's no session to add to; a
                // lagging receiver just misses that batch.
                let (Ok(events), true, Some(s)) = (events, json, seq) else { continue };
                for (t, d) in events.iter() {
                    let frame = serde_json::json!({ "op": 0, "t": t, "s": s, "d": d });
                    let bytes = serde_json::to_vec(&frame)?;
                    client_tx.send(reencode(&mut codec, &bytes, compressed)?).await?;
                }
            }
        }
    }
    Ok(())
}

/// How often plugins may send something of their own to Discord.
const POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// The plugins' sides of one gateway connection, with each plugin's name.
struct Sessions {
    sessions: Vec<(&'static str, Box<dyn ClientSession>)>,
    config: Arc<RwLock<Config>>,
}

impl Sessions {
    fn new(plugins: &[Box<dyn Plugin>], config: Arc<RwLock<Config>>) -> Self {
        Sessions {
            sessions: plugins
                .iter()
                .filter_map(|p| Some((p.name(), p.client_session()?)))
                .collect(),
            config,
        }
    }

    fn on_dispatch(&mut self, event: &str, data: &Value) {
        for (_, session) in &mut self.sessions {
            session.on_dispatch(event, data);
        }
    }

    /// Offers a client's message to the plugins. Anything they leave alone,
    /// and anything but plain JSON text, comes back byte for byte.
    fn on_client_message(&mut self, msg: Message) -> Message {
        let Message::Text(text) = &msg else {
            return msg;
        };
        let Ok(mut value) = serde_json::from_str::<Value>(text.as_str()) else {
            return msg;
        };
        let Some(op) = value.get("op").and_then(Value::as_u64) else {
            return msg;
        };
        let Some(data) = value.get_mut("d") else {
            return msg;
        };
        crate::link::client().on_client_message(op, data);
        let mut changed = false;
        for (name, session) in &mut self.sessions {
            // Lock only for the check, as in `dispatch`.
            let on = self.config.read().enabled(name);
            changed |= session.on_client_message(on, op, data);
        }
        if changed {
            Message::text(value.to_string())
        } else {
            msg
        }
    }

    fn poll(&mut self) -> Vec<Message> {
        let mut out = Vec::new();
        for (name, session) in &mut self.sessions {
            let on = self.config.read().enabled(name);
            if let Some((op, d)) = session.poll(on) {
                out.push(Message::text(
                    serde_json::json!({ "op": op, "d": d }).to_string(),
                ));
            }
        }
        out
    }
}

type Injected = Arc<Vec<(String, Value)>>;

/// Events of our own for every connected client, sent as if from Discord.
/// They skip the plugins.
fn injector() -> &'static tokio::sync::broadcast::Sender<Injected> {
    static INJECTOR: std::sync::LazyLock<tokio::sync::broadcast::Sender<Injected>> =
        std::sync::LazyLock::new(|| tokio::sync::broadcast::channel(16).0);
    &INJECTOR
}

/// Takes ghosts (deleted messages ReviveDeleted kept on screen) off every
/// client's screen, by telling it they were deleted. Sent to every connected
/// client: one that doesn't have a message ignores its delete.
#[cfg_attr(target_os = "macos", allow(dead_code))] // no overlay there
pub fn delete_ghosts(ghosts: &[ferrocord_core::link::Ghost]) {
    if ghosts.is_empty() {
        return;
    }
    let events = ghosts
        .iter()
        .map(|g| {
            let d = serde_json::json!({ "id": g.message_id, "channel_id": g.channel_id });
            ("MESSAGE_DELETE".to_owned(), d)
        })
        .collect();
    // No gateway connected is not an error.
    let _ = injector().send(Arc::new(events));
}

/// The gateway's binary transport: `zlib-stream` (old client) or `zstd-stream`
/// (Phoenix). Holds the connection-long (de)compression contexts for its kind.
enum Codec {
    Zlib(ZlibInflater, ZlibDeflater),
    Zstd(ZstdInflater, ZstdDeflater),
}

impl Codec {
    fn inflate(&mut self, frame: &[u8]) -> Result<Option<Vec<u8>>> {
        match self {
            Codec::Zlib(i, _) => i.push(frame),
            Codec::Zstd(i, _) => i.push(frame),
        }
    }

    fn deflate(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        match self {
            Codec::Zlib(_, d) => d.push(data),
            Codec::Zstd(_, d) => d.push(data),
        }
    }
}

/// Decode a Discord→client json message, run it through the plugins, and
/// re-encode it. Returns no messages to drop it (or while a frame is still
/// partial), several when a plugin splits one event into many.
/// Anything that isn't the json we expect is forwarded verbatim.
fn process_discord(
    codec: &mut Codec,
    msg: Message,
    plugins: &[Box<dyn Plugin>],
    config: &RwLock<Config>,
    sessions: &mut Sessions,
    seq: &mut Option<u64>,
) -> Result<Vec<Message>> {
    let (bytes, compressed) = match msg {
        Message::Text(t) => (t.as_bytes().to_vec(), false),
        Message::Binary(b) => match codec
            .inflate(b.as_ref())
            .context("gateway inflate failed")?
        {
            Some(decoded) => (decoded, true),
            None => return Ok(vec![]),
        },
        other => return Ok(vec![other]),
    };

    let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(vec![reencode(codec, &bytes, compressed)?]);
    };
    if let Some(s) = value.get("s").and_then(Value::as_u64) {
        *seq = Some(s);
    }

    if let Some(event) = value.get("t").and_then(Value::as_str) {
        sessions.on_dispatch(event, value.get("d").unwrap_or(&Value::Null));
    }

    match dispatch(plugins, config, &value) {
        Action::Pass => {
            if edit(plugins, config, &mut value) {
                let bytes = serde_json::to_vec(&value)?;
                return Ok(vec![reencode(codec, &bytes, compressed)?]);
            }
            Ok(vec![reencode(codec, &bytes, compressed)?])
        }
        Action::Drop => Ok(vec![]),
        Action::Replace(data) => {
            value["d"] = data;
            edit(plugins, config, &mut value);
            Ok(vec![reencode(
                codec,
                &serde_json::to_vec(&value)?,
                compressed,
            )?])
        }
        // Keep op/s on each; swap the event name and data (e.g. DELETE → UPDATE).
        // Several frames then share one `s`: the client only keeps the latest
        // seq for heartbeats/resume, so a repeat is harmless.
        Action::ReplaceEvents(events) => events
            .into_iter()
            .map(|(t, d)| {
                value["t"] = Value::String(t);
                value["d"] = d;
                edit(plugins, config, &mut value);
                reencode(codec, &serde_json::to_vec(&value)?, compressed)
            })
            .collect(),
    }
}

/// Runs every enabled plugin's `on_gateway_data` over a dispatch about to go
/// to the client. Returns whether any changed it.
fn edit(plugins: &[Box<dyn Plugin>], config: &RwLock<Config>, value: &mut Value) -> bool {
    let Some(event) = value.get("t").and_then(Value::as_str).map(str::to_owned) else {
        return false;
    };
    let Some(data) = value.get_mut("d") else {
        return false;
    };
    let mut changed = false;
    for p in plugins {
        if config.read().enabled(p.name()) {
            changed |= p.on_gateway_data(&event, data);
        }
    }
    changed
}

/// First enabled plugin to return something other than `Pass` wins. Only op 0
/// (dispatch) events carry a `t`/`d` pair to offer; everything else passes.
fn dispatch(plugins: &[Box<dyn Plugin>], config: &RwLock<Config>, value: &Value) -> Action {
    if value.get("op").and_then(Value::as_u64) != Some(0) {
        return Action::Pass;
    }
    let Some(event) = value.get("t").and_then(Value::as_str) else {
        return Action::Pass;
    };
    let data = value.get("d").unwrap_or(&Value::Null);
    // Before any plugin, so it sees every event as Discord sent it.
    crate::link::client().on_gateway_event(event, data);
    if event == "READY" {
        SEEN_READY.store(true, Ordering::Relaxed);
        // Plugins that are off still learn who you are (and names), so turning
        // one on live later works; their answer is ignored.
        for p in plugins.iter().filter(|p| !config.read().enabled(p.name())) {
            let _ = p.on_gateway_event(event, data);
        }
    }
    // Lock only for the on/off check, never while a plugin runs: a plugin that
    // reads the config itself (KeywordLogger) would deadlock behind a waiting writer.
    let server = crate::link::client().server_of_event(data);
    first_action(
        plugins,
        |n| config.read().enabled_in(n, server.as_deref()),
        |p| p.on_gateway_event(event, data),
    )
}

/// Whether any gateway connection in this process has seen a READY.
static SEEN_READY: AtomicBool = AtomicBool::new(false);

/// Whether Discord has logged in through this proxy.
pub fn seen_ready() -> bool {
    SEEN_READY.load(Ordering::Relaxed)
}

/// A client RESUME (op 6). Client→Discord frames are plain JSON text.
fn is_resume(msg: &Message) -> bool {
    let Message::Text(t) = msg else {
        return false;
    };
    serde_json::from_str::<Value>(t.as_str())
        .is_ok_and(|v| v.get("op").and_then(Value::as_u64) == Some(6))
}

fn reencode(codec: &mut Codec, bytes: &[u8], compressed: bool) -> Result<Message> {
    if compressed {
        Ok(Message::binary(codec.deflate(bytes)?))
    } else {
        Ok(Message::text(String::from_utf8_lossy(bytes).into_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DropTyping;
    impl Plugin for DropTyping {
        fn name(&self) -> &'static str {
            "drop-typing"
        }
        fn on_gateway_event(&self, event: &str, _data: &Value) -> Action {
            if event == "TYPING_START" {
                Action::Drop
            } else {
                Action::Pass
            }
        }
    }

    fn json(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn dispatch_only_fires_on_matching_dispatch_events() {
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(DropTyping)];
        let on = RwLock::new(Config::default());
        assert!(matches!(
            dispatch(
                &plugins,
                &on,
                &json(r#"{"op":0,"t":"TYPING_START","d":{}}"#)
            ),
            Action::Drop
        ));
        assert!(matches!(
            dispatch(
                &plugins,
                &on,
                &json(r#"{"op":0,"t":"MESSAGE_CREATE","d":{}}"#)
            ),
            Action::Pass
        ));
        // Non-dispatch ops (hello/heartbeat-ack) are never offered to plugins.
        assert!(matches!(
            dispatch(&plugins, &on, &json(r#"{"op":11}"#)),
            Action::Pass
        ));
    }

    #[test]
    fn a_server_has_its_own_switches_for_events() {
        struct HideTyping;
        impl Plugin for HideTyping {
            fn name(&self) -> &'static str {
                "HideOthersTyping"
            }
            fn on_gateway_event(&self, event: &str, _data: &Value) -> Action {
                match event {
                    "TYPING_START" | "MESSAGE_DELETE" => Action::Drop,
                    _ => Action::Pass,
                }
            }
        }
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(HideTyping)];
        let config =
            "[plugins]\nHideOthersTyping = false\n[servers.990]\nHideOthersTyping = true\n";
        let config = RwLock::new(toml::from_str(config).unwrap());
        let dropped = |event: &str, data: Value| {
            let value = serde_json::json!({ "op": 0, "t": event, "d": data });
            matches!(dispatch(&plugins, &config, &value), Action::Drop)
        };
        let ids = |channel: &str, guild: &str| serde_json::json!({ "channel_id": channel, "guild_id": guild });
        assert!(dropped("TYPING_START", ids("9901", "990")));
        assert!(!dropped("TYPING_START", ids("9911", "991")));
        // Without the server's id, by the channel seen above.
        assert!(dropped("MESSAGE_DELETE", json(r#"{"channel_id":"9901"}"#)));
        assert!(!dropped("MESSAGE_DELETE", json(r#"{"channel_id":"9999"}"#)));
    }

    struct DeleteToUpdate;
    impl Plugin for DeleteToUpdate {
        fn name(&self) -> &'static str {
            "delete-to-update"
        }
        fn on_gateway_event(&self, event: &str, _data: &Value) -> Action {
            match event {
                "MESSAGE_DELETE" => Action::ReplaceEvents(vec![(
                    "MESSAGE_UPDATE".into(),
                    json(r#"{"id":"1","content":"ghost"}"#),
                )]),
                "MESSAGE_DELETE_BULK" => Action::ReplaceEvents(vec![
                    ("MESSAGE_UPDATE".into(), json(r#"{"id":"1"}"#)),
                    ("MESSAGE_UPDATE".into(), json(r#"{"id":"2"}"#)),
                ]),
                "TYPING_START" => Action::Drop,
                _ => Action::Pass,
            }
        }
    }

    fn no_sessions() -> Sessions {
        Sessions::new(&[], Arc::new(RwLock::new(Config::default())))
    }

    /// Edits what others let through or made, and speaks for itself.
    struct Editor;
    impl Plugin for Editor {
        fn name(&self) -> &'static str {
            "editor"
        }
        fn on_gateway_data(&self, event: &str, data: &mut Value) -> bool {
            if event != "MESSAGE_UPDATE" {
                return false;
            }
            data["edited"] = true.into();
            true
        }
        fn client_session(&self) -> Option<Box<dyn ClientSession>> {
            struct Side;
            impl ClientSession for Side {
                fn on_client_message(&mut self, on: bool, op: u64, data: &mut Value) -> bool {
                    if !on || op != 3 {
                        return false;
                    }
                    data["status"] = "idle".into();
                    true
                }
                fn poll(&mut self, on: bool) -> Option<(u64, Value)> {
                    on.then_some((3, Value::Null))
                }
            }
            Some(Box::new(Side))
        }
    }

    #[test]
    fn edits_also_reach_events_another_plugin_made() {
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(DeleteToUpdate), Box::new(Editor)];
        let cfg = RwLock::new(Config::default());
        let mut codec = Codec::Zlib(ZlibInflater::new(), ZlibDeflater::new());
        let mut send = |text: &str| {
            let out = process_discord(
                &mut codec,
                Message::text(text.to_owned()),
                &plugins,
                &cfg,
                &mut no_sessions(),
                &mut None,
            );
            json(out.unwrap()[0].to_text().unwrap())
        };
        let made = send(r#"{"op":0,"s":1,"t":"MESSAGE_DELETE","d":{"id":"1"}}"#);
        assert_eq!(made["d"]["edited"], true);
        let passed = send(r#"{"op":0,"s":2,"t":"MESSAGE_UPDATE","d":{"id":"1"}}"#);
        assert_eq!(
            (&passed["d"]["edited"], &passed["s"]),
            (&true.into(), &2.into())
        );
        let other = send(r#"{"op":0,"s":3,"t":"MESSAGE_CREATE","d":{"id":"1"}}"#);
        assert_eq!(other["d"].get("edited"), None);
    }

    #[test]
    fn client_messages_change_only_where_a_plugin_says_so() {
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(Editor)];
        let on = Arc::new(RwLock::new(Config::default()));
        let mut sessions = Sessions::new(&plugins, on);
        // Spacing no serializer would keep: untouched means byte for byte.
        let raw = r#"{ "op":1, "d":5 }"#;
        let out = sessions.on_client_message(Message::text(raw.to_owned()));
        assert_eq!(out.to_text().unwrap(), raw);
        let presence = Message::text(r#"{"op":3,"d":{"status":"online"}}"#.to_owned());
        let out = sessions.on_client_message(presence.clone());
        assert_eq!(json(out.to_text().unwrap())["d"]["status"], "idle");
        assert_eq!(sessions.poll().len(), 1);

        let off = toml::from_str::<Config>("[plugins]\neditor = false\n").unwrap();
        let mut sessions = Sessions::new(&plugins, Arc::new(RwLock::new(off)));
        assert_eq!(sessions.on_client_message(presence.clone()), presence);
        assert!(sessions.poll().is_empty());
    }

    fn run(text: &str) -> Option<Message> {
        run_all(text).pop()
    }

    fn run_all(text: &str) -> Vec<Message> {
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(DeleteToUpdate)];
        let cfg = RwLock::new(Config::default());
        let mut codec = Codec::Zlib(ZlibInflater::new(), ZlibDeflater::new());
        process_discord(
            &mut codec,
            Message::text(text.to_owned()),
            &plugins,
            &cfg,
            &mut no_sessions(),
            &mut None,
        )
        .unwrap()
    }

    #[test]
    fn replace_event_swaps_t_and_d_but_keeps_op_and_seq() {
        let Some(Message::Text(out)) =
            run(r#"{"op":0,"s":42,"t":"MESSAGE_DELETE","d":{"id":"1"}}"#)
        else {
            panic!("expected a text message");
        };
        let v = json(out.as_str());
        assert_eq!(v["op"], 0);
        assert_eq!(v["s"], 42); // the client tracks seq for resume; must survive
        assert_eq!(v["t"], "MESSAGE_UPDATE");
        assert_eq!(v["d"]["content"], "ghost");
    }

    #[test]
    fn replace_events_splits_one_frame_into_many() {
        let out = run_all(r#"{"op":0,"s":7,"t":"MESSAGE_DELETE_BULK","d":{"ids":["1","2"]}}"#);
        let ids: Vec<Value> = out
            .iter()
            .map(|m| {
                let v = json(m.to_text().unwrap());
                assert_eq!(
                    (v["s"].clone(), v["t"].clone()),
                    (7.into(), "MESSAGE_UPDATE".into())
                );
                v["d"]["id"].clone()
            })
            .collect();
        assert_eq!(ids, vec![Value::from("1"), Value::from("2")]);
    }

    /// Phoenix's transport: pass, drop and split frames through zstd, and the
    /// client's decoder must read every frame we send, in order.
    #[test]
    fn zstd_stream_rewrites_reach_the_client_intact() {
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(DeleteToUpdate)];
        let cfg = RwLock::new(Config::default());
        let mut codec = Codec::Zstd(ZstdInflater::new().unwrap(), ZstdDeflater::new().unwrap());
        let mut discord = ZstdDeflater::new().unwrap();
        let mut client = ZstdInflater::new().unwrap();
        let mut send = |raw: &str| -> Vec<Value> {
            let frame = discord.push(raw.as_bytes()).unwrap();
            process_discord(
                &mut codec,
                Message::binary(frame),
                &plugins,
                &cfg,
                &mut no_sessions(),
                &mut None,
            )
            .unwrap()
            .into_iter()
            .map(|m| {
                let Message::Binary(b) = m else {
                    panic!("expected a binary frame");
                };
                serde_json::from_slice(&client.push(&b).unwrap().unwrap()).unwrap()
            })
            .collect()
        };

        let pass = send(r#"{"op":0,"s":1,"t":"MESSAGE_CREATE","d":{"id":"7"}}"#);
        assert_eq!(pass[0]["d"]["id"], "7");
        assert!(send(r#"{"op":0,"s":2,"t":"TYPING_START","d":{}}"#).is_empty());
        let split = send(r#"{"op":0,"s":3,"t":"MESSAGE_DELETE_BULK","d":{"ids":["1","2"]}}"#);
        let ids: Vec<Value> = split.iter().map(|v| v["d"]["id"].clone()).collect();
        assert_eq!(ids, ["1", "2"]);
        assert!(split.iter().all(|v| v["t"] == "MESSAGE_UPDATE"));
        let after = send(r#"{"op":0,"s":4,"t":"MESSAGE_CREATE","d":{"id":"8"}}"#);
        assert_eq!(after[0]["d"]["id"], "8");
    }

    #[test]
    fn drop_withholds_and_pass_is_untouched() {
        assert!(run_all(r#"{"op":0,"s":1,"t":"TYPING_START","d":{}}"#).is_empty());
        let raw = r#"{"op":0,"s":2,"t":"MESSAGE_CREATE","d":{"id":"7"}}"#;
        let Some(Message::Text(out)) = run(raw) else {
            panic!("expected a text message");
        };
        assert_eq!(out.as_str(), raw); // passed bytes are forwarded verbatim
    }

    /// No config lock is held while a plugin runs, so a plugin reading the config
    /// can't deadlock behind the watcher's write (parking_lot readers queue
    /// behind a waiting writer).
    #[test]
    fn plugins_run_without_the_config_lock_held() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Probe(Arc<RwLock<Config>>, Arc<AtomicBool>);
        impl Plugin for Probe {
            fn name(&self) -> &'static str {
                "probe"
            }
            fn on_gateway_event(&self, _event: &str, _data: &Value) -> Action {
                self.1.store(self.0.try_write().is_some(), Ordering::SeqCst);
                Action::Pass
            }
        }
        let cfg = Arc::new(RwLock::new(Config::default()));
        let free = Arc::new(AtomicBool::new(false));
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(Probe(cfg.clone(), free.clone()))];
        dispatch(&plugins, &cfg, &json(r#"{"op":0,"t":"X","d":{}}"#));
        assert!(free.load(Ordering::SeqCst), "dispatch held the config lock");
    }

    #[test]
    fn disabled_plugin_still_sees_ready_but_cannot_change_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Learner(Arc<AtomicBool>);
        impl Plugin for Learner {
            fn name(&self) -> &'static str {
                "learner"
            }
            fn on_gateway_event(&self, event: &str, _data: &Value) -> Action {
                self.0.store(event == "READY", Ordering::SeqCst);
                Action::Drop
            }
        }
        let saw = Arc::new(AtomicBool::new(false));
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(Learner(saw.clone()))];
        let off = RwLock::new(toml::from_str::<Config>("[plugins]\nlearner = false\n").unwrap());
        let ready = json(r#"{"op":0,"t":"READY","d":{"user":{"id":"me"}}}"#);
        assert!(matches!(dispatch(&plugins, &off, &ready), Action::Pass));
        assert!(saw.load(Ordering::SeqCst));
        saw.store(false, Ordering::SeqCst);
        let other = json(r#"{"op":0,"t":"MESSAGE_CREATE","d":{}}"#);
        assert!(matches!(dispatch(&plugins, &off, &other), Action::Pass));
        assert!(!saw.load(Ordering::SeqCst)); // only READY reaches a disabled plugin
    }

    #[test]
    fn spots_client_resume_only() {
        let text = |s: &str| Message::text(s.to_owned());
        assert!(is_resume(&text(
            r#"{"op":6,"d":{"token":"t","session_id":"s","seq":5}}"#
        )));
        assert!(!is_resume(&text(r#"{"op":2,"d":{}}"#))); // identify
        assert!(!is_resume(&text(r#"{"op":1,"d":5}"#))); // heartbeat
        assert!(!is_resume(&text("not json")));
        assert!(!is_resume(&Message::binary(vec![6u8])));
    }

    #[test]
    fn disabled_plugin_is_skipped() {
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(DropTyping)];
        let off =
            RwLock::new(toml::from_str::<Config>("[plugins]\ndrop-typing = false\n").unwrap());
        assert!(matches!(
            dispatch(
                &plugins,
                &off,
                &json(r#"{"op":0,"t":"TYPING_START","d":{}}"#)
            ),
            Action::Pass
        ));
    }
}
