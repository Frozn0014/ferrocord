//! Turns window messages into [`Pointer`] events for the router, and acts on
//! what it decides: hands what belongs to the overlay to its egui UI and
//! swallows it, passes the rest on.
//!
//! GPUI 0.3 reads the mouse through the classic `WM_MOUSEMOVE` and
//! `WM_*BUTTON*` messages. `WM_POINTER*` are handled too, for builds that
//! turn on `EnableMouseInPointer`; a pointer message the app doesn't handle
//! comes back as a mouse message, which the router copes with.
//!
//! Presses on the overlay's title bar button can come as non-client
//! messages (`WM_NC*`), though we answer the hit test with client area
//! there; they're the overlay's all the same (see [`non_client_event`]).
//!
//! Key presses belong to the app, except while one of the overlay's text
//! fields has the keyboard (see [`typed`]).

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT,
    TrackMouseEvent, VIRTUAL_KEY, VK_A, VK_BACK, VK_CONTROL, VK_DELETE, VK_END, VK_ESCAPE, VK_F12,
    VK_HOME, VK_LBUTTON, VK_LEFT, VK_MBUTTON, VK_MENU, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_SHIFT,
    VK_SPACE, VK_TAB, VK_V, VK_XBUTTON1, VK_XBUTTON2, VK_Z,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetCursorPos, HTCLIENT, IDC_ARROW, IDC_HAND, IDC_IBEAM, IDC_NO, IDC_SIZEALL,
    IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, KillTimer, LoadCursorW, MSG,
    SetCursor, TranslateMessage, WHEEL_DELTA, WM_CHAR, WM_DEADCHAR, WM_IME_CHAR,
    WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_NCLBUTTONDBLCLK,
    WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSEMOVE, WM_NCRBUTTONDBLCLK, WM_NCRBUTTONDOWN,
    WM_NCRBUTTONUP, WM_POINTERDOWN, WM_POINTERHWHEEL, WM_POINTERUP, WM_POINTERUPDATE,
    WM_POINTERWHEEL, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_TIMER, WM_XBUTTONDBLCLK, WM_XBUTTONDOWN, WM_XBUTTONUP, XBUTTON1,
};
use windows::core::PCWSTR;

use std::cell::{Cell, RefCell};

use egui::{
    CursorIcon, Event, Key, Modifiers, MouseWheelSource, MouseWheelUnit, PointerButton, TouchPhase,
    Vec2,
};

use crate::log::log;
use crate::routing::{Button, Capture, Pointer, Route};
use crate::window;

/// Sent when the mouse leaves a window that asked with `TrackMouseEvent`. The
/// `windows` crate files it under `UI::Controls`.
pub const WM_MOUSELEAVE: u32 = 0x02A3;
/// The same, for the window's non-client area.
const WM_NCMOUSELEAVE: u32 = 0x02A2;

/// What the window procedure should do with a message.
#[derive(Default)]
pub struct Handled {
    /// `Some`: the overlay took the message; return this without calling the
    /// app. `None`: pass it on.
    pub result: Option<LRESULT>,
    /// Send the app a `WM_MOUSELEAVE` first.
    pub app_leave: bool,
    /// Pass the app this `LPARAM` in place of the message's: the pointer
    /// moved to where the app drew what's under it (see `shift`).
    pub lparam: Option<LPARAM>,
}

impl Handled {
    fn taken(result: isize) -> Self {
        Handled {
            result: Some(LRESULT(result)),
            ..Handled::default()
        }
    }
}

/// The message's `LPARAM` with its pointer position moved to where the app
/// drew what's shown there, if the window has a part drawn moved (the
/// member list) and the position is in it.
fn app_lparam(hwnd: isize, msg: u32, lparam: LPARAM) -> Option<LPARAM> {
    let shift = crate::shift::current(hwnd)?;
    let (x, y) = words(lparam);
    // Wheel, pointer and hit-test messages carry screen coordinates.
    let screen = matches!(
        msg,
        WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL
            | WM_POINTERWHEEL
            | WM_POINTERHWHEEL
            | WM_POINTERUPDATE
            | WM_POINTERDOWN
            | WM_POINTERUP
            | WM_NCHITTEST
            | WM_NCMOUSEMOVE
            | WM_NCLBUTTONDOWN
            | WM_NCLBUTTONDBLCLK
            | WM_NCLBUTTONUP
            | WM_NCRBUTTONDOWN
            | WM_NCRBUTTONDBLCLK
            | WM_NCRBUTTONUP
    );
    let (cx, cy) = if screen {
        to_client(hwnd, (x, y))
    } else {
        (x, y)
    };
    let (ax, ay) = shift.app_point(cx, cy)?;
    let (nx, ny) = (x + ax - cx, y + ay - cy);
    let packed = ((ny as u16 as u32) << 16) | nx as u16 as u32;
    Some(LPARAM(packed as isize))
}

pub fn handle(hwnd: isize, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Handled {
    if msg == window::repaint_message() {
        window::on_repaint_message(hwnd);
        return Handled::taken(0);
    }
    if matches!(msg, WM_LBUTTONDOWN | WM_NCLBUTTONDOWN) {
        log_title_press(hwnd, msg, wparam, lparam);
    }
    // A click may open or close a menu, which the member list moves around.
    // Not keys: checking each frame while typing would load the app, and an
    // open menu is watched anyway.
    if matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN) {
        crate::anchor::watch_menus();
    }
    if matches!(msg, WM_MOUSEWHEEL | WM_POINTERWHEEL) {
        crate::anchor::scrolled();
    }
    if let Some(taken) = gif_click(hwnd, msg, lparam) {
        return taken;
    }
    if msg == WM_RBUTTONDOWN {
        // Before the app opens its menu: was it on a deleted message?
        let mut point = POINT::default();
        // SAFETY: a plain call with a valid out pointer.
        if unsafe { GetCursorPos(&mut point) }.is_ok() {
            crate::anchor::right_clicked(point.x, point.y);
        }
    }
    match msg {
        // The app would put an input method's text in its own message box.
        // Windows' default handling turns it into WM_CHARs, for `typed`.
        WM_IME_STARTCOMPOSITION | WM_IME_COMPOSITION | WM_IME_ENDCOMPOSITION | WM_IME_CHAR
            if typing(hwnd) =>
        {
            // SAFETY: plain default handling of our own window's message.
            // It may send more to the window; no state is borrowed here.
            let result = unsafe { DefWindowProcW(HWND(hwnd as _), msg, wparam, lparam) };
            Handled::taken(result.0)
        }
        WM_TIMER if wparam.0 == window::REPAINT_TIMER => {
            // SAFETY: a plain call on our own window.
            let _ = unsafe { KillTimer(Some(HWND(hwnd as _)), window::REPAINT_TIMER) };
            window::request_repaint(hwnd);
            Handled::taken(0)
        }
        // Over the overlay the window must report client area, or a click on
        // a custom title bar would drag the window instead.
        WM_NCHITTEST => {
            let (x, y) = to_client(hwnd, words(lparam));
            let over = over_overlay(hwnd, x, y);
            LAST_HIT_TEST.set((x, y, over));
            if over {
                return Handled::taken(HTCLIENT as isize);
            }
            Handled {
                lparam: app_lparam(hwnd, msg, lparam),
                ..Handled::default()
            }
        }
        WM_SETCURSOR => set_cursor(hwnd, lparam),
        _ => match non_client_event(hwnd, msg, lparam)
            .or_else(|| pointer_event(hwnd, msg, wparam, lparam))
        {
            Some(event) => {
                let mut handled = route(hwnd, msg, wparam, event);
                if handled.result.is_none() {
                    handled.lparam = app_lparam(hwnd, msg, lparam);
                }
                handled
            }
            None => Handled::default(),
        },
    }
}

thread_local! {
    /// A press on a GIF was taken, and its release isn't for the app either.
    static GIF_PRESSED: Cell<bool> = const { Cell::new(false) };
}

/// Takes a click on a GIF in the picker, for GifPaste.
fn gif_click(hwnd: isize, msg: u32, lparam: LPARAM) -> Option<Handled> {
    match msg {
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let (x, y) = words(lparam);
            let mut point = POINT { x, y };
            // SAFETY: a plain call with a valid in/out pointer.
            let known = unsafe { ClientToScreen(HWND(hwnd as _), &mut point) }.as_bool();
            let taken = known
                && !over_overlay(hwnd, x, y)
                && window::visible()
                && crate::anchor::take_gif_click(hwnd, point.x, point.y);
            GIF_PRESSED.set(taken);
            taken.then(|| Handled::taken(0))
        }
        WM_LBUTTONUP if GIF_PRESSED.take() => Some(Handled::taken(0)),
        _ => None,
    }
}

/// Whether the point (client pixels) is over something the overlay drew.
fn over_overlay(hwnd: isize, x: i32, y: i32) -> bool {
    window::visible() && window::with(hwnd, |w| w.gui.hit(x, y)).unwrap_or(false)
}

/// Shows the cursor egui asks for over the overlay and during its presses.
/// GPUI would otherwise show whatever its own hover state last picked.
fn set_cursor(hwnd: isize, lparam: LPARAM) -> Handled {
    if lparam.0 as u32 & 0xffff != HTCLIENT {
        return Handled::default();
    }
    let mut point = POINT::default();
    // SAFETY: a plain call with a valid out pointer.
    if unsafe { GetCursorPos(&mut point) }.is_err() {
        return Handled::default();
    }
    let (x, y) = to_client(hwnd, (point.x, point.y));
    let ours = window::with(hwnd, |w| w.router.overlay_pressed()).unwrap_or(false)
        || over_overlay(hwnd, x, y);
    let Some(icon) = window::with(hwnd, |w| w.gui.cursor()).filter(|_| ours) else {
        return Handled::default();
    };
    let shape = match icon {
        CursorIcon::None => {
            // SAFETY: hiding the cursor needs no handle.
            unsafe { SetCursor(None) };
            return Handled::taken(1);
        }
        CursorIcon::PointingHand => IDC_HAND,
        CursorIcon::Text | CursorIcon::VerticalText => IDC_IBEAM,
        CursorIcon::Wait | CursorIcon::Progress => IDC_WAIT,
        CursorIcon::NotAllowed | CursorIcon::NoDrop => IDC_NO,
        CursorIcon::Move | CursorIcon::Grab | CursorIcon::Grabbing | CursorIcon::AllScroll => {
            IDC_SIZEALL
        }
        CursorIcon::ResizeHorizontal
        | CursorIcon::ResizeEast
        | CursorIcon::ResizeWest
        | CursorIcon::ResizeColumn => IDC_SIZEWE,
        CursorIcon::ResizeVertical
        | CursorIcon::ResizeNorth
        | CursorIcon::ResizeSouth
        | CursorIcon::ResizeRow => IDC_SIZENS,
        CursorIcon::ResizeNeSw | CursorIcon::ResizeNorthEast | CursorIcon::ResizeSouthWest => {
            IDC_SIZENESW
        }
        CursorIcon::ResizeNwSe | CursorIcon::ResizeNorthWest | CursorIcon::ResizeSouthEast => {
            IDC_SIZENWSE
        }
        _ => IDC_ARROW,
    };
    set_system_cursor(shape);
    Handled::taken(1)
}

fn set_system_cursor(shape: PCWSTR) {
    // SAFETY: system cursors need no module and are never freed.
    unsafe {
        if let Ok(cursor) = LoadCursorW(None, shape) {
            SetCursor(Some(cursor));
        }
    }
}

fn pointer_event(hwnd: isize, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<Pointer> {
    // Mouse button and move messages carry client coordinates; wheel and
    // pointer messages carry screen coordinates.
    let (x, y) = words(lparam);
    let screen = || to_client(hwnd, (x, y));
    let x_button = || {
        if (wparam.0 >> 16) as u16 == XBUTTON1 {
            Button::X1
        } else {
            Button::X2
        }
    };
    Some(match msg {
        WM_MOUSEMOVE => Pointer::Move(x, y),
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => Pointer::Down(Button::Left, x, y),
        WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => Pointer::Down(Button::Right, x, y),
        WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => Pointer::Down(Button::Middle, x, y),
        WM_XBUTTONDOWN | WM_XBUTTONDBLCLK => Pointer::Down(x_button(), x, y),
        WM_LBUTTONUP => Pointer::Up(Button::Left, x, y),
        WM_RBUTTONUP => Pointer::Up(Button::Right, x, y),
        WM_MBUTTONUP => Pointer::Up(Button::Middle, x, y),
        WM_XBUTTONUP => Pointer::Up(x_button(), x, y),
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL | WM_POINTERWHEEL | WM_POINTERHWHEEL => {
            let (x, y) = screen();
            Pointer::Wheel(x, y)
        }
        WM_MOUSELEAVE | WM_NCMOUSELEAVE => Pointer::Leave,
        WM_POINTERUPDATE => {
            let (x, y) = screen();
            Pointer::Move(x, y)
        }
        WM_POINTERDOWN => {
            let (x, y) = screen();
            Pointer::Down(Button::Left, x, y)
        }
        WM_POINTERUP => {
            let (x, y) = screen();
            Pointer::Up(Button::Left, x, y)
        }
        _ => return None,
    })
}

/// The pointer event for a non-client mouse message that concerns the
/// overlay: one over it, or ending its press. The app would take a press
/// there as the start of a window drag. The rest of the title bar is the
/// app's; the overlay only learns that the pointer isn't on it.
fn non_client_event(hwnd: isize, msg: u32, lparam: LPARAM) -> Option<Pointer> {
    if !matches!(
        msg,
        WM_NCMOUSEMOVE
            | WM_NCLBUTTONDOWN
            | WM_NCLBUTTONDBLCLK
            | WM_NCLBUTTONUP
            | WM_NCRBUTTONDOWN
            | WM_NCRBUTTONDBLCLK
            | WM_NCRBUTTONUP
    ) {
        return None;
    }
    let (x, y) = to_client(hwnd, words(lparam));
    let ours = over_overlay(hwnd, x, y)
        || window::with(hwnd, |w| w.router.overlay_pressed()).unwrap_or(false);
    if !ours {
        return (msg == WM_NCMOUSEMOVE).then_some(Pointer::Leave);
    }
    Some(match msg {
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK => Pointer::Down(Button::Left, x, y),
        WM_NCLBUTTONUP => Pointer::Up(Button::Left, x, y),
        WM_NCRBUTTONDOWN | WM_NCRBUTTONDBLCLK => Pointer::Down(Button::Right, x, y),
        WM_NCRBUTTONUP => Pointer::Up(Button::Right, x, y),
        _ => Pointer::Move(x, y),
    })
}

thread_local! {
    /// Where the last hit test was, in client pixels, and whether we
    /// answered it for the overlay, for the log.
    static LAST_HIT_TEST: Cell<(i32, i32, bool)> = const { Cell::new((0, 0, false)) };
}

/// Logs a left press near the window's top, where the menu button is: which
/// message it came as, whether it's over the overlay, and who has the
/// press, to see where a click on the button went.
fn log_title_press(hwnd: isize, msg: u32, wparam: WPARAM, lparam: LPARAM) {
    let point = words(lparam);
    let (x, y) = if msg == WM_NCLBUTTONDOWN {
        to_client(hwnd, point)
    } else {
        point
    };
    let Some(owner) = window::with(hwnd, |w| w.router.owner()) else {
        return;
    };
    // SAFETY: a plain call; a stale handle gives 0.
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(HWND(hwnd as _)) }.max(96);
    if y > 48 * dpi as i32 / 96 {
        return;
    }
    let kind = if msg == WM_NCLBUTTONDOWN {
        format!("non-client press (hit test {})", wparam.0)
    } else {
        "press".to_owned()
    };
    log!(
        "title bar {kind} at ({x}, {y}): over the overlay {}, press already held by {owner:?}, \
         last hit test (x, y, over the overlay) {:?}",
        over_overlay(hwnd, x, y),
        LAST_HIT_TEST.get()
    );
}

/// Whether the mouse button is down, as of the message being handled.
fn button_down(button: Button) -> bool {
    let key = match button {
        Button::Left => VK_LBUTTON,
        Button::Right => VK_RBUTTON,
        Button::Middle => VK_MBUTTON,
        Button::X1 => VK_XBUTTON1,
        Button::X2 => VK_XBUTTON2,
    };
    // SAFETY: a plain call.
    let state = unsafe { GetKeyState(key.0 as i32) };
    state < 0
}

fn route(hwnd: isize, msg: u32, wparam: WPARAM, event: Pointer) -> Handled {
    let over = event
        .position()
        .is_some_and(|(x, y)| over_overlay(hwnd, x, y));
    let Some(outcome) = window::with(hwnd, |w| {
        let mut fed = false;
        // A press whose release Windows kept from the window is over. Mouse
        // messages only: pen and touch don't set the mouse buttons' state.
        let pointer = matches!(
            msg,
            WM_POINTERDOWN | WM_POINTERUP | WM_POINTERUPDATE | WM_POINTERWHEEL | WM_POINTERHWHEEL
        );
        if !pointer
            && !matches!(event, Pointer::Up(..) | Pointer::Leave)
            && w.router.sync(button_down)
        {
            // SAFETY: a plain call; the press that took capture is gone.
            let _ = unsafe { ReleaseCapture() };
            w.gui.push(Event::PointerGone);
            fed = true;
        }
        if matches!(event, Pointer::Down(..)) {
            w.gui.take_over();
        }
        let outcome = w.router.handle(over, event);
        if outcome.route == Route::Overlay
            && let Some(input) = egui_event(&w.gui, msg, wparam, event)
        {
            // egui scrolls what's under the pointer, which it may not have
            // seen move there.
            if let Pointer::Wheel(x, y) = event {
                w.gui.push(Event::PointerMoved(w.gui.to_points(x, y)));
            }
            w.gui.push(input);
            fed = true;
        }
        // A click in the app: it takes the keyboard back.
        if outcome.route == Route::App && matches!(event, Pointer::Down(..)) && w.gui.typing() {
            w.gui.stop_typing();
            fed = true;
        }
        if outcome.overlay_leave {
            w.gui.push(Event::PointerGone);
            fed = true;
        }
        (outcome, fed)
    }) else {
        return Handled::default();
    };
    let (outcome, fed) = outcome;
    let handle = HWND(hwnd as _);
    // SAFETY: plain calls on our own live window, made on its thread. They
    // may send messages to the window, which is why no state is borrowed
    // here.
    unsafe {
        match outcome.capture {
            Capture::Set => {
                SetCapture(handle);
            }
            Capture::Release => {
                let _ = ReleaseCapture();
            }
            Capture::Keep => {}
        }
        if outcome.app_leave {
            let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                // Windows says at once that the pointer left if it's asked
                // about the area the pointer isn't in.
                dwFlags: if msg == WM_NCMOUSEMOVE {
                    TME_LEAVE | TME_NONCLIENT
                } else {
                    TME_LEAVE
                },
                hwndTrack: handle,
                dwHoverTime: 0,
            });
        }
    }
    if fed {
        window::request_repaint(hwnd);
    }
    Handled {
        result: (outcome.route == Route::Overlay).then_some(LRESULT(0)),
        app_leave: outcome.app_leave,
        lparam: None,
    }
}

/// The egui event for a pointer message routed to the overlay.
fn egui_event(gui: &crate::gui::Gui, msg: u32, wparam: WPARAM, event: Pointer) -> Option<Event> {
    let button = |button: Button| match button {
        Button::Left => PointerButton::Primary,
        Button::Right => PointerButton::Secondary,
        Button::Middle => PointerButton::Middle,
        Button::X1 => PointerButton::Extra1,
        Button::X2 => PointerButton::Extra2,
    };
    Some(match event {
        Pointer::Move(x, y) => Event::PointerMoved(gui.to_points(x, y)),
        Pointer::Down(b, x, y) | Pointer::Up(b, x, y) => Event::PointerButton {
            pos: gui.to_points(x, y),
            button: button(b),
            pressed: matches!(event, Pointer::Down(..)),
            modifiers: modifiers(),
        },
        Pointer::Wheel(..) => {
            // The high word of wParam is the distance, in 120ths of a notch.
            let notches = (wparam.0 >> 16) as u16 as i16 as f32 / WHEEL_DELTA as f32;
            // Wheel up scrolls content down; tilting right scrolls it left.
            let delta = if matches!(msg, WM_MOUSEHWHEEL | WM_POINTERHWHEEL) {
                Vec2::new(-notches, 0.0)
            } else {
                Vec2::new(0.0, notches)
            };
            Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta,
                phase: TouchPhase::Move,
                source: MouseWheelSource::Wheel,
                modifiers: modifiers(),
            }
        }
        Pointer::Leave => Event::PointerGone,
    })
}

fn modifiers() -> Modifiers {
    // SAFETY: plain calls.
    let held = |key: u16| unsafe { GetKeyState(key as i32) } < 0;
    let ctrl = held(VK_CONTROL.0);
    Modifiers {
        alt: held(VK_MENU.0),
        ctrl,
        shift: held(VK_SHIFT.0),
        mac_cmd: false,
        command: ctrl,
    }
}

/// The hotkey that shows and hides the overlay: Ctrl+Shift+F12.
const HOTKEY: u16 = VK_F12.0;

thread_local! {
    /// The hotkey's key-down was swallowed, so its key-up is too.
    static SWALLOW_KEY_UP: Cell<bool> = const { Cell::new(false) };
}

/// Called with each keyboard message as it leaves the queue. Returns `true`
/// to swallow it.
pub fn hotkey(msg: &MSG) -> bool {
    if msg.wParam.0 as u16 != HOTKEY {
        return false;
    }
    match msg.message {
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            // SAFETY: plain calls.
            let held = |key: u16| unsafe { GetKeyState(key as i32) } < 0;
            if !held(VK_CONTROL.0) || !held(VK_SHIFT.0) {
                return false;
            }
            // Bit 30: the key was already down, so this is auto-repeat.
            if msg.lParam.0 & (1 << 30) == 0 {
                window::toggle();
            }
            SWALLOW_KEY_UP.set(true);
            true
        }
        WM_KEYUP | WM_SYSKEYUP => SWALLOW_KEY_UP.replace(false),
        _ => false,
    }
}

/// Whether key presses in the window are for one of the overlay's text
/// fields.
fn typing(hwnd: isize) -> bool {
    window::visible() && window::with(hwnd, |w| w.gui.typing()).unwrap_or(false)
}

thread_local! {
    /// Keys whose key-down went to the overlay, so their key-up does too,
    /// even if the field lost the keyboard in between.
    static TAKEN_KEYS: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
    /// The characters being typed into the overlay.
    static UNITS: RefCell<crate::text::Units> = RefCell::default();
}

/// Called with each message for one of our windows as it leaves the queue:
/// GPUI handles key presses in its message loop, so the window procedure is
/// too late. Hands key presses to the overlay while one of its text fields
/// has the keyboard, and returns `true` to swallow them.
///
/// Modifiers and Alt combinations (`WM_SYSKEYDOWN`, such as Alt+F4) still go
/// to the app. Other shortcuts don't: Ctrl+V would paste into its message
/// box.
pub fn typed(msg: &MSG) -> bool {
    let hwnd = msg.hwnd.0 as isize;
    let vk = msg.wParam.0 as u16;
    match msg.message {
        WM_KEYDOWN => {
            TAKEN_KEYS.with_borrow_mut(|keys| keys.retain(|&k| k != vk));
            window::with(hwnd, |w| w.gui.take_over());
            if [VK_SHIFT.0, VK_CONTROL.0, VK_MENU.0].contains(&vk) || !typing(hwnd) {
                return false;
            }
            TAKEN_KEYS.with_borrow_mut(|keys| keys.push(vk));
            let held = modifiers();
            // Not with Alt: see `editing_key`.
            if vk == VK_V.0 && held.ctrl && !held.alt {
                crate::gui::paste();
                return true;
            }
            let key = editing_key(vk, modifiers());
            if let Some(key) = key {
                feed(hwnd, key_event(key, true));
            }
            // The app would have done this for its own keys. It posts the
            // characters the key types as WM_CHAR.
            if matches!(key, None | Some(Key::Space)) {
                // SAFETY: a plain call with a message from the queue.
                let _ = unsafe { TranslateMessage(msg) };
            }
            true
        }
        WM_KEYUP | WM_SYSKEYUP => {
            let taken = TAKEN_KEYS.with_borrow_mut(|keys| {
                let before = keys.len();
                keys.retain(|&k| k != vk);
                keys.len() != before
            });
            if taken && let Some(key) = editing_key(vk, modifiers()) {
                feed(hwnd, key_event(key, false));
            }
            taken
        }
        WM_CHAR | WM_DEADCHAR if typing(hwnd) => {
            if msg.message == WM_CHAR
                && let Some(c) = UNITS.with_borrow_mut(|units| units.push(vk))
                && !c.is_control()
            {
                feed(hwnd, Event::Text(c.to_string()));
            }
            true
        }
        _ => false,
    }
}

fn feed(hwnd: isize, event: Event) {
    window::with(hwnd, |w| w.gui.push(event));
    window::request_repaint(hwnd);
}

fn key_event(key: Key, pressed: bool) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed,
        // egui works this out itself.
        repeat: false,
        modifiers: modifiers(),
    }
}

/// The keys that edit a text field rather than type into it.
fn editing_key(vk: u16, modifiers: Modifiers) -> Option<Key> {
    Some(match VIRTUAL_KEY(vk) {
        VK_BACK => Key::Backspace,
        VK_DELETE => Key::Delete,
        VK_LEFT => Key::ArrowLeft,
        VK_RIGHT => Key::ArrowRight,
        VK_HOME => Key::Home,
        VK_END => Key::End,
        VK_RETURN => Key::Enter,
        VK_TAB => Key::Tab,
        // For a button reached with Tab; `typed` types it too.
        VK_SPACE => Key::Space,
        VK_ESCAPE => Key::Escape,
        // Not with Alt: AltGr, which types characters, reads as Ctrl+Alt.
        VK_A if modifiers.ctrl && !modifiers.alt => Key::A,
        VK_Z if modifiers.ctrl && !modifiers.alt => Key::Z,
        _ => return None,
    })
}

/// The signed x and y packed into an `LPARAM`.
fn words(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xffff) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xffff) as u16 as i16 as i32;
    (x, y)
}

fn to_client(hwnd: isize, (x, y): (i32, i32)) -> (i32, i32) {
    let mut point = POINT { x, y };
    // SAFETY: a plain call with a valid in/out pointer.
    let _ = unsafe { ScreenToClient(HWND(hwnd as _), &mut point) };
    (point.x, point.y)
}
