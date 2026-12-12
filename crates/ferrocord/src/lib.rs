use serde_json::Value;

/// What a gateway/HTTP payload can be turned into by a plugin.
pub enum Action {
    Pass,           // leave it alone
    Replace(Value), // swap in a modified payload (gateway: the event's `d`)
    Drop,           // swallow it entirely
    /// Gateway only: re-emit this dispatch as these `(t, d)` events instead,
    /// each keeping the frame's `op`/`s` so the client's sequence stays intact.
    /// Used to turn a `MESSAGE_DELETE` into a `MESSAGE_UPDATE` so the message
    /// stays visible, or a bulk delete into one update per message.
    ReplaceEvents(Vec<(String, Value)>),
}

pub trait Plugin: Send + Sync {
    fn name(&self) -> &'static str;

    /// Gateway events from Discord → client (e.g. MESSAGE_DELETE for a logger)
    fn on_gateway_event(&self, _event: &str, _data: &Value) -> Action {
        Action::Pass
    }

    /// HTTP requests client → Discord (e.g. block /science for NoTrack)
    fn on_request(&self, _method: &str, _path: &str) -> Action {
        Action::Pass
    }

    /// JSON request bodies client → Discord, for requests `on_request` passed.
    /// Unlike the other hooks every enabled plugin runs, in order, each editing
    /// the body in place, since two plugins may both touch one message send.
    fn on_request_body(&self, _method: &str, _path: &str, _body: &mut Value) {}
}

/// The dispatch rule for every hook: skip plugins `enabled` says are off, and
/// the first answer that isn't `Pass` wins; none → `Pass`.
pub fn first_action(
    plugins: &[Box<dyn Plugin>],
    enabled: impl Fn(&str) -> bool,
    call: impl Fn(&dyn Plugin) -> Action,
) -> Action {
    plugins
        .iter()
        .filter(|p| enabled(p.name()))
        .map(|p| call(p.as_ref()))
        .find(|a| !matches!(a, Action::Pass))
        .unwrap_or(Action::Pass)
}
