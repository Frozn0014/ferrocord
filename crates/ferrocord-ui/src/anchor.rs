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

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest,
    IUIAutomationCondition, IUIAutomationElement, TreeScope_Children, TreeScope_Descendants,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId,
    UIA_ControlTypePropertyId,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::core::{Interface, Result};

use crate::dock::{self, Dock, Found, Locate, Rect, WORKSPACE_ID};
use crate::log::log;
use crate::window;

/// The least time between two looks.
const MIN_INTERVAL: Duration = Duration::from_millis(200);
/// How often to look when the app isn't presenting.
const HEARTBEAT: Duration = Duration::from_secs(1);
/// How long one UI Automation call may wait for the app's UI thread.
const TIMEOUT_MS: u32 = 1000;

type Docks = HashMap<Dock, Found>;

struct State {
    /// Something may have moved since the last look.
    dirty: bool,
    found: BTreeMap<isize, Docks>,
}

static STATE: Mutex<State> = Mutex::new(State {
    dirty: false,
    found: BTreeMap::new(),
});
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

/// Forgets a window that's going away.
pub fn forget(hwnd: isize) {
    if let Ok(mut state) = STATE.lock() {
        state.found.remove(&hwnd);
    }
}

fn run() {
    let result = std::panic::catch_unwind(|| {
        let mut client = None;
        loop {
            wait();
            if !window::visible() {
                continue;
            }
            if client.is_none() {
                match Client::new() {
                    Ok(made) => client = Some(made),
                    Err(e) => {
                        log!("couldn't start UI Automation, so no docked buttons: {e}");
                        return;
                    }
                }
            }
            let client = client.as_ref().expect("made above");
            for hwnd in window::handles() {
                look(client, hwnd);
            }
            std::thread::sleep(MIN_INTERVAL);
        }
    });
    if result.is_err() {
        log!("the anchor thread panicked; docked buttons are off");
        if let Ok(mut state) = STATE.lock() {
            state.found.clear();
        }
        window::wake_all();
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

/// Looks for the window's docks and keeps what's found. If it changed, the
/// window redraws the overlay.
fn look(client: &Client, hwnd: isize) {
    let docks = match client.find(hwnd) {
        Ok(docks) => docks,
        Err(e) => {
            // The window may be closing, or its tree not built yet.
            log_once(
                hwnd,
                &format!("couldn't read window {hwnd:#x}'s controls: {e}"),
            );
            Docks::new()
        }
    };
    let changed = STATE.lock().is_ok_and(|mut state| {
        let old = state.found.get(&hwnd);
        if old == Some(&docks) || (old.is_none() && docks.is_empty()) {
            return false;
        }
        for dock in Dock::ALL {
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
}

impl Client {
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
            let everything = uia.CreateTrueCondition()?;
            let by_id = |id: &str| {
                uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(id))
            };
            let workspace = by_id(WORKSPACE_ID)?;
            let conditions = Dock::ALL
                .into_iter()
                .filter_map(|dock| match dock.locate() {
                    Locate::Id(id) => Some(by_id(id).map(|c| (dock, c))),
                    Locate::TitleBar => None,
                })
                .collect::<Result<_>>()?;
            log!("UI Automation client ready");
            Ok(Client {
                uia,
                cache,
                everything,
                workspace,
                conditions,
            })
        }
    }

    /// Finds each dock's anchor in the window, with its siblings and its
    /// parent's bounds. A dock whose anchor isn't there is left out.
    fn find(&self, hwnd: isize) -> Result<Docks> {
        // SAFETY: plain COM calls; a stale window or element fails with an
        // error.
        unsafe {
            let root = self.uia.ElementFromHandle(HWND(hwnd as _))?;
            let walker = self.uia.RawViewWalker()?;
            let mut docks = Docks::new();
            for (dock, condition) in &self.conditions {
                // Not found comes back as an error too.
                let Ok(anchor) =
                    root.FindFirstBuildCache(TreeScope_Descendants, condition, &self.cache)
                else {
                    continue;
                };
                let parent = walker.GetParentElementBuildCache(&anchor, &self.cache)?;
                let siblings =
                    parent.FindAllBuildCache(TreeScope_Children, &self.everything, &self.cache)?;
                let mut obstacles = Vec::new();
                for i in 0..siblings.Length()? {
                    obstacles.push(bounds(&siblings.GetElement(i)?)?);
                }
                docks.insert(
                    *dock,
                    Found {
                        anchor: bounds(&anchor)?,
                        obstacles,
                        bounds: bounds(&parent)?,
                    },
                );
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
            Ok(docks)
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
