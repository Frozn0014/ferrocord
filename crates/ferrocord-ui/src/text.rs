//! What the call timer and the character counter say. Plain text with no
//! Windows calls, so it's tested on any platform.

// Only Windows code uses this; the tests use it everywhere.
#![cfg_attr(not(windows), allow(dead_code))]

/// How long a call has gone on: `01:02:03`, or `1h 2m 3s` for `human`.
pub fn call_time(seconds: u64, human: bool) -> String {
    let (d, h) = (seconds / 86_400, seconds / 3600 % 24);
    let (m, s) = (seconds / 60 % 60, seconds % 60);
    if human {
        let parts = [(d, "d"), (h, "h"), (m, "m"), (s, "s")];
        let text: Vec<String> = parts
            .iter()
            .skip_while(|(n, unit)| *n == 0 && *unit != "s")
            .map(|(n, unit)| format!("{n}{unit}"))
            .collect();
        text.join(" ")
    } else if d > 0 {
        format!("{d}:{h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

/// Characters typed as UTF-16, which Windows sends one unit at a time: an
/// emoji comes in two halves.
#[derive(Default)]
pub struct Units(Option<u16>);

impl Units {
    /// The character `unit` completes, if it does. A half without its other
    /// half is dropped.
    pub fn push(&mut self, unit: u16) -> Option<char> {
        let units = self.0.take().into_iter().chain([unit]);
        match char::decode_utf16(units).last()? {
            Ok(c) => Some(c),
            Err(half) => {
                let half = half.unpaired_surrogate();
                self.0 = (0xd800..0xdc00).contains(&half).then_some(half);
                None
            }
        }
    }
}

/// The most characters a message may have.
pub fn message_limit(nitro: bool) -> usize {
    if nitro { 4000 } else { 2000 }
}

/// The character count: `12/2000`, or `3/12/2000` with 3 selected. `None`
/// for an empty message box.
pub fn character_count(selected: usize, count: usize, limit: usize) -> Option<String> {
    match (selected, count) {
        (_, 0) => None,
        (0, _) => Some(format!("{count}/{limit}")),
        _ => Some(format!("{selected}/{count}/{limit}")),
    }
}

/// How full the message is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fill {
    Fine,
    Half,
    High,
    Full,
}

pub fn fill(count: usize, limit: usize) -> Fill {
    match count * 100 / limit.max(1) {
        0..50 => Fill::Fine,
        50..75 => Fill::Half,
        75..90 => Fill::High,
        _ => Fill::Full,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emojis_are_put_together_from_halves() {
        let typed = |units: &[u16]| {
            let mut typing = Units::default();
            units
                .iter()
                .filter_map(|&u| typing.push(u))
                .collect::<String>()
        };
        let text = "a🦀é";
        assert_eq!(typed(&text.encode_utf16().collect::<Vec<_>>()), text);
        // Halves on their own: the first, the first twice, the second.
        assert_eq!(typed(&[0xd83e, 0x61]), "a");
        assert_eq!(typed(&[0xd83e, 0xd83e, 0xdd80]), "🦀");
        assert_eq!(typed(&[0xdd80, 0x61]), "a");
    }

    #[test]
    fn call_times_read_both_ways() {
        assert_eq!(call_time(3723, false), "01:02:03");
        assert_eq!(call_time(3723, true), "1h 2m 3s");
        assert_eq!(call_time(0, false), "00:00:00");
        assert_eq!(call_time(0, true), "0s");
        assert_eq!(call_time(3600, true), "1h 0m 0s");
        assert_eq!(call_time(90_061, false), "1:01:01:01");
    }

    #[test]
    fn counts_show_only_with_text() {
        assert_eq!(character_count(0, 0, 2000), None);
        assert_eq!(character_count(0, 12, 2000).as_deref(), Some("12/2000"));
        assert_eq!(character_count(3, 12, 4000).as_deref(), Some("3/12/4000"));
        assert_eq!(fill(999, message_limit(false)), Fill::Fine);
        assert_eq!(fill(1000, 2000), Fill::Half);
        assert_eq!(fill(1500, 2000), Fill::High);
        assert_eq!(fill(2500, 2000), Fill::Full);
    }
}
