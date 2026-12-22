//! The app's top-level windows: finding them, subclassing their window
//! procedure, and the message hook that catches the hotkey.
//!
//! Everything here runs on the thread that owns the windows, which for GPUI
//! is also the thread that presents. The state is thread-local for that
//! reason: no locks, and a `Present` from some other thread finds no windows
//! and draws nothing.
//!
//! Windows are found from the `Present` hook: when a frame can't be matched to
//! a window we already know, we look through the presenting thread's
//! top-level windows. GPUI draws inside its window procedure (`WM_PAINT` and
//! its own messages), so once a window is subclassed, every frame it presents
//! happens while our procedure is on the stack, and [`current`] names it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CallWindowProcW, DefWindowProcW, EnumThreadWindows, GW_OWNER, GWL_EXSTYLE,
    GWLP_WNDPROC, GetClassNameW, GetClientRect, GetWindow, GetWindowLongPtrW,
    GetWindowThreadProcessId, HC_ACTION, MSG, PM_REMOVE, PostMessageW, RegisterWindowMessageW,
    SetTimer, SetWindowLongPtrW, SetWindowsHookExW, WH_GETMESSAGE, WM_KEYDOWN, WM_KEYUP,
    WM_NCDESTROY, WM_NULL, WNDPROC, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, w};

use crate::guard::{broken, guarded};
use crate::gui::Gui;
use crate::log::log;
use crate::routing::Router;

/// GPUI's window class.
const WINDOW_CLASS: &str = "Zed::Window";

/// Whether the overlay is shown. One switch for every window.
static VISIBLE: AtomicBool = AtomicBool::new(true);

pub fn visible() -> bool {
    VISIBLE.load(Ordering::Relaxed)
}

/// What we keep for each subclassed window.
pub struct Attached {
    /// The window procedure we replaced.
    original: isize,
    pub router: Router,
    pub gui: Gui,
    /// The swap chain this window presents, once a frame has been matched.
    pub swap_chain: Option<usize>,
    /// A repaint message is posted and not handled yet.
    repaint_posted: bool,
    /// A repaint arrived while one of our procedures was already running and
    /// waits until it returns.
    repaint_deferred: bool,
}

thread_local! {
    static WINDOWS: RefCell<HashMap<isize, Attached>> = RefCell::new(HashMap::new());
    /// Windows whose original procedure is running, innermost last.
    static RUNNING: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
}

/// Runs `f` on the window's state, if it's one of ours.
pub fn with<R>(hwnd: isize, f: impl FnOnce(&mut Attached) -> R) -> Option<R> {
    WINDOWS.with_borrow_mut(|windows| windows.get_mut(&hwnd).map(f))
}

/// Our windows on this thread.
pub fn all() -> Vec<isize> {
    WINDOWS.with_borrow(|windows| windows.keys().copied().collect())
}

/// The innermost window whose procedure is running on this thread.
pub fn current() -> Option<isize> {
    RUNNING.with_borrow(|running| running.last().copied())
}

/// The window's client size in pixels.
pub fn client_size(hwnd: isize) -> (i32, i32) {
    let mut rect = RECT::default();
    // SAFETY: a plain call; a stale handle just fails.
    let _ = unsafe { GetClientRect(HWND(hwnd as _), &mut rect) };
    (rect.right - rect.left, rect.bottom - rect.top)
}

/// Every attached window, for threads other than the UI thread, which can't
/// see [`WINDOWS`].
static HANDLES: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// Asks every attached window to redraw the overlay, from any thread: the
/// proxy link calls it when what the panel shows has changed.
pub fn wake_all() {
    if visible() {
        repaint_all();
    }
}

/// Every attached window's handle, from any thread.
pub fn handles() -> Vec<isize> {
    HANDLES.lock().map(|h| h.clone()).unwrap_or_default()
}

/// Redraws every attached window from any thread, whether or not the overlay
/// is shown: a theme change has to reach the app's frames either way.
pub fn repaint_all() {
    for hwnd in handles() {
        post_repaint(hwnd);
    }
}

/// Asks one window to redraw the overlay, from any thread.
pub fn post_repaint(hwnd: isize) {
    // SAFETY: a plain call; a stale handle just fails. The message is
    // handled on the window's own thread.
    let _ = unsafe {
        PostMessageW(
            Some(HWND(hwnd as _)),
            repaint_message(),
            WPARAM(0),
            LPARAM(0),
        )
    };
}

/// Closes the app's open menu, by pressing Escape in each window as far as
/// the app can tell. The overlay took the click that chose our own row in
/// it, so the app never saw one and would leave its menu open.
pub fn close_app_menus() {
    const VK_ESCAPE: usize = 0x1b;
    // Repeat count 1 and Escape's scan code (1); key-up also sets bits 30
    // (was down) and 31 (being released).
    let down = LPARAM(1 | (1 << 16));
    let up = LPARAM(1 | (1 << 16) | (1 << 30) | (1 << 31));
    for hwnd in handles() {
        // SAFETY: plain calls; a stale handle just fails. The app reads them
        // from its queue like a real key press.
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as _)), WM_KEYDOWN, WPARAM(VK_ESCAPE), down);
            let _ = PostMessageW(Some(HWND(hwnd as _)), WM_KEYUP, WPARAM(VK_ESCAPE), up);
        }
    }
}

/// The message we post to a window to have the overlay redrawn on it.
pub fn repaint_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    // SAFETY: a plain call with a static string.
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("ferrocord-ui.repaint")) })
}

/// Asks for the overlay to be redrawn on `hwnd` soon. Several requests before
/// it happens make one redraw.
pub fn request_repaint(hwnd: isize) {
    let post = with(hwnd, |w| !std::mem::replace(&mut w.repaint_posted, true)).unwrap_or(false);
    if post {
        // SAFETY: a plain call; a stale handle just fails.
        let _ = unsafe {
            PostMessageW(
                Some(HWND(hwnd as _)),
                repaint_message(),
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
}

/// Handles our repaint message. Redrawing re-presents the last frame, which
/// must not happen in the middle of one of the app's own frames, so while any
/// of the app's window procedures is running it waits for that to return.
pub fn on_repaint_message(hwnd: isize) {
    if current().is_some() {
        with(hwnd, |w| w.repaint_deferred = true);
        return;
    }
    with(hwnd, |w| w.repaint_posted = false);
    crate::overlay::repaint(hwnd);
}

/// The timer that wakes the overlay when egui asked to run again later. An
/// odd number, so it doesn't clash with the app's own timers.
pub const REPAINT_TIMER: usize = 0x00fe_c0de;

/// Redraws the overlay on `hwnd` after `delay`, for egui's animations and
/// delayed tooltips. Never sooner than about one frame, so an animation
/// doesn't re-present as fast as the message loop spins.
pub fn schedule_repaint(hwnd: isize, delay: Duration) {
    let ms = delay.as_millis().clamp(16, u32::MAX as u128) as u32;
    // SAFETY: a plain call on our own window; a later call replaces the
    // timer, and its WM_TIMER comes through our window procedure.
    unsafe { SetTimer(Some(HWND(hwnd as _)), REPAINT_TIMER, ms, None) };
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
    for hwnd in all() {
        if !now {
            with(hwnd, |w| {
                if w.router.hide() {
                    w.gui.push(egui::Event::PointerGone);
                }
                w.gui.stop_typing();
            });
        }
        request_repaint(hwnd);
    }
}

/// Subclasses this thread's top-level GPUI windows that aren't ours yet, and
/// installs the hotkey hook on the thread the first time.
pub fn attach_thread_windows() {
    // SAFETY: plain calls; the callback only runs during `EnumThreadWindows`.
    unsafe {
        let thread = GetCurrentThreadId();
        hook_thread(thread);
        let _ = EnumThreadWindows(thread, Some(attach_if_ours), LPARAM(0));
    }
}

/// Threads with our message hook.
static HOOKED_THREADS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
/// Windows to attach once their thread's message hook runs (see [`adopt`]).
static PENDING: Mutex<Vec<isize>> = Mutex::new(Vec::new());
static HAS_PENDING: AtomicBool = AtomicBool::new(false);

/// Installs the hotkey hook on `thread`, once. Works from any thread of this
/// process: a thread-specific hook in our own code needs no module handle.
fn hook_thread(thread: u32) {
    let Ok(mut hooked) = HOOKED_THREADS.lock() else {
        return;
    };
    if hooked.contains(&thread) {
        return;
    }
    hooked.push(thread);
    // SAFETY: `get_message_hook` lives as long as the process (the DLL is
    // pinned).
    match unsafe { SetWindowsHookExW(WH_GETMESSAGE, Some(get_message_hook), None, thread) } {
        Ok(_) => log!("hotkey hook installed on thread {thread}"),
        Err(e) => log!("couldn't install the hotkey hook on thread {thread}: {e}"),
    }
}

/// Subclasses `hwnd` without waiting for a `Present`, for apps drawn through
/// our composition layer. From any thread: on the window's own thread it
/// attaches now; otherwise the window's thread does it the next time its
/// message hook runs, which a posted `WM_NULL` brings about.
pub fn adopt(hwnd: isize) {
    let mut pid = 0;
    // SAFETY: plain calls; a stale handle gives thread 0.
    let thread = unsafe { GetWindowThreadProcessId(HWND(hwnd as _), Some(&mut pid)) };
    if thread == 0 {
        return;
    }
    // SAFETY: a plain call.
    if thread == unsafe { GetCurrentThreadId() } {
        attach_thread_windows();
        request_repaint(hwnd);
        return;
    }
    if let Ok(mut pending) = PENDING.lock()
        && !pending.contains(&hwnd)
    {
        pending.push(hwnd);
        HAS_PENDING.store(true, Ordering::Release);
    }
    hook_thread(thread);
    // SAFETY: a plain call; a stale handle just fails.
    let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_NULL, WPARAM(0), LPARAM(0)) };
    log!("window {hwnd:#x} belongs to thread {thread}; attaching from there");
}

/// On a window's thread, from its message hook: attaches the windows
/// [`adopt`] left for this thread.
fn attach_pending() {
    let Ok(mut pending) = PENDING.lock() else {
        return;
    };
    // SAFETY: a plain call.
    let thread = unsafe { GetCurrentThreadId() };
    let mine: Vec<isize> = pending
        .iter()
        .copied()
        // SAFETY: a plain call; a stale handle gives thread 0.
        .filter(|&h| unsafe { GetWindowThreadProcessId(HWND(h as _), None) } == thread)
        .collect();
    if mine.is_empty() {
        return;
    }
    pending.retain(|h| !mine.contains(h));
    HAS_PENDING.store(!pending.is_empty(), Ordering::Release);
    drop(pending);
    attach_thread_windows();
    for hwnd in mine {
        request_repaint(hwnd);
    }
}

unsafe extern "system" fn attach_if_ours(hwnd: HWND, _: LPARAM) -> BOOL {
    let _ = guarded("window search", || {
        let key = hwnd.0 as isize;
        if WINDOWS.with_borrow(|windows| windows.contains_key(&key)) || !eligible(hwnd) {
            return;
        }
        // SAFETY: the window belongs to this thread, and `window_proc`
        // forwards everything it doesn't handle to the procedure it replaces.
        let original = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, our_proc()) };
        if original == 0 {
            log!("couldn't subclass window {key:#x}");
            return;
        }
        WINDOWS.with_borrow_mut(|windows| {
            windows.insert(
                key,
                Attached {
                    original,
                    router: Router::default(),
                    gui: Gui::new(),
                    swap_chain: None,
                    repaint_posted: false,
                    repaint_deferred: false,
                },
            )
        });
        if let Ok(mut handles) = HANDLES.lock() {
            handles.push(key);
        }
        log!("attached to window {key:#x}");
    });
    BOOL(1)
}

/// A main window: GPUI's class, not owned by another window and not a tool
/// window. That leaves out popups and tooltips.
fn eligible(hwnd: HWND) -> bool {
    let mut class = [0u16; 64];
    // SAFETY: plain calls on a live window of this thread.
    unsafe {
        let len = GetClassNameW(hwnd, &mut class);
        if String::from_utf16_lossy(&class[..len.max(0) as usize]) != WINDOW_CLASS {
            return false;
        }
        let owned = GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid());
        let tool = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
        !owned && !tool
    }
}

/// `window_proc` as a `GWLP_WNDPROC` value.
fn our_proc() -> isize {
    (window_proc as WindowProc) as usize as isize
}

type WindowProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

/// Calls the window's original procedure, noting that it's running.
fn call_original(hwnd: HWND, original: isize, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    RUNNING.with_borrow_mut(|running| running.push(hwnd.0 as isize));
    // SAFETY: `original` is the procedure `SetWindowLongPtrW` returned for
    // this window.
    let result = unsafe {
        let original: WNDPROC = std::mem::transmute(original);
        CallWindowProcW(original, hwnd, msg, wparam, lparam)
    };
    RUNNING.with_borrow_mut(|running| running.pop());
    result
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let key = hwnd.0 as isize;
    let original = WINDOWS
        .try_with(|windows| windows.try_borrow().ok()?.get(&key).map(|w| w.original))
        .ok()
        .flatten();
    let Some(original) = original else {
        // Not ours any more, which shouldn't happen while we're installed.
        // SAFETY: plain default handling.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };

    if msg == WM_NCDESTROY {
        let _ = guarded("window teardown", || detach(hwnd, original));
        return call_original(hwnd, original, msg, wparam, lparam);
    }
    if broken() {
        return call_original(hwnd, original, msg, wparam, lparam);
    }

    let handled = guarded("window procedure", || {
        crate::input::handle(key, msg, wparam, lparam)
    })
    .unwrap_or_default();
    if handled.app_leave {
        call_original(
            hwnd,
            original,
            crate::input::WM_MOUSELEAVE,
            WPARAM(0),
            LPARAM(0),
        );
    }
    let result = match handled.result {
        Some(result) => result,
        None => call_original(
            hwnd,
            original,
            msg,
            wparam,
            handled.lparam.unwrap_or(lparam),
        ),
    };
    if current().is_none() {
        let _ = guarded("deferred repaint", run_deferred_repaints);
    }
    result
}

fn run_deferred_repaints() {
    for hwnd in all() {
        if with(hwnd, |w| std::mem::take(&mut w.repaint_deferred)).unwrap_or(false) {
            with(hwnd, |w| w.repaint_posted = false);
            crate::overlay::repaint(hwnd);
        }
    }
}

/// Puts the original procedure back and forgets the window.
fn detach(hwnd: HWND, original: isize) {
    // SAFETY: the window is being destroyed on this thread; we only restore
    // the procedure if nobody subclassed it after us.
    unsafe {
        if GetWindowLongPtrW(hwnd, GWLP_WNDPROC) == our_proc() {
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, original);
        }
    }
    let key = hwnd.0 as isize;
    if let Ok(mut handles) = HANDLES.lock() {
        handles.retain(|&h| h != key);
    }
    crate::anchor::forget(key);
    if let Some(Some(swap_chain)) = WINDOWS
        .with_borrow_mut(|w| w.remove(&key))
        .map(|w| w.swap_chain)
    {
        crate::overlay::forget(swap_chain);
    }
    log!("detached from window {key:#x}");
}

/// Sees each message as the thread takes it from its queue, before GPUI's
/// message loop looks at it. GPUI handles key presses there, before they're
/// dispatched, so the window procedure can't be relied on to see the hotkey
/// or what's typed into the overlay.
unsafe extern "system" fn get_message_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && HAS_PENDING.load(Ordering::Acquire) {
        let _ = guarded("pending windows", attach_pending);
    }
    // Only messages being removed: a peek would toggle twice.
    if code == HC_ACTION as i32 && wparam.0 == PM_REMOVE.0 as usize {
        // SAFETY: for WH_GETMESSAGE, `lparam` points at the message, which
        // the hook may change.
        let msg = unsafe { &mut *(lparam.0 as *mut MSG) };
        let ours = WINDOWS
            .try_with(|w| {
                w.try_borrow()
                    .is_ok_and(|w| w.contains_key(&(msg.hwnd.0 as isize)))
            })
            .unwrap_or(false);
        if ours
            && guarded("keyboard hook", || {
                crate::input::hotkey(msg) || crate::input::typed(msg)
            }) == Some(true)
        {
            msg.message = WM_NULL;
        }
    }
    // SAFETY: passes the hook on as required.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
