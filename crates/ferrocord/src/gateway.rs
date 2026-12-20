//! Gateway (WebSocket) proxy.
//!
//! Terminates the client's gateway WebSocket, opens our own to Discord with the
//! same query (version/encoding/compression), and pumps messages both ways.
//! Discord→client dispatch events run through `on_gateway_event`; client→Discord
//! is forwarded untouched (no hook for client ops yet).
//!
//! shortcut: only `encoding=json` (plain, `zlib-stream` or `zstd-stream`) is
//! decoded; `encoding=etf` is forwarded byte-for-byte without dispatch. Add an
//! ETF codec if a target client defaults to it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use ferrocord::{Action, Plugin, first_action};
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

    loop {
        tokio::select! {
            msg = upstream_rx.next() => {
                let Some(msg) = msg else { break };
                match msg? {
                    m @ (Message::Text(_) | Message::Binary(_)) if json => {
                        for out in process_discord(&mut codec, m, &plugins, &config, &mut seq)? {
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
                let close = msg.is_close();
                upstream_tx.send(msg).await?;
                if close {
                    break;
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
#[cfg_attr(not(windows), allow(dead_code))] // the overlay link is Windows-only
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

    match dispatch(plugins, config, &value) {
        Action::Pass => Ok(vec![reencode(codec, &bytes, compressed)?]),
        Action::Drop => Ok(vec![]),
        Action::Replace(data) => {
            value["d"] = data;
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
                reencode(codec, &serde_json::to_vec(&value)?, compressed)
            })
            .collect(),
    }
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
    first_action(
        plugins,
        |n| config.read().enabled(n),
        |p| p.on_gateway_event(event, data),
    )
}

/// Whether any gateway connection in this process has seen a READY.
static SEEN_READY: AtomicBool = AtomicBool::new(false);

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
