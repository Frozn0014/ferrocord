//! Where the overlay's docked buttons go, next to the app's own controls.
//! Plain geometry with no Windows calls, so it's tested on any platform;
//! `anchor` finds the controls through UI Automation and `gui` draws the
//! buttons where [`place_left`] puts them.

// Only Windows code uses this; the tests use it everywhere.
#![cfg_attr(not(windows), allow(dead_code))]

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
}

/// The overlay's docked buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dock {
    /// Opens the deleted and edited messages for the open channel. Sits in
    /// the channel header, left of its row of buttons.
    Messages,
}

impl Dock {
    pub const ALL: [Dock; 1] = [Dock::Messages];

    /// The UI Automation `AutomationId` of the control the button docks to.
    /// Phoenix sets these itself and doesn't translate them, unlike names.
    pub fn automation_id(self) -> &'static str {
        match self {
            // "Pinned Messages", in the channel header of text channels,
            // threads and DMs.
            Dock::Messages => "tb-pins",
        }
    }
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

    #[test]
    fn offset_moves_everything() {
        let found = header().offset(-10, 5);
        assert_eq!(found.anchor, Rect::new(519, 13, 32, 32));
        assert_eq!(found.bounds, Rect::new(-10, 5, 905, 49));
        assert_eq!(found.obstacles[1], Rect::new(34, 17, 70, 24));
    }
}
