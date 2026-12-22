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
//! at most every [`MIN_INTERVAL`], and every [`HEARTBEAT`] otherwise. What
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
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::Win32::Foundation::{HWND, POINT, RECT};
#[cfg(windows)]
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
#[cfg(windows)]
use windows::Win32::System::Variant::VARIANT;
#[cfg(windows)]
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest,
    IUIAutomationCondition, IUIAutomationElement, IUIAutomationTreeWalker, TreeScope_Children,
    TreeScope_Descendants, TreeScope_Subtree, UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId, UIA_ControlTypePropertyId,
    UIA_GroupControlTypeId, UIA_ListControlTypeId, UIA_MenuControlTypeId, UIA_NamePropertyId,
    UIA_TitleBarControlTypeId,
};
#[cfg(windows)]
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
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

use actions::Cells;
#[cfg(windows)]
pub use actions::take_gif_click;
#[cfg(windows)]
use actions::{Finders, GifClick};
pub use actions::{emoji_text, menu_emoji};

/// The least time between two looks.
const MIN_INTERVAL: Duration = Duration::from_millis(200);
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
    /// Each mention of someone in a message, with the picture for it.
    pub mentions: Vec<(Rect, String)>,
}

struct State {
    /// Something may have moved since the last look.
    dirty: bool,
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
    #[cfg(windows)]
    gif_click: Option<GifClick>,
}

static STATE: Mutex<State> = Mutex::new(State {
    dirty: false,
    found: BTreeMap::new(),
    seen: BTreeMap::new(),
    menu_ghost: None,
    menus: BTreeMap::new(),
    menu_watch: None,
    clicked: None,
    cells: BTreeMap::new(),
    menu_emoji: None,
    #[cfg(windows)]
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
    }
}

/// Asks for a look soon: the app presented a frame, or the overlay was just
/// shown.
pub fn refresh() {
    if let Ok(mut state) = STATE.lock() {
        state.dirty = true;
        WAKE.notify_one();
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
                wait();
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
            #[cfg(windows)]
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
            if !watching_menus() {
                let since = last_look.map_or(MIN_INTERVAL, |t| t.elapsed());
                pause(MIN_INTERVAL.max(rest(took)).saturating_sub(since));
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
    STATE.lock().is_ok_and(|s| {
        !s.menus.is_empty() || s.menu_watch.is_some_and(|until| Instant::now() < until)
    })
}

/// Whether a menu is open in any window, as last seen.
fn any_menu() -> bool {
    STATE.lock().is_ok_and(|s| !s.menus.is_empty())
}

/// Takes the request for a look, if there is one.
fn take_dirty() -> bool {
    STATE.lock().is_ok_and(|mut s| std::mem::take(&mut s.dirty))
}

/// Sleeps for `time`, or less if menus come to be watched meanwhile.
fn pause(time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end && !watching_menus() {
        std::thread::sleep(MENU_POLL.min(end - Instant::now()));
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

/// Waits until a look is asked for, or for the heartbeat.
fn wait() {
    let Ok(state) = STATE.lock() else {
        std::thread::sleep(HEARTBEAT);
        return;
    };
    let Ok((mut state, _)) = WAKE.wait_timeout_while(state, HEARTBEAT, |s| !s.dirty) else {
        return;
    };
    state.dirty = false;
}

/// Looks for the window's docks and marked messages and keeps what's found.
/// If it changed, the window redraws the overlay.
fn look(client: &Client, hwnd: isize) {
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
        if let Some(seen) = seen {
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
    /// Matches the toolbar over a message.
    actions: IUIAutomationCondition,
    /// Matches an open menu, such as the one a right-click opens.
    menu: IUIAutomationCondition,
    /// Matches the member list.
    members: IUIAutomationCondition,
    /// Matches any list, the messages' among them.
    lists: IUIAutomationCondition,
    /// Matches the elements of the messages the overlay marks (see
    /// [`Client::marked`]), made again only when which ones changes.
    marks: RefCell<Option<(Vec<String>, IUIAutomationCondition)>>,
    finders: Finders,
}

/// The `AutomationId` Phoenix gives a message's text.
#[cfg(windows)]
fn content_id(message_id: &str) -> String {
    format!("message-content-{message_id}")
}

/// The `AutomationId` Phoenix gives a message's "(edited)" label.
#[cfg(windows)]
fn edited_id(message_id: &str) -> String {
    format!("edited-{message_id}")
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
#[derive(Debug, PartialEq, Eq)]
enum Mark {
    /// A message's text, to recolour.
    Content(Tone, String),
    /// The "(edited)" label of the message with this id.
    Edited(String),
}

impl Wanted {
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
            let actions = uia.CreateAndCondition(
                &uia.CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(MESSAGE_ACTIONS))?,
                &uia.CreatePropertyCondition(
                    UIA_ControlTypePropertyId,
                    &VARIANT::from(UIA_GroupControlTypeId.0),
                )?,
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
                actions,
                menu,
                members,
                lists,
                marks: RefCell::new(None),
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
                    menus: self.menus(&root)?,
                    cells: None,
                });
            }
            // Anything else that opens over the app (the inbox, a dialog, a
            // profile card) does much the same: the pane holding the app is
            // emptied while it's open.
            let popups = self.covering_popups(&root)?;
            if !popups.is_empty() {
                self.trust(&root);
                return Ok(Look {
                    docks,
                    seen: None,
                    channel: None,
                    menus: popups,
                    cells: Some(self.cells(&root).unwrap_or_default()),
                });
            }
            self.uncovered();
            // The toolbars over messages, each with its message's bounds, and
            // those over deleted messages kept on screen apart: the Clear
            // button only docks by those.
            let wanted = wanted();
            let mut toolbars = Vec::new();
            let mut ghost_toolbars = Vec::new();
            let mut ghost_toolbar_ids = Vec::new();
            let mut list = None;
            if let Ok(found) =
                root.FindAllBuildCache(TreeScope_Descendants, &self.actions, &self.cache)
            {
                for i in 0..found.Length()? {
                    let toolbar = found.GetElement(i)?;
                    let message = walker.GetParentElementBuildCache(&toolbar, &self.cache)?;
                    if list.is_none() {
                        list = self.message_list(&walker, &message)?;
                    }
                    let pair = (bounds(&toolbar)?, bounds(&message)?);
                    let id = message
                        .CachedAutomationId()
                        .map(|s| String::from_utf16_lossy(&s));
                    if let Some(ghost) = id.ok().and_then(|id| {
                        message_id(&id)
                            .filter(|m| wanted.ghosts.iter().any(|g| g == m))
                            .map(str::to_owned)
                    }) {
                        ghost_toolbars.push(pair);
                        ghost_toolbar_ids.push(ghost);
                    }
                    toolbars.push(pair);
                }
            }
            let marked = self.marked(&root, &wanted)?;
            if list.is_none()
                && let Some((first, _)) = marked.first()
            {
                let message = walker.GetParentElementBuildCache(first, &self.cache)?;
                list = self.message_list(&walker, &message)?;
            }
            let mut ghost_contents = Vec::new();
            let mut keyword_contents = Vec::new();
            let mut seen = Seen::default();
            for (element, mark) in &marked {
                let rect = bounds(element)?;
                match mark {
                    Mark::Edited(id) => {
                        // Only labels wholly in view: not under the header.
                        if !rect.is_tiny() && list.is_none_or(|l| l.intersect(&rect) == Some(rect))
                        {
                            seen.edited.push((id.clone(), rect));
                        }
                    }
                    Mark::Content(tone, id) => {
                        // The whole message, its author line included.
                        let message = walker.GetParentElementBuildCache(element, &self.cache)?;
                        let whole = bounds(&message)?;
                        match tone {
                            Tone::Deleted => {
                                ghost_contents.push(rect);
                                // For telling whether a right-click was on it.
                                seen.ghost_messages.push((id.clone(), whole));
                            }
                            Tone::Keyword => {
                                keyword_contents.push(rect);
                                if let Some(shown) =
                                    list.map_or(Some(whole), |l| whole.intersect(&l))
                                {
                                    seen.keyword_messages.push(shown);
                                }
                            }
                        }
                    }
                }
            }
            let toolbar_rects: Vec<Rect> = toolbars.iter().map(|(t, _)| *t).collect();
            // Deleted first: a deleted message with a keyword stays red.
            for (contents, tone) in [
                (&ghost_contents, Tone::Deleted),
                (&keyword_contents, Tone::Keyword),
            ] {
                for area in dock::ghost_areas(contents, list, &toolbar_rects) {
                    seen.tinted.push((area, tone));
                }
            }
            if features.mention_avatars {
                // Not worth losing the rest over.
                seen.mentions = self
                    .mentions(&root, &walker, &toolbar_rects)
                    .unwrap_or_default();
            }
            if features.character_counter {
                seen.typed = self.typed(&root);
            }
            seen.toolbars = toolbar_rects;
            let mut cursor = POINT::default();
            if GetCursorPos(&mut cursor).is_ok()
                && let Some(found) =
                    dock::message_actions(&ghost_toolbars, list, (cursor.x, cursor.y))
            {
                seen.toolbar_ghost = ghost_toolbars
                    .iter()
                    .position(|(toolbar, _)| *toolbar == found.anchor)
                    .map(|i| ghost_toolbar_ids[i].clone());
                docks.insert(Dock::Clear, found);
            }
            Ok(Look {
                docks,
                seen: Some(seen),
                channel: self.channel_on_screen(&root, &walker).ok().flatten(),
                menus: Vec::new(),
                cells: Some(Cells::default()),
            })
        }
    }

    /// Whether `menu` is the one a right-click on a message opens: its
    /// items' `AutomationId`s end in `-root-reply`, `-root-copy-text` and
    /// so on.
    /// Where each open menu is, from the menu and everything in it: its own
    /// bounds can stop short of its last rows. Its faint shadow is left out:
    /// the list unmoved beside a menu shows as a seam, which is worse.
    fn menus(&self, root: &IUIAutomationElement) -> Result<Vec<Rect>> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            let menus = root.FindAllBuildCache(TreeScope_Descendants, &self.menu, &self.cache)?;
            let mut found = Vec::new();
            for i in 0..menus.Length()? {
                let menu = menus.GetElement(i)?;
                let parts =
                    menu.FindAllBuildCache(TreeScope_Subtree, &self.everything, &self.cache)?;
                let mut whole: Option<Rect> = None;
                for j in 0..parts.Length()? {
                    let part = bounds(&parts.GetElement(j)?)?;
                    if part.is_tiny() {
                        continue;
                    }
                    whole = Some(whole.map_or(part, |w| w.union(&part)));
                }
                if let Some(whole) = whole {
                    found.push(whole);
                }
            }
            Ok(found)
        }
    }

    /// What covers the app now, as [`Client::menus`] gives for menus: the open
    /// menus, or else, while the pane holding the app is empty or gone,
    /// the popup that took its place (a profile card, say). Empty when
    /// nothing does.
    fn covers(&self, root: &IUIAutomationElement) -> Result<Vec<Rect>> {
        let menus = self.menus(root)?;
        if !menus.is_empty() {
            return Ok(menus);
        }
        self.covering_popups(root)
    }

    /// The popups covering the app, if the pane holding it is empty or gone
    /// from the tree; empty if it holds the app. Whatever opens over the app
    /// (the inbox, a dialog, a profile card) empties the pane and shows at
    /// the tree's top level, beside it. Quick: it looks at two levels only.
    fn covering_popups(&self, root: &IUIAutomationElement) -> Result<Vec<Rect>> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        let holds_app = unsafe {
            root.FindFirstBuildCache(TreeScope_Children, &self.workspace, &self.cache)
                .and_then(|pane| {
                    pane.FindFirstBuildCache(TreeScope_Children, &self.everything, &self.cache)
                })
                .is_ok()
        };
        if holds_app {
            return Ok(Vec::new());
        }
        self.popups(root)
    }

    /// Where the window's popups are, while one is open: what sits at the
    /// top level of the tree beside the emptied pane, other than the pane,
    /// the title bar and the window's own buttons, clipped to the window. A
    /// full-page one (channel settings, say) covers the whole window.
    fn popups(&self, root: &IUIAutomationElement) -> Result<Vec<Rect>> {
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
            let mut popups = Vec::new();
            let mut described = Vec::new();
            for i in 0..children.Length()? {
                let child = children.GetElement(i)?;
                let r = bounds(&child)?;
                let kind = child.CachedControlType()?;
                let id = String::from_utf16_lossy(&child.CachedAutomationId()?);
                described.push(format!("{} {id:?} {r:?}", kind.0));
                let part_of_window = id == WORKSPACE_ID
                    || kind == UIA_ButtonControlTypeId
                    || kind == UIA_TitleBarControlTypeId;
                if !part_of_window && !r.is_tiny() {
                    popups.extend(r.intersect(&window));
                }
            }
            log_popups(&described);
            // Biggest first: only so many are left out of the member list shift.
            popups.sort_by_key(|r| std::cmp::Reverse(r.width() as i64 * r.height() as i64));
            Ok(popups)
        }
    }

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

    /// The list of messages a message (`chat-messages-…` group) is in: its
    /// parent is the list item, and that one's parent the list.
    fn message_list(
        &self,
        walker: &IUIAutomationTreeWalker,
        message: &IUIAutomationElement,
    ) -> Result<Option<Rect>> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            let item = walker.GetParentElementBuildCache(message, &self.cache)?;
            let list = walker.GetParentElementBuildCache(&item, &self.cache)?;
            (list.CachedControlType()? == UIA_ListControlTypeId)
                .then(|| bounds(&list))
                .transpose()
        }
    }

    /// The elements of the messages the overlay marks that are in the
    /// window's tree now: the text (`message-content-…`) of deleted messages
    /// kept on screen and of those with your keywords, and the "(edited)"
    /// label (`edited-…`) of edited ones, each with what it is.
    fn marked(
        &self,
        root: &IUIAutomationElement,
        wanted: &Wanted,
    ) -> Result<Vec<(IUIAutomationElement, Mark)>> {
        let mut ids: Vec<String> = Vec::new();
        ids.extend(wanted.ghosts.iter().map(|id| content_id(id)));
        ids.extend(wanted.keywords.iter().map(|id| content_id(id)));
        ids.extend(wanted.edited.iter().map(|id| edited_id(id)));
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut cached = self.marks.borrow_mut();
        if cached.as_ref().is_none_or(|(known, _)| *known != ids) {
            *cached = Some((ids.clone(), self.any_id(&ids)?));
        }
        let (_, condition) = cached.as_ref().expect("made above");
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            // Not found comes back as an error too.
            let Ok(found) = root.FindAllBuildCache(TreeScope_Descendants, condition, &self.cache)
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            for i in 0..found.Length()? {
                let element = found.GetElement(i)?;
                let id = String::from_utf16_lossy(&element.CachedAutomationId()?);
                if let Some(mark) = wanted.mark(&id) {
                    out.push((element, mark));
                }
            }
            Ok(out)
        }
    }

    /// A condition matching an element with any of the `AutomationId`s.
    fn any_id(&self, ids: &[String]) -> Result<IUIAutomationCondition> {
        // SAFETY: plain COM calls building conditions.
        unsafe {
            let by_id = |id: &str| {
                self.uia
                    .CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(id))
            };
            let mut condition = by_id(&ids[0])?;
            for id in &ids[1..] {
                condition = self.uia.CreateOrCondition(&condition, &by_id(id)?)?;
            }
            Ok(condition)
        }
    }

    /// The channel whose messages are on screen, from the `AutomationId` of
    /// one of the last messages in the window's lists. The message list has
    /// no `AutomationId` of its own; its rows hold the messages.
    fn channel_on_screen(
        &self,
        root: &IUIAutomationElement,
        walker: &IUIAutomationTreeWalker,
    ) -> Result<Option<String>> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            let Ok(lists) = root.FindAllBuildCache(TreeScope_Descendants, &self.lists, &self.cache)
            else {
                return Ok(None);
            };
            for i in 0..lists.Length()? {
                let mut row =
                    walker.GetLastChildElementBuildCache(&lists.GetElement(i)?, &self.cache);
                for _ in 0..ROWS_TRIED {
                    let Ok(this) = row else { break };
                    if let Ok(message) = walker.GetFirstChildElementBuildCache(&this, &self.cache)
                        && let Ok(id) = message.CachedAutomationId()
                        && let Some(channel) = channel_id(&String::from_utf16_lossy(&id))
                    {
                        return Ok(Some(channel.to_owned()));
                    }
                    row = walker.GetPreviousSiblingElementBuildCache(&this, &self.cache);
                }
            }
            Ok(None)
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
