//! Turns window messages into [`Pointer`] events for the router, and acts on
//! what it decides: swallows what belongs to the overlay, passes the rest on.
//!
//! GPUI 0.3 reads the mouse through the classic `WM_MOUSEMOVE` and
//! `WM_*BUTTON*` messages. `WM_POINTER*` are handled too, for builds that
//! turn on `EnableMouseInPointer`; a pointer message the app doesn't handle
//! comes back as a mouse message, which the router copes with.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_CONTROL, VK_F12, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, HTCLIENT, IDC_ARROW, IDC_SIZEALL, LoadCursorW, MSG, SetCursor, WM_KEYDOWN,
    WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_POINTERDOWN,
    WM_POINTERHWHEEL, WM_POINTERUP, WM_POINTERUPDATE, WM_POINTERWHEEL, WM_RBUTTONDBLCLK,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDBLCLK,
    WM_XBUTTONDOWN, WM_XBUTTONUP, XBUTTON1,
};

use std::cell::Cell;

use crate::routing::{Button, Capture, Pointer, Route};
use crate::window;

/// Sent when the mouse leaves a window that asked with `TrackMouseEvent`. The
/// `windows` crate files it under `UI::Controls`.
pub const WM_MOUSELEAVE: u32 = 0x02A3;

/// What the window procedure should do with a message.
#[derive(Default)]
pub struct Handled {
    /// `Some`: the overlay took the message; return this without calling the
    /// app. `None`: pass it on.
    pub result: Option<LRESULT>,
    /// Send the app a `WM_MOUSELEAVE` first.
    pub app_leave: bool,
}

impl Handled {
    fn taken(result: isize) -> Self {
        Handled {
            result: Some(LRESULT(result)),
            app_leave: false,
        }
    }
}

pub fn handle(hwnd: isize, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Handled {
    if msg == window::repaint_message() {
        window::on_repaint_message(hwnd);
        return Handled::taken(0);
    }
    match msg {
        // Over the panel the window must report client area, or a click on a
        // custom title bar would drag the window instead.
        WM_NCHITTEST => {
            let (x, y) = to_client(hwnd, words(lparam));
            if over_panel(hwnd, x, y) {
                return Handled::taken(HTCLIENT as isize);
            }
            Handled::default()
        }
        WM_SETCURSOR => set_cursor(hwnd, lparam),
        _ => match pointer_event(hwnd, msg, wparam, lparam) {
            Some(event) => route(hwnd, event),
            None => Handled::default(),
        },
    }
}

fn over_panel(hwnd: isize, x: i32, y: i32) -> bool {
    window::with(hwnd, |w| w.router.over_panel(window::visible(), x, y)).unwrap_or(false)
}

/// Shows an arrow over the panel, or a move cursor while dragging it. GPUI
/// would otherwise show whatever its own hover state last picked.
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
    let state = window::with(hwnd, |w| {
        (
            w.router.overlay_pressed() || w.router.over_panel(window::visible(), x, y),
            w.router.panel().dragging(),
        )
    });
    let Some((true, dragging)) = state else {
        return Handled::default();
    };
    let shape = if dragging { IDC_SIZEALL } else { IDC_ARROW };
    // SAFETY: system cursors need no module and are never freed.
    unsafe {
        if let Ok(cursor) = LoadCursorW(None, shape) {
            SetCursor(Some(cursor));
        }
    }
    Handled::taken(1)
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
        WM_MOUSELEAVE => Pointer::Leave,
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

fn route(hwnd: isize, event: Pointer) -> Handled {
    let client = window::client_size(hwnd);
    let Some(outcome) = window::with(hwnd, |w| w.router.handle(window::visible(), client, event))
    else {
        return Handled::default();
    };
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
        if outcome.track_leave {
            let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: handle,
                dwHoverTime: 0,
            });
        }
    }
    if outcome.repaint {
        window::request_repaint(hwnd);
    }
    Handled {
        result: (outcome.route == Route::Overlay).then_some(LRESULT(0)),
        app_leave: outcome.app_leave,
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
