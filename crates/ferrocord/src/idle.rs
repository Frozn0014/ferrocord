//! CustomIdle: decides when you go idle, in place of the client's fixed ten
//! minutes.
//!
//! The client tells Discord your status in presence messages (op 3), so the
//! proxy can hold back the client's own "idle", and send one of its own when
//! the PC hasn't been used for as long as you set. How long that is comes
//! from Windows, or on Linux the X server or GNOME. On macOS and other Wayland
//! desktops the plugin does nothing.
//!
//! Only the switch between online and idle is touched: Do Not Disturb,
//! Invisible and an Idle you picked yourself go through as they are. The
//! client's `afk` flag, which decides when your phone gets notifications, is
//! never changed.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ferrocord::{ClientSession, Plugin};
use parking_lot::{Mutex, RwLock};
use serde_json::Value;

use crate::config::Config;

/// The gateway messages that carry a presence or a session.
const IDENTIFY: u64 = 2;
const PRESENCE: u64 = 3;
const RESUME: u64 = 6;

/// An "idle" sent with the PC unused for this long is the client's doing, not
/// a status someone just picked.
const AWAY: Duration = Duration::from_secs(60);

/// Sessions remembered for a resume. Only the last few can still be resumed.
const SAVED_CAP: usize = 8;

type Saved = Arc<Mutex<HashMap<String, Presence>>>;

pub struct CustomIdle {
    config: Arc<RwLock<Config>>,
    saved: Saved,
}

impl CustomIdle {
    pub fn new(config: Arc<RwLock<Config>>) -> Self {
        CustomIdle {
            config,
            saved: Saved::default(),
        }
    }
}

impl Plugin for CustomIdle {
    fn name(&self) -> &'static str {
        "CustomIdle"
    }

    fn client_session(&self) -> Option<Box<dyn ClientSession>> {
        Some(Box::new(Session {
            config: self.config.clone(),
            saved: self.saved.clone(),
            id: None,
            presence: Presence::default(),
            exits: crate::link::client().idle_exits(),
            asking: false,
        }))
    }
}

/// What applies at one moment.
struct Now {
    /// How long the PC has gone unused.
    unused: Duration,
    /// Go idle after this; `None`: never.
    timeout: Option<Duration>,
    /// Stay idle on coming back until told otherwise. Needs the overlay,
    /// which has the button for it.
    remain: bool,
    /// The button was just clicked.
    exit: bool,
    unix_ms: u64,
}

/// Your presence on one gateway session.
#[derive(Clone, Default)]
struct Presence {
    /// The status you picked. `None` until the client or Discord has said.
    chosen: Option<String>,
    /// The client's last presence, as it is while you're not idle.
    last: Option<Value>,
    /// We have you as idle.
    idle: bool,
}

impl Presence {
    /// Takes in a presence the client sends.
    fn note(&mut self, data: &Value, unused: Duration) {
        let Some(status) = data.get("status").and_then(Value::as_str) else {
            return;
        };
        let since = data.get("since").and_then(Value::as_u64).unwrap_or(0);
        tracing::debug!("CustomIdle: the client says {status}, since {since}");
        // The client only goes idle by itself while you're online, so Do Not
        // Disturb or Invisible has ended. With you away, it doesn't say so.
        if status == "idle"
            && since > 0
            && matches!(self.chosen.as_deref(), Some("dnd" | "invisible"))
        {
            self.chosen = Some("online".to_owned());
        }
        let looks_automatic = status == "idle" && (since > 0 || unused >= AWAY);
        let automatic = looks_automatic && self.chosen.as_deref() != Some("idle");
        let mut last = data.clone();
        if automatic {
            // Without knowing what you picked, this could be your own idle.
            let Some(chosen) = &self.chosen else { return };
            last["status"] = chosen.as_str().into();
            last["since"] = 0.into();
        } else if status != "unknown" {
            if self.chosen.as_deref() != Some(status) {
                self.idle = false;
                self.chosen = Some(status.to_owned());
            }
        } else if let Some(chosen) = &self.chosen {
            last["status"] = chosen.as_str().into();
        }
        self.last = Some(last);
    }

    /// Goes idle or comes back. Returns whether to ask if you want to come
    /// back.
    fn update(&mut self, now: &Now) -> bool {
        let Some(timeout) = now
            .timeout
            .filter(|_| self.chosen.as_deref() == Some("online"))
        else {
            self.idle = false;
            return false;
        };
        if now.unused >= timeout {
            self.idle = true;
            return false;
        }
        self.idle &= now.remain && !now.exit;
        self.idle
    }

    /// Writes online or idle into a presence.
    fn write(&self, data: &mut Value, now: &Now) {
        if self.chosen.as_deref() != Some("online") {
            return;
        }
        if self.idle {
            data["status"] = "idle".into();
            if data.get("since").and_then(Value::as_u64).unwrap_or(0) == 0 {
                let unused = u64::try_from(now.unused.as_millis()).unwrap_or(u64::MAX);
                data["since"] = now.unix_ms.saturating_sub(unused).into();
            }
        } else if data.get("status").and_then(Value::as_str) == Some("idle") {
            data["status"] = "online".into();
            data["since"] = 0.into();
        }
    }
}

/// One gateway connection.
struct Session {
    config: Arc<RwLock<Config>>,
    saved: Saved,
    /// The gateway session, once known: a resume carries on with it on a new
    /// connection, where the client may not say its presence again.
    id: Option<String>,
    presence: Presence,
    /// How many "Exit idle" clicks were seen.
    exits: u64,
    /// The overlay was told to ask.
    asking: bool,
}

impl Session {
    fn now(&mut self, unused: Duration) -> Now {
        let link = crate::link::client();
        let exits = link.idle_exits();
        let config = self.config.read();
        Now {
            unused,
            timeout: config.idle_timeout(),
            remain: config.remain_in_idle() && link.overlay_connected(),
            exit: std::mem::replace(&mut self.exits, exits) != exits,
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        }
    }

    fn ask(&mut self, asking: bool) {
        if self.asking != asking {
            self.asking = asking;
            crate::link::client().set_idle_held(asking);
        }
    }

    /// Your status in Discord's list of your sessions, if this one is there
    /// and the client hasn't said it.
    fn learn_status(&mut self, sessions: Option<&Value>) {
        if self.presence.chosen.is_some() {
            return;
        }
        let Some(id) = self.id.as_deref() else { return };
        self.presence.chosen = sessions
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|s| s.get("session_id").and_then(Value::as_str) == Some(id))
            .and_then(|s| s.get("status").and_then(Value::as_str))
            .filter(|s| matches!(*s, "online" | "idle" | "dnd" | "invisible"))
            .map(str::to_owned);
        if let (Some(chosen), Some(last)) = (&self.presence.chosen, &mut self.presence.last) {
            last["status"] = chosen.as_str().into();
        }
    }
}

impl ClientSession for Session {
    fn on_dispatch(&mut self, event: &str, data: &Value) {
        match event {
            "READY" => {
                self.id = data
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.learn_status(data.get("sessions"));
            }
            "SESSIONS_REPLACE" => {
                for session in data.as_array().into_iter().flatten() {
                    if session.get("session_id").and_then(Value::as_str) == self.id.as_deref() {
                        tracing::debug!("CustomIdle: Discord has you as {}", session["status"]);
                    }
                }
                self.learn_status(Some(data));
            }
            _ => {}
        }
    }

    fn on_client_message(&mut self, on: bool, op: u64, data: &mut Value) -> bool {
        let unused = unused_for();
        match op {
            IDENTIFY => {
                if let Some(presence) = data.get("presence") {
                    self.presence.note(presence, unused.unwrap_or_default());
                }
                false
            }
            RESUME => {
                self.id = data
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(saved) = self.id.as_ref().and_then(|id| self.saved.lock().remove(id)) {
                    self.presence = saved;
                }
                false
            }
            PRESENCE => {
                self.presence.note(data, unused.unwrap_or_default());
                let Some(unused) = unused.filter(|_| on) else {
                    self.presence.idle = false;
                    self.ask(false);
                    return false;
                };
                let now = self.now(unused);
                let asking = self.presence.update(&now);
                self.ask(asking);
                let before = data.clone();
                self.presence.write(data, &now);
                *data != before
            }
            _ => false,
        }
    }

    fn poll(&mut self, on: bool) -> Option<(u64, Value)> {
        // Nothing to send until the client has said its presence.
        let mut presence = self.presence.last.clone()?;
        let was = self.presence.idle;
        let unused = unused_for().filter(|_| on);
        let now = self.now(unused.unwrap_or_default());
        let asking = if unused.is_some() {
            self.presence.update(&now)
        } else {
            self.presence.idle = false;
            false
        };
        self.ask(asking);
        if self.presence.idle == was {
            return None;
        }
        self.presence.write(&mut presence, &now);
        tracing::debug!("CustomIdle: telling Discord {}", presence["status"]);
        Some((PRESENCE, presence))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.ask(false);
        if let Some(id) = self.id.take() {
            let mut saved = self.saved.lock();
            if saved.len() >= SAVED_CAP {
                saved.clear();
            }
            saved.insert(id, std::mem::take(&mut self.presence));
        }
    }
}

/// How long the mouse and keyboard have gone unused.
#[cfg(windows)]
fn unused_for() -> Option<Duration> {
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: plain calls; `info` is valid and says its size.
    unsafe {
        (GetLastInputInfo(&mut info) != 0)
            // Both count milliseconds since Windows started, and wrap.
            .then(|| Duration::from_millis(GetTickCount().wrapping_sub(info.dwTime).into()))
    }
}

/// How long the mouse and keyboard have gone unused, as of a second ago. A
/// thread of its own asks, so nobody waits for the answer.
#[cfg(target_os = "linux")]
fn unused_for() -> Option<Duration> {
    static UNUSED: Mutex<Option<Duration>> = Mutex::new(None);
    static ASKING: std::sync::Once = std::sync::Once::new();
    ASKING.call_once(|| {
        std::thread::spawn(|| {
            let Some(ask) = desktop::idle_clock() else {
                return;
            };
            loop {
                *UNUSED.lock() = ask();
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    });
    *UNUSED.lock()
}

#[cfg(target_os = "macos")]
fn unused_for() -> Option<Duration> {
    None
}

/// Who knows how long the PC has gone unused.
#[cfg(target_os = "linux")]
mod desktop {
    use std::time::Duration;

    use x11rb::connection::Connection;
    use x11rb::protocol::screensaver::ConnectionExt;

    type Ask = Box<dyn Fn() -> Option<Duration>>;

    /// On X11 the X server. On Wayland that only sees X11 programs, so there
    /// it's GNOME. shortcut: other Wayland desktops have no such question;
    /// `ext-idle-notify-v1` would cover them.
    pub fn idle_clock() -> Option<Ask> {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|d| !d.is_empty());
        let (clock, from) = if wayland {
            (gnome(), "GNOME")
        } else {
            (x_server(), "the X server")
        };
        match &clock {
            Some(_) => tracing::debug!("CustomIdle: asking {from} how long the PC is unused"),
            None => tracing::warn!(
                "CustomIdle does nothing: this desktop doesn't say how long the PC is unused"
            ),
        }
        clock
    }

    fn x_server() -> Option<Ask> {
        let (connection, screen) = x11rb::connect(None).ok()?;
        let root = connection.setup().roots.get(screen)?.root;
        let ask = move || {
            let info = connection.screensaver_query_info(root).ok()?.reply().ok()?;
            Some(Duration::from_millis(info.ms_since_user_input.into()))
        };
        ask()?;
        Some(Box::new(ask))
    }

    fn gnome() -> Option<Ask> {
        let bus = zbus::block_on(zbus::Connection::session()).ok()?;
        let ask = move || {
            let reply = zbus::block_on(bus.call_method(
                Some("org.gnome.Mutter.IdleMonitor"),
                "/org/gnome/Mutter/IdleMonitor/Core",
                Some("org.gnome.Mutter.IdleMonitor"),
                "GetIdletime",
                &(),
            ));
            let ms: u64 = reply.ok()?.body().deserialize().ok()?;
            Some(Duration::from_millis(ms))
        };
        ask()?;
        Some(Box::new(ask))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MINUTE: Duration = Duration::from_secs(60);

    fn now(unused: u32, timeout: Option<u32>, remain: bool) -> Now {
        Now {
            unused: MINUTE * unused,
            timeout: timeout.map(|t| MINUTE * t),
            remain,
            exit: false,
            unix_ms: 100 * 60_000,
        }
    }

    fn presence(status: &str, since: u64) -> Value {
        json!({"status": status, "since": since, "activities": [{"name": "x"}], "afk": false})
    }

    fn online() -> Presence {
        let mut p = Presence::default();
        p.note(&presence("online", 0), Duration::ZERO);
        p
    }

    /// The presence sent on for one from the client.
    fn sent(p: &mut Presence, mut data: Value, now: &Now) -> Value {
        p.note(&data, now.unused);
        p.update(now);
        p.write(&mut data, now);
        data
    }

    #[test]
    fn a_longer_timeout_holds_back_the_clients_idle() {
        let mut p = online();
        let out = sent(&mut p, presence("idle", 5), &now(10, Some(30), false));
        assert_eq!(out, presence("online", 0));
        // Our own time comes later.
        assert!(!p.update(&now(30, Some(30), false)));
        assert!(p.idle);
        let mut later = p.last.clone().unwrap();
        p.write(&mut later, &now(30, Some(30), false));
        assert_eq!(later["status"], "idle");
        assert_eq!(later["since"], 70 * 60_000);
        assert_eq!(later["activities"][0]["name"], "x");
    }

    #[test]
    fn never_means_never() {
        let mut p = online();
        let out = sent(&mut p, presence("idle", 5), &now(600, None, true));
        assert_eq!(out["status"], "online");
        assert!(!p.idle);
    }

    #[test]
    fn coming_back_asks_first_when_told_to() {
        let mut p = online();
        assert!(!p.update(&now(5, Some(5), true)));
        assert!(p.update(&now(0, Some(5), true)), "asks");
        // The client reporting you back doesn't end it, nor does a game.
        let out = sent(&mut p, presence("online", 0), &now(0, Some(5), true));
        assert_eq!(out["status"], "idle");
        let exit = Now {
            exit: true,
            ..now(0, Some(5), true)
        };
        assert!(!p.update(&exit));
        assert!(!p.idle);
        // Without it you're simply back.
        assert!(!p.update(&now(5, Some(5), false)) && p.idle);
        assert!(!p.update(&now(0, Some(5), false)) && !p.idle);
    }

    #[test]
    fn statuses_you_picked_are_left_alone() {
        for status in ["dnd", "invisible", "idle"] {
            let mut p = online();
            p.idle = true;
            let picked = presence(status, 0);
            assert_eq!(
                sent(&mut p, picked.clone(), &now(0, Some(5), true)),
                picked,
                "{status}"
            );
            assert!(!p.idle);
            // And stay so once you're away.
            let away = presence(status, 9);
            assert_eq!(sent(&mut p, away.clone(), &now(20, Some(30), true)), away);
        }
    }

    #[test]
    fn going_from_do_not_disturb_straight_to_the_clients_idle() {
        for status in ["dnd", "invisible"] {
            let mut p = online();
            p.note(&presence(status, 0), Duration::ZERO);
            let out = sent(&mut p, presence("idle", 5), &now(0, Some(30), true));
            assert_eq!(out, presence("online", 0), "{status}");
        }
    }

    #[test]
    fn an_unknown_status_is_not_guessed_at() {
        let mut p = Presence::default();
        p.note(&presence("unknown", 0), Duration::ZERO);
        let away = presence("idle", 9);
        assert_eq!(sent(&mut p, away.clone(), &now(20, Some(30), true)), away);
    }

    #[test]
    fn a_resumed_session_carries_on() {
        let plugin = CustomIdle::new(Arc::new(RwLock::new(Config::default())));
        let mut first = plugin.client_session().unwrap();
        first.on_client_message(true, 2, &mut json!({"presence": presence("unknown", 0)}));
        first.on_dispatch(
            "READY",
            &json!({"session_id": "s", "sessions": [{"session_id": "s", "status": "online"}]}),
        );
        drop(first);
        let saved = plugin.saved.lock().get("s").cloned().unwrap();
        assert_eq!(saved.chosen.as_deref(), Some("online"));
        assert_eq!(saved.last.unwrap()["status"], "online");
        let mut second = plugin.client_session().unwrap();
        second.on_client_message(true, 6, &mut json!({"session_id": "s"}));
        assert!(plugin.saved.lock().is_empty());
        drop(second);
        assert!(plugin.saved.lock().contains_key("s"));
    }
}
