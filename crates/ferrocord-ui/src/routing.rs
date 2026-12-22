//! Decides who gets each pointer event, the overlay or the app. Plain logic
//! with no Windows calls, so it's tested on any platform; `input` turns window
//! messages into [`Pointer`] events, says whether each one is over the
//! overlay, and acts on the [`Outcome`].
//!
//! The rules:
//! - A press belongs to whoever it started on, until every button is up. A
//!   drag that starts on the overlay stays with the overlay when it leaves it,
//!   and one that starts in the app stays with the app when it crosses the
//!   overlay.
//! - With no button down, events over the overlay go to the overlay and the
//!   rest go to the app.
//! - A button release the overlay didn't see the press for always goes to the
//!   app, so the app never misses the end of its own press.
//!
//! Each side is told when the pointer leaves it for the other, so neither
//! keeps a hover state for something the pointer is no longer over.

// Only the overlay's input code uses this; the tests use it everywhere.
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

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

impl Pointer {
    /// Where the event happened; `None` for [`Pointer::Leave`].
    pub fn position(&self) -> Option<(i32, i32)> {
        match *self {
            Pointer::Move(x, y)
            | Pointer::Down(_, x, y)
            | Pointer::Up(_, x, y)
            | Pointer::Wheel(x, y) => Some((x, y)),
            Pointer::Leave => None,
        }
    }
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
    /// The pointer just moved onto the overlay: tell the app it left, so it
    /// drops its hover state instead of keeping it under the overlay. Also
    /// ask Windows for a leave message, so the overlay's hover ends when the
    /// pointer leaves the window from over it.
    pub app_leave: bool,
    /// The pointer is no longer the overlay's: tell it the pointer is gone.
    pub overlay_leave: bool,
    pub capture: Capture,
}

impl Outcome {
    fn to(route: Route) -> Self {
        Outcome {
            route,
            app_leave: false,
            overlay_leave: false,
            capture: Capture::Keep,
        }
    }
}

/// Routing state for one window.
#[derive(Debug, Default)]
pub struct Router {
    /// Buttons down in the current press, as `Button::bit`s.
    pressed: u8,
    /// Who the current press belongs to; `None` with no button down.
    owner: Option<Route>,
    /// The overlay has seen the pointer and hasn't been told it left.
    overlay_has_pointer: bool,
}

impl Router {
    /// Who the press in progress belongs to, if one is.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn owner(&self) -> Option<Route> {
        self.owner
    }

    /// Whether the overlay owns the press in progress.
    pub fn overlay_pressed(&self) -> bool {
        self.owner == Some(Route::Overlay)
    }

    /// Drops buttons the press thinks are down but aren't (`down` says which
    /// are), and the press with them when none is left. Windows can keep a
    /// release from the window: dragging the title bar runs its own move
    /// loop, which takes it. Without this the app would keep a press that
    /// ended, and get every event, the overlay's clicks too, until the next
    /// full click. Not for releases, which come once the button is up.
    /// Returns whether a press the overlay owned was dropped.
    pub fn sync(&mut self, down: impl Fn(Button) -> bool) -> bool {
        for button in [
            Button::Left,
            Button::Right,
            Button::Middle,
            Button::X1,
            Button::X2,
        ] {
            if !down(button) {
                self.pressed &= !button.bit();
            }
        }
        if self.pressed != 0 {
            return false;
        }
        self.owner.take() == Some(Route::Overlay)
    }

    /// The overlay was hidden. Returns whether it must be told the pointer
    /// left. A press the overlay owns stays its own until the buttons are up.
    pub fn hide(&mut self) -> bool {
        std::mem::take(&mut self.overlay_has_pointer)
    }

    /// Routes one event. `over` says whether the event's position is over
    /// the visible overlay; it's ignored for [`Pointer::Leave`].
    pub fn handle(&mut self, over: bool, event: Pointer) -> Outcome {
        let route = match event {
            Pointer::Down(button, ..) => {
                let route =
                    *self
                        .owner
                        .get_or_insert(if over { Route::Overlay } else { Route::App });
                self.pressed |= button.bit();
                route
            }
            Pointer::Up(button, ..) => match self.owner {
                Some(owner) if self.pressed & button.bit() != 0 => {
                    self.pressed &= !button.bit();
                    owner
                }
                _ => Route::App,
            },
            Pointer::Move(..) | Pointer::Wheel(..) => match self.owner {
                Some(owner) => owner,
                None if over => Route::Overlay,
                None => Route::App,
            },
            Pointer::Leave => {
                let mut outcome = Outcome::to(Route::App);
                if !self.overlay_pressed() {
                    outcome.overlay_leave = std::mem::take(&mut self.overlay_has_pointer);
                }
                return outcome;
            }
        };
        let mut outcome = Outcome::to(route);
        match event {
            Pointer::Down(..) if route == Route::Overlay && self.pressed.count_ones() == 1 => {
                outcome.capture = Capture::Set;
            }
            Pointer::Up(..) if self.owner.is_some() && self.pressed == 0 => {
                self.owner = None;
                if route == Route::Overlay {
                    outcome.capture = Capture::Release;
                }
            }
            _ => {}
        }
        match route {
            Route::Overlay => {
                outcome.app_leave = !std::mem::replace(&mut self.overlay_has_pointer, true)
            }
            Route::App => outcome.overlay_leave = std::mem::take(&mut self.overlay_has_pointer),
        }
        // An overlay press released off the overlay: the overlay gets the
        // release, then loses the pointer.
        if route == Route::Overlay && self.owner.is_none() && !over {
            outcome.overlay_leave = std::mem::take(&mut self.overlay_has_pointer);
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A point on the overlay, and one well away from it.
    const ON: (i32, i32) = (20, 20);
    const OFF: (i32, i32) = (400, 300);

    fn over(event: Pointer) -> bool {
        event
            .position()
            .is_some_and(|(x, y)| (0..100).contains(&x) && (0..100).contains(&y))
    }

    fn run(router: &mut Router, event: Pointer) -> Outcome {
        router.handle(over(event), event)
    }

    #[test]
    fn a_press_whose_release_went_elsewhere_is_dropped() {
        let mut r = Router::default();
        // A press in the app (a title bar drag) whose release Windows kept.
        assert_eq!(
            r.handle(false, Pointer::Down(Button::Left, OFF.0, OFF.1))
                .route,
            Route::App
        );
        // Without a sync the overlay's click would go to the app.
        assert!(!r.sync(|_| false));
        assert_eq!(
            r.handle(true, Pointer::Down(Button::Left, ON.0, ON.1))
                .route,
            Route::Overlay
        );
        assert_eq!(
            r.handle(true, Pointer::Up(Button::Left, ON.0, ON.1)).route,
            Route::Overlay
        );
        // A press still held is kept, and the overlay hears when it loses one.
        r.handle(true, Pointer::Down(Button::Right, ON.0, ON.1));
        assert!(!r.sync(|b| b == Button::Right));
        assert!(r.overlay_pressed());
        assert!(r.sync(|_| false));
        assert!(!r.overlay_pressed());
    }

    #[test]
    fn moves_go_to_whoever_is_under_the_pointer() {
        let mut r = Router::default();
        let o = run(&mut r, Pointer::Move(OFF.0, OFF.1));
        assert_eq!(o.route, Route::App);
        assert!(!o.overlay_leave && !o.app_leave);
        let onto = run(&mut r, Pointer::Move(ON.0, ON.1));
        assert_eq!(onto.route, Route::Overlay);
        assert!(onto.app_leave);
        let again = run(&mut r, Pointer::Move(ON.0 + 1, ON.1));
        assert!(!again.app_leave);
        let off = run(&mut r, Pointer::Move(OFF.0, OFF.1));
        assert_eq!(off.route, Route::App);
        assert!(off.overlay_leave && !off.app_leave);
    }

    #[test]
    fn hidden_overlay_takes_nothing() {
        let mut r = Router::default();
        assert_eq!(r.handle(false, Pointer::Move(ON.0, ON.1)).route, Route::App);
        let o = r.handle(false, Pointer::Down(Button::Left, ON.0, ON.1));
        assert_eq!(o.route, Route::App);
        assert_eq!(o.capture, Capture::Keep);
    }

    #[test]
    fn press_on_the_overlay_stays_with_it_when_it_leaves() {
        let mut r = Router::default();
        run(&mut r, Pointer::Move(ON.0, ON.1));
        let down = run(&mut r, Pointer::Down(Button::Left, ON.0, ON.1));
        assert_eq!(down.route, Route::Overlay);
        assert_eq!(down.capture, Capture::Set);
        assert!(r.overlay_pressed());

        let mv = run(&mut r, Pointer::Move(OFF.0, OFF.1));
        assert_eq!(mv.route, Route::Overlay);
        assert!(!mv.overlay_leave);

        let up = run(&mut r, Pointer::Up(Button::Left, OFF.0, OFF.1));
        assert_eq!(up.route, Route::Overlay);
        assert_eq!(up.capture, Capture::Release);
        // Released off the overlay, so it loses the pointer after the release.
        assert!(up.overlay_leave);
        assert!(!r.overlay_pressed());
        assert!(!run(&mut r, Pointer::Move(OFF.0, OFF.1)).overlay_leave);
    }

    #[test]
    fn press_released_back_on_the_overlay_keeps_its_hover() {
        let mut r = Router::default();
        run(&mut r, Pointer::Down(Button::Left, ON.0, ON.1));
        let up = run(&mut r, Pointer::Up(Button::Left, ON.0 + 5, ON.1));
        assert!(!up.overlay_leave);
        assert!(!run(&mut r, Pointer::Move(ON.0, ON.1)).app_leave);
    }

    #[test]
    fn press_in_the_app_stays_with_the_app_over_the_overlay() {
        let mut r = Router::default();
        assert_eq!(
            run(&mut r, Pointer::Down(Button::Left, OFF.0, OFF.1)).route,
            Route::App
        );
        let mv = run(&mut r, Pointer::Move(ON.0, ON.1));
        assert_eq!(mv.route, Route::App);
        assert!(!mv.app_leave);
        let up = run(&mut r, Pointer::Up(Button::Left, ON.0, ON.1));
        assert_eq!(up.route, Route::App);
        // The next move over the overlay hands it the pointer.
        let mv = run(&mut r, Pointer::Move(ON.0, ON.1));
        assert_eq!(mv.route, Route::Overlay);
        assert!(mv.app_leave);
    }

    #[test]
    fn stray_release_goes_to_the_app() {
        let mut r = Router::default();
        run(&mut r, Pointer::Move(ON.0, ON.1));
        let up = run(&mut r, Pointer::Up(Button::Left, ON.0, ON.1));
        assert_eq!(up.route, Route::App);
        assert_eq!(up.capture, Capture::Keep);
        assert!(up.overlay_leave);
    }

    #[test]
    fn second_button_joins_the_first_press() {
        let mut r = Router::default();
        assert_eq!(
            run(&mut r, Pointer::Down(Button::Right, ON.0, ON.1)).capture,
            Capture::Set
        );
        let second = run(&mut r, Pointer::Down(Button::Left, OFF.0, OFF.1));
        assert_eq!(second.route, Route::Overlay);
        assert_eq!(second.capture, Capture::Keep);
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
    fn leave_ends_hover_but_not_during_an_overlay_press() {
        let mut r = Router::default();
        run(&mut r, Pointer::Move(ON.0, ON.1));
        let leave = run(&mut r, Pointer::Leave);
        assert_eq!(leave.route, Route::App);
        assert!(leave.overlay_leave);
        assert!(!run(&mut r, Pointer::Leave).overlay_leave);

        run(&mut r, Pointer::Move(ON.0, ON.1));
        run(&mut r, Pointer::Down(Button::Left, ON.0, ON.1));
        assert!(!run(&mut r, Pointer::Leave).overlay_leave);
    }

    #[test]
    fn hide_ends_hover_and_keeps_the_press() {
        let mut r = Router::default();
        run(&mut r, Pointer::Move(ON.0, ON.1));
        run(&mut r, Pointer::Down(Button::Left, ON.0, ON.1));
        assert!(r.hide());
        assert!(!r.hide());
        // The press is still the overlay's until it ends.
        assert_eq!(
            r.handle(false, Pointer::Up(Button::Left, ON.0, ON.1)).route,
            Route::Overlay
        );
    }
}
