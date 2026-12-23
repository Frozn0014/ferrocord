//! Finds the app's controls that the overlay's docked buttons sit beside,
//! through UI Automation (see `dock`).
//!
//! GPUI exposes its UI to UI Automation through AccessKit, and Phoenix gives
//! many controls a stable `AutomationId` (`tb-pins` for the channel header's
//! Pinned Messages button). AccessKit only builds its tree once a client has
//! asked for it, and then on each frame, so the first look may find nothing
//! and a later one does.
//!
//! The looking happens on a thread of its own: Microsoft says a UI
//! Automation client mustn't run on the UI thread of the window it reads,
//! and here that thread is the app's. It runs only while the overlay is
//! shown: soon after the app presents a frame (its layout may have moved),
//! at most every [`MIN_INTERVAL`], and every [`HEARTBEAT`] otherwise. A
//! second thread keeps the marks on messages as those scroll (`follow`). What
//! it finds is kept in screen pixels, so moving the window needs no new
//! look, and when it changes the window is asked to redraw the overlay. No
//! lock is held during a UI Automation call, so the UI thread, which
//! answers those calls, never waits on this one.
//!
//! On Linux the same tree comes over AT-SPI instead (`atspi`), where an
//! `AutomationId` is called an `AccessibleId`, and positions are kept in the
//! window's pixels rather than the screen's.

mod actions;
#[cfg(windows)]
mod follow;
#[cfg(windows)]
mod frames;

#[cfg(windows)]
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::Win32::Foundation::{HWND, RECT};
#[cfg(windows)]
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
#[cfg(windows)]
use windows::Win32::System::Variant::VARIANT;
#[cfg(windows)]
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest,
    IUIAutomationCondition, IUIAutomationElement, TreeScope_Children, TreeScope_Descendants,
    TreeScope_Subtree, UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId,
    UIA_ButtonControlTypeId, UIA_ControlTypePropertyId, UIA_ListControlTypeId,
    UIA_MenuControlTypeId, UIA_NamePropertyId, UIA_TitleBarControlTypeId,
};
#[cfg(windows)]
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
#[cfg(windows)]
use windows::core::{Interface, Result};

#[cfg(target_os = "linux")]
mod atspi;
#[cfg(target_os = "linux")]
use atspi::Client;

use ferrocord_core::link::EmojiQuery;

#[cfg(windows)]
use crate::dock::{self, WORKSPACE_ID};
use crate::dock::{Dock, Found, Locate, Rect, Tone};
use crate::log::log;
use crate::window;

#[cfg(windows)]
use actions::Finders;
use actions::{Cells, GifClick};
pub use actions::{emoji_text, menu_emoji, take_gif_click};

/// The least time between two looks.
const MIN_INTERVAL: Duration = Duration::from_millis(200);
/// The least time between two while messages scroll, which `follow` sees to.
const SCROLL_INTERVAL: Duration = Duration::from_secs(1);
/// How long after the last movement they still count as scrolling.
/// The app's word on where they are comes that much later.
const SCROLL_ENDS: Duration = Duration::from_millis(300);
/// How often to check for menus while one is open: each frame, so the
/// member list moves back as soon as it goes. Cheap then: the tree holds
/// only the menu.
const MENU_POLL: Duration = Duration::from_millis(16);
/// How often to check for one just after a click. Slower, as without a
/// menu the search walks the whole tree, which keeps the app's UI thread
/// busy (some 15 ms each time).
const MENU_WAIT: Duration = Duration::from_millis(50);
/// How long after a click menus are checked for.
const MENU_WATCH: Duration = Duration::from_millis(700);
/// How often to look when the app isn't presenting.
const HEARTBEAT: Duration = Duration::from_secs(1);
/// How long one UI Automation call may wait for the app's UI thread.
#[cfg(windows)]
const TIMEOUT_MS: u32 = 1000;
/// Look for at most this many of each kind of message the overlay marks
/// (deleted, with keywords, edited), the newest. More than fit on a screen.
const MARKS_LOOKED_FOR: usize = 200;
/// The name Phoenix gives the toolbar over a message (Reply, Forward,
/// More). shortcut: it's the English name, and names are translated; find
/// the toolbar by its place in the message instead if that matters.
const MESSAGE_ACTIONS: &str = "Message Actions";
/// The name Phoenix gives the member list, which has no `AutomationId`.
/// shortcut: English, like [`MESSAGE_ACTIONS`]; the group around it is
/// "Members list for <channel>", if a translation needs telling apart.
const MEMBERS: &str = "Members";

type Docks = HashMap<Dock, Found>;

/// What the overlay marks on the messages in one window, in screen pixels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// Parts of messages' text to recolour, each with its colour.
    pub tinted: Vec<(Rect, Tone)>,
    /// The whole of each deleted message kept on screen, with its id.
    pub ghost_messages: Vec<(String, Rect)>,
    /// The deleted message whose toolbar the Clear button sits by.
    pub toolbar_ghost: Option<String>,
    /// The whole of each message with one of your keywords, in view.
    pub keyword_messages: Vec<Rect>,
    /// The "(edited)" label of each edited message whose earlier versions
    /// are known, with the message's id.
    pub edited: Vec<(String, Rect)>,
    /// The toolbars over messages, which nothing the overlay adds covers.
    pub toolbars: Vec<Rect>,
    /// How many characters are selected and how many there are in the message
    /// box (CharacterCounter).
    pub typed: Option<(usize, usize)>,
}

struct State {
    /// Something may have moved since the last look.
    dirty: bool,
    /// The app drew something since messages were last followed.
    #[cfg(windows)]
    drew: bool,
    /// When messages last moved, or the wheel turned.
    scrolled: Option<Instant>,
    /// The buttons of the bars over each window's messages, and the window's
    /// own.
    bars: BTreeMap<isize, Vec<Rect>>,
    found: BTreeMap<isize, Docks>,
    seen: BTreeMap<isize, Seen>,
    /// The deleted message kept on screen that the last right-click was on,
    /// so the menu it opens gets a row that clears it.
    menu_ghost: Option<String>,
    /// Where the menus open in each window are (a right-click's, say), in
    /// screen pixels, as last seen.
    menus: BTreeMap<isize, Vec<Rect>>,
    /// Until when to check for menus each frame, after a click.
    menu_watch: Option<Instant>,
    /// The last click.
    clicked: Option<Instant>,
    /// What each window's open emoji or GIF picker shows.
    cells: BTreeMap<isize, Cells>,
    /// The emoji the last right-click was on, and when that was.
    menu_emoji: Option<(EmojiQuery, Instant)>,
    /// A GIF whose link is to go into the message box.
    gif_click: Option<GifClick>,
}

static STATE: Mutex<State> = Mutex::new(State {
    dirty: false,
    #[cfg(windows)]
    drew: false,
    scrolled: None,
    bars: BTreeMap::new(),
    found: BTreeMap::new(),
    seen: BTreeMap::new(),
    menu_ghost: None,
    menus: BTreeMap::new(),
    menu_watch: None,
    clicked: None,
    cells: BTreeMap::new(),
    menu_emoji: None,
    gif_click: None,
});

/// Where the window's open menus (a right-click's and its submenus) or
/// popups (the inbox, a dialog, a settings page) were at the last look, in
/// screen pixels. The app draws them where they fall, so the member list is
/// moved around them, not with them, and nothing is drawn over them.
pub fn open_menus(hwnd: isize) -> Vec<Rect> {
    STATE
        .lock()
        .ok()
        .and_then(|s| s.menus.get(&hwnd).cloned())
        .unwrap_or_default()
}

/// Whether `r` (screen pixels) is under a menu or popup open over the app,
/// where the overlay draws nothing: what's under it can't be seen.
pub fn covered(covers: &[Rect], r: &Rect) -> bool {
    covers.iter().any(|c| c.overlaps(r))
}

/// What one look found in a window.
struct Look {
    docks: Docks,
    /// `None` while a menu is open, when the tree shows only the menu and
    /// what was last seen still holds.
    seen: Option<Seen>,
    /// The channel whose messages are on screen, if any are.
    channel: Option<String>,
    /// Where the open menus are (a submenu is a second one), in screen
    /// pixels; empty if none is open.
    menus: Vec<Rect>,
    /// What the open picker shows; `None` while a menu hides it.
    cells: Option<Cells>,
}

/// Called when the app's window got a right-click at `x`, `y` (screen
/// pixels), before the app opens its menu for it.
pub fn right_clicked(x: i32, y: i32) {
    if let Ok(mut state) = STATE.lock() {
        state.menu_ghost = state
            .seen
            .values()
            .flat_map(|s| &s.ghost_messages)
            .find(|(_, r)| r.left <= x && x < r.right && r.top <= y && y < r.bottom)
            .map(|(id, _)| id.clone());
        actions::emoji_right_clicked(&mut state, x, y);
    }
    refresh();
}

/// The deleted message the open menu's "Clear" row is for: the one last
/// right-clicked.
pub fn menu_ghost() -> Option<String> {
    STATE.lock().ok().and_then(|s| s.menu_ghost.clone())
}

/// The deleted message the toolbar's Clear button is for, in any window.
pub fn toolbar_ghost() -> Option<String> {
    STATE
        .lock()
        .ok()
        .and_then(|s| s.seen.values().find_map(|seen| seen.toolbar_ghost.clone()))
}
static WAKE: Condvar = Condvar::new();

/// Starts the thread, once. It does nothing until the overlay is shown.
pub fn start() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if !STARTED.swap(true, Ordering::Relaxed) {
        std::thread::spawn(run);
        #[cfg(windows)]
        std::thread::spawn(follow::run);
    }
}

/// Asks for a look soon: the app presented a frame, or the overlay was just
/// shown.
pub fn refresh() {
    if let Ok(mut state) = STATE.lock() {
        state.dirty = true;
        WAKE.notify_one();
        #[cfg(windows)]
        {
            state.drew = true;
            follow::WAKE.notify_one();
        }
    }
}

/// Called when the wheel turned over the app: messages may be about to move.
#[cfg(windows)]
pub fn scrolled() {
    if let Ok(mut state) = STATE.lock() {
        state.scrolled = Some(Instant::now());
        follow::WAKE.notify_one();
    }
}

/// What was last found for the window's docks, in screen pixels.
pub fn found(hwnd: isize) -> Docks {
    STATE
        .lock()
        .ok()
        .and_then(|state| state.found.get(&hwnd).cloned())
        .unwrap_or_default()
}

/// What the overlay marks on the window's messages, as last seen.
pub fn seen(hwnd: isize) -> Seen {
    STATE
        .lock()
        .ok()
        .and_then(|state| state.seen.get(&hwnd).cloned())
        .unwrap_or_default()
}

/// The parts of the window's messages to recolour, in screen pixels, as
/// last seen.
pub fn tinted(hwnd: isize) -> Vec<(Rect, Tone)> {
    STATE
        .lock()
        .ok()
        .and_then(|state| state.seen.get(&hwnd).map(|s| s.tinted.clone()))
        .unwrap_or_default()
}

/// Whether any window has messages on screen to recolour.
#[cfg(windows)]
pub fn any_tinted() -> bool {
    STATE
        .lock()
        .is_ok_and(|state| state.seen.values().any(|s| !s.tinted.is_empty()))
}

/// Forgets a window that's going away.
pub fn forget(hwnd: isize) {
    if let Ok(mut state) = STATE.lock() {
        state.found.remove(&hwnd);
        state.seen.remove(&hwnd);
        state.menus.remove(&hwnd);
        state.cells.remove(&hwnd);
        state.bars.remove(&hwnd);
    }
}

fn run() {
    let result = std::panic::catch_unwind(|| {
        let mut client = None;
        let mut last_look: Option<Instant> = None;
        // How long the last round of questions took.
        let mut took = Duration::ZERO;
        loop {
            // While menus are watched the loop runs each frame, checking only
            // for menus between the full looks.
            let watched = watching_menus();
            if watched {
                let every = if any_menu() { MENU_POLL } else { MENU_WAIT };
                std::thread::sleep(every.max(rest(took)));
            } else {
                wait(last_look, rest(took));
                if watching_menus() {
                    continue;
                }
            }
            if !window::visible() {
                continue;
            }
            if client.is_none() {
                match Client::new() {
                    Ok(made) => client = Some(made),
                    Err(e) => {
                        log!(
                            "couldn't start reading the app's controls, so no docked buttons: {e}"
                        );
                        return;
                    }
                }
            }
            let client = client.as_ref().expect("made above");
            actions::paste_gif(client);
            // Watching, a full look still waits for the app to present and for
            // its interval; otherwise `wait` saw to both.
            let due =
                !watched || (last_look.is_none_or(|t| t.elapsed() >= MIN_INTERVAL) && take_dirty());
            let asked = Instant::now();
            for hwnd in window::handles() {
                if due {
                    look(client, hwnd);
                } else {
                    check_menus(client, hwnd);
                }
            }
            took = asked.elapsed();
            if due {
                last_look = Some(Instant::now());
            }
        }
    });
    if result.is_err() {
        log!("the anchor thread panicked; docked buttons are off");
        if let Ok(mut state) = STATE.lock() {
            state.found.clear();
            state.seen.clear();
        }
        window::wake_all();
    }
}

/// How long to leave the app alone after questions that took `took`. Over
/// AT-SPI a big tree takes many of them, so there they get a fifth of the
/// time at most.
fn rest(took: Duration) -> Duration {
    if cfg!(target_os = "linux") {
        took * 4
    } else {
        Duration::ZERO
    }
}

/// Checks for menus each frame for a while: a click may have opened or
/// closed one.
pub fn watch_menus() {
    if let Ok(mut state) = STATE.lock() {
        state.menu_watch = Some(Instant::now() + MENU_WATCH);
        state.clicked = Some(Instant::now());
        WAKE.notify_one();
    }
}

/// Whether menus are checked for each frame: one is open, or a click was
/// just made.
fn watching_menus() -> bool {
    STATE.lock().is_ok_and(|s| s.watching_menus())
}

/// Whether a menu is open in any window, as last seen.
fn any_menu() -> bool {
    STATE.lock().is_ok_and(|s| !s.menus.is_empty())
}

/// Takes the request for a look, if there is one.
fn take_dirty() -> bool {
    STATE.lock().is_ok_and(|mut s| std::mem::take(&mut s.dirty))
}

impl State {
    fn watching_menus(&self) -> bool {
        !self.menus.is_empty() || self.menu_watch.is_some_and(|until| Instant::now() < until)
    }

    /// Whether messages are scrolling, as far as is known. Only the Windows
    /// client follows them.
    fn scrolling(&self) -> bool {
        cfg!(windows) && self.scrolled.is_some_and(|t| t.elapsed() < SCROLL_ENDS)
    }
}

/// Keeps what was seen on the window's messages, and redraws the overlay if
/// it changed. While something is open over the app, only a full look says.
#[cfg(windows)]
fn put(hwnd: isize, mut seen: Seen, clear: Option<Found>) {
    let changed = STATE.lock().is_ok_and(|mut state| {
        if state.menus.contains_key(&hwnd) {
            return false;
        }
        let old = state.seen.entry(hwnd).or_default();
        seen.typed = old.typed;
        let mut changed = *old != seen;
        *old = seen;
        if let Some(docks) = state.found.get_mut(&hwnd) {
            changed |= docks.get(&Dock::Clear) != clear.as_ref();
            match clear {
                Some(found) => docks.insert(Dock::Clear, found),
                None => docks.remove(&Dock::Clear),
            };
        }
        changed
    });
    if changed {
        window::post_repaint(hwnd);
    }
}

/// Checks only for menus in the window, and keeps what's found: quick
/// enough to run each frame, so the member list moves around a menu as it
/// opens and back as it closes.
fn check_menus(client: &Client, hwnd: isize) {
    let menus = client.covering(hwnd).unwrap_or_default();
    let changed = STATE.lock().is_ok_and(|mut state| {
        let old = if menus.is_empty() {
            actions::menu_closed(&mut state);
            state.menus.remove(&hwnd)
        } else {
            state.menus.insert(hwnd, menus.clone())
        };
        old.unwrap_or_default() != menus
    });
    if changed {
        window::post_repaint(hwnd);
        // What the menu hid is in the tree again, or the menu's own row.
        refresh();
    }
}

/// Waits until a look is asked for and due, for the heartbeat, or until menus
/// come to be watched. `rest`: the least time since the last look.
fn wait(last_look: Option<Instant>, rest: Duration) {
    let start = Instant::now();
    let Ok(mut state) = STATE.lock() else {
        std::thread::sleep(HEARTBEAT);
        return;
    };
    loop {
        if state.watching_menus() {
            return;
        }
        let scrolling = state.scrolling();
        let interval = if scrolling {
            SCROLL_INTERVAL
        } else {
            MIN_INTERVAL
        };
        let look_at = match last_look {
            _ if !state.dirty => start + HEARTBEAT,
            Some(last) => last + interval.max(rest),
            None => start,
        };
        let now = Instant::now();
        if now >= look_at {
            state.dirty = false;
            return;
        }
        let mut time = look_at - now;
        if scrolling {
            // It may be due sooner once they stop.
            time = time.min(SCROLL_ENDS);
        }
        match WAKE.wait_timeout(state, time) {
            Ok((woken, _)) => state = woken,
            Err(_) => return,
        }
    }
}

/// Looks for the window's docks and marked messages and keeps what's found.
/// If it changed, the window redraws the overlay.
fn look(client: &Client, hwnd: isize) {
    let began = Instant::now();
    let menu_for_ghost = STATE.lock().is_ok_and(|s| s.menu_ghost.is_some());
    let Look {
        docks,
        seen,
        channel,
        menus,
        cells,
    } = match client.find(hwnd, menu_for_ghost) {
        Ok(found) => found,
        Err(e) => {
            // The window may be closing, or its tree not built yet.
            log_once(
                hwnd,
                &format!("couldn't read window {hwnd:#x}'s controls: {e}"),
            );
            Look {
                docks: Docks::new(),
                seen: Some(Seen::default()),
                channel: None,
                menus: Vec::new(),
                cells: Some(Cells::default()),
            }
        }
    };
    if let Some(channel) = channel {
        crate::link::viewing(&channel);
    }
    let changed = STATE.lock().is_ok_and(|mut state| {
        match cells {
            Some(cells) if cells == Cells::default() => {
                state.cells.remove(&hwnd);
            }
            Some(cells) => {
                state.cells.insert(hwnd, cells);
            }
            None => {}
        }
        if menus.is_empty() {
            actions::menu_closed(&mut state);
        }
        // `seen` is held back while a menu is open.
        let menu_open = !menus.is_empty();
        let old_menus = if menu_open {
            state.menus.insert(hwnd, menus.clone())
        } else {
            state.menus.remove(&hwnd)
        };
        let mut seen_changed = old_menus.unwrap_or_default() != menus;
        // And so are the docks: the tree shows only the menu, but the
        // controls are still on screen. Those that come and go with the
        // pointer go.
        let mut docks = docks;
        if menu_open && let Some(old) = state.found.get(&hwnd) {
            for (&dock, found) in old {
                let fleeting =
                    matches!(dock.locate(), Locate::MessageActions | Locate::ContextMenu);
                if !fleeting {
                    docks.entry(dock).or_insert_with(|| found.clone());
                }
            }
        }
        if let Some(mut seen) = seen {
            if state.scrolled.is_some_and(|t| t >= began) {
                // The messages moved meanwhile, and `follow` knows better.
                let typed = seen.typed;
                seen = state.seen.get(&hwnd).cloned().unwrap_or_default();
                seen.typed = typed;
                docks.remove(&Dock::Clear);
                if let Some(clear) = state.found.get(&hwnd).and_then(|f| f.get(&Dock::Clear)) {
                    docks.insert(Dock::Clear, clear.clone());
                }
            }
            seen_changed |= state
                .seen
                .get(&hwnd)
                .map_or(seen != Seen::default(), |s| *s != seen);
            if seen_changed {
                state.seen.insert(hwnd, seen);
            }
        }
        let old = state.found.get(&hwnd);
        if old == Some(&docks) || (old.is_none() && docks.is_empty()) {
            return seen_changed;
        }
        // The message toolbar and menu come and go with the pointer; not
        // logged.
        for dock in Dock::ALL
            .into_iter()
            .filter(|&d| d.locate() != Locate::MessageActions && d.locate() != Locate::ContextMenu)
        {
            let was = old.is_some_and(|o| o.contains_key(&dock));
            let is = docks.contains_key(&dock);
            if was != is {
                log!(
                    "{dock:?} anchor {} in window {hwnd:#x}",
                    if is { "found" } else { "gone" }
                );
            }
        }
        state.found.insert(hwnd, docks);
        true
    });
    if changed {
        window::post_repaint(hwnd);
    }
}

/// Logs what a popup looks like in the tree (control type, id, bounds of
/// the tree's top level), once for each new kind, to see what Phoenix
/// shows.
fn log_popups(described: &[String]) {
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let shape: Vec<String> = described
        .iter()
        .map(|d| {
            d.split_once(" Rect")
                .map_or(d.as_str(), |(kind, _)| kind)
                .to_owned()
        })
        .collect();
    let key = shape.join(" | ");
    let Ok(mut seen) = SEEN.lock() else { return };
    if !seen.contains(&key) {
        log!(
            "a popup covers the app; the tree's top level: {}",
            described.join(" | ")
        );
        seen.push(key);
    }
}

/// Logs a failure only when it differs from the window's last one.
fn log_once(hwnd: isize, message: &str) {
    static LAST: Mutex<Option<(isize, String)>> = Mutex::new(None);
    let Ok(mut last) = LAST.lock() else { return };
    if last
        .as_ref()
        .is_some_and(|(h, m)| *h == hwnd && m == message)
    {
        return;
    }
    log!("{message}");
    *last = Some((hwnd, message.to_owned()));
}

/// A UI Automation client, made on this thread and used only here.
#[cfg(windows)]
struct Client {
    uia: IUIAutomation,
    /// Fetches bounding rectangles along with the elements found, in the
    /// same call.
    cache: IUIAutomationCacheRequest,
    everything: IUIAutomationCondition,
    /// Matches the workspace pane, whose children include the title bar's
    /// buttons.
    workspace: IUIAutomationCondition,
    /// One condition per dock found by `AutomationId`.
    conditions: Vec<(Dock, IUIAutomationCondition)>,
    /// Matches an open menu, such as the one a right-click opens.
    menu: IUIAutomationCondition,
    /// Matches the member list.
    members: IUIAutomationCondition,
    /// Matches any list, the messages' among them.
    lists: IUIAutomationCondition,
    /// Fetches a list with everything in it, names too, in the same call.
    whole_list: IUIAutomationCacheRequest,
    finders: Finders,
}

/// The message id in the `AutomationId` Phoenix gives a whole message,
/// `chat-messages-<channel>-<message>`.
fn message_id(automation_id: &str) -> Option<&str> {
    automation_id
        .strip_prefix("chat-messages-")?
        .rsplit_once('-')
        .map(|(_, message)| message)
}

/// The channel id in the `AutomationId` Phoenix gives a whole message,
/// `chat-messages-<channel>-<message>`.
fn channel_id(automation_id: &str) -> Option<&str> {
    automation_id
        .strip_prefix("chat-messages-")?
        .rsplit_once('-')
        .map(|(channel, _)| channel)
        .filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit()))
}

/// How many rows from the bottom of a list to try for a message: the last
/// may be a divider or the typing line.
#[cfg(target_os = "linux")]
const ROWS_TRIED: usize = 4;

/// The messages to look for, each list newest first.
#[derive(Default)]
struct Wanted {
    /// Deleted messages kept on screen.
    ghosts: Vec<String>,
    /// Messages with your keywords.
    keywords: Vec<String>,
    /// Edited messages whose earlier versions are known.
    edited: Vec<String>,
}

/// What a found element is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Mark {
    /// A message's text, to recolour.
    Content(Tone, String),
    /// The "(edited)" label of the message with this id.
    Edited(String),
}

impl Wanted {
    #[cfg(windows)]
    fn is_empty(&self) -> bool {
        self.ghosts.is_empty() && self.keywords.is_empty() && self.edited.is_empty()
    }

    /// What the element with this `AutomationId` is, if it's one we want.
    fn mark(&self, automation_id: &str) -> Option<Mark> {
        if let Some(id) = automation_id.strip_prefix("message-content-") {
            let has = |list: &[String]| list.iter().any(|w| w == id);
            if has(&self.ghosts) {
                Some(Mark::Content(Tone::Deleted, id.to_owned()))
            } else if has(&self.keywords) {
                Some(Mark::Content(Tone::Keyword, id.to_owned()))
            } else {
                None
            }
        } else {
            let id = automation_id.strip_prefix("edited-")?;
            self.edited
                .iter()
                .any(|w| w == id)
                .then(|| Mark::Edited(id.to_owned()))
        }
    }
}

/// The messages to look for, from what the proxy sent.
fn wanted() -> Wanted {
    crate::link::with(|history, _| Wanted {
        ghosts: history
            .ghost_ids()
            .take(MARKS_LOOKED_FOR)
            .map(str::to_owned)
            .collect(),
        keywords: history
            .keyword_ids()
            .take(MARKS_LOOKED_FOR)
            .map(str::to_owned)
            .collect(),
        edited: history
            .edited_ids()
            .into_iter()
            .take(MARKS_LOOKED_FOR)
            .map(str::to_owned)
            .collect(),
    })
    .unwrap_or_default()
}

#[cfg(windows)]
impl Client {
    /// Where the menus and popups open in the window are.
    fn covering(&self, hwnd: isize) -> Result<Vec<Rect>> {
        // SAFETY: a plain COM call; a stale window fails with an error.
        let root = unsafe { self.uia.ElementFromHandle(HWND(hwnd as _)) }?;
        let covers = self.covers(&root)?;
        if covers.is_empty() {
            self.uncovered();
        } else {
            self.trust(&root);
        }
        Ok(covers)
    }

    fn new() -> Result<Client> {
        // SAFETY: plain COM calls on a thread of our own, which joins the
        // multithreaded apartment for its whole life.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            // UI Automation reports physical pixels to a thread that's
            // per-monitor aware, and those are what the window's client area
            // is measured in.
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
                let _ = uia2.SetConnectionTimeout(TIMEOUT_MS);
                let _ = uia2.SetTransactionTimeout(TIMEOUT_MS);
            }
            let cache = uia.CreateCacheRequest()?;
            cache.AddProperty(UIA_BoundingRectanglePropertyId)?;
            cache.AddProperty(UIA_ControlTypePropertyId)?;
            // Says which message a `chat-messages-…` group is.
            cache.AddProperty(UIA_AutomationIdPropertyId)?;
            let whole_list = cache.Clone()?;
            whole_list.AddProperty(UIA_NamePropertyId)?;
            whole_list.SetTreeScope(TreeScope_Subtree)?;
            let everything = uia.CreateTrueCondition()?;
            let by_id = |id: &str| {
                uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(id))
            };
            let workspace = by_id(WORKSPACE_ID)?;
            let conditions = Dock::ALL
                .into_iter()
                .filter_map(|dock| match dock.locate() {
                    Locate::Id(id) => Some(by_id(id).map(|c| (dock, c))),
                    Locate::TitleBar
                    | Locate::MessageActions
                    | Locate::ContextMenu
                    | Locate::MemberList => None,
                })
                .collect::<Result<_>>()?;
            let menu = uia.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_MenuControlTypeId.0),
            )?;
            let members = uia.CreateAndCondition(
                &uia.CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(MEMBERS))?,
                &uia.CreatePropertyCondition(
                    UIA_ControlTypePropertyId,
                    &VARIANT::from(UIA_ListControlTypeId.0),
                )?,
            )?;
            let lists = uia.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_ListControlTypeId.0),
            )?;
            let finders = Finders::new(&uia)?;
            log!("UI Automation client ready");
            Ok(Client {
                uia,
                cache,
                everything,
                workspace,
                conditions,
                menu,
                members,
                lists,
                whole_list,
                finders,
            })
        }
    }

    /// Finds each dock's anchor in the window, with its siblings and its
    /// parent's bounds, and the parts of the deleted messages on screen to
    /// draw in red. A dock whose anchor isn't there is left out.
    /// `menu_for_ghost`: the last right-click was on a deleted message, so an
    /// open message menu gets the "Clear history" row.
    fn find(&self, hwnd: isize, menu_for_ghost: bool) -> Result<Look> {
        // SAFETY: plain COM calls; a stale window or element fails with an
        // error.
        unsafe {
            let root = self.uia.ElementFromHandle(HWND(hwnd as _))?;
            let walker = self.uia.RawViewWalker()?;
            let mut docks = Docks::new();
            let features = crate::config::features();
            let in_call =
                crate::link::with(|history, connected| connected && history.call.is_some());
            // Two docks by one control need one search.
            let mut by_place: Vec<(Locate, Option<Found>)> = Vec::new();
            for (dock, condition) in &self.conditions {
                // Each search walks the whole tree, so none for nothing.
                let wanted = match dock {
                    Dock::Typing => features.typing_button,
                    Dock::Counter => features.character_counter,
                    Dock::Call => features.call_timer && in_call == Some(true),
                    _ => true,
                };
                if !wanted {
                    continue;
                }
                if let Some((_, found)) = by_place.iter().find(|(l, _)| *l == dock.locate()) {
                    if let Some(found) = found {
                        docks.insert(*dock, found.clone());
                    }
                    continue;
                }
                // Not found comes back as an error too.
                let Ok(anchor) =
                    root.FindFirstBuildCache(TreeScope_Descendants, condition, &self.cache)
                else {
                    by_place.push((dock.locate(), None));
                    continue;
                };
                let parent = walker.GetParentElementBuildCache(&anchor, &self.cache)?;
                let siblings =
                    parent.FindAllBuildCache(TreeScope_Children, &self.everything, &self.cache)?;
                let mut obstacles = Vec::new();
                for i in 0..siblings.Length()? {
                    obstacles.push(bounds(&siblings.GetElement(i)?)?);
                }
                let found = Found {
                    anchor: bounds(&anchor)?,
                    obstacles,
                    bounds: bounds(&parent)?,
                };
                by_place.push((dock.locate(), Some(found.clone())));
                docks.insert(*dock, found);
            }
            if Dock::ALL.iter().any(|d| d.locate() == Locate::TitleBar)
                && let Some(found) = self.title_bar(&root)?
            {
                for dock in Dock::ALL {
                    if dock.locate() == Locate::TitleBar {
                        docks.insert(dock, found.clone());
                    }
                }
            }
            // Not worth losing the other docks over.
            if let Ok(Some(found)) = self.member_list(&root) {
                docks.insert(Dock::MemberStats, found);
            }
            // While a menu is open the tree holds only it: the messages are
            // gone from it, but not from the screen.
            if let Ok(menu) =
                root.FindFirstBuildCache(TreeScope_Descendants, &self.menu, &self.cache)
            {
                let of_message = self.is_message_menu(&menu)?;
                let row = if of_message {
                    menu_for_ghost.then_some(Dock::MenuClear)
                } else {
                    actions::menu_emoji().map(|_| Dock::MenuEmoji)
                };
                if let Some(row) = row {
                    let window = match root.FindFirstBuildCache(
                        TreeScope_Children,
                        &self.workspace,
                        &self.cache,
                    ) {
                        Ok(workspace) => bounds(&workspace)?,
                        Err(_) => {
                            let r = root.CurrentBoundingRectangle()?;
                            Rect {
                                left: r.left,
                                top: r.top,
                                right: r.right,
                                bottom: r.bottom,
                            }
                        }
                    };
                    docks.insert(
                        row,
                        Found {
                            anchor: bounds(&menu)?,
                            obstacles: Vec::new(),
                            bounds: window,
                        },
                    );
                }
                return Ok(Look {
                    docks,
                    seen: None,
                    channel: None,
                    menus: self.covers(&root)?,
                    cells: None,
                });
            }
            // Anything else that opens over the app (the inbox, a dialog, a
            // profile card) may do much the same.
            let popups = self.covers(&root)?;
            let mut cells = Cells::default();
            if popups.is_empty() {
                self.uncovered();
            } else {
                self.trust(&root);
                cells = self.cells(&root).unwrap_or_default();
                if !self.holds_app(&root) {
                    return Ok(Look {
                        docks,
                        seen: None,
                        channel: None,
                        menus: popups,
                        cells: Some(cells),
                    });
                }
            }
            let pages = self.pages(&root)?;
            let bars = self.window_buttons(&root).unwrap_or_default();
            let (mut seen, clear) = follow::arranged(&pages, &bars);
            if let Ok(mut state) = STATE.lock() {
                state.bars.insert(hwnd, bars);
            }
            if let Some(found) = clear {
                docks.insert(Dock::Clear, found);
            }
            if features.character_counter {
                seen.typed = self.typed(&root);
            }
            Ok(Look {
                docks,
                seen: Some(seen),
                channel: pages.into_iter().find_map(|p| p.channel),
                menus: popups,
                cells: Some(cells),
            })
        }
    }

    /// Where the menus and popups open over the app are, the biggest first:
    /// only so many are left out of the member list's shift. They sit at the
    /// top level of the tree, beside the pane holding the app and the
    /// window's own buttons. A full-page one (channel settings, say) covers
    /// the whole window. Quick, unless a menu is big: it looks at one level.
    fn covers(&self, root: &IUIAutomationElement) -> Result<Vec<Rect>> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            let window = root.CurrentBoundingRectangle()?;
            let window = Rect {
                left: window.left,
                top: window.top,
                right: window.right,
                bottom: window.bottom,
            };
            let children =
                root.FindAllBuildCache(TreeScope_Children, &self.everything, &self.cache)?;
            let mut covers = Vec::new();
            let mut described = Vec::new();
            for i in 0..children.Length()? {
                let child = children.GetElement(i)?;
                let kind = child.CachedControlType()?;
                let id = String::from_utf16_lossy(&child.CachedAutomationId()?);
                if id == WORKSPACE_ID
                    || kind == UIA_ButtonControlTypeId
                    || kind == UIA_TitleBarControlTypeId
                {
                    continue;
                }
                let r = bounds(&child)?;
                described.push(format!("{} {id:?} {r:?}", kind.0));
                let whole = if kind == UIA_MenuControlTypeId {
                    self.whole(&child)?
                } else {
                    r
                };
                if !whole.is_tiny() {
                    covers.extend(whole.intersect(&window));
                }
            }
            if !covers.is_empty() {
                log_popups(&described);
            }
            covers.sort_by_key(|r| std::cmp::Reverse(r.width() as i64 * r.height() as i64));
            Ok(covers)
        }
    }

    /// A menu and everything in it, as its own bounds can stop short of its
    /// last rows. Its faint shadow is left out: the list unmoved beside a
    /// menu shows as a seam, which is worse.
    fn whole(&self, menu: &IUIAutomationElement) -> Result<Rect> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            let mut whole = bounds(menu)?;
            let parts =
                menu.FindAllBuildCache(TreeScope_Descendants, &self.everything, &self.cache)?;
            for i in 0..parts.Length()? {
                let part = bounds(&parts.GetElement(i)?)?;
                if !part.is_tiny() {
                    whole = whole.union(&part);
                }
            }
            Ok(whole)
        }
    }

    /// Whether the pane holding the app still does. A dialog, say, empties it
    /// while it's open, though the app is still on screen; the emoji and GIF
    /// pickers don't.
    fn holds_app(&self, root: &IUIAutomationElement) -> bool {
        // SAFETY: plain COM calls; not found comes back as an error.
        unsafe {
            root.FindFirstBuildCache(TreeScope_Children, &self.workspace, &self.cache)
                .and_then(|pane| {
                    pane.FindFirstBuildCache(TreeScope_Children, &self.everything, &self.cache)
                })
                .is_ok()
        }
    }

    /// Whether `menu` is the one a right-click on a message opens: its
    /// items' `AutomationId`s end in `-root-reply`, `-root-copy-text` and
    /// so on.
    fn is_message_menu(&self, menu: &IUIAutomationElement) -> Result<bool> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            let items =
                menu.FindAllBuildCache(TreeScope_Children, &self.everything, &self.cache)?;
            for i in 0..items.Length()? {
                let id = String::from_utf16_lossy(&items.GetElement(i)?.CachedAutomationId()?);
                if id.ends_with("-root-copy-text") || id.ends_with("-root-reply") {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }

    /// The member list. `None` if there's none on screen.
    fn member_list(&self, root: &IUIAutomationElement) -> Result<Option<Found>> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            // Not found comes back as an error too.
            let Ok(list) =
                root.FindFirstBuildCache(TreeScope_Descendants, &self.members, &self.cache)
            else {
                return Ok(None);
            };
            let list = bounds(&list)?;
            Ok((!list.is_tiny()).then(|| Found {
                anchor: list,
                obstacles: Vec::new(),
                bounds: list,
            }))
        }
    }

    /// The title bar's right-hand buttons, from the workspace pane's
    /// children. `None` if there's no workspace or no such buttons.
    fn title_bar(&self, root: &IUIAutomationElement) -> Result<Option<Found>> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            let Ok(workspace) =
                root.FindFirstBuildCache(TreeScope_Children, &self.workspace, &self.cache)
            else {
                return Ok(None);
            };
            let children =
                workspace.FindAllBuildCache(TreeScope_Children, &self.everything, &self.cache)?;
            let mut list = Vec::new();
            for i in 0..children.Length()? {
                let child = children.GetElement(i)?;
                let button = child.CachedControlType()? == UIA_ButtonControlTypeId;
                list.push((bounds(&child)?, button));
            }
            Ok(dock::title_bar(bounds(&workspace)?, &list))
        }
    }
}

/// An element's cached bounding rectangle. Elements with none, such as
/// hidden ones, give an empty one.
#[cfg(windows)]
unsafe fn bounds(element: &IUIAutomationElement) -> Result<Rect> {
    // SAFETY: a plain COM call on a live element; the rectangle was asked
    // for in the cache request.
    let RECT {
        left,
        top,
        right,
        bottom,
    } = unsafe { element.CachedBoundingRectangle()? };
    Ok(Rect {
        left,
        top,
        right,
        bottom,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_ids_come_from_the_whole_message() {
        assert_eq!(
            message_id("chat-messages-1550649785743315065-1583934312183504939"),
            Some("1583934312183504939")
        );
        assert_eq!(message_id("message-content-1583934312183504939"), None);
        assert_eq!(message_id("chat-messages-"), None);
        assert_eq!(
            channel_id("chat-messages-1550649785743315065-1583934312183504939"),
            Some("1550649785743315065")
        );
        assert_eq!(channel_id("message-content-1583934312183504939"), None);
        assert_eq!(channel_id("chat-messages--1"), None);
    }

    #[test]
    fn found_elements_are_told_apart_by_id() {
        let wanted = Wanted {
            ghosts: vec!["1".into()],
            keywords: vec!["1".into(), "2".into()],
            edited: vec!["3".into()],
        };
        // Deleted wins over a keyword in the same message.
        assert_eq!(
            wanted.mark("message-content-1"),
            Some(Mark::Content(Tone::Deleted, "1".into()))
        );
        assert_eq!(
            wanted.mark("message-content-2"),
            Some(Mark::Content(Tone::Keyword, "2".into()))
        );
        assert_eq!(wanted.mark("edited-3"), Some(Mark::Edited("3".into())));
        assert_eq!(wanted.mark("edited-1"), None);
        assert_eq!(wanted.mark("message-content-3"), None);
    }
}
