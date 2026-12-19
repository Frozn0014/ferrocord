//! The deleted and edited messages the proxy sent over the link, and the
//! channel you're on, as the panel shows them. No Windows calls, so it's
//! tested on any platform.

// Only the Windows panel uses this; the tests use it everywhere.
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::VecDeque;

use ferrocord_core::link::{Channel, Logged, ToUi};

/// Keep at most this many, like the proxy.
const CAP: usize = 1000;

#[derive(Default)]
pub struct History {
    /// Oldest first.
    entries: VecDeque<Logged>,
    /// The channel you're on, as the proxy last saw it.
    pub channel: Option<Channel>,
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
        }
    }

    pub fn apply(&mut self, message: ToUi) {
        match message {
            ToUi::Hello { .. } => {}
            ToUi::Backlog { entries, channel } => {
                self.entries = entries.into();
                self.channel = channel;
                self.trim();
            }
            ToUi::Logged { entry } => {
                self.entries.push_back(entry);
                self.trim();
            }
            ToUi::Channel { channel } => self.channel = channel,
        }
    }

    fn trim(&mut self) {
        while self.entries.len() > CAP {
            self.entries.pop_front();
        }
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
    use ferrocord_core::link::Change;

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
        });
        assert_eq!(ids(h.select(&Filter::All)), ["x"]);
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
