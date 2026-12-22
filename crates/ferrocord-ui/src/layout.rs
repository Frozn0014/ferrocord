//! What the overlay draws in a window this time and where: which docked
//! buttons and marks are switched on and have room, and whether the member
//! list moves down. Shared by the Windows and Linux overlays, which only
//! differ in how they draw it.

use crate::dock::{
    Dock, MAX_HOLES, Place, Shift, above_right, after, edited_mark, inside_right, menu_row,
    place_left, shifted_strip,
};
use crate::gui::{Docked, Marks};

#[derive(Default)]
pub struct Layout {
    pub docks: Vec<Docked>,
    pub marks: Marks,
    /// The member list moved down to make room for the member counts.
    pub shift: Option<Shift>,
}

impl Layout {
    /// The window's layout now. `origin` is where its client area starts in
    /// the pixels `anchor` keeps what it found in (the screen's on Windows,
    /// the window's own on Linux).
    pub fn new(hwnd: isize, pixels_per_point: f32, origin: (i32, i32)) -> Layout {
        // Only what's switched on, by its plugin or its own switch.
        let features = crate::config::features();
        let mut docks = docked(hwnd, pixels_per_point, origin);
        docks.retain(|d| match d.dock {
            Dock::Menu => true,
            Dock::Messages => features.logged_messages(),
            Dock::Clear | Dock::MenuClear => features.kept_deleted(),
            Dock::Typing => features.typing_button,
            Dock::MemberStats => features.member_counts,
            Dock::Call => features.call_timer,
            Dock::Counter => features.character_counter,
            Dock::MenuEmoji => features.copy_emoji,
        });
        let mut marks = marks(hwnd, pixels_per_point, origin);
        if !features.edit_pencils() {
            marks.edited.clear();
        }
        if !features.keyword_logger {
            marks.keywords.clear();
        }
        if !features.mention_avatars {
            marks.mentions.clear();
        }
        let shift = features
            .member_counts
            .then(|| member_shift(hwnd, pixels_per_point, origin))
            .flatten();
        Layout {
            docks,
            marks,
            shift,
        }
    }

    /// Settles whether the member list was drawn moved. The counts only go
    /// where that made room for them.
    pub fn shifted(&mut self, drawn: bool) {
        if !drawn {
            self.shift = None;
            self.docks.retain(|d| d.dock != Dock::MemberStats);
        }
    }
}

/// Where the window's docked buttons go, in egui points, from what
/// `anchor` last found. A dock with no room is left out.
fn docked(hwnd: isize, pixels_per_point: f32, origin: (i32, i32)) -> Vec<Docked> {
    let found = crate::anchor::found(hwnd);
    if found.is_empty() {
        return Vec::new();
    }
    // Nothing goes over a menu or popup: what it would sit by is hidden.
    let covers: Vec<crate::dock::Rect> = crate::anchor::open_menus(hwnd)
        .iter()
        .map(|c| c.offset(-origin.0, -origin.1))
        .collect();
    let mut docks: Vec<Docked> = found
        .iter()
        .filter_map(|(&dock, found)| {
            let (size, gap) = dock.size_and_gap();
            let size = (size * pixels_per_point).round() as i32;
            let gap = (gap * pixels_per_point).round() as i32;
            let width = (dock.text_width() * pixels_per_point).round() as i32;
            let found = found.offset(-origin.0, -origin.1);
            let spot = match dock.place() {
                Place::Beside => place_left(&found, size, size, gap)?,
                Place::MenuRow => menu_row(&found, width, size, gap)?,
                Place::InsideRight => inside_right(&found, size, gap)?,
                Place::Shifted => shifted_strip(&found, size, gap)?,
                Place::After => after(&found, width, size, gap)?,
                Place::AboveRight => above_right(&found, width, size, gap)?,
            };
            // The emoji's menu is over the picker, which is a popup too.
            if dock != Dock::MenuEmoji && crate::anchor::covered(&covers, &spot) {
                return None;
            }
            let min = egui::pos2(spot.left as f32, spot.top as f32) / pixels_per_point;
            let max = egui::pos2(spot.right as f32, spot.bottom as f32) / pixels_per_point;
            Some(Docked {
                dock,
                rect: egui::Rect::from_min_max(min, max),
            })
        })
        .collect();
    // The same order every run, for egui.
    docks.sort_by_key(|d| Dock::ALL.iter().position(|&a| a == d.dock));
    docks
}

/// The member list moved down to make room for the member counts, in
/// client pixels, while the counts are known. A menu the app opened over
/// the list is left where it fell.
fn member_shift(hwnd: isize, pixels_per_point: f32, origin: (i32, i32)) -> Option<Shift> {
    let known = crate::link::with(|history, connected| connected && history.stats.is_some());
    if known != Some(true) {
        return None;
    }
    let found = crate::anchor::found(hwnd).remove(&Dock::MemberStats)?;
    let found = found.offset(-origin.0, -origin.1);
    let (height, inset) = Dock::MemberStats.size_and_gap();
    let by = (height * pixels_per_point).round() as i32;
    let inset = (inset * pixels_per_point).round() as i32;
    shifted_strip(&found, by, inset)?;
    let mut holes = [crate::dock::Rect::default(); MAX_HOLES];
    for (hole, menu) in holes.iter_mut().zip(crate::anchor::open_menus(hwnd)) {
        *hole = menu.offset(-origin.0, -origin.1);
    }
    Some(Shift {
        area: found.anchor,
        by,
        holes,
    })
}

/// The pencil by each edited message's "(edited)" label, in points.
const EDITED_MARK: f32 = 16.0;
const EDITED_GAP: f32 = 4.0;

/// What the overlay adds to the window's messages, in egui points, from what
/// `anchor` last saw.
fn marks(hwnd: isize, pixels_per_point: f32, origin: (i32, i32)) -> Marks {
    let seen = crate::anchor::seen(hwnd);
    if seen == Default::default() {
        return Marks::default();
    }
    let points = |r: crate::dock::Rect| {
        egui::Rect::from_min_max(
            egui::pos2((r.left - origin.0) as f32, (r.top - origin.1) as f32) / pixels_per_point,
            egui::pos2((r.right - origin.0) as f32, (r.bottom - origin.1) as f32)
                / pixels_per_point,
        )
    };
    let covers = crate::anchor::open_menus(hwnd);
    let shown = |r: &crate::dock::Rect| !crate::anchor::covered(&covers, r);
    let size = (EDITED_MARK * pixels_per_point).round() as i32;
    let gap = (EDITED_GAP * pixels_per_point).round() as i32;
    Marks {
        edited: seen
            .edited
            .iter()
            .filter(|(_, label)| shown(label))
            .filter_map(|(id, label)| {
                edited_mark(*label, size, gap, &seen.toolbars).map(|r| (id.clone(), points(r)))
            })
            .collect(),
        keywords: seen
            .keyword_messages
            .iter()
            .filter(|r| shown(r))
            .map(|r| points(*r))
            .collect(),
        typed: seen.typed,
        mentions: seen
            .mentions
            .iter()
            .filter(|(r, _)| shown(r))
            .map(|(r, image)| (points(*r), image.clone()))
            .collect(),
    }
}
