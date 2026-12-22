//! The app's windows, by X11 window id: what the overlay keeps for each, and
//! getting one drawn again.
//!
//! The overlay is drawn on the frames the app presents, and the app only
//! presents one when its own UI changes. So to redraw, the overlay sends the
//! app an `Expose` event. Where the app would read it, on the thread it
//! draws on, `vulkan` shows its last frame again with the overlay as it is
//! now.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use super::x11;
use crate::gui::Gui;
use crate::log::log;
use crate::routing::Router;

/// Whether the overlay is shown. One switch for every window.
static VISIBLE: AtomicBool = AtomicBool::new(true);

pub fn visible() -> bool {
    VISIBLE.load(Ordering::Relaxed) && !crate::guard::broken()
}

/// What we keep for each window.
pub struct Attached {
    pub router: Router,
    pub gui: Gui,
}

static WINDOWS: Mutex<Option<HashMap<isize, Attached>>> = Mutex::new(None);
/// Every window, apart from [`WINDOWS`], which is locked while the overlay's
/// UI runs.
static HANDLES: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// Runs `f` on the window's state, if it's one of ours.
pub fn with<R>(window: isize, f: impl FnOnce(&mut Attached) -> R) -> Option<R> {
    WINDOWS.lock().ok()?.as_mut()?.get_mut(&window).map(f)
}

/// Every window's id.
pub fn handles() -> Vec<isize> {
    HANDLES.lock().map(|h| h.clone()).unwrap_or_default()
}

/// The app is about to draw frames in the window. Returns whether
/// it's a window we didn't know.
pub fn made(window: isize) -> bool {
    let Ok(mut windows) = WINDOWS.lock() else {
        return false;
    };
    let windows = windows.get_or_insert_with(HashMap::new);
    if windows.contains_key(&window) {
        return false;
    }
    windows.insert(
        window,
        Attached {
            router: Router::default(),
            gui: Gui::new(),
        },
    );
    if let Ok(mut handles) = HANDLES.lock() {
        handles.push(window);
    }
    true
}

/// The window is going away.
pub fn forget(window: isize) {
    if let Ok(mut handles) = HANDLES.lock() {
        handles.retain(|&h| h != window);
    }
    if let Ok(mut windows) = WINDOWS.lock()
        && let Some(windows) = windows.as_mut()
    {
        windows.remove(&window);
    }
    if let Ok(mut repaints) = REPAINTS.lock() {
        repaints.retain(|r| r.window != window);
    }
    crate::anchor::forget(window);
    crate::shift::set(window, None);
}

/// A redraw asked for and not seen yet.
struct Repaint {
    window: isize,
    /// When to ask the app, if we haven't.
    due: Option<Instant>,
    /// When we last asked. It may never answer: a window that's hidden isn't
    /// drawn.
    asked: Option<Instant>,
}

static REPAINTS: Mutex<Vec<Repaint>> = Mutex::new(Vec::new());
static WAKE: Condvar = Condvar::new();

/// How long an unanswered request keeps others from being sent.
const UNANSWERED: Duration = Duration::from_millis(250);
/// The least time before the overlay redraws on its own, about one frame.
const FRAME: Duration = Duration::from_millis(16);

/// Asks for one window to be drawn again soon, from any thread. Several
/// requests before it happens make one.
pub fn post_repaint(window: isize) {
    let ask = REPAINTS.lock().is_ok_and(|mut repaints| {
        let now = Instant::now();
        let repaint = entry(&mut repaints, window);
        repaint.due = None;
        let waiting = repaint.asked.is_some_and(|t| now - t < UNANSWERED);
        if waiting {
            // That one will show this too; in case it never comes, ask again.
            repaint.due = Some(now);
            start_timer();
            WAKE.notify_one();
        } else {
            repaint.asked = Some(now);
        }
        !waiting
    });
    if ask {
        x11::expose(window);
    }
}

fn entry(repaints: &mut Vec<Repaint>, window: isize) -> &mut Repaint {
    let at = repaints
        .iter()
        .position(|r| r.window == window)
        .unwrap_or_else(|| {
            repaints.push(Repaint {
                window,
                due: None,
                asked: None,
            });
            repaints.len() - 1
        });
    &mut repaints[at]
}

/// The app is presenting a frame, which the overlay is about to be drawn on.
pub fn presented(window: isize) {
    if let Ok(mut repaints) = REPAINTS.lock()
        && let Some(repaint) = repaints.iter_mut().find(|r| r.window == window)
    {
        repaint.asked = None;
        // This frame shows whatever was waiting for one.
        repaint.due = None;
    }
}

/// Redraws the window after `delay`, for egui's animations and delayed
/// tooltips. A later call replaces it.
pub fn schedule_repaint(window: isize, delay: Duration) {
    start_timer();
    if let Ok(mut repaints) = REPAINTS.lock() {
        entry(&mut repaints, window).due = Some(Instant::now() + delay.max(FRAME));
        WAKE.notify_one();
    }
}

fn start_timer() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if !STARTED.swap(true, Ordering::Relaxed) {
        std::thread::spawn(timer);
    }
}

/// Asks for scheduled redraws when they're due.
fn timer() {
    let Ok(mut repaints) = REPAINTS.lock() else {
        return;
    };
    loop {
        let now = Instant::now();
        let mut next = Duration::from_secs(1);
        let mut ask = Vec::new();
        for r in repaints.iter_mut() {
            let Some(due) = r.due else { continue };
            // Behind a request the app hasn't answered.
            let due = match r.asked {
                Some(asked) => due.max(asked + UNANSWERED),
                None => due,
            };
            if due <= now {
                r.due = None;
                r.asked = Some(now);
                ask.push(r.window);
            } else {
                next = next.min(due - now);
            }
        }
        if !ask.is_empty() {
            drop(repaints);
            for window in ask {
                x11::expose(window);
            }
            repaints = match REPAINTS.lock() {
                Ok(repaints) => repaints,
                Err(_) => return,
            };
            continue;
        }
        repaints = match WAKE.wait_timeout(repaints, next) {
            Ok((repaints, _)) => repaints,
            Err(_) => return,
        };
    }
}

/// Asks every window to redraw the overlay, from any thread: the proxy link
/// calls it when what the panel shows has changed.
pub fn wake_all() {
    if visible() {
        repaint_all();
    }
}

/// Redraws every window from any thread, whether or not the overlay is
/// shown: a theme change has to reach the app's frames either way.
pub fn repaint_all() {
    for window in handles() {
        post_repaint(window);
    }
}

/// Closes the app's open menu, by pressing Escape in each window as far as
/// the app can tell. The overlay took the click that chose our own row in
/// it, so the app never saw one and would leave its menu open.
pub fn close_app_menus() {
    for window in handles() {
        x11::press_escape(window);
    }
}

/// Shows or hides the overlay in every window.
pub fn toggle() {
    let now = !VISIBLE.fetch_xor(true, Ordering::Relaxed);
    log!("overlay {}", if now { "shown" } else { "hidden" });
    if now {
        // Shown with the panel open, so it's reachable without a docked
        // button.
        crate::gui::open_panel();
        crate::anchor::refresh();
    }
    for window in handles() {
        if !now {
            with(window, |w| {
                if w.router.hide() {
                    w.gui.push(egui::Event::PointerGone);
                }
                w.gui.stop_typing();
            });
        }
        post_repaint(window);
    }
}
