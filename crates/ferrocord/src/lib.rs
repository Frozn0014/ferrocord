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

    /// Gateway events on their way to the client, after `on_gateway_event`: as
    /// Discord sent them, or as another plugin made them. Every enabled plugin
    /// edits the data in place, in order, and says whether it changed it.
    fn on_gateway_data(&self, _event: &str, _data: &mut Value) -> bool {
        false
    }

    /// State for one new gateway connection, for plugins that need to see or
    /// send what goes from the client to Discord.
    fn client_session(&self) -> Option<Box<dyn ClientSession>> {
        None
    }

    /// HTTP requests client → Discord (e.g. block /science for NoTrack)
    fn on_request(&self, _method: &str, _path: &str) -> Action {
        Action::Pass
    }

    /// JSON request bodies client → Discord, for requests `on_request` passed.
    /// Unlike the other hooks every enabled plugin runs, in order, each editing
    /// the body in place, since two plugins may both touch one message send.
    fn on_request_body(&self, _method: &str, _path: &str, _body: &mut Value) {}

    /// Whether this plugin wants the JSON response of this request in
    /// `on_response_body`. Asked before sending, because a `true` makes the
    /// proxy ask Discord for an uncompressed reply.
    fn wants_response(&self, _method: &str, _path: &str) -> bool {
        false
    }

    /// The query string (no `?`) of requests `on_request` passed, before they're
    /// sent. Every enabled plugin edits it in place, in order.
    fn on_request_query(&self, _method: &str, _path: &str, _query: &mut String) {}

    /// JSON response bodies Discord → client, for requests `wants_response`
    /// accepted. `query` is the client's original one. Like `on_request_body`,
    /// every such plugin edits in place.
    fn on_response_body(&self, _method: &str, _path: &str, _query: &str, _body: &mut Value) {}
}

/// A plugin's side of one gateway connection, kept until it closes. `on` says
/// whether the plugin is enabled; one that's off should only watch.
pub trait ClientSession: Send {
    /// An event from Discord, as it came.
    fn on_dispatch(&mut self, _event: &str, _data: &Value) {}

    /// A message client → Discord, by its op and data. Edits the data in place
    /// and says whether it changed it.
    fn on_client_message(&mut self, _on: bool, _op: u64, _data: &mut Value) -> bool {
        false
    }

    /// Asked about once a second: a message of its own to send to Discord, as
    /// op and data.
    fn poll(&mut self, _on: bool) -> Option<(u64, Value)> {
        None
    }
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
