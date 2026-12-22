//! Themes: a palette of colour pairs, read from and written to `[ui.theme]`
//! in the proxy's `config.toml`, and the mapping the recolour pass
//! (`recolor`) applies to every pixel of every frame. No Windows calls, so
//! it's tested on any platform.
//!
//! A theme names the app's colours and what each should become:
//!
//! ```toml
//! [ui.theme]
//! enabled = true
//! reach = 0.1
//! colors = [
//!     { from = "#121214", to = "#1e1e2e" },
//!     { from = "#dbdee1", to = "#cdd6f4" },
//! ]
//! ```
//!
//! Recolouring by palette rather than shifting every hue keeps images and
//! everything else unlisted as they are. The catch is anti-aliasing: the
//! edges of text, icons and rounded corners are blends of two colours, so
//! moving only the listed colours would leave a fringe of the old ones. So
//! every pair of listed colours is also a line through colour space: a colour
//! on the line between two listed colours (a blend of them) moves to the same
//! blend of their targets. GPUI blends in the swap chain's non-sRGB values,
//! so those blends are straight lines in plain RGB. Colours near the listed
//! ones and their lines move with them, less the further away they are, out
//! to `reach`; beyond it nothing moves.
//!
//! The mapping is worked out per pixel on the GPU rather than baked into a
//! 3D lookup table: the UI's greys are a few levels apart and map to targets
//! further apart than that, which no interpolated table of a sensible size
//! can follow exactly.

// Only the Windows overlay uses this; the tests use it everywhere.
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

use std::collections::HashMap;
use std::ops::RangeInclusive;

pub type Rgb = [u8; 3];

/// One listed colour and what it becomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub from: Rgb,
    pub to: Rgb,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub enabled: bool,
    pub colors: Vec<Mapping>,
    /// How far from a listed colour (or a blend of two) a colour still moves
    /// with it, as a distance in the RGB cube with each channel from 0 to 1.
    pub reach: f32,
}

pub const DEFAULT_REACH: f32 = 0.1;
pub const REACH_RANGE: RangeInclusive<f32> = 0.02..=0.4;
/// The shader's work per pixel grows with the square of this (see
/// `MAX_LINES`).
pub const MAX_COLORS: usize = 16;

impl Default for Theme {
    fn default() -> Self {
        Theme {
            enabled: true,
            colors: Vec::new(),
            reach: DEFAULT_REACH,
        }
    }
}

impl Theme {
    /// Whether frames get recoloured at all.
    pub fn active(&self) -> bool {
        self.enabled && self.colors.iter().any(|m| m.from != m.to)
    }

    /// The theme in the config file `doc`, and what was wrong with it, if
    /// anything. Bad entries are skipped; the rest still apply.
    pub fn from_config(doc: &toml::Table) -> (Theme, Option<String>) {
        let mut theme = Theme::default();
        let mut problems = Vec::new();
        let Some(table) = doc
            .get("ui")
            .and_then(|ui| ui.get("theme"))
            .and_then(toml::Value::as_table)
        else {
            return (theme, None);
        };
        match table.get("enabled") {
            None => {}
            Some(toml::Value::Boolean(on)) => theme.enabled = *on,
            Some(_) => problems.push("enabled isn't true or false".to_owned()),
        }
        match table.get("reach") {
            None => {}
            Some(value) => match value
                .as_float()
                .or_else(|| value.as_integer().map(|i| i as f64))
            {
                Some(reach) if reach.is_finite() => {
                    theme.reach = (reach as f32).clamp(*REACH_RANGE.start(), *REACH_RANGE.end());
                }
                _ => problems.push("reach isn't a number".to_owned()),
            },
        }
        match table.get("colors") {
            None => {}
            Some(toml::Value::Array(colors)) => {
                for (i, entry) in colors.iter().enumerate() {
                    let pair = |key: &str| {
                        entry
                            .get(key)
                            .and_then(toml::Value::as_str)
                            .and_then(parse_hex)
                    };
                    match (pair("from"), pair("to")) {
                        (Some(from), Some(to)) => theme.colors.push(Mapping { from, to }),
                        _ => problems
                            .push(format!("colour {} needs from and to as \"#rrggbb\"", i + 1)),
                    }
                }
                if theme.colors.len() > MAX_COLORS {
                    theme.colors.truncate(MAX_COLORS);
                    problems.push(format!("only the first {MAX_COLORS} colours are used"));
                }
            }
            Some(_) => problems.push("colors isn't a list".to_owned()),
        }
        let problem =
            (!problems.is_empty()).then(|| format!("[ui.theme]: {}", problems.join("; ")));
        (theme, problem)
    }

    /// Writes the theme into the config file `doc`, keeping anything else
    /// under `[ui]` and `[ui.theme]`.
    pub fn write_config(&self, doc: &mut toml::Table) {
        let ui = crate::config::table(doc, "ui");
        let table = crate::config::table(ui, "theme");
        table.insert("enabled".into(), self.enabled.into());
        // Rounded so the file doesn't say 0.10000000149011612.
        let reach = (self.reach as f64 * 1000.0).round() / 1000.0;
        table.insert("reach".into(), reach.into());
        let colors = self
            .colors
            .iter()
            .map(|m| {
                let mut entry = toml::Table::new();
                entry.insert("from".into(), hex(m.from).into());
                entry.insert("to".into(), hex(m.to).into());
                toml::Value::Table(entry)
            })
            .collect::<Vec<_>>();
        table.insert("colors".into(), colors.into());
    }
}

/// `#rrggbb`, `rrggbb`, `#rgb` or `rgb`, in either case.
pub fn parse_hex(text: &str) -> Option<Rgb> {
    let digits = text.trim().strip_prefix('#').unwrap_or(text.trim());
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    match digits.len() {
        6 => Some([(value >> 16) as u8, (value >> 8) as u8, value as u8]),
        3 => {
            let [r, g, b] = [(value >> 8) & 0xf, (value >> 4) & 0xf, value & 0xf].map(|v| v as u8);
            Some([r * 17, g * 17, b * 17])
        }
        _ => None,
    }
}

pub fn hex(rgb: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

/// The most lines a theme can make: one per colour and one per pair.
pub const MAX_LINES: usize = MAX_COLORS * (MAX_COLORS + 1) / 2;

/// `float4`s per line in the packed buffer.
pub const LINE_SIZE: usize = 6;

/// The theme as the recolour shader's constant buffer: a header of the line
/// count (as `u32` bits) and `reach²`, then `MAX_LINES` lines of
/// `LINE_SIZE` `float4`s each, in the order of [`Line`]'s fields, with
/// `1 / length²` in the first one's fourth component. Unused lines are zero.
pub fn pack(theme: &Theme) -> Vec<[f32; 4]> {
    let field = Field::new(theme);
    let mut packed = vec![[0.0f32; 4]; 1 + MAX_LINES * LINE_SIZE];
    let count = field.lines.len().min(MAX_LINES);
    packed[0] = [f32::from_bits(count as u32), field.reach2, 0.0, 0.0];
    for (i, line) in field.lines.iter().take(count).enumerate() {
        let at = 1 + i * LINE_SIZE;
        let vectors = [
            line.start,
            line.along,
            line.shift,
            line.shift_change,
            line.inverse_delta,
            line.trust,
        ];
        for (k, v) in vectors.into_iter().enumerate() {
            packed[at + k] = [v[0], v[1], v[2], 0.0];
        }
        packed[at][3] = line.inverse_length2;
    }
    packed
}

/// A listed colour, or the line between two, with how far each end moves.
struct Line {
    start: [f32; 3],
    /// From `start` to the other end; zero for a single colour.
    along: [f32; 3],
    /// `1 / |along|²`, or 0 for a single colour.
    inverse_length2: f32,
    /// How far `start` moves, and how much more the other end moves.
    shift: [f32; 3],
    shift_change: [f32; 3],
    /// `1 / along` per channel, or 0 where the ends are the same.
    inverse_delta: [f32; 3],
    /// Per channel, how far to trust that channel's own blend over the
    /// position along the line (see `Field::map`): 1 where the ends differ
    /// a lot in that channel, down to 0 where they barely do.
    trust: [f32; 3],
}

/// Where the theme moves each colour. `map` is the recolour shader's
/// `recolor` (in `recolor.rs`) step for step, so the tests here check what
/// the GPU does; a change to one needs the same change to the other.
struct Field {
    lines: Vec<Line>,
    reach2: f32,
}

/// Keeps a colour sitting exactly on a line from dividing by zero; small
/// enough that it then takes that line's shift to well under one level.
pub const EPSILON: f32 = 1e-10;

/// How much the distance from a line counts while a colour stays inside the
/// box its two ends span (see `Field::map`).
pub const TUBE: f32 = 0.1;

/// A line passing within this distance (two levels) of a third listed colour
/// is left out (see `Field::new`).
const CROWDED: f32 = 2.0 / 255.0;

impl Field {
    fn new(theme: &Theme) -> Field {
        let unit = |rgb: Rgb| rgb.map(|v| v as f32 / 255.0);
        // A colour listed twice counts once, as first listed.
        let mut colors: Vec<([f32; 3], [f32; 3])> = Vec::new();
        for m in theme.colors.iter().take(MAX_COLORS) {
            let from = unit(m.from);
            if !colors.iter().any(|(c, _)| *c == from) {
                colors.push((from, sub(unit(m.to), from)));
            }
        }
        // A third listed colour lying on a line is, as far as the pixels can
        // tell, a blend of the line's ends, and the line would fight that
        // colour's own pull over the pixels around it, flipping between the
        // two from one level to the next. So the line is left out and its
        // two halves through the third colour cover it. Greys are the usual
        // case: each sits close to the line between a darker and a lighter
        // one.
        let crowded = |a: usize, b: usize| {
            let (start, end) = (colors[a].0, colors[b].0);
            let along = sub(end, start);
            let length2 = dot(along, along);
            colors.iter().enumerate().any(|(k, &(c, _))| {
                let t = dot(sub(c, start), along) / length2;
                let offset = sub(c, add(start, scale(along, t)));
                k != a && k != b && t > 0.0 && t < 1.0 && dot(offset, offset) < CROWDED * CROWDED
            })
        };
        let mut lines = Vec::new();
        for (i, &(start, shift)) in colors.iter().enumerate() {
            lines.push(Line {
                start,
                along: [0.0; 3],
                inverse_length2: 0.0,
                shift,
                shift_change: [0.0; 3],
                inverse_delta: [0.0; 3],
                trust: [0.0; 3],
            });
            for (j, &(end, end_shift)) in colors.iter().enumerate().skip(i + 1) {
                if crowded(i, j) {
                    continue;
                }
                let along = sub(end, start);
                let widest = along.iter().fold(0.0f32, |m, v| m.max(v.abs()));
                lines.push(Line {
                    start,
                    along,
                    inverse_length2: 1.0 / dot(along, along),
                    shift,
                    shift_change: sub(end_shift, shift),
                    inverse_delta: along
                        .map(|d| if d.abs() >= 1.0 / 255.0 { 1.0 / d } else { 0.0 }),
                    // Within a quarter of the widest channel's difference, a
                    // level of noise moves that channel's blend too far.
                    trust: along.map(|d| {
                        if d.abs() >= 1.0 / 255.0 {
                            (d.abs() / (0.25 * widest)).min(1.0)
                        } else {
                            0.0
                        }
                    }),
                });
            }
        }
        Field {
            lines,
            reach2: theme.reach * theme.reach,
        }
    }

    /// Where `c` (each channel 0 to 1) goes.
    ///
    /// Each line within reach pulls `c` by its shift at `c`, weighted by the
    /// inverse fourth power of the distance, so the nearest line all but
    /// decides it and one passing through `c` decides it outright. The pull
    /// fades out with the distance to the nearest line, to nothing at
    /// `reach`.
    ///
    /// Text is drawn with ClearType, which blends each channel by its own
    /// amount, so the edges of glyphs sit off the line between the text and
    /// background colours, inside the box the two span. Inside that box the
    /// distance from the line counts for only `TUBE` of itself, and the
    /// shift follows each channel's own blend: `to = a' + (b' - a') * blend`
    /// channel by channel, which is what the same coverage over the new
    /// colours gives. Where the two colours barely differ in a channel, its
    /// blend can't be read from the pixel, and the position along the line
    /// stands in.
    ///
    /// The GPU runs the shader's copy; this one is what the tests check.
    #[cfg(test)]
    fn map(&self, c: [f32; 3]) -> [f32; 3] {
        let mut total = [0.0f32; 3];
        let mut weights = 0.0f32;
        let mut nearest2 = f32::INFINITY;
        for line in &self.lines {
            let t = (dot(sub(c, line.start), line.along) * line.inverse_length2).clamp(0.0, 1.0);
            let off_line = sub(c, add(line.start, scale(line.along, t)));
            let low = [0, 1, 2].map(|i| line.start[i] + line.along[i].min(0.0));
            let high = [0, 1, 2].map(|i| line.start[i] + line.along[i].max(0.0));
            let off_box = [0, 1, 2].map(|i| c[i] - c[i].clamp(low[i], high[i]));
            let distance2 = dot(off_box, off_box).max(TUBE * TUBE * dot(off_line, off_line));
            nearest2 = nearest2.min(distance2);
            if distance2 < self.reach2 {
                let weight = 1.0 / ((distance2 + EPSILON) * (distance2 + EPSILON));
                let blend = [0, 1, 2].map(|i| {
                    let own = ((c[i] - line.start[i]) * line.inverse_delta[i]).clamp(0.0, 1.0);
                    t + (own - t) * line.trust[i]
                });
                let shift = [0, 1, 2].map(|i| line.shift[i] + line.shift_change[i] * blend[i]);
                total = add(total, scale(shift, weight));
                weights += weight;
            }
        }
        if nearest2 >= self.reach2 || weights == 0.0 {
            return c;
        }
        let fade = 1.0 - nearest2 / self.reach2;
        let fade = fade * fade;
        add(c, scale(total, fade / weights)).map(|v| v.clamp(0.0, 1.0))
    }
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Whether two colours are within two levels of each other in every channel:
/// close enough to count as one when listing a frame's colours. The UI's own
/// greys are further apart than that.
pub fn close(a: Rgb, b: Rgb) -> bool {
    (0..3).all(|i| a[i].abs_diff(b[i]) <= 2)
}

/// The colours covering most of a frame, most first, each with the share of
/// pixels it and the colours merged into it cover. A colour [`close`] to a
/// more common one is merged into it, so noise doesn't fill the list. At most
/// `max`, and none under `min_share`.
pub fn dominant(
    pixels: impl IntoIterator<Item = Rgb>,
    max: usize,
    min_share: f32,
) -> Vec<(Rgb, f32)> {
    let mut counts: HashMap<Rgb, u32> = HashMap::new();
    let mut total = 0u64;
    for pixel in pixels {
        *counts.entry(pixel).or_default() += 1;
        total += 1;
    }
    if total == 0 {
        return Vec::new();
    }
    let mut by_count: Vec<(Rgb, u32)> = counts.into_iter().collect();
    // Ties broken by colour, so the order doesn't depend on hashing.
    by_count.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut chosen: Vec<(Rgb, u64)> = Vec::new();
    for (color, count) in by_count {
        match chosen.iter_mut().find(|(c, _)| close(*c, color)) {
            Some((_, merged)) => *merged += count as u64,
            None => chosen.push((color, count as u64)),
        }
    }
    chosen.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    chosen
        .into_iter()
        .map(|(color, count)| (color, count as f32 / total as f32))
        .filter(|&(_, share)| share >= min_share)
        .take(max)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(rgb: Rgb) -> [f32; 3] {
        rgb.map(|v| v as f32 / 255.0)
    }

    fn lerp(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
        [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t)
    }

    /// The largest channel difference, in 8-bit levels.
    fn levels(a: [f32; 3], b: [f32; 3]) -> f32 {
        (0..3)
            .map(|i| (a[i] - b[i]).abs() * 255.0)
            .fold(0.0, f32::max)
    }

    /// Discord-like dark greys, text and an accent, moved to another dark
    /// theme; the accent stays.
    fn sample_theme() -> Theme {
        let pairs = [
            ("#121214", "#1e1e2e"),
            ("#18181b", "#181825"),
            ("#0b0b0d", "#11111b"),
            ("#dbdee1", "#cdd6f4"),
            ("#ffffff", "#ffffff"),
            ("#5865f2", "#5865f2"),
        ];
        Theme {
            colors: pairs
                .iter()
                .map(|(from, to)| Mapping {
                    from: parse_hex(from).unwrap(),
                    to: parse_hex(to).unwrap(),
                })
                .collect(),
            ..Theme::default()
        }
    }

    #[test]
    fn hex_round_trips_and_rejects_junk() {
        assert_eq!(parse_hex("#1E1e2e"), Some([0x1e, 0x1e, 0x2e]));
        assert_eq!(parse_hex("fff"), Some([255, 255, 255]));
        assert_eq!(parse_hex(" #0a0 "), Some([0, 0xaa, 0]));
        for bad in ["", "#", "#12345", "#1234567", "#gggggg", "+12345", "#-1234"] {
            assert_eq!(parse_hex(bad), None, "{bad:?}");
        }
        assert_eq!(hex([0x1e, 0x1e, 0x2e]), "#1e1e2e");
    }

    #[test]
    fn listed_colours_land_on_their_targets() {
        let theme = sample_theme();
        let field = Field::new(&theme);
        for m in &theme.colors {
            let got = field.map(unit(m.from));
            assert!(levels(got, unit(m.to)) < 0.5, "{m:?}: got {got:?}");
        }
    }

    #[test]
    fn blends_of_listed_colours_become_blends_of_targets() {
        // The accent on a panel, as at a button's anti-aliased corners.
        let theme = sample_theme();
        let field = Field::new(&theme);
        let (panel, accent) = (theme.colors[1], theme.colors[5]);
        for t in [0.05, 0.25, 0.5, 0.75, 0.95] {
            let blend = lerp(unit(panel.from), unit(accent.from), t);
            let want = lerp(unit(panel.to), unit(accent.to), t);
            let got = field.map(blend);
            assert!(levels(got, want) < 0.5, "t={t}: got {got:?}, want {want:?}");
        }
    }

    #[test]
    fn a_colour_on_a_line_splits_it_and_the_blend_stays_smooth() {
        // #18181b lies within a level of the line from #121214 to #dbdee1,
        // so text on #121214 blends through it. Walking that line a level at
        // a time, the result never jumps.
        let theme = sample_theme();
        let field = Field::new(&theme);
        let (bg, text) = (unit(theme.colors[0].from), unit(theme.colors[3].from));
        let mut last = field.map(bg);
        for step in 1..=255 {
            let next = field.map(lerp(bg, text, step as f32 / 255.0));
            let jump = levels(next, last);
            assert!(jump < 3.0, "step {step}: jumped {jump} levels");
            last = next;
        }
        assert!(levels(last, unit(theme.colors[3].to)) < 0.5);
        // Halfway it follows the line from #18181b instead.
        let panel = theme.colors[1];
        let c = lerp(bg, text, 0.5);
        let along = sub(text, unit(panel.from));
        let t = dot(sub(c, unit(panel.from)), along) / dot(along, along);
        let want = add(
            c,
            lerp(
                sub(unit(panel.to), unit(panel.from)),
                sub(unit(theme.colors[3].to), text),
                t,
            ),
        );
        let half = field.map(c);
        assert!(levels(half, want) < 1.0, "{half:?} vs {want:?}");
    }
    #[test]
    fn colours_far_from_the_listed_ones_barely_move() {
        // The listed greys move by up to 26 levels. Saturated colours stay
        // put, or nearly: those inside the box from the darkest listed grey
        // to white follow each channel's blend a little (see `Field::map`).
        let field = Field::new(&sample_theme());
        for (c, most) in [
            ([255, 0, 0], 0.0),
            ([0, 200, 80], 0.5),
            ([250, 180, 20], 4.0),
            ([200, 0, 255], 0.5),
        ] {
            let c = unit(c);
            let moved = levels(field.map(c), c);
            assert!(moved <= most, "{c:?} moved {moved} levels");
        }
    }

    #[test]
    fn nearby_colours_move_less_with_distance() {
        let theme = Theme {
            colors: vec![Mapping {
                from: [100, 100, 100],
                to: [100, 100, 160],
            }],
            reach: 0.2,
            ..Theme::default()
        };
        let field = Field::new(&theme);
        let blue_shift = |grey: u8| {
            let c = unit([grey, grey, grey]);
            (field.map(c)[2] - c[2]) * 255.0
        };
        let (at, near, far, out) = (
            blue_shift(100),
            blue_shift(110),
            blue_shift(125),
            blue_shift(140),
        );
        assert!((at - 60.0).abs() < 0.5, "{at}");
        assert!(at > near && near > far && far > 0.0, "{at} {near} {far}");
        assert_eq!(out, 0.0);
    }

    #[test]
    fn identity_theme_changes_nothing() {
        let mut theme = sample_theme();
        for m in &mut theme.colors {
            m.to = m.from;
        }
        assert!(!theme.active());
        let field = Field::new(&theme);
        for c in [[0, 0, 0], [18, 18, 20], [100, 120, 140], [255, 255, 255]] {
            let c = unit(c);
            assert!(levels(field.map(c), c) < 0.01);
        }
    }

    /// The shader's `recolor`, reading the packed buffer as HLSL indexes it.
    fn shade(packed: &[[f32; 4]], c: [f32; 3]) -> [f32; 3] {
        let count = packed[0][0].to_bits() as usize;
        let reach2 = packed[0][1];
        let xyz = |v: [f32; 4]| [v[0], v[1], v[2]];
        let (mut total, mut weights, mut nearest2) = ([0.0f32; 3], 0.0f32, f32::INFINITY);
        for i in 0..count {
            let at = 1 + i * LINE_SIZE;
            let (start, along) = (xyz(packed[at]), xyz(packed[at + 1]));
            let (shift, change) = (xyz(packed[at + 2]), xyz(packed[at + 3]));
            let (inverse_delta, trust) = (xyz(packed[at + 4]), xyz(packed[at + 5]));
            let t = (dot(sub(c, start), along) * packed[at][3]).clamp(0.0, 1.0);
            let off_line = sub(c, add(start, scale(along, t)));
            let low = [0, 1, 2].map(|k| start[k] + along[k].min(0.0));
            let high = [0, 1, 2].map(|k| start[k] + along[k].max(0.0));
            let off_box = [0, 1, 2].map(|k| c[k] - c[k].clamp(low[k], high[k]));
            let d2 = dot(off_box, off_box).max(TUBE * TUBE * dot(off_line, off_line));
            nearest2 = nearest2.min(d2);
            if d2 < reach2 {
                let w = 1.0 / ((d2 + EPSILON) * (d2 + EPSILON));
                let s = [0, 1, 2].map(|k| {
                    let own = ((c[k] - start[k]) * inverse_delta[k]).clamp(0.0, 1.0);
                    shift[k] + change[k] * (t + (own - t) * trust[k])
                });
                total = add(total, scale(s, w));
                weights += w;
            }
        }
        if nearest2 >= reach2 || weights == 0.0 {
            return c;
        }
        let fade = (1.0 - nearest2 / reach2) * (1.0 - nearest2 / reach2);
        add(c, scale(total, fade / weights)).map(|v| v.clamp(0.0, 1.0))
    }

    #[test]
    fn cleartype_edges_follow_each_channel() {
        // A glyph edge of light text on a dark panel, with each channel
        // covered by its own amount, as ClearType draws it, under a theme
        // that swaps light and dark. It lands most of the way on the same
        // coverage over the new colours.
        let pair = |from: &str, to: &str| Mapping {
            from: parse_hex(from).unwrap(),
            to: parse_hex(to).unwrap(),
        };
        let (panel, accent) = (pair("#202024", "#eff1f5"), pair("#dbdee1", "#4c4f69"));
        let theme = Theme {
            colors: vec![panel, accent],
            ..Theme::default()
        };
        let field = Field::new(&theme);
        let coverage = [0.3, 0.5, 0.7];
        let mix = |a: Rgb, b: Rgb| {
            let (a, b) = (unit(a), unit(b));
            [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * coverage[i])
        };
        let c = mix(panel.from, accent.from);
        let want = mix(panel.to, accent.to);
        let got = field.map(c);
        let (before, after) = (levels(c, want), levels(got, want));
        assert!(before > 5.0, "the test colour should need moving");
        assert!(
            after < 0.15 * before,
            "still {after} levels off, was {before}"
        );
    }

    #[test]
    fn packed_buffer_holds_the_same_mapping() {
        let theme = sample_theme();
        let field = Field::new(&theme);
        let packed = pack(&theme);
        assert_eq!(packed.len(), 1 + MAX_LINES * LINE_SIZE);
        assert_eq!(packed[0][0].to_bits() as usize, field.lines.len());
        for c in [
            [18, 18, 20],
            [30, 31, 33],
            [120, 122, 125],
            [88, 101, 242],
            [255, 0, 0],
        ] {
            let c = unit(c);
            assert_eq!(shade(&packed, c), field.map(c), "{c:?}");
        }
        // The most colours there can be still fit.
        let full = Theme {
            colors: (0..MAX_COLORS as u8 + 4)
                .map(|i| Mapping {
                    from: [i * 13, 255 - i * 7, i * 3],
                    to: [i, i, i],
                })
                .collect(),
            ..Theme::default()
        };
        let packed = pack(&full);
        assert!(packed[0][0].to_bits() as usize <= MAX_LINES);
        assert_eq!(packed.len(), 1 + MAX_LINES * LINE_SIZE);
    }

    #[test]
    fn config_round_trips_and_keeps_other_settings() {
        let mut doc: toml::Table = toml::from_str(
            "[plugins]\nNoTrack = false\n[ui]\nenabled = true\n[ui.theme]\nnote = \"mine\"\n",
        )
        .unwrap();
        let mut theme = sample_theme();
        theme.reach = 0.15;
        theme.enabled = false;
        theme.write_config(&mut doc);
        let text = toml::to_string(&doc).unwrap();
        let doc: toml::Table = toml::from_str(&text).unwrap();
        let (read, problem) = Theme::from_config(&doc);
        assert_eq!(problem, None);
        assert_eq!(read, theme);
        assert_eq!(doc["plugins"]["NoTrack"].as_bool(), Some(false));
        assert_eq!(doc["ui"]["enabled"].as_bool(), Some(true));
        assert_eq!(doc["ui"]["theme"]["note"].as_str(), Some("mine"));
    }

    #[test]
    fn bad_entries_are_reported_and_skipped() {
        let doc: toml::Table = toml::from_str(
            "[ui.theme]\nreach = 5\ncolors = [{ from = \"#000000\", to = \"#111111\" }, { from = \"nope\", to = \"#fff\" }, 3]\n",
        )
        .unwrap();
        let (theme, problem) = Theme::from_config(&doc);
        assert_eq!(theme.colors.len(), 1);
        assert_eq!(theme.reach, *REACH_RANGE.end());
        let problem = problem.unwrap();
        assert!(
            problem.contains("colour 2") && problem.contains("colour 3"),
            "{problem}"
        );
        // No [ui.theme] at all: the default, inactive.
        let (theme, problem) = Theme::from_config(&toml::Table::new());
        assert!(problem.is_none() && !theme.active());
    }

    #[test]
    fn dominant_merges_near_colours_and_orders_by_share() {
        let mut pixels = vec![[18, 18, 20]; 600];
        pixels.extend(vec![[20, 19, 22]; 100]); // merged into the first
        pixels.extend(vec![[219, 222, 225]; 200]);
        pixels.extend(vec![[88, 101, 242]; 95]);
        pixels.extend(vec![[255, 0, 0]; 5]); // under the minimum share
        let found = dominant(pixels, 10, 0.01);
        let colors: Vec<Rgb> = found.iter().map(|(c, _)| *c).collect();
        assert_eq!(colors, [[18, 18, 20], [219, 222, 225], [88, 101, 242]]);
        assert!((found[0].1 - 0.7).abs() < 1e-6);
        assert_eq!(dominant(Vec::new(), 10, 0.0), []);
    }
}
