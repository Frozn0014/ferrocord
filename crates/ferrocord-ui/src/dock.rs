//! Where the overlay's docked buttons go, next to the app's own controls.
//! Plain geometry with no Windows calls, so it's tested on any platform;
//! `anchor` finds the controls through UI Automation and `gui` draws the
//! buttons where [`place_left`] puts them.

// Only the overlay uses this; the tests use it everywhere.
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

/// A rectangle in pixels, right and bottom exclusive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn new(left: i32, top: i32, width: i32, height: i32) -> Self {
        Rect {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    /// Whether the two share any pixel.
    pub fn overlaps(&self, other: &Rect) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }

    /// Moved by `dx`, `dy`.
    pub fn offset(&self, dx: i32, dy: i32) -> Rect {
        Rect {
            left: self.left + dx,
            top: self.top + dy,
            right: self.right + dx,
            bottom: self.bottom + dy,
        }
    }

    /// Too small to be something on screen. Screen-reader-only text in
    /// Phoenix's tree is one pixel square.
    pub fn is_tiny(&self) -> bool {
        self.width() <= 1 || self.height() <= 1
    }

    /// The smallest rectangle holding both.
    pub fn union(&self, other: &Rect) -> Rect {
        Rect {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    /// The part inside both, if any.
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let r = Rect {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        (r.left < r.right && r.top < r.bottom).then_some(r)
    }

    /// What's left of this one with `cut` taken out, as up to four
    /// rectangles: the bands above and below `cut`, and the parts left and
    /// right of it between them.
    pub fn subtract(&self, cut: &Rect) -> Vec<Rect> {
        let Some(cut) = self.intersect(cut) else {
            return vec![*self];
        };
        let bands = [
            Rect {
                bottom: cut.top,
                ..*self
            },
            Rect {
                top: cut.bottom,
                ..*self
            },
            Rect {
                top: cut.top,
                bottom: cut.bottom,
                right: cut.left,
                ..*self
            },
            Rect {
                top: cut.top,
                bottom: cut.bottom,
                left: cut.right,
                ..*self
            },
        ];
        bands
            .into_iter()
            .filter(|r| r.left < r.right && r.top < r.bottom)
            .collect()
    }
}

/// The overlay's docked buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dock {
    /// Opens Ferrocord's menu (plugins and theme). Sits in the window's
    /// title bar, left of the Inbox and Help buttons.
    Menu,
    /// Opens the deleted and edited messages for the open channel. Sits in
    /// the channel header, left of its row of buttons.
    Messages,
    /// Takes the deleted messages kept on screen away. Sits left of the
    /// toolbar (Reply, Forward, More) of the message under the pointer, and
    /// only while there are any.
    Clear,
    /// The same, as a "Clear history" row joined to the menu you get by
    /// right-clicking a deleted message kept on screen: below it, or above
    /// it when there's no room below.
    MenuClear,
    /// Shows whether SilentTyping hides that you're typing, and switches
    /// it. Sits inside the right end of the message box, by the app's own
    /// buttons (gift, GIF, emoji).
    Typing,
    /// How many of the server's members are online, in all, and in voice.
    /// Not a button: a row across the top of the member list, which is
    /// drawn again lower down to make room for it (see [`Shift`]).
    MemberStats,
    /// How long you've been in your call. Not a button: text by the call's
    /// status ("Voice Connected") above the user panel.
    Call,
    /// How many characters the message box holds. Not a button: text above
    /// its right end.
    Counter,
    /// "Copy Emoji Markdown", joined to the menu you get by right-clicking an
    /// emoji in the emoji picker, like [`Dock::MenuClear`].
    MenuEmoji,
}

/// How a dock is put next to its anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Left of the anchor's row of controls: [`place_left`].
    Beside,
    /// Joined to a menu: [`menu_row`].
    MenuRow,
    /// Inside the anchor's right end: [`inside_right`].
    InsideRight,
    /// Across the anchor's top, which moves down: [`shifted_strip`].
    Shifted,
    /// Right of the anchor: [`after`].
    After,
    /// Above the anchor's right end: [`above_right`].
    AboveRight,
}

/// What the overlay recolours a message's text to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Red: a deleted message kept on screen.
    Deleted,
    /// Gold: a message with one of your keywords.
    Keyword,
}

impl Tone {
    /// The colour text turns: Discord's own red for danger, and the gold it
    /// marks mentions of you with.
    pub fn color(self) -> [f32; 3] {
        let [r, g, b] = match self {
            Tone::Deleted => [0xf2, 0x3f, 0x43],
            Tone::Keyword => [0xf0, 0xb2, 0x32],
        };
        [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0]
    }
}

/// Discord's dark theme: message text and the chat's background. Darker
/// backgrounds (a hovered message, code blocks) count as background too.
pub const MESSAGE_TEXT: [u8; 3] = [0xdb, 0xde, 0xe1];
pub const MESSAGE_BACKGROUND: [u8; 3] = [0x31, 0x33, 0x38];

/// How `anchor` finds a dock's control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Locate {
    /// The control with this UI Automation `AutomationId`. Phoenix sets
    /// these itself and doesn't translate them, unlike names.
    Id(&'static str),
    /// The row of buttons at the right end of the title bar, which have no
    /// `AutomationId`: see [`title_bar`].
    TitleBar,
    /// The toolbar that shows over the message under the pointer.
    MessageActions,
    /// The menu a right-click on a message opens.
    ContextMenu,
    /// The member list, which has no `AutomationId`.
    MemberList,
}

impl Dock {
    pub const ALL: [Dock; 9] = [
        Dock::Menu,
        Dock::Messages,
        Dock::Clear,
        Dock::MenuClear,
        Dock::Typing,
        Dock::MemberStats,
        Dock::Call,
        Dock::Counter,
        Dock::MenuEmoji,
    ];

    pub fn place(self) -> Place {
        match self {
            Dock::MenuClear | Dock::MenuEmoji => Place::MenuRow,
            Dock::Typing => Place::InsideRight,
            Dock::MemberStats => Place::Shifted,
            Dock::Call => Place::After,
            Dock::Counter => Place::AboveRight,
            Dock::Menu | Dock::Messages | Dock::Clear => Place::Beside,
        }
    }

    pub fn locate(self) -> Locate {
        match self {
            Dock::Menu => Locate::TitleBar,
            // "Pinned Messages", in the channel header of text channels,
            // threads and DMs.
            Dock::Messages => Locate::Id("tb-pins"),
            Dock::Clear => Locate::MessageActions,
            Dock::MenuClear | Dock::MenuEmoji => Locate::ContextMenu,
            // The message box.
            Dock::Typing | Dock::Counter => Locate::Id("chat-composer"),
            Dock::MemberStats => Locate::MemberList,
            // "Voice Connected" and such.
            Dock::Call => Locate::Id("rtc-status"),
        }
    }

    /// The button's side and its gap from the app's controls, in points,
    /// matching the controls it sits beside: the title bar's are 24 square
    /// and 12 apart, the channel header's 32 square and 8 apart. The message
    /// toolbar is 34 tall; the button is a square as tall, just left of it.
    /// For the menu row it's the row's height: one 36-point item with the
    /// menu's 8 points of padding around it.
    /// In the message box it matches the 32-point buttons there. The member
    /// counts take a 34-point strip, centred, at least 16 in from each side.
    pub fn size_and_gap(self) -> (f32, f32) {
        match self {
            Dock::Menu => (24.0, 12.0),
            Dock::Messages => (32.0, 8.0),
            Dock::Clear => (34.0, 4.0),
            Dock::MenuClear | Dock::MenuEmoji => (52.0, 4.0),
            Dock::Typing => (32.0, 4.0),
            Dock::MemberStats => (34.0, 16.0),
            Dock::Call => (18.0, 6.0),
            Dock::Counter => (18.0, 4.0),
        }
    }

    /// How wide a dock that's text is, in points.
    pub fn text_width(self) -> f32 {
        match self {
            Dock::Call => 84.0,
            // Discord's emoji menu is narrower than the row's label.
            Dock::MenuEmoji => 176.0,
            _ => 120.0,
        }
    }
}

/// Where [`Dock::MenuClear`] and [`Dock::MenuEmoji`] go: as wide as the menu
/// (the anchor) but at least `min_width`, `gap` below it, or above it if that leaves `bounds` (Discord fits its menus to
/// the window, so there's often no room below). `None` if neither fits.
pub fn menu_row(found: &Found, min_width: i32, height: i32, gap: i32) -> Option<Rect> {
    let Found { anchor, bounds, .. } = found;
    if anchor.is_tiny() {
        return None;
    }
    let width = anchor.width().max(min_width);
    // A row wider than the menu moves left where it would leave the window.
    let left = anchor.left.min(bounds.right - width).max(bounds.left);
    let below = Rect::new(left, anchor.bottom + gap, width, height);
    let above = Rect::new(left, anchor.top - gap - height, width, height);
    [below, above]
        .into_iter()
        .find(|r| r.top >= bounds.top && r.bottom <= bounds.bottom)
}

/// Where [`Dock::Typing`] goes: a `size` square inside the anchor's right
/// end, `gap` from its edge and vertically centred. In a box of several lines
/// that would cover text, so there it goes under the button right of the
/// anchor. `None` if the anchor is too small to hold it.
pub fn inside_right(found: &Found, size: i32, gap: i32) -> Option<Rect> {
    let anchor = found.anchor;
    if anchor.width() < 4 * size || anchor.height() < size {
        return None;
    }
    let beside = found
        .obstacles
        .iter()
        .filter(|o| !o.is_tiny() && o.left >= anchor.right - gap)
        .filter(|o| o.top >= anchor.top && o.bottom <= anchor.bottom)
        .min_by_key(|o| o.left);
    if let Some(button) = beside
        && button.bottom + size <= anchor.bottom
    {
        let left = button.left + (button.width() - size) / 2;
        return Some(Rect::new(left, button.bottom, size, size));
    }
    Some(Rect::new(
        anchor.right - gap - size,
        anchor.top + (anchor.height() - size) / 2,
        size,
        size,
    ))
}

/// Where [`Dock::Call`] goes: right of the anchor on its line; in the
/// anchor's own right end if a button is there, since the anchor is wider
/// than its text; or above its parent if that has no room either. `None` for
/// a hidden anchor.
pub fn after(found: &Found, width: i32, height: i32, gap: i32) -> Option<Rect> {
    let Found {
        anchor,
        obstacles,
        bounds,
    } = found;
    if anchor.is_tiny() {
        return None;
    }
    let top = anchor.top + (anchor.height() - height) / 2;
    let spot = Rect::new(anchor.right + gap, top, width, height);
    let in_the_way = obstacles
        .iter()
        .filter(|o| !o.is_tiny() && o.overlaps(&spot))
        .map(|o| o.left)
        .min();
    let end = in_the_way.map_or(bounds.right, |left| left - gap);
    let left = spot.left.min(end - width);
    let covered = anchor.right - left;
    Some(if covered <= anchor.width() / 4 {
        Rect::new(left, top, width, height)
    } else {
        Rect::new(bounds.left, bounds.top - gap - height, width, height)
    })
}

/// Where [`Dock::Counter`] goes: in the strip above the anchor, at its
/// parent's right end, or inside the anchor left of [`Dock::Typing`] if
/// something's there. `None` if neither has room.
pub fn above_right(found: &Found, width: i32, height: i32, gap: i32) -> Option<Rect> {
    let Found {
        anchor,
        obstacles,
        bounds,
    } = found;
    if anchor.is_tiny() {
        return None;
    }
    let above = Rect::new(
        bounds.right - 4 * gap - width,
        anchor.top - gap - height,
        width,
        height,
    );
    // What the anchor lies on, like the message list on Linux, isn't in the way.
    let in_the_way = |o: &Rect| !o.is_tiny() && o.overlaps(&above) && !o.overlaps(anchor);
    if above.top >= bounds.top && !obstacles.iter().any(in_the_way) {
        return Some(above);
    }
    (anchor.width() > 4 * width).then(|| {
        Rect::new(
            anchor.right - 2 * gap - 2 * height - width,
            anchor.top + (anchor.height() - height) / 2,
            width,
            height,
        )
    })
}

/// Where the pencil for an edited message goes: a `size` square `gap` right
/// of its "(edited)" `label`, vertically centred on it. `None` if that
/// covers one of the `toolbars` over messages.
pub fn edited_mark(label: Rect, size: i32, gap: i32, toolbars: &[Rect]) -> Option<Rect> {
    let spot = Rect::new(
        label.right + gap,
        label.top + (label.height() - size) / 2,
        size,
        size,
    );
    (!toolbars.iter().any(|t| t.overlaps(&spot))).then_some(spot)
}

/// The `AutomationId` of the pane holding the whole app, title bar included.
pub const WORKSPACE_ID: &str = "workspace";

/// How far below the workspace's top the title bar's buttons may reach.
const TITLE_BAR_DEPTH: i32 = 48;

/// Finds the title bar's right-hand buttons (Inbox and Help) among the
/// workspace's children, given as their bounds and whether each is a button.
/// The anchor is the rightmost button near the workspace's top, so
/// [`place_left`] walks left along its row from there. The bounds are the
/// strip of title bar it sits in, reaching as far below the buttons as they
/// are below the top, so the button stays out of what's under the title bar.
pub fn title_bar(workspace: Rect, children: &[(Rect, bool)]) -> Option<Found> {
    let anchor = children
        .iter()
        .filter(|(r, button)| {
            *button
                && !r.is_tiny()
                && r.top >= workspace.top
                && r.bottom <= workspace.top + TITLE_BAR_DEPTH
        })
        .map(|(r, _)| *r)
        .max_by_key(|r| r.right)?;
    let bounds = Rect {
        left: workspace.left,
        top: workspace.top,
        right: workspace.right,
        bottom: anchor.bottom + (anchor.top - workspace.top),
    };
    let obstacles = children
        .iter()
        .map(|(r, _)| *r)
        .filter(|r| r.overlaps(&bounds))
        .collect();
    Some(Found {
        anchor,
        obstacles,
        bounds,
    })
}

/// Where [`Dock::Clear`] docks: the toolbar of the message under the
/// `cursor`, given each toolbar with its message's bounds. Phoenix may keep
/// a toolbar for a message the pointer has left, so the message decides. The
/// button may sit anywhere left of the toolbar on its row, inside the
/// message `list` when it's known.
pub fn message_actions(
    toolbars: &[(Rect, Rect)],
    list: Option<Rect>,
    cursor: (i32, i32),
) -> Option<Found> {
    let (x, y) = cursor;
    let (toolbar, message) = toolbars.iter().find(|(toolbar, message)| {
        !toolbar.is_tiny()
            && message.left <= x
            && x < message.right
            && message.top.min(toolbar.top) <= y
            && y < message.bottom
    })?;
    let left = list.map_or(message.left, |l| l.left);
    Some(Found {
        anchor: *toolbar,
        obstacles: Vec::new(),
        bounds: Rect {
            left,
            top: toolbar.top,
            right: toolbar.right,
            bottom: toolbar.bottom,
        },
    })
}

/// The parts of the deleted messages' text areas (`contents`) to draw in
/// red: inside the message `list` when it's known, which keeps out what's
/// scrolled under the channel header, and never under a message's toolbar.
pub fn ghost_areas(contents: &[Rect], list: Option<Rect>, toolbars: &[Rect]) -> Vec<Rect> {
    let mut areas: Vec<Rect> = contents
        .iter()
        .filter(|r| !r.is_tiny())
        .filter_map(|r| match list {
            Some(list) => r.intersect(&list),
            None => Some(*r),
        })
        .collect();
    for toolbar in toolbars.iter().filter(|t| !t.is_tiny()) {
        areas = areas.iter().flat_map(|a| a.subtract(toolbar)).collect();
    }
    areas
}

/// The most menus left in place at once: a menu and its submenus.
pub const MAX_HOLES: usize = 4;

/// A part of the app drawn again `by` pixels lower (`shift`), opening a gap
/// at its top for the overlay: the member list, moved down to make room
/// for the member counts. The part's bottom `by` pixels are pushed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shift {
    /// Where the app drew the part, in client pixels.
    pub area: Rect,
    pub by: i32,
    /// Menus the app opened over the part, in client pixels: left where the
    /// app drew them, so they show and take input as the app placed them.
    /// Unused ones are empty.
    pub holes: [Rect; MAX_HOLES],
}

impl Shift {
    /// Where the app drew what's shown at `x`, `y` (client pixels), for
    /// the app's pointer input: moved up inside the part, kept below its
    /// top (the gap is the overlay's, but a drag can cross it). `None`
    /// outside the part or in its hole, where nothing moved.
    pub fn app_point(self, x: i32, y: i32) -> Option<(i32, i32)> {
        let inside = |r: &Rect| r.left <= x && x < r.right && r.top <= y && y < r.bottom;
        (inside(&self.area) && !self.holes.iter().any(inside))
            .then(|| (x, (y - self.by).max(self.area.top)))
    }
}

/// Where [`Dock::MemberStats`] goes when the member list is moved down to
/// make room: the gap, a `height` strip across the list's whole top, so the
/// overlay has the pointer there; its text goes `inset` in. `None` for a
/// list too small to give up the room, or to hold the text.
pub fn shifted_strip(found: &Found, height: i32, inset: i32) -> Option<Rect> {
    let anchor = found.anchor;
    (anchor.width() > 4 * inset && anchor.height() > 4 * height).then(|| Rect {
        bottom: anchor.top + height,
        ..anchor
    })
}

/// One dock's control as UI Automation last saw it, in screen pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub anchor: Rect,
    /// The control's siblings: what the button must not cover.
    pub obstacles: Vec<Rect>,
    /// The parent's bounds, which the button stays inside.
    pub bounds: Rect,
}

impl Found {
    /// Moved by `dx`, `dy`, to turn screen pixels into client pixels.
    pub fn offset(&self, dx: i32, dy: i32) -> Found {
        Found {
            anchor: self.anchor.offset(dx, dy),
            obstacles: self.obstacles.iter().map(|o| o.offset(dx, dy)).collect(),
            bounds: self.bounds.offset(dx, dy),
        }
    }
}

/// Puts a `width` by `height` button left of the anchor's row of controls,
/// vertically centred on the anchor. The row is the anchor and the controls
/// like it on its left (on the same line and about as tall, so not text),
/// each within twice `gap` of the next; the button goes `gap` pixels left of
/// the row's first one. `None` if that spot covers another obstacle or
/// leaves `bounds`: no room.
pub fn place_left(found: &Found, width: i32, height: i32, gap: i32) -> Option<Rect> {
    let Found {
        anchor,
        obstacles,
        bounds,
    } = found;
    if anchor.is_tiny() {
        return None;
    }
    let obstacles: Vec<&Rect> = obstacles.iter().filter(|o| !o.is_tiny()).collect();
    let like_anchor = |o: &Rect| {
        o.top < anchor.bottom
            && anchor.top < o.bottom
            && (o.height() - anchor.height()).abs() <= anchor.height() / 8
    };
    let mut row_left = anchor.left;
    // Each pass moves the row's left edge further left, so this ends.
    while let Some(next) = obstacles
        .iter()
        .filter(|o| like_anchor(o) && o.left < row_left && o.right >= row_left - 2 * gap)
        .map(|o| o.left)
        .min()
    {
        row_left = next;
    }
    let top = anchor.top + (anchor.height() - height) / 2;
    let spot = Rect::new(row_left - gap - width, top, width, height);
    let inside = spot.left >= bounds.left
        && spot.top >= bounds.top
        && spot.bottom <= bounds.bottom
        && spot.right <= bounds.right;
    (inside && !obstacles.iter().any(|o| o.overlaps(&spot))).then_some(spot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_goes_inside_the_message_box_by_its_buttons() {
        // The message box from a dump: 1151x56, the gift button right after.
        let found = Found {
            anchor: Rect::new(743, 1046, 1151, 56),
            obstacles: Vec::new(),
            bounds: Rect::new(671, 1021, 1436, 90),
        };
        assert_eq!(
            inside_right(&found, 32, 4),
            Some(Rect::new(1858, 1058, 32, 32))
        );
        // The buttons stay by the first line; the text wraps up to them.
        let gift = Rect::new(1894, 1058, 32, 32);
        let one_line = Found {
            obstacles: vec![gift, gift.offset(40, 0)],
            ..found.clone()
        };
        assert_eq!(
            inside_right(&one_line, 32, 4),
            Some(Rect::new(1858, 1058, 32, 32))
        );
        for height in [78, 276] {
            let lines = Found {
                anchor: Rect::new(743, 1046, 1151, height),
                ..one_line.clone()
            };
            assert_eq!(
                inside_right(&lines, 32, 4),
                Some(Rect::new(1894, 1090, 32, 32))
            );
        }
        let squeezed = Found {
            anchor: Rect::new(0, 0, 100, 56),
            ..found
        };
        assert_eq!(inside_right(&squeezed, 32, 4), None);
    }

    #[test]
    fn the_counter_goes_above_the_message_box_or_inside_it() {
        // From the same dump as the message box above.
        let mut found = Found {
            anchor: Rect::new(743, 1046, 1151, 56),
            obstacles: vec![Rect::new(1894, 1058, 32, 32)],
            bounds: Rect::new(671, 1021, 1436, 90),
        };
        assert_eq!(
            above_right(&found, 120, 18, 4),
            Some(Rect::new(1971, 1024, 120, 18))
        );
        // The message list reaches behind the box.
        found.obstacles.push(Rect::new(671, 200, 1436, 860));
        assert_eq!(
            above_right(&found, 120, 18, 4),
            Some(Rect::new(1971, 1024, 120, 18))
        );
        // A reply's bar takes the strip.
        found.obstacles.push(Rect::new(671, 1021, 1436, 24));
        assert_eq!(
            above_right(&found, 120, 18, 4),
            Some(Rect::new(1730, 1065, 120, 18))
        );
    }

    #[test]
    fn the_call_timer_goes_after_the_status_or_above_it() {
        let mut found = Found {
            anchor: Rect::new(20, 100, 110, 18),
            obstacles: vec![Rect::new(20, 100, 110, 18), Rect::new(20, 120, 180, 16)],
            bounds: Rect::new(20, 98, 220, 40),
        };
        assert_eq!(after(&found, 84, 18, 6), Some(Rect::new(136, 100, 84, 18)));
        found.obstacles.push(Rect::new(180, 98, 24, 24));
        assert_eq!(after(&found, 84, 18, 6), Some(Rect::new(20, 74, 84, 18)));
        // From a dump: the status is wider than "Voice Connected", which ends
        // at 177, and reaches almost to the buttons.
        let wide = Found {
            anchor: Rect::new(60, 559, 155, 24),
            obstacles: vec![
                Rect::new(60, 559, 155, 24),
                Rect::new(60, 582, 155, 18),
                Rect::new(286, 564, 32, 32),
            ],
            bounds: Rect::new(8, 553, 359, 159),
        };
        assert_eq!(after(&wide, 84, 18, 6), Some(Rect::new(196, 562, 84, 18)));
    }

    #[test]
    fn member_stats_take_a_strip_across_the_moved_list() {
        // The member list from a dump.
        let list = Rect::new(2296, 82, 264, 1310);
        let found = |anchor| Found {
            anchor,
            obstacles: Vec::new(),
            bounds: anchor,
        };
        assert_eq!(
            shifted_strip(&found(list), 28, 16),
            Some(Rect::new(2296, 82, 264, 28))
        );
        // Too short to give up the room, or too narrow.
        assert_eq!(
            shifted_strip(&found(Rect::new(0, 0, 264, 100)), 28, 16),
            None
        );
        assert_eq!(
            shifted_strip(&found(Rect::new(0, 0, 60, 900)), 28, 16),
            None
        );
    }

    #[test]
    fn pointer_input_follows_the_moved_list() {
        let shift = Shift {
            area: Rect::new(100, 50, 200, 400),
            by: 28,
            holes: [Rect::default(); MAX_HOLES],
        };
        // A member drawn at y 130 is where the app drew it, at 102.
        assert_eq!(shift.app_point(150, 130), Some((150, 102)));
        // In the gap: held to the list's top, for a drag that crosses it.
        assert_eq!(shift.app_point(150, 60), Some((150, 50)));
        // The last pixel row inside, and outside on each side.
        assert_eq!(shift.app_point(299, 449), Some((299, 421)));
        assert_eq!(shift.app_point(300, 130), None);
        assert_eq!(shift.app_point(99, 130), None);
        assert_eq!(shift.app_point(150, 450), None);
        assert_eq!(shift.app_point(150, 49), None);
        // A menu over the list keeps its place, and its input.
        let shift = Shift {
            holes: [
                Rect::new(120, 200, 100, 80),
                Rect::new(10, 300, 150, 40),
                Rect::default(),
                Rect::default(),
            ],
            ..shift
        };
        assert_eq!(shift.app_point(150, 230), None);
        assert_eq!(shift.app_point(150, 320), None);
        assert_eq!(shift.app_point(150, 130), Some((150, 102)));
    }

    #[test]
    fn edited_marks_sit_after_the_label_unless_a_toolbar_is_there() {
        let label = Rect::new(743, 194, 34, 22);
        let spot = Rect::new(781, 195, 20, 20);
        assert_eq!(edited_mark(label, 20, 4, &[]), Some(spot));
        let toolbar = Rect::new(790, 180, 257, 34);
        assert_eq!(edited_mark(label, 20, 4, &[toolbar]), None);
    }

    /// Phoenix's channel header as UI Automation reported it, moved so the
    /// header's corner is at 0,0.
    fn header() -> Found {
        Found {
            // "Pinned Messages"
            anchor: Rect::new(529, 8, 32, 32),
            obstacles: vec![
                Rect::new(16, 23, 1, 1),     // "Text Channel", screen-reader only
                Rect::new(44, 12, 70, 24),   // channel name
                Rect::new(168, 12, 75, 24),  // "Thread: Poll Queue"
                Rect::new(449, 8, 32, 32),   // "Threads"
                Rect::new(489, 8, 32, 32),   // "Notification Settings"
                Rect::new(529, 8, 32, 32),   // "Pinned Messages"
                Rect::new(569, 8, 32, 32),   // "Hide Member List"
                Rect::new(609, 8, 32, 32),   // "More"
                Rect::new(654, 13, 218, 22), // search
            ],
            bounds: Rect::new(0, 0, 905, 49),
        }
    }

    #[test]
    fn docks_left_of_the_row_of_buttons() {
        let spot = place_left(&header(), 32, 32, 8).unwrap();
        // Left of "Threads", 8 pixels apart, on the same row.
        assert_eq!(spot, Rect::new(409, 8, 32, 32));
    }

    #[test]
    fn centres_on_the_anchor() {
        let spot = place_left(&header(), 24, 24, 8).unwrap();
        assert_eq!(spot, Rect::new(417, 12, 24, 24));
    }

    #[test]
    fn gives_up_when_the_title_runs_up_to_the_buttons() {
        let mut found = header();
        found.obstacles.push(Rect::new(120, 12, 320, 24));
        assert_eq!(place_left(&found, 32, 32, 8), None);
    }

    #[test]
    fn row_ends_at_a_wider_gap() {
        let found = Found {
            anchor: Rect::new(200, 0, 20, 20),
            obstacles: vec![Rect::new(170, 0, 22, 20), Rect::new(130, 0, 20, 20)],
            bounds: Rect::new(0, 0, 400, 20),
        };
        // 170 joins the row (8 apart); 130 doesn't (20 apart), and a
        // 10-wide button fits between them.
        assert_eq!(
            place_left(&found, 10, 20, 4),
            Some(Rect::new(156, 0, 10, 20))
        );
        // A 20-wide one would cover 130.
        assert_eq!(place_left(&found, 20, 20, 4), None);
    }

    #[test]
    fn ignores_tiny_obstacles_and_other_rows() {
        let found = Found {
            anchor: Rect::new(100, 50, 20, 20),
            obstacles: vec![Rect::new(80, 55, 1, 1), Rect::new(60, 0, 40, 20)],
            bounds: Rect::new(0, 0, 200, 200),
        };
        assert_eq!(
            place_left(&found, 20, 20, 8),
            Some(Rect::new(72, 50, 20, 20))
        );
    }

    #[test]
    fn stays_inside_the_parent() {
        let found = Found {
            anchor: Rect::new(20, 0, 20, 20),
            obstacles: vec![],
            bounds: Rect::new(0, 0, 100, 20),
        };
        assert_eq!(place_left(&found, 20, 20, 8), None);
        assert_eq!(place_left(&found, 12, 20, 8), Some(Rect::new(0, 0, 12, 20)));
        let mut short = header();
        short.bounds = Rect::new(0, 10, 905, 30);
        assert_eq!(place_left(&short, 32, 32, 8), None);
    }

    #[test]
    fn refuses_a_hidden_anchor() {
        let mut found = header();
        found.anchor = Rect::new(529, 8, 0, 0);
        assert_eq!(place_left(&found, 32, 32, 8), None);
    }

    /// Phoenix's workspace and the children UI Automation reported, in
    /// screen pixels, with whether each is a button.
    fn workspace() -> (Rect, Vec<(Rect, bool)>) {
        (
            Rect::new(196, 195, 1811, 990),
            vec![
                (Rect::new(1083, 202, 61, 18), false),   // window title
                (Rect::new(204, 199, 24, 24), true),     // "Go back"
                (Rect::new(236, 199, 24, 24), true),     // "Go forward"
                (Rect::new(1818, 199, 24, 24), true),    // "Inbox"
                (Rect::new(1854, 199, 24, 24), true),    // "Help"
                (Rect::new(196, 227, 72, 838), false),   // servers sidebar
                (Rect::new(269, 228, 302, 957), false),  // channels
                (Rect::new(204, 1049, 359, 128), false), // user panel
                (Rect::new(571, 228, 1436, 49), false),  // channel header
            ],
        )
    }

    #[test]
    fn title_bar_anchors_on_its_rightmost_button() {
        let (workspace, children) = workspace();
        let found = title_bar(workspace, &children).unwrap();
        assert_eq!(found.anchor, Rect::new(1854, 199, 24, 24));
        assert_eq!(found.bounds, Rect::new(196, 195, 1811, 32));
        // Only what's in the title bar.
        assert_eq!(found.obstacles.len(), 5);
    }

    #[test]
    fn menu_docks_left_of_inbox() {
        let (workspace, children) = workspace();
        let found = title_bar(workspace, &children).unwrap();
        // Left of "Inbox", 12 pixels apart, on the same row.
        assert_eq!(
            place_left(&found, 24, 24, 12),
            Some(Rect::new(1782, 199, 24, 24))
        );
    }

    #[test]
    fn no_title_bar_without_buttons_near_the_top() {
        let (workspace, children) = workspace();
        let rest: Vec<_> = children.into_iter().filter(|(r, _)| r.top > 220).collect();
        assert_eq!(title_bar(workspace, &rest), None);
    }

    #[test]
    fn offset_moves_everything() {
        let found = header().offset(-10, 5);
        assert_eq!(found.anchor, Rect::new(519, 13, 32, 32));
        assert_eq!(found.bounds, Rect::new(-10, 5, 905, 49));
        assert_eq!(found.obstacles[1], Rect::new(34, 17, 70, 24));
    }

    /// Two toolbars Phoenix had in its tree at once, from UI Automation:
    /// (toolbar, its message).
    fn toolbars() -> Vec<(Rect, Rect)> {
        vec![
            (Rect::new(1834, 843, 257, 34), Rect::new(671, 868, 1420, 70)),
            (Rect::new(1834, 939, 257, 34), Rect::new(671, 955, 1420, 66)),
        ]
    }

    #[test]
    fn clear_docks_by_the_toolbar_of_the_message_under_the_pointer() {
        let list = Some(Rect::new(671, 203, 1420, 858));
        let found = message_actions(&toolbars(), list, (900, 990)).unwrap();
        assert_eq!(found.anchor, Rect::new(1834, 939, 257, 34));
        assert_eq!(found.bounds, Rect::new(671, 939, 1420, 34));
        // Just left of the toolbar, as tall, 4 pixels apart.
        let spot = place_left(&found, 34, 34, 4).unwrap();
        assert_eq!(spot, Rect::new(1796, 939, 34, 34));
        // Over the toolbar itself, above its message's top, still counts.
        assert!(message_actions(&toolbars(), list, (1900, 945)).is_some());
        // Over no message with a toolbar: no button.
        assert_eq!(message_actions(&toolbars(), list, (900, 600)), None);
    }

    #[test]
    fn ghost_areas_stay_in_the_list_and_out_from_under_toolbars() {
        let list = Rect::new(671, 203, 1420, 858);
        let contents = [
            Rect::new(743, 979, 1324, 40), // below its toolbar: kept whole
            Rect::new(743, 190, 1324, 40), // part scrolled up under the header
            Rect::new(743, 950, 1324, 1),  // screen-reader only
        ];
        let toolbars: Vec<Rect> = toolbars().into_iter().map(|(t, _)| t).collect();
        let areas = ghost_areas(&contents, Some(list), &toolbars);
        assert_eq!(
            areas,
            [Rect::new(743, 979, 1324, 40), Rect::new(743, 203, 1324, 27)]
        );
        // A one-line message whose row a toolbar overlaps keeps the part
        // left of it.
        let row = [Rect::new(743, 950, 1324, 22)];
        let areas = ghost_areas(&row, Some(list), &toolbars);
        assert_eq!(areas, [Rect::new(743, 950, 1834 - 743, 22)]);
    }

    #[test]
    fn subtract_leaves_the_bands_around_the_cut() {
        let r = Rect::new(0, 0, 10, 10);
        assert_eq!(r.subtract(&Rect::new(20, 20, 5, 5)), [r]);
        assert!(r.subtract(&Rect::new(-1, -1, 12, 12)).is_empty());
        let parts = r.subtract(&Rect::new(4, 4, 2, 2));
        let area: i32 = parts.iter().map(|p| p.width() * p.height()).sum();
        assert_eq!(area, 100 - 4);
        assert!(parts.iter().all(|p| !p.overlaps(&Rect::new(4, 4, 2, 2))));
    }

    #[test]
    fn the_menu_row_goes_below_the_menu_or_above_it() {
        // The right-click menu as UI Automation reported it, in a window
        // whose client area ends 8 pixels below it.
        let menu = Rect::new(915, 434, 222, 669);
        let window = Rect::new(296, 121, 1811, 990);
        let found = Found {
            anchor: menu,
            obstacles: Vec::new(),
            bounds: window,
        };
        assert_eq!(
            menu_row(&found, 120, 52, 4),
            Some(Rect::new(915, 378, 222, 52))
        );
        let high = Found {
            anchor: Rect::new(915, 200, 222, 300),
            ..found.clone()
        };
        assert_eq!(
            menu_row(&high, 120, 52, 4),
            Some(Rect::new(915, 504, 222, 52))
        );
        let full = Found {
            anchor: Rect::new(915, 125, 222, 980),
            ..found
        };
        assert_eq!(menu_row(&full, 120, 52, 4), None);
        // A narrow menu gets a wider row, kept inside the window.
        let narrow = Found {
            anchor: Rect::new(700, 300, 148, 54),
            ..full.clone()
        };
        let row = menu_row(&narrow, 176, 52, 4);
        assert_eq!(row, Some(Rect::new(700, 358, 176, 52)));
        let right = narrow.bounds.right;
        let edge = Found {
            anchor: Rect::new(right - 148, 300, 148, 54),
            ..narrow
        };
        let row = menu_row(&edge, 176, 52, 4);
        assert_eq!(row, Some(Rect::new(right - 176, 358, 176, 52)));
    }
}
