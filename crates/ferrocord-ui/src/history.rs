//! The deleted and edited messages the proxy sent over the link, and the
//! channel you're on, as the panel shows them. No Windows calls, so it's
//! tested on any platform.

// Only the overlay's panel uses this; the tests use it everywhere.
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

use std::collections::VecDeque;

use ferrocord_core::link::{Change, Channel, Ghost, GuildStats, KeywordHit, Logged, ToUi, Update};

/// Keep at most this many, like the proxy.
const CAP: usize = 1000;

#[derive(Default)]
pub struct History {
    /// Oldest first.
    entries: VecDeque<Logged>,
    /// The channel you're on, as the proxy last saw it.
    pub channel: Option<Channel>,
    /// Deleted messages kept on screen, oldest first.
    ghosts: VecDeque<Ghost>,
    /// Messages with your keywords, oldest first.
    keywords: VecDeque<KeywordHit>,
    /// The member counts of the server you're in.
    pub stats: Option<GuildStats>,
    /// When you joined the call you're in, in Unix milliseconds.
    pub call: Option<u64>,
    /// Whether you have full Nitro.
    pub nitro: bool,
    /// CustomIdle keeps you idle until you say otherwise.
    pub idle: bool,
    /// A newer Ferrocord, if the daily check found one.
    pub update: Option<Update>,
}

/// Which messages the panel lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    /// The channel you're on, following you as you move.
    #[default]
    Current,
    Channel(String),
    All,
}

impl History {
    pub const fn new() -> Self {
        History {
            entries: VecDeque::new(),
            channel: None,
            ghosts: VecDeque::new(),
            keywords: VecDeque::new(),
            stats: None,
            call: None,
            nitro: false,
            idle: false,
            update: None,
        }
    }

    pub fn apply(&mut self, message: ToUi) {
        match message {
            ToUi::Hello { .. } => {}
            ToUi::Backlog {
                entries,
                channel,
                ghosts,
                keywords,
                stats,
                call,
                nitro,
                idle,
                update,
            } => {
                self.entries = entries.into();
                self.channel = channel;
                self.ghosts = ghosts.into();
                self.keywords = keywords.into();
                self.stats = stats;
                self.call = call;
                self.nitro = nitro;
                self.idle = idle;
                self.update = update;
                self.trim();
            }
            ToUi::Logged { entry } => {
                self.entries.push_back(entry);
                self.trim();
            }
            ToUi::Channel { channel } => self.channel = channel,
            ToUi::Ghost { ghost } => {
                self.ghosts.push_back(ghost);
                self.trim();
            }
            ToUi::GhostsCleared { message_ids } => {
                self.ghosts.retain(|g| !message_ids.contains(&g.message_id));
            }
            ToUi::Keyword { hit } => {
                self.keywords.push_back(hit);
                self.trim();
            }
            ToUi::Stats { stats } => self.stats = stats,
            ToUi::Call { since } => self.call = since,
            ToUi::Account { nitro } => self.nitro = nitro,
            ToUi::Idle { held } => self.idle = held,
            ToUi::Update { update } => self.update = update,
            // The answer to a request, which reads it on its own connection.
            ToUi::Emoji { .. } => {}
        }
    }

    fn trim(&mut self) {
        while self.entries.len() > CAP {
            self.entries.pop_front();
        }
        while self.ghosts.len() > CAP {
            self.ghosts.pop_front();
        }
        while self.keywords.len() > CAP {
            self.keywords.pop_front();
        }
    }

    /// The ids of the deleted messages kept on screen, newest first.
    pub fn ghost_ids(&self) -> impl Iterator<Item = &str> {
        self.ghosts.iter().rev().map(|g| g.message_id.as_str())
    }

    /// How many deleted messages are kept on screen.
    pub fn ghost_count(&self) -> usize {
        self.ghosts.len()
    }

    /// The ids of the messages with your keywords, newest first.
    pub fn keyword_ids(&self) -> impl Iterator<Item = &str> {
        self.keywords.iter().rev().map(|k| k.message_id.as_str())
    }

    /// The ids of the messages with edits whose earlier text is known,
    /// newest edit first, each once.
    pub fn edited_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = Vec::new();
        for entry in self.entries.iter().rev() {
            if matches!(entry.change, Change::Edited { .. })
                && !ids.contains(&entry.message_id.as_str())
            {
                ids.push(&entry.message_id);
            }
        }
        ids
    }

    /// A message's versions, oldest first, ending with what it says now,
    /// each with when it was replaced (Unix milliseconds; `None` for the
    /// current one). Empty if no edit of it is known.
    pub fn versions(&self, message_id: &str) -> Vec<(&str, Option<u64>)> {
        let mut out: Vec<(&str, Option<u64>)> = Vec::new();
        for entry in self.entries.iter().filter(|e| e.message_id == message_id) {
            if let Change::Edited { old, new } = &entry.change {
                // Each edit's old text is the last one's new text; after a
                // gap (an edit the proxy missed) both show.
                let joined = match out.last_mut() {
                    Some((last, at)) => {
                        *at = Some(entry.ts);
                        *last == old.as_str()
                    }
                    None => false,
                };
                if !joined {
                    out.push((old, Some(entry.ts)));
                }
                out.push((new, None));
            }
        }
        out
    }

    /// The entries `filter` picks, newest first.
    pub fn select<'a>(&'a self, filter: &'a Filter) -> impl Iterator<Item = &'a Logged> {
        let id = match filter {
            Filter::Current => Some(self.channel.as_ref().map_or("", |c| c.id.as_str())),
            Filter::Channel(id) => Some(id.as_str()),
            Filter::All => None,
        };
        self.entries
            .iter()
            .rev()
            .filter(move |e| id.is_none_or(|id| e.channel.id == id))
    }

    /// Those of [`History::select`] with every word of `query` in their text,
    /// old or new, or their author's name, ignoring case. A blank query finds
    /// them all.
    pub fn search<'a>(
        &'a self,
        filter: &'a Filter,
        query: &str,
    ) -> impl Iterator<Item = &'a Logged> {
        let query = query.to_lowercase();
        let words: Vec<String> = query.split_whitespace().map(str::to_owned).collect();
        self.select(filter).filter(move |entry| {
            if words.is_empty() {
                return true;
            }
            let (old, new) = match &entry.change {
                Change::Deleted { content } => (content.as_str(), ""),
                Change::Edited { old, new } => (old.as_str(), new.as_str()),
            };
            let text = format!("{}\n{old}\n{new}", entry.author).to_lowercase();
            words.iter().all(|word| text.contains(word))
        })
    }

    /// Every channel with entries and how many, most recent first. The name is
    /// the latest one seen.
    pub fn channels(&self) -> Vec<(&Channel, usize)> {
        let mut out: Vec<(&Channel, usize)> = Vec::new();
        for entry in self.entries.iter().rev() {
            match out.iter_mut().find(|(c, _)| c.id == entry.channel.id) {
                Some((_, count)) => *count += 1,
                None => out.push((&entry.channel, 1)),
            }
        }
        out
    }
}

/// A channel's name, or its id when the proxy doesn't know the name.
pub fn label(channel: &Channel) -> String {
    match &channel.name {
        Some(name) => name.clone(),
        None => format!("channel {}", channel.id),
    }
}

/// How long ago `ts` was, both in Unix milliseconds: "just now", "5 min ago".
pub fn ago(now: u64, ts: u64) -> String {
    let secs = now.saturating_sub(ts) / 1000;
    match secs {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86_400 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(channel: &str, id: &str) -> Logged {
        Logged {
            ts: 0,
            channel: Channel {
                id: channel.into(),
                name: None,
            },
            message_id: id.into(),
            author: "ferris".into(),
            change: Change::Deleted { content: id.into() },
        }
    }

    fn ids<'a>(entries: impl Iterator<Item = &'a Logged>) -> Vec<&'a str> {
        entries.map(|e| e.message_id.as_str()).collect()
    }

    #[test]
    fn filters_follow_the_current_channel() {
        let mut h = History::default();
        h.apply(ToUi::Backlog {
            entries: vec![entry("1", "a"), entry("2", "b")],
            channel: None,
            ghosts: Vec::new(),
            keywords: Vec::new(),
            stats: None,
            call: None,
            nitro: false,
            idle: false,
            update: None,
        });
        h.apply(ToUi::Logged {
            entry: entry("1", "c"),
        });
        assert!(ids(h.select(&Filter::Current)).is_empty());
        h.apply(ToUi::Channel {
            channel: Some(Channel {
                id: "1".into(),
                name: None,
            }),
        });
        assert_eq!(ids(h.select(&Filter::Current)), ["c", "a"]);
        assert_eq!(ids(h.select(&Filter::Channel("2".into()))), ["b"]);
        assert_eq!(ids(h.select(&Filter::All)), ["c", "b", "a"]);
        let channels: Vec<(&str, usize)> = h
            .channels()
            .into_iter()
            .map(|(c, n)| (c.id.as_str(), n))
            .collect();
        assert_eq!(channels, [("1", 2), ("2", 1)]);
    }

    #[test]
    fn search_looks_at_the_text_and_the_author() {
        let mut h = History::default();
        h.apply(ToUi::Logged {
            entry: entry("1", "Hello Wörld"),
        });
        h.apply(edit("b", 10, "old text", "new text"));
        h.apply(ToUi::Logged {
            entry: entry("2", "hello again"),
        });
        let found = |filter: Filter, query: &str| {
            ids(h.search(&filter, query))
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(found(Filter::All, "HELLO"), ["hello again", "Hello Wörld"]);
        assert_eq!(found(Filter::All, " wÖrld hello "), ["Hello Wörld"]);
        assert_eq!(found(Filter::Channel("2".into()), "hello"), ["hello again"]);
        assert_eq!(found(Filter::All, "old"), ["b"]);
        assert_eq!(found(Filter::All, "new ferris"), ["b"]);
        assert_eq!(found(Filter::All, " ").len(), 3);
        assert!(found(Filter::All, "hello nobody").is_empty());
    }

    #[test]
    fn a_backlog_replaces_everything_and_the_list_is_capped() {
        let mut h = History::default();
        for i in 0..CAP + 3 {
            h.apply(ToUi::Logged {
                entry: entry("1", &i.to_string()),
            });
        }
        assert_eq!(h.select(&Filter::All).count(), CAP);
        assert_eq!(h.select(&Filter::All).last().unwrap().message_id, "3");
        h.apply(ToUi::Backlog {
            entries: vec![entry("2", "x")],
            channel: None,
            ghosts: vec![ferrocord_core::link::Ghost {
                channel_id: "2".into(),
                message_id: "x".into(),
            }],
            keywords: Vec::new(),
            stats: None,
            call: None,
            nitro: false,
            idle: false,
            update: None,
        });
        assert_eq!(ids(h.select(&Filter::All)), ["x"]);
        // Ghosts come and go with their own messages.
        assert_eq!(h.ghost_ids().collect::<Vec<_>>(), ["x"]);
        h.apply(ToUi::Ghost {
            ghost: ferrocord_core::link::Ghost {
                channel_id: "2".into(),
                message_id: "y".into(),
            },
        });
        assert_eq!(h.ghost_ids().collect::<Vec<_>>(), ["y", "x"]);
        h.apply(ToUi::GhostsCleared {
            message_ids: vec!["x".into()],
        });
        assert_eq!(h.ghost_ids().collect::<Vec<_>>(), ["y"]);
    }

    fn edit(id: &str, ts: u64, old: &str, new: &str) -> ToUi {
        ToUi::Logged {
            entry: Logged {
                ts,
                change: Change::Edited {
                    old: old.into(),
                    new: new.into(),
                },
                ..entry("1", id)
            },
        }
    }

    #[test]
    fn edits_chain_into_versions() {
        let mut h = History::default();
        h.apply(edit("a", 10, "one", "two"));
        h.apply(edit("b", 15, "x", "y"));
        h.apply(edit("a", 20, "two", "three"));
        h.apply(ToUi::Logged {
            entry: entry("1", "c"),
        });
        assert_eq!(h.edited_ids(), ["a", "b"]);
        assert_eq!(
            h.versions("a"),
            [("one", Some(10)), ("two", Some(20)), ("three", None)]
        );
        // A missed edit leaves a gap, and both sides show.
        h.apply(edit("b", 30, "z", "w"));
        assert_eq!(
            h.versions("b"),
            [
                ("x", Some(15)),
                ("y", Some(30)),
                ("z", Some(30)),
                ("w", None)
            ]
        );
        assert!(h.versions("c").is_empty());
    }

    #[test]
    fn keyword_hits_are_kept() {
        let mut h = History::default();
        let hit = |id: &str, keyword: &str| ToUi::Keyword {
            hit: KeywordHit {
                channel_id: "1".into(),
                message_id: id.into(),
                keyword: keyword.into(),
            },
        };
        h.apply(hit("a", "rust"));
        h.apply(hit("b", "ferris"));
        assert_eq!(h.keyword_ids().collect::<Vec<_>>(), ["b", "a"]);
    }

    #[test]
    fn ages_read_naturally() {
        assert_eq!(ago(59_000, 0), "just now");
        assert_eq!(ago(5 * 60_000, 0), "5 min ago");
        assert_eq!(ago(3 * 3_600_000, 0), "3 h ago");
        assert_eq!(ago(2 * 86_400_000, 0), "2 d ago");
        // A clock that went backwards isn't a panic.
        assert_eq!(ago(0, 10_000), "just now");
    }
}
