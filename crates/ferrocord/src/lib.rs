use serde_json::Value;

/// What a gateway/HTTP payload can be turned into by a plugin.
pub enum Action {
    Pass,           // leave it alone
    Replace(Value), // swap in a modified payload
    Drop,           // swallow it entirely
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
}
