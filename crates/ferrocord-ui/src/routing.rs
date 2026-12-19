//! Decides who gets each pointer event, the overlay or the app, and moves the
//! overlay's panel. Plain logic with no Windows calls, so it's tested on any
//! platform; `input` turns window messages into [`Pointer`] events and acts on
//! the [`Outcome`].
//!
//! The rules:
//! - A press belongs to whoever it started on, until every button is up. A
//!   drag that starts on the panel stays with the overlay when it leaves the
//!   panel, and one that starts in the app stays with the app when it crosses
//!   the panel.
//! - With no button down, events over the visible panel go to the overlay and
//!   the rest go to the app.
//! - A button release the overlay didn't see the press for always goes to the
//!   app, so the app never misses the end of its own press.

// Only `input` uses this, and it's Windows-only; the tests use it everywhere.
#![cfg_attr(not(windows), allow(dead_code))]

/// A rectangle in client pixels, right and bottom exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl Button {
    fn bit(self) -> u8 {
        match self {
            Button::Left => 1,
            Button::Right => 2,
            Button::Middle => 4,
            Button::X1 => 8,
            Button::X2 => 16,
        }
    }
}

/// A pointer event, in client pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    Move(i32, i32),
    Down(Button, i32, i32),
    Up(Button, i32, i32),
    Wheel(i32, i32),
    /// The pointer left the window.
    Leave,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Overlay,
    App,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capture {
    Keep,
    /// Take mouse capture, so the overlay's press keeps getting events
    /// outside the window.
    Set,
    Release,
}

/// What to do with one event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub route: Route,
    /// The panel's look or position changed.
    pub repaint: bool,
    /// The pointer just moved onto the panel: tell the app it left, so it
    /// drops its hover state instead of keeping it under the panel.
    pub app_leave: bool,
    /// Ask Windows for a leave message, so the panel's hover ends when the
    /// pointer leaves the window from over it.
    pub track_leave: bool,
    pub capture: Capture,
}

impl Outcome {
    fn to(route: Route) -> Self {
        Outcome {
            route,
            repaint: false,
            app_leave: false,
            track_leave: false,
            capture: Capture::Keep,
        }
    }
}

/// Where the panel starts, in client pixels.
pub const DEFAULT_PANEL: Rect = Rect {
    left: 16,
    top: 16,
    right: 256,
    bottom: 56,
};

/// The overlay's panel in one window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Panel {
    pub rect: Rect,
    pub hovered: bool,
    /// While dragging: the press point's offset from the panel's top left.
    drag: Option<(i32, i32)>,
}

impl Panel {
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }
}

/// Routing state for one window.
#[derive(Debug)]
pub struct Router {
    panel: Panel,
    /// Buttons down in the current press, as `Button::bit`s.
    pressed: u8,
    /// Who the current press belongs to; `None` with no button down.
    owner: Option<Route>,
}

impl Default for Router {
    fn default() -> Self {
        Router {
            panel: Panel {
                rect: DEFAULT_PANEL,
                hovered: false,
                drag: None,
            },
            pressed: 0,
            owner: None,
        }
    }
}

impl Router {
    pub fn panel(&self) -> &Panel {
        &self.panel
    }

    /// Whether the point is over the panel, for hit testing and the cursor.
    pub fn over_panel(&self, visible: bool, x: i32, y: i32) -> bool {
        visible && self.panel.rect.contains(x, y)
    }

    /// Whether the overlay owns the press in progress.
    pub fn overlay_pressed(&self) -> bool {
        self.owner == Some(Route::Overlay)
    }

    /// The overlay was hidden: drop hover and any drag. A press the overlay
    /// owns stays its own until the buttons are up.
    pub fn hide(&mut self) {
        self.panel.hovered = false;
        self.panel.drag = None;
    }

    /// Routes one event. `visible` says whether the overlay is shown, and
    /// `client` is the window's client size, which bounds the panel.
    pub fn handle(&mut self, visible: bool, client: (i32, i32), event: Pointer) -> Outcome {
        match event {
            Pointer::Down(button, x, y) => self.down(visible, button, x, y),
            Pointer::Up(button, x, y) => self.up(visible, button, x, y),
            Pointer::Move(x, y) => self.moved(visible, client, x, y),
            Pointer::Wheel(x, y) => match self.owner {
                Some(owner) => Outcome::to(owner),
                None if self.over_panel(visible, x, y) => Outcome::to(Route::Overlay),
                None => Outcome::to(Route::App),
            },
            Pointer::Leave => {
                let mut outcome = Outcome::to(Route::App);
                if self.panel.hovered && !self.overlay_pressed() {
                    self.panel.hovered = false;
                    outcome.repaint = true;
                }
                outcome
            }
        }
    }

    fn down(&mut self, visible: bool, button: Button, x: i32, y: i32) -> Outcome {
        let mut outcome;
        match self.owner {
            Some(owner) => outcome = Outcome::to(owner),
            None => {
                let owner = if self.over_panel(visible, x, y) {
                    Route::Overlay
                } else {
                    Route::App
                };
                self.owner = Some(owner);
                outcome = Outcome::to(owner);
                if owner == Route::Overlay {
                    outcome.capture = Capture::Set;
                }
            }
        }
        self.pressed |= button.bit();
        if outcome.route == Route::Overlay && button == Button::Left && self.panel.drag.is_none() {
            self.panel.drag = Some((x - self.panel.rect.left, y - self.panel.rect.top));
            outcome.repaint = true;
        }
        outcome
    }

    fn up(&mut self, visible: bool, button: Button, x: i32, y: i32) -> Outcome {
        let Some(owner) = self.owner.filter(|_| self.pressed & button.bit() != 0) else {
            return Outcome::to(Route::App);
        };
        let mut outcome = Outcome::to(owner);
        self.pressed &= !button.bit();
        if button == Button::Left && self.panel.drag.take().is_some() {
            outcome.repaint = true;
        }
        if self.pressed == 0 {
            self.owner = None;
            if owner == Route::Overlay {
                outcome.capture = Capture::Release;
            }
            // The press may have ended somewhere else than it started.
            let over = self.over_panel(visible, x, y);
            if over != self.panel.hovered {
                self.panel.hovered = over;
                outcome.repaint = true;
                outcome.track_leave = over;
                outcome.app_leave = over && owner == Route::App;
            }
        }
        outcome
    }

    fn moved(&mut self, visible: bool, client: (i32, i32), x: i32, y: i32) -> Outcome {
        match self.owner {
            Some(Route::Overlay) => {
                let mut outcome = Outcome::to(Route::Overlay);
                if let Some((dx, dy)) = self.panel.drag {
                    let moved = place(self.panel.rect, x - dx, y - dy, client);
                    if moved != self.panel.rect {
                        self.panel.rect = moved;
                        outcome.repaint = true;
                    }
                }
                outcome
            }
            Some(Route::App) => Outcome::to(Route::App),
            None => {
                let over = self.over_panel(visible, x, y);
                let mut outcome = Outcome::to(if over { Route::Overlay } else { Route::App });
                if over != self.panel.hovered {
                    self.panel.hovered = over;
                    outcome.repaint = true;
                    outcome.app_leave = over;
                    outcome.track_leave = over;
                }
                outcome
            }
        }
    }
}

/// `rect` moved to `(left, top)`, kept inside a client area of `client`.
fn place(rect: Rect, left: i32, top: i32, client: (i32, i32)) -> Rect {
    let left = left.min(client.0 - rect.width()).max(0);
    let top = top.min(client.1 - rect.height()).max(0);
    Rect {
        left,
        top,
        right: left + rect.width(),
        bottom: top + rect.height(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: (i32, i32) = (800, 600);
    /// A point on the default panel, and one well away from it.
    const ON: (i32, i32) = (20, 20);
    const OFF: (i32, i32) = (400, 300);

    fn run(router: &mut Router, event: Pointer) -> Outcome {
        router.handle(true, CLIENT, event)
    }

    #[test]
    fn moves_go_to_whoever_is_under_the_pointer() {
        let mut r = Router::default();
        assert_eq!(run(&mut r, Pointer::Move(OFF.0, OFF.1)).route, Route::App);
        let onto = run(&mut r, Pointer::Move(ON.0, ON.1));
        assert_eq!(onto.route, Route::Overlay);
        assert!(onto.repaint && onto.app_leave && onto.track_leave);
        assert!(r.panel().hovered);
        let again = run(&mut r, Pointer::Move(ON.0 + 1, ON.1));
        assert!(!again.repaint && !again.app_leave);
        let off = run(&mut r, Pointer::Move(OFF.0, OFF.1));
        assert_eq!(off.route, Route::App);
        assert!(off.repaint && !off.app_leave);
        assert!(!r.panel().hovered);
    }

    #[test]
    fn hidden_panel_takes_nothing() {
        let mut r = Router::default();
        let o = r.handle(false, CLIENT, Pointer::Move(ON.0, ON.1));
        assert_eq!(o.route, Route::App);
        assert!(!o.repaint);
        let o = r.handle(false, CLIENT, Pointer::Down(Button::Left, ON.0, ON.1));
        assert_eq!(o.route, Route::App);
        assert_eq!(
            r.handle(false, CLIENT, Pointer::Wheel(ON.0, ON.1)).route,
            Route::App
        );
    }

    #[test]
    fn drag_from_the_panel_moves_it_and_stays_with_the_overlay() {
        let mut r = Router::default();
        run(&mut r, Pointer::Move(ON.0, ON.1));
        let down = run(&mut r, Pointer::Down(Button::Left, ON.0, ON.1));
        assert_eq!(down.route, Route::Overlay);
        assert_eq!(down.capture, Capture::Set);
        assert!(r.panel().dragging());

        let mv = run(&mut r, Pointer::Move(OFF.0, OFF.1));
        assert_eq!(mv.route, Route::Overlay);
        assert!(mv.repaint);
        let rect = r.panel().rect;
        assert_eq!((rect.left, rect.top), (OFF.0 - 4, OFF.1 - 4));
        assert_eq!(rect.width(), DEFAULT_PANEL.width());

        let up = run(&mut r, Pointer::Up(Button::Left, OFF.0, OFF.1));
        assert_eq!(up.route, Route::Overlay);
        assert_eq!(up.capture, Capture::Release);
        assert!(!r.panel().dragging());
        // It was released over the panel's new spot, so it's still hovered.
        assert!(r.panel().hovered);
    }

    #[test]
    fn drag_keeps_the_panel_inside_the_window() {
        let mut r = Router::default();
        run(&mut r, Pointer::Down(Button::Left, ON.0, ON.1));
        run(&mut r, Pointer::Move(-500, 5000));
        let rect = r.panel().rect;
        assert_eq!(rect.left, 0);
        assert_eq!(rect.bottom, CLIENT.1);
    }

    #[test]
    fn press_in_the_app_stays_with_the_app_over_the_panel() {
        let mut r = Router::default();
        assert_eq!(
            run(&mut r, Pointer::Down(Button::Left, OFF.0, OFF.1)).route,
            Route::App
        );
        let mv = run(&mut r, Pointer::Move(ON.0, ON.1));
        assert_eq!(mv.route, Route::App);
        assert!(!r.panel().hovered);
        // Released over the panel: the app gets the release, then the panel
        // is hovered and the app is told the pointer left.
        let up = run(&mut r, Pointer::Up(Button::Left, ON.0, ON.1));
        assert_eq!(up.route, Route::App);
        assert!(up.repaint && up.app_leave);
        assert!(r.panel().hovered);
    }

    #[test]
    fn stray_release_goes_to_the_app() {
        let mut r = Router::default();
        run(&mut r, Pointer::Move(ON.0, ON.1));
        let up = run(&mut r, Pointer::Up(Button::Left, ON.0, ON.1));
        assert_eq!(up.route, Route::App);
        assert_eq!(up.capture, Capture::Keep);
    }

    #[test]
    fn second_button_joins_the_first_press() {
        let mut r = Router::default();
        run(&mut r, Pointer::Down(Button::Right, ON.0, ON.1));
        assert!(!r.panel().dragging());
        assert_eq!(
            run(&mut r, Pointer::Down(Button::Left, OFF.0, OFF.1)).route,
            Route::Overlay
        );
        let up = run(&mut r, Pointer::Up(Button::Right, OFF.0, OFF.1));
        assert_eq!(up.route, Route::Overlay);
        assert_eq!(up.capture, Capture::Keep);
        let up = run(&mut r, Pointer::Up(Button::Left, OFF.0, OFF.1));
        assert_eq!(up.capture, Capture::Release);
        assert!(r.owner.is_none());
    }

    #[test]
    fn duplicate_down_and_up_from_pointer_promotion() {
        // WM_POINTERDOWN the app doesn't handle comes back as WM_LBUTTONDOWN.
        let mut r = Router::default();
        run(&mut r, Pointer::Down(Button::Left, OFF.0, OFF.1));
        run(&mut r, Pointer::Down(Button::Left, OFF.0, OFF.1));
        run(&mut r, Pointer::Up(Button::Left, ON.0, ON.1));
        assert_eq!(
            run(&mut r, Pointer::Up(Button::Left, ON.0, ON.1)).route,
            Route::App
        );
    }

    #[test]
    fn wheel_follows_press_owner_then_position() {
        let mut r = Router::default();
        assert_eq!(
            run(&mut r, Pointer::Wheel(ON.0, ON.1)).route,
            Route::Overlay
        );
        assert_eq!(run(&mut r, Pointer::Wheel(OFF.0, OFF.1)).route, Route::App);
        run(&mut r, Pointer::Down(Button::Left, OFF.0, OFF.1));
        assert_eq!(run(&mut r, Pointer::Wheel(ON.0, ON.1)).route, Route::App);
    }

    #[test]
    fn leave_clears_hover_but_not_during_an_overlay_press() {
        let mut r = Router::default();
        run(&mut r, Pointer::Move(ON.0, ON.1));
        let leave = run(&mut r, Pointer::Leave);
        assert_eq!(leave.route, Route::App);
        assert!(leave.repaint && !r.panel().hovered);

        run(&mut r, Pointer::Move(ON.0, ON.1));
        run(&mut r, Pointer::Down(Button::Left, ON.0, ON.1));
        assert!(!run(&mut r, Pointer::Leave).repaint);
        assert!(r.panel().hovered);
    }

    #[test]
    fn hide_drops_hover_and_drag() {
        let mut r = Router::default();
        run(&mut r, Pointer::Move(ON.0, ON.1));
        run(&mut r, Pointer::Down(Button::Left, ON.0, ON.1));
        r.hide();
        assert!(!r.panel().hovered && !r.panel().dragging());
        // The press is still the overlay's until it ends.
        assert_eq!(
            r.handle(false, CLIENT, Pointer::Up(Button::Left, ON.0, ON.1))
                .route,
            Route::Overlay
        );
    }
}
