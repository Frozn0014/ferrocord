//! The link between the proxy and the in-process overlay (`ferrocord-ui`): a
//! named pipe (a socket on Linux) carrying one JSON object per line.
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

/// The socket that does the pipe's job outside Windows. In the user's runtime
/// folder, which only they can open, or beside the config without one.
#[cfg(unix)]
pub fn socket_path() -> Option<std::path::PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|dir| dir.is_absolute());
    match runtime {
        Some(dir) => Some(dir.join("ferrocord-ui.sock")),
        None => crate::ca::current_ca_dir()
            .ok()
            .map(|dir| dir.join("ui.sock")),
    }
}

/// Bumped on a change one side can't read from the other. A side that gets a
/// hello with another version closes the link.
pub const VERSION: u32 = 6;

/// Longest line either side accepts, so a broken peer can't make the other
/// buffer without end. A backlog of a thousand long messages fits.
pub const MAX_LINE: usize = 16 * 1024 * 1024;

/// Overlay → proxy.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToProxy {
    Hello {
        version: u32,
    },
    /// Take these ghosts off the screen: the proxy tells the client they
    /// were deleted after all.
    ClearGhosts {
        message_ids: Vec<String>,
    },
    /// The channel on screen, as the overlay reads it from the app. Phoenix
    /// shows a channel it has cached without asking Discord for anything,
    /// so the proxy can't always tell. It answers with
    /// [`ToUi::Channel`], even when it already knew.
    Viewing {
        channel_id: String,
    },
    /// Go back online (CustomIdle). It answers with [`ToUi::Idle`].
    ExitIdle,
    /// The markdown of a custom emoji. It answers with [`ToUi::Emoji`].
    Emoji {
        emoji: EmojiQuery,
    },
    /// An avatar or role icon ([`Mention::image`]). It answers with
    /// [`ToUi::Image`].
    Image {
        path: String,
    },
}

/// Proxy → overlay.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToUi {
    Hello {
        version: u32,
    },
    /// Sent once, right after the hello: the deleted and edited messages the
    /// proxy holds, oldest first, the channel you're on, the ghosts on
    /// screen, and the messages with your keywords.
    Backlog {
        entries: Vec<Logged>,
        channel: Option<Channel>,
        #[serde(default)]
        ghosts: Vec<Ghost>,
        #[serde(default)]
        keywords: Vec<KeywordHit>,
        /// The member counts of the server you're in, if you're in one.
        #[serde(default)]
        stats: Option<GuildStats>,
        /// When you joined the call you're in, in Unix milliseconds.
        #[serde(default)]
        call: Option<u64>,
        /// Whether you have full Nitro, which doubles the message length.
        #[serde(default)]
        nitro: bool,
        /// CustomIdle keeps you idle until you say otherwise.
        #[serde(default)]
        idle: bool,
        #[serde(default)]
        mentions: Vec<Mentions>,
    },
    /// A message was deleted or edited.
    Logged {
        entry: Logged,
    },
    /// You moved to another channel.
    Channel {
        channel: Option<Channel>,
    },
    /// A deleted message was kept on screen (ReviveDeleted).
    Ghost {
        ghost: Ghost,
    },
    /// These ghosts were taken off the screen.
    GhostsCleared {
        message_ids: Vec<String>,
    },
    /// Someone else's message has one of your keywords (KeywordLogger).
    Keyword {
        hit: KeywordHit,
    },
    /// The member counts of the server you're in changed, or you moved to
    /// another server. `None`: you're not in a server.
    Stats {
        stats: Option<GuildStats>,
    },
    /// You joined, moved between or left (`None`) voice channels.
    Call {
        since: Option<u64>,
    },
    /// Whether you have full Nitro.
    Account {
        nitro: bool,
    },
    /// You're back, but CustomIdle keeps you idle until you say otherwise;
    /// or no longer.
    Idle {
        held: bool,
    },
    /// A message that mentions users or roles (MentionAvatars).
    Mentions {
        message: Mentions,
    },
    /// The answer to [`ToProxy::Emoji`]. `None`: the proxy doesn't know it.
    Emoji {
        emoji: EmojiQuery,
        markdown: Option<String>,
    },
    /// The answer to [`ToProxy::Image`]: the PNG in hex. `None`: it couldn't
    /// be fetched.
    Image {
        path: String,
        png: Option<String>,
    },
}

/// A custom emoji as the overlay reads it from the emoji picker.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct EmojiQuery {
    /// `None` if the app doesn't say; the name then has to be unique.
    pub id: Option<String>,
    pub name: String,
}

/// The users and roles one message mentions.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct Mentions {
    pub message_id: String,
    pub mentions: Vec<Mention>,
}

/// One mentioned user or role.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct Mention {
    /// What may follow the `@`: a nickname, display name or username.
    pub names: Vec<String>,
    /// The picture's path on Discord's CDN, without its extension:
    /// `avatars/<user>/<hash>`.
    pub image: String,
}

/// How many members the server you're in has: online, in all, and in a
/// voice channel. The overlay shows them at the top of the member list.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct GuildStats {
    pub guild_id: String,
    /// `None` until Discord has sent the member list.
    pub online: Option<u64>,
    /// `None` until Discord has said.
    pub members: Option<u64>,
    pub voice: u64,
}

/// A deleted message that ReviveDeleted keeps on screen. The overlay draws
/// its text in red.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct Ghost {
    pub channel_id: String,
    pub message_id: String,
}

/// A message with one of your keywords in it. The overlay highlights it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeywordHit {
    pub channel_id: String,
    pub message_id: String,
    pub keyword: String,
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
                ghosts: vec![Ghost {
                    channel_id: "1".into(),
                    message_id: "3".into(),
                }],
                keywords: vec![KeywordHit {
                    channel_id: "1".into(),
                    message_id: "4".into(),
                    keyword: "rust".into(),
                }],
                stats: None,
                call: Some(1_700_000_000_000),
                nitro: true,
                idle: false,
                mentions: vec![Mentions {
                    message_id: "5".into(),
                    mentions: vec![Mention {
                        names: vec!["Ferris".into()],
                        image: "avatars/9/abc".into(),
                    }],
                }],
            },
            ToUi::Call { since: None },
            ToUi::Account { nitro: false },
            ToUi::Idle { held: true },
            ToUi::Emoji {
                emoji: EmojiQuery {
                    id: None,
                    name: "crab".into(),
                },
                markdown: Some("<:crab:1>".into()),
            },
            ToUi::Image {
                path: "avatars/9/abc".into(),
                png: Some("89504e47".into()),
            },
            ToUi::Logged { entry },
            ToUi::Channel {
                channel: Some(Channel {
                    id: "1".into(),
                    name: None,
                }),
            },
            ToUi::Ghost {
                ghost: Ghost {
                    channel_id: "1".into(),
                    message_id: "3".into(),
                },
            },
            ToUi::GhostsCleared {
                message_ids: vec!["3".into()],
            },
            ToUi::Keyword {
                hit: KeywordHit {
                    channel_id: "1".into(),
                    message_id: "4".into(),
                    keyword: "rust".into(),
                },
            },
            ToUi::Stats {
                stats: Some(GuildStats {
                    guild_id: "100".into(),
                    online: Some(12_513),
                    members: None,
                    voice: 5,
                }),
            },
        ] {
            let line = encode(&message).unwrap();
            assert_eq!(line.matches('\n').count(), 1, "{line}");
            assert_eq!(decode::<ToUi>(&line).unwrap(), message);
        }
        let hello = encode(&ToProxy::Hello { version: VERSION }).unwrap();
        assert_eq!(hello, "{\"type\":\"hello\",\"version\":6}\n");
        let clear = encode(&ToProxy::ClearGhosts {
            message_ids: vec!["3".into()],
        })
        .unwrap();
        assert!(matches!(
            decode::<ToProxy>(&clear).unwrap(),
            ToProxy::ClearGhosts { message_ids } if message_ids == ["3"]
        ));
        let viewing = encode(&ToProxy::Viewing {
            channel_id: "1".into(),
        })
        .unwrap();
        assert_eq!(viewing, "{\"type\":\"viewing\",\"channel_id\":\"1\"}\n");
    }

    #[test]
    fn unknown_messages_are_errors_not_panics() {
        assert!(decode::<ToUi>(r#"{"type":"nope"}"#).is_err());
        assert!(decode::<ToProxy>("not json").is_err());
    }
}
