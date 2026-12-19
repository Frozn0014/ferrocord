//! The link between the proxy and the in-process overlay (`ferrocord-ui`): a
//! named pipe carrying one JSON object per line.
//!
//! The overlay connects and sends [`ToProxy::Hello`]. The proxy answers with
//! its own hello, then a [`ToUi::Backlog`] of what it already holds and the
//! channel you're on, and from then on pushes each change as it happens. The
//! proxy keeps one listening instance free, so the overlay can reconnect
//! whenever the proxy restarts.
//!
//! Both sides use these types, so they can't drift apart.

use serde::{Deserialize, Serialize};

/// The pipe's name. Only the user who runs the proxy can open it.
pub const PIPE_NAME: &str = r"\\.\pipe\ferrocord-ui";

/// Bumped on a change one side can't read from the other. A side that gets a
/// hello with another version closes the link.
pub const VERSION: u32 = 1;

/// Longest line either side accepts, so a broken peer can't make the other
/// buffer without end. A backlog of a thousand long messages fits.
pub const MAX_LINE: usize = 16 * 1024 * 1024;

/// Overlay → proxy.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToProxy {
    Hello { version: u32 },
}

/// Proxy → overlay.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToUi {
    Hello {
        version: u32,
    },
    /// Sent once, right after the hello: the deleted and edited messages the
    /// proxy holds, oldest first, and the channel you're on.
    Backlog {
        entries: Vec<Logged>,
        channel: Option<Channel>,
    },
    /// A message was deleted or edited.
    Logged {
        entry: Logged,
    },
    /// You moved to another channel.
    Channel {
        channel: Option<Channel>,
    },
}

/// A channel, with a name to show when the proxy knows one.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct Channel {
    pub id: String,
    /// `#general · Server`, `@someone`, or a group DM's name.
    pub name: Option<String>,
}

/// One deleted or edited message.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Logged {
    /// When the proxy saw it, in Unix milliseconds.
    pub ts: u64,
    pub channel: Channel,
    pub message_id: String,
    pub author: String,
    pub change: Change,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    Deleted { content: String },
    Edited { old: String, new: String },
}

/// One message as a line to send, newline included.
pub fn encode<T: Serialize>(message: &T) -> serde_json::Result<String> {
    let mut line = serde_json::to_string(message)?;
    line.push('\n');
    Ok(line)
}

/// One received line, with or without its newline.
pub fn decode<'a, T: Deserialize<'a>>(line: &'a str) -> serde_json::Result<T> {
    serde_json::from_str(line.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip_as_single_lines() {
        let entry = Logged {
            ts: 1_700_000_000_000,
            channel: Channel {
                id: "1".into(),
                name: Some("#general · Rust".into()),
            },
            message_id: "2".into(),
            author: "ferris".into(),
            change: Change::Edited {
                old: "line one\nline two".into(),
                new: "fixed".into(),
            },
        };
        for message in [
            ToUi::Hello { version: VERSION },
            ToUi::Backlog {
                entries: vec![entry.clone()],
                channel: None,
            },
            ToUi::Logged { entry },
            ToUi::Channel {
                channel: Some(Channel {
                    id: "1".into(),
                    name: None,
                }),
            },
        ] {
            let line = encode(&message).unwrap();
            assert_eq!(line.matches('\n').count(), 1, "{line}");
            assert_eq!(decode::<ToUi>(&line).unwrap(), message);
        }
        let hello = encode(&ToProxy::Hello { version: VERSION }).unwrap();
        assert_eq!(hello, "{\"type\":\"hello\",\"version\":1}\n");
    }

    #[test]
    fn unknown_messages_are_errors_not_panics() {
        assert!(decode::<ToUi>(r#"{"type":"nope"}"#).is_err());
        assert!(decode::<ToProxy>("not json").is_err());
    }
}
