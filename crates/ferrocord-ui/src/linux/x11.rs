//! Input from X11, and what the overlay asks of the X server itself.
//!
//! Phoenix reads its events from libxcb. Our versions of the two functions
//! that hand one over look at it first: what's for the overlay goes to egui
//! and the app gets the next event instead. Pointer moves it always gets,
//! since they also carry how far the wheel has turned, but while the pointer
//! is the overlay's they're moved to a point far outside the window, so
//! nothing in the app under the overlay lights up.
//!
//! A press gives its window every pointer event until it's released (X11's
//! implicit grab), so the overlay needn't ask for that.
//!
//! What the overlay asks for goes over a connection of its own, never the
//! app's.

use std::cell::Cell;
use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use egui::{CursorIcon, Event, Key, Modifiers, MouseWheelUnit, PointerButton, Vec2};
use egui::{MouseWheelSource, TouchPhase};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt, EXPOSE_EVENT, EventMask, ExposeEvent,
    KEY_PRESS_EVENT, KEY_RELEASE_EVENT, KeyButMask, KeyPressEvent,
};
use x11rb::rust_connection::RustConnection;
use xkeysym::Keysym;

use super::vulkan::Repeated;
use super::window;
use crate::guard::guarded;
use crate::log::log;
use crate::routing::{Button, Pointer, Route};

// --- Our own connection ---------------------------------------------------

struct Server {
    connection: RustConnection,
    root: u32,
    scale: f32,
    cursors: Option<x11rb::cursor::Handle>,
    first_keycode: u8,
    last_keycode: u8,
}

static SERVER: OnceLock<Option<Server>> = OnceLock::new();

fn server() -> Option<&'static Server> {
    SERVER
        .get_or_init(|| match connect() {
            Ok(server) => Some(server),
            Err(e) => {
                log!("couldn't connect to the X server, so the overlay can't redraw: {e}");
                None
            }
        })
        .as_ref()
}

fn connect() -> Result<Server, Box<dyn std::error::Error>> {
    let (connection, screen) = x11rb::connect(None)?;
    let root = connection
        .setup()
        .roots
        .get(screen)
        .ok_or("no such screen")?
        .root;
    let resources = x11rb::resource_manager::new_from_default(&connection)?;
    // As GPUI works out its own scale.
    let scale = std::env::var("GPUI_X11_SCALE_FACTOR")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .or_else(|| {
            let dpi = resources.get_value::<f32>("Xft.dpi", "").ok().flatten()?;
            Some(dpi / 96.0)
        })
        .filter(|s| s.is_finite() && (0.5..=8.0).contains(s))
        .unwrap_or(1.0);
    let cursors = x11rb::cursor::Handle::new(&connection, screen, &resources)
        .ok()
        .and_then(|c| c.reply().ok());
    let (first_keycode, last_keycode) = (
        connection.setup().min_keycode,
        connection.setup().max_keycode,
    );
    log!("connected to the X server; scale {scale}");
    Ok(Server {
        connection,
        root,
        scale,
        cursors,
        first_keycode,
        last_keycode,
    })
}

/// Pixels per egui point.
pub fn scale() -> f32 {
    server().map_or(1.0, |s| s.scale)
}

/// Has the window drawn again: sends the app an event that says it was
/// uncovered, which wakes it to read its events, where [`exposed`] takes it.
pub fn expose(window: isize) {
    let Some(server) = server() else { return };
    let event = ExposeEvent {
        response_type: EXPOSE_EVENT,
        sequence: 0,
        window: window as u32,
        x: 0,
        y: 0,
        width: 1,
        height: 1,
        count: 0,
    };
    // Without an event mask it goes to whoever made the window.
    if let Ok(sent) = server
        .connection
        .send_event(false, window as u32, EventMask::NO_EVENT, event)
    {
        // The window may have just closed.
        sent.ignore_error();
    }
    let _ = server.connection.flush();
}

/// Presses and releases Escape in the window, as far as the app can tell.
pub fn press_escape(window: isize) {
    let none = KeyButMask::default();
    send_keys(
        window,
        &[
            (Keysym::Escape, KEY_PRESS_EVENT, none),
            (Keysym::Escape, KEY_RELEASE_EVENT, none),
        ],
    );
}

/// Ctrl+V, likewise.
pub fn press_paste(window: isize) {
    let (none, control) = (KeyButMask::default(), KeyButMask::CONTROL);
    send_keys(
        window,
        &[
            (Keysym::Control_L, KEY_PRESS_EVENT, none),
            (Keysym::v, KEY_PRESS_EVENT, control),
            (Keysym::v, KEY_RELEASE_EVENT, control),
            (Keysym::Control_L, KEY_RELEASE_EVENT, control),
        ],
    );
}

/// Sends the window keys, each with the modifiers held as it's pressed or
/// released.
fn send_keys(window: isize, keys: &[(Keysym, u8, KeyButMask)]) {
    let Some(server) = server() else { return };
    for &(key, kind, state) in keys {
        let Some(keycode) = keycode(key) else {
            return;
        };
        let event = KeyPressEvent {
            response_type: kind,
            detail: keycode,
            sequence: 0,
            time: x11rb::CURRENT_TIME,
            root: server.root,
            event: window as u32,
            child: x11rb::NONE,
            root_x: 0,
            root_y: 0,
            event_x: 0,
            event_y: 0,
            state,
            same_screen: true,
        };
        if let Ok(sent) =
            server
                .connection
                .send_event(false, window as u32, EventMask::NO_EVENT, event)
        {
            sent.ignore_error();
        }
    }
    let _ = server.connection.flush();
}

/// Shows the cursor egui asks for while the pointer is the overlay's, and an
/// arrow once it no longer is. The app sets its own when the pointer reaches
/// something of its that wants another.
pub fn show_cursor(window: isize) {
    static SHOWN: Mutex<Option<CursorIcon>> = Mutex::new(None);
    let wanted = (POINTER.on_overlay(window))
        .then(|| window::with(window, |w| w.gui.cursor()))
        .flatten();
    let Ok(mut shown) = SHOWN.lock() else { return };
    if *shown == wanted {
        return;
    }
    *shown = wanted;
    let names: &[&str] = match wanted.unwrap_or_default() {
        CursorIcon::PointingHand => &["pointer", "hand2", "hand1"],
        CursorIcon::Text | CursorIcon::VerticalText => &["text", "xterm"],
        CursorIcon::Wait | CursorIcon::Progress => &["wait", "watch"],
        CursorIcon::NotAllowed | CursorIcon::NoDrop => &["not-allowed", "crossed_circle"],
        CursorIcon::Move | CursorIcon::Grab | CursorIcon::Grabbing | CursorIcon::AllScroll => {
            &["move", "fleur"]
        }
        CursorIcon::ResizeHorizontal
        | CursorIcon::ResizeEast
        | CursorIcon::ResizeWest
        | CursorIcon::ResizeColumn => &["ew-resize", "sb_h_double_arrow"],
        CursorIcon::ResizeVertical
        | CursorIcon::ResizeNorth
        | CursorIcon::ResizeSouth
        | CursorIcon::ResizeRow => &["ns-resize", "sb_v_double_arrow"],
        _ => &["default", "left_ptr"],
    };
    let Some(server) = server() else { return };
    let Some(cursors) = &server.cursors else {
        return;
    };
    let cursor = names
        .iter()
        .filter_map(|name| cursors.load_cursor(&server.connection, name).ok())
        .find(|&c| c != x11rb::NONE);
    if let Some(cursor) = cursor {
        let change = ChangeWindowAttributesAux::new().cursor(cursor);
        if let Ok(sent) = server
            .connection
            .change_window_attributes(window as u32, &change)
        {
            sent.ignore_error();
        }
        let _ = server.connection.flush();
    }
}

// --- The keyboard ----------------------------------------------------------

/// The keyboard's keysyms, `per` for each keycode from the first.
struct Keyboard {
    per: usize,
    keysyms: Vec<u32>,
}

static KEYBOARD: Mutex<Option<Keyboard>> = Mutex::new(None);

fn with_keyboard<R>(f: impl FnOnce(&Server, &Keyboard) -> R) -> Option<R> {
    let server = server()?;
    let mut keyboard = KEYBOARD.lock().ok()?;
    // The server tells every client when the layout changes.
    while let Ok(Some(event)) = server.connection.poll_for_event() {
        if matches!(event, x11rb::protocol::Event::MappingNotify(_)) {
            *keyboard = None;
        }
    }
    if keyboard.is_none() {
        let count = server.last_keycode - server.first_keycode + 1;
        let reply = server
            .connection
            .get_keyboard_mapping(server.first_keycode, count)
            .ok()?
            .reply()
            .ok()?;
        *keyboard = Some(Keyboard {
            per: reply.keysyms_per_keycode as usize,
            keysyms: reply.keysyms,
        });
    }
    keyboard.as_ref().map(|k| f(server, k))
}

fn keycode(wanted: Keysym) -> Option<u8> {
    with_keyboard(|server, k| {
        let at = k.keysyms.iter().position(|&s| s == wanted.raw())?;
        Some(server.first_keycode + (at / k.per.max(1)) as u8)
    })
    .flatten()
}

const SHIFT: u16 = 1;
const LOCK: u16 = 1 << 1;
const CONTROL: u16 = 1 << 2;
const ALT: u16 = 1 << 3;
const NUM_LOCK: u16 = 1 << 4;
const SUPER: u16 = 1 << 6;
const ALT_GR: u16 = 1 << 7;

/// What a key types with these modifiers. shortcut: no dead keys or input
/// methods; the overlay's one text field searches plugins' English names.
fn keysym(code: u8, state: u16) -> Option<Keysym> {
    with_keyboard(|server, k| {
        let row = code.checked_sub(server.first_keycode)? as usize * k.per;
        let row = k.keysyms.get(row..row + k.per)?;
        pick_shortcut(row, state)
    })
    .flatten()
}

/// The keysym in a key's row of the core mapping, where XKB puts the first
/// two levels of layouts 1 and 2, then levels 3 and 4 of each.
fn pick_keysym(row: &[u32], state: u16) -> Option<Keysym> {
    let at = |i: usize| row.get(i).copied().filter(|&s| s != 0).map(Keysym::new);
    // XKB puts the layout in use in bits 13 and 14.
    let layout = ((state >> 13) & 1) as usize * 2;
    let level3 = if state & ALT_GR != 0 { 4 } else { 0 };
    let base = if at(layout + level3).is_some() {
        layout + level3
    } else if at(layout).is_some() {
        layout
    } else {
        0
    };
    let plain = at(base)?;
    let shifted = at(base + 1).unwrap_or(plain);
    let letter = plain.key_char().is_some_and(char::is_alphabetic);
    let shift = state & SHIFT != 0;
    let upper = if letter {
        shift != (state & LOCK != 0)
    } else if shifted.is_keypad_key() {
        shift != (state & NUM_LOCK != 0)
    } else {
        shift
    };
    let picked = if upper { shifted } else { plain };
    Some(picked)
}

/// [`pick_keysym`], but with Ctrl a key of a layout without Latin letters is
/// what it is in the other one: Ctrl+V is Ctrl+V in Russian too.
fn pick_shortcut(row: &[u32], state: u16) -> Option<Keysym> {
    let sym = pick_keysym(row, state)?;
    let latin = |s: &Keysym| s.key_char().is_some_and(|c| c.is_ascii());
    if state & CONTROL == 0 || sym.key_char().is_none() || latin(&sym) {
        return Some(sym);
    }
    // The layout is in bits 13 and 14.
    [state & !(3 << 13), state & !(3 << 13) | 1 << 13]
        .into_iter()
        .filter_map(|state| pick_keysym(row, state))
        .find(latin)
        .or(Some(sym))
}

fn modifiers(state: u16) -> Modifiers {
    let ctrl = state & CONTROL != 0;
    Modifiers {
        alt: state & ALT != 0,
        ctrl,
        shift: state & SHIFT != 0,
        mac_cmd: false,
        command: ctrl,
    }
}

/// The keys that edit a text field rather than type into it.
fn editing_key(sym: Keysym, state: u16) -> Option<Key> {
    let ctrl = state & CONTROL != 0;
    Some(match sym {
        Keysym::BackSpace => Key::Backspace,
        Keysym::Delete | Keysym::KP_Delete => Key::Delete,
        Keysym::Left | Keysym::KP_Left => Key::ArrowLeft,
        Keysym::Right | Keysym::KP_Right => Key::ArrowRight,
        Keysym::Home | Keysym::KP_Home => Key::Home,
        Keysym::End | Keysym::KP_End => Key::End,
        Keysym::Return | Keysym::KP_Enter => Key::Enter,
        Keysym::Escape => Key::Escape,
        Keysym::Tab | Keysym::ISO_Left_Tab => Key::Tab,
        // For a button reached with Tab; `key` types it too.
        Keysym::space => Key::Space,
        Keysym::a | Keysym::A if ctrl => Key::A,
        Keysym::z | Keysym::Z if ctrl => Key::Z,
        _ => return None,
    })
}

// --- The app's events ------------------------------------------------------

type PollFn = unsafe extern "C" fn(*mut c_void) -> *mut u8;

static POLL: OnceLock<PollFn> = OnceLock::new();
static WAIT: OnceLock<PollFn> = OnceLock::new();

/// Our version of a function the app got from libxcb.
///
/// # Safety
/// `real` must be the library's function of that name.
pub unsafe fn wrap(name: &CStr, real: *mut c_void) -> Option<*mut c_void> {
    let (keep, ours): (&OnceLock<PollFn>, PollFn) = match name.to_bytes() {
        b"xcb_poll_for_event" => (&POLL, poll_for_event),
        b"xcb_wait_for_event" => (&WAIT, wait_for_event),
        _ => return None,
    };
    // SAFETY: as the caller says; both functions take a connection and
    // return an event.
    let _ = keep.set(unsafe { std::mem::transmute::<*mut c_void, PollFn>(real) });
    Some(ours as *mut c_void)
}

unsafe extern "C" fn poll_for_event(connection: *mut c_void) -> *mut u8 {
    // SAFETY: the app's own connection.
    unsafe { next(POLL.get(), connection) }
}

unsafe extern "C" fn wait_for_event(connection: *mut c_void) -> *mut u8 {
    // SAFETY: as above.
    unsafe { next(WAIT.get(), connection) }
}

/// The next event that's for the app.
unsafe fn next(real: Option<&PollFn>, connection: *mut c_void) -> *mut u8 {
    let Some(real) = real else {
        return std::ptr::null_mut();
    };
    loop {
        // SAFETY: the app's own connection. An event is a block from malloc
        // that's ours to change and free until the app gets it.
        unsafe {
            let event = real(connection);
            if event.is_null() {
                return event;
            }
            let mut event_view = Raw::new(event);
            let taken = guarded("an input event", || handle(&mut event_view)).unwrap_or(false);
            if !taken {
                return event;
            }
            libc::free(event.cast());
        }
    }
}

/// An event as libxcb hands it over: the protocol's bytes, but for four of
/// its own after the first 32.
struct Raw<'a>(&'a mut [u8]);

const GENERIC: u8 = 35;
/// The bytes of an XInput pointer event before its lists.
const XI_FIXED: usize = 80;

impl Raw<'_> {
    /// # Safety
    /// `event` must be an event from libxcb, not used elsewhere meanwhile.
    unsafe fn new<'a>(event: *mut u8) -> Raw<'a> {
        // SAFETY: every event has 36 bytes, and one of the generic kind says
        // how many more it has.
        unsafe {
            let mut len = 36;
            if *event & 0x7f == GENERIC {
                len += event.add(4).cast::<u32>().read_unaligned() as usize * 4;
            }
            Raw(std::slice::from_raw_parts_mut(event, len))
        }
    }

    fn at(offset: usize) -> usize {
        if offset < 32 { offset } else { offset + 4 }
    }

    fn get<const N: usize>(&self, offset: usize) -> [u8; N] {
        let at = Self::at(offset);
        self.0
            .get(at..at + N)
            .and_then(|b| b.try_into().ok())
            .unwrap_or([0; N])
    }

    fn set(&mut self, offset: usize, bytes: &[u8]) {
        let at = Self::at(offset);
        if let Some(to) = self.0.get_mut(at..at + bytes.len()) {
            to.copy_from_slice(bytes);
        }
    }

    fn u16(&self, offset: usize) -> u16 {
        u16::from_ne_bytes(self.get(offset))
    }

    fn u32(&self, offset: usize) -> u32 {
        u32::from_ne_bytes(self.get(offset))
    }

    fn i16(&self, offset: usize) -> i32 {
        i16::from_ne_bytes(self.get(offset)) as i32
    }

    /// Reads an event for a pointer or key, core or XInput 2.
    fn read(&self) -> Option<Input> {
        let kind = self.0[0] & 0x7f;
        if kind == GENERIC {
            // Phoenix asks for generic events of no extension but XInput
            // and Present, whose types are other numbers.
            let kind = match self.u16(8) {
                2 => Kind::KeyPress,
                3 => Kind::KeyRelease,
                4 => Kind::Press,
                5 => Kind::Release,
                6 => Kind::Move,
                7 => Kind::Enter,
                8 => Kind::Leave,
                _ => return None,
            };
            if self.0.len() < XI_FIXED {
                return None;
            }
            let crossing = matches!(kind, Kind::Enter | Kind::Leave);
            let fixed = |offset| (self.u32(offset) as i32) >> 16;
            let mask_words = if crossing { 0 } else { self.u16(48) };
            return Some(Input {
                kind,
                window: self.u32(24) as isize,
                x: fixed(40),
                y: fixed(44),
                detail: if crossing { 0 } else { self.u32(16) },
                // The modifiers in effect, and the layout where core events
                // have it.
                state: if crossing {
                    0
                } else {
                    let [layout] = self.get(79);
                    self.u32(72) as u16 & 0xff | (layout as u16 & 3) << 13
                },
                // Bit n is button n.
                buttons: (mask_words > 0).then(|| self.u32(80)),
                xinput: true,
            });
        }
        let kind = match kind {
            2 => Kind::KeyPress,
            3 => Kind::KeyRelease,
            4 => Kind::Press,
            5 => Kind::Release,
            6 => Kind::Move,
            7 => Kind::Enter,
            8 => Kind::Leave,
            _ => return None,
        };
        let state = self.u16(28);
        Some(Input {
            kind,
            window: self.u32(12) as isize,
            x: self.i16(24),
            y: self.i16(26),
            detail: self.0[1] as u32,
            state,
            // Bits 8 to 12 are buttons 1 to 5.
            buttons: Some(((state as u32 >> 8) & 0x1f) << 1),
            xinput: false,
        })
    }

    /// Makes a button event one of another button.
    fn set_button(&mut self, input: &Input, button: u8) {
        if input.xinput {
            self.set(16, &(button as u32).to_ne_bytes());
        } else {
            self.0[1] = button;
        }
        // On a release, the buttons down before it include its own.
        if input.kind == Kind::Release {
            if input.xinput {
                let others = self.u32(80) & !(1 << input.detail);
                self.set(80, &(others | 1 << button).to_ne_bytes());
            } else {
                let bit = |b: u32| 1u16 << (7 + b);
                let others = input.state & !bit(input.detail);
                self.set(28, &(others | bit(button as u32)).to_ne_bytes());
            }
        }
    }

    /// Moves a pointer event to another point in its window.
    fn move_to(&mut self, input: &Input, (x, y): (i32, i32)) {
        let (dx, dy) = (x - input.x, y - input.y);
        if input.xinput {
            for (offset, by) in [(32, dx), (36, dy), (40, dx), (44, dy)] {
                let v = (self.u32(offset) as i32).wrapping_add(by << 16);
                self.set(offset, &v.to_ne_bytes());
            }
        } else {
            for (offset, by) in [(20, dx), (22, dy), (24, dx), (26, dy)] {
                let v = (self.i16(offset) + by).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                self.set(offset, &v.to_ne_bytes());
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Press,
    Release,
    Move,
    Enter,
    Leave,
    KeyPress,
    KeyRelease,
}

#[derive(Debug, PartialEq, Eq)]
struct Input {
    kind: Kind,
    window: isize,
    /// In the window's pixels.
    x: i32,
    y: i32,
    /// The button or keycode.
    detail: u32,
    /// Modifiers and layout, before the event.
    state: u16,
    /// The buttons down before the event, bit n for button n, if it says.
    buttons: Option<u32>,
    xinput: bool,
}

/// Somewhere no window reaches: where the app thinks the pointer is while
/// it's the overlay's.
const AWAY: (i32, i32) = (-10_000, -10_000);

/// Where the pointer last was in the app's windows, for `anchor`'s thread.
struct Position {
    x: AtomicI32,
    y: AtomicI32,
    /// The window whose overlay has the pointer; 0 for none.
    overlay: AtomicI32,
}

static POINTER: Position = Position {
    x: AtomicI32::new(AWAY.0),
    y: AtomicI32::new(AWAY.1),
    overlay: AtomicI32::new(0),
};

impl Position {
    fn on_overlay(&self, window: isize) -> bool {
        self.overlay.load(Ordering::Relaxed) as u32 as isize == window
    }
}

/// Where the pointer last was, in its window's pixels.
pub fn pointer() -> (i32, i32) {
    (
        POINTER.x.load(Ordering::Relaxed),
        POINTER.y.load(Ordering::Relaxed),
    )
}

/// Looks at one of the app's events. Returns whether the overlay took it;
/// if not, the app gets it, perhaps changed.
fn handle(event: &mut Raw<'_>) -> bool {
    if event.0[0] == EXPOSE_EVENT | SENT {
        return exposed(event.u32(4) as isize);
    }
    let Some(input) = event.read() else {
        return false;
    };
    if !window::handles().contains(&input.window) {
        return false;
    }
    match input.kind {
        Kind::KeyPress | Kind::KeyRelease => key(&input),
        _ => pointer_event(event, &input),
    }
}

/// Set in the type of an event a client sent, not the server.
const SENT: u8 = 0x80;

/// [`expose`]'s event is here, on the thread where the app draws: shows the
/// overlay's changes. The app gets the event only if that didn't work.
fn exposed(window: isize) -> bool {
    match super::vulkan::repeat(window) {
        Repeated::Done => true,
        Repeated::Busy => {
            window::presented(window);
            window::schedule_repaint(window, Duration::ZERO);
            true
        }
        Repeated::No => false,
    }
}

/// Wheel turns come as presses of these buttons. The app reads the wheel
/// from pointer moves instead when it can.
fn wheel(detail: u32) -> Option<Vec2> {
    Some(match detail {
        4 => Vec2::new(0.0, 1.0),
        5 => Vec2::new(0.0, -1.0),
        6 => Vec2::new(1.0, 0.0),
        7 => Vec2::new(-1.0, 0.0),
        _ => return None,
    })
}

fn button(detail: u32) -> Option<Button> {
    Some(match detail {
        1 => Button::Left,
        2 => Button::Middle,
        3 => Button::Right,
        8 => Button::X1,
        9 => Button::X2,
        _ => return None,
    })
}

fn pointer_event(event: &mut Raw<'_>, input: &Input) -> bool {
    let (x, y) = (input.x, input.y);
    if input.kind != Kind::Leave {
        POINTER.x.store(x, Ordering::Relaxed);
        POINTER.y.store(y, Ordering::Relaxed);
    }
    let scroll = wheel(input.detail).filter(|_| matches!(input.kind, Kind::Press | Kind::Release));
    let pointer = match input.kind {
        _ if scroll.is_some() => Pointer::Wheel(x, y),
        Kind::Press => match button(input.detail) {
            Some(b) => Pointer::Down(b, x, y),
            None => return false,
        },
        Kind::Release => match button(input.detail) {
            Some(b) => Pointer::Up(b, x, y),
            None => return false,
        },
        Kind::Leave => Pointer::Leave,
        _ => Pointer::Move(x, y),
    };
    if let (Pointer::Down(b, ..), Kind::Press) = (pointer, input.kind) {
        // A click may open or close a menu, which the member list moves
        // around.
        if matches!(b, Button::Left | Button::Right) {
            crate::anchor::watch_menus();
        }
        if b == Button::Right {
            // Before the app opens its menu: was it on a deleted message?
            crate::anchor::right_clicked(x, y);
        }
    }
    let visible = window::visible();
    let Some((route, fed)) = window::with(input.window, |w| {
        let mut fed = false;
        // A press whose release never came: a window manager takes over the
        // pointer when the title bar is dragged.
        if let Some(down) = input.buttons
            && matches!(input.kind, Kind::Press | Kind::Move)
        {
            let is_down = |b: Button| {
                let n = match b {
                    Button::Left => 1,
                    Button::Middle => 2,
                    Button::Right => 3,
                    // Core events don't say.
                    Button::X1 | Button::X2 if !input.xinput => return true,
                    Button::X1 => 8,
                    Button::X2 => 9,
                };
                down & (1 << n) != 0
            };
            if w.router.sync(is_down) {
                w.gui.push(Event::PointerGone);
                fed = true;
            }
        }
        if matches!(pointer, Pointer::Down(..)) {
            w.gui.take_over();
        }
        let over = visible && pointer.position().is_some_and(|(x, y)| w.gui.hit(x, y));
        let outcome = w.router.handle(over, pointer);
        if outcome.route == Route::Overlay {
            let at = w.gui.to_points(x, y);
            match pointer {
                Pointer::Move(..) => w.gui.push(Event::PointerMoved(at)),
                Pointer::Down(b, ..) | Pointer::Up(b, ..) => {
                    // egui needn't have seen the pointer get here.
                    w.gui.push(Event::PointerMoved(at));
                    w.gui.push(Event::PointerButton {
                        pos: at,
                        button: egui_button(b),
                        pressed: matches!(pointer, Pointer::Down(..)),
                        modifiers: modifiers(input.state),
                    });
                }
                Pointer::Wheel(..) => {
                    if let (Some(delta), Kind::Press) = (scroll, input.kind) {
                        w.gui.push(Event::PointerMoved(at));
                        w.gui.push(Event::MouseWheel {
                            unit: MouseWheelUnit::Line,
                            delta,
                            phase: TouchPhase::Move,
                            source: MouseWheelSource::Wheel,
                            modifiers: modifiers(input.state),
                        });
                    }
                }
                Pointer::Leave => {}
            }
            fed = true;
        }
        // A click in the app: it takes the keyboard back.
        if outcome.route == Route::App && matches!(pointer, Pointer::Down(..)) && w.gui.typing() {
            w.gui.stop_typing();
            fed = true;
        }
        if outcome.overlay_leave {
            w.gui.push(Event::PointerGone);
            fed = true;
        }
        (outcome.route, fed)
    }) else {
        return false;
    };
    let overlay = route == Route::Overlay;
    POINTER.overlay.store(
        if overlay {
            input.window as u32 as i32
        } else {
            0
        },
        Ordering::Relaxed,
    );
    if fed {
        window::post_repaint(input.window);
    }
    if !overlay && input.detail == 1 {
        // GifPaste: a click on a GIF opens its menu, where its link is,
        // rather than sending it.
        let theirs = match input.kind {
            Kind::Press => {
                let gif = visible && crate::anchor::take_gif_click(input.window, x, y);
                GIF_PRESSED.set(gif);
                gif
            }
            Kind::Release => GIF_PRESSED.take(),
            _ => false,
        };
        if theirs {
            event.set_button(input, 3);
        }
    }
    if overlay {
        if matches!(input.kind, Kind::Press | Kind::Release) {
            return true;
        }
        event.move_to(input, AWAY);
    } else if input.kind != Kind::Leave
        && let Some(to) = crate::shift::current(input.window).and_then(|s| s.app_point(x, y))
    {
        // To where the app drew what's shown there.
        event.move_to(input, to);
    }
    false
}

fn egui_button(b: Button) -> PointerButton {
    match b {
        Button::Left => PointerButton::Primary,
        Button::Right => PointerButton::Secondary,
        Button::Middle => PointerButton::Middle,
        Button::X1 => PointerButton::Extra1,
        Button::X2 => PointerButton::Extra2,
    }
}

thread_local! {
    /// A press on a GIF became a right press; so does its release.
    static GIF_PRESSED: Cell<bool> = const { Cell::new(false) };
    /// Keys whose press the overlay took, bit n for keycode n, so it takes
    /// their release too.
    static TAKEN: Cell<[u128; 2]> = const { Cell::new([0; 2]) };
}

/// Sets whether the overlay has the key; returns whether it had.
fn take_key(code: u8, on: bool) -> bool {
    let mut taken = TAKEN.get();
    let (word, bit) = (&mut taken[code as usize / 128], 1u128 << (code % 128));
    let had = *word & bit != 0;
    *word = if on { *word | bit } else { *word & !bit };
    TAKEN.set(taken);
    had
}

/// Ctrl+Shift+F12, which shows and hides the overlay, and, while one of the
/// overlay's text fields has the keyboard, what's typed into it. Alt and
/// Super combinations are still the app's.
fn key(input: &Input) -> bool {
    let code = input.detail as u8;
    let state = input.state;
    let typing = window::visible()
        && window::with(input.window, |w| {
            w.gui.take_over();
            w.gui.typing()
        })
        .unwrap_or(false);
    if input.kind == Kind::KeyRelease {
        let taken = take_key(code, false);
        if taken
            && typing
            && let Some(key) = keysym(code, state).and_then(|s| editing_key(s, state))
        {
            feed(input.window, key_event(key, false, state));
        }
        return taken;
    }
    let hotkey = state & (CONTROL | SHIFT) == CONTROL | SHIFT;
    if !typing && !hotkey {
        return false;
    }
    let Some(sym) = keysym(code, state) else {
        return false;
    };
    if hotkey && sym == Keysym::F12 {
        // A repeat comes without a release, or right after one.
        if !take_key(code, true) {
            window::toggle();
        }
        return true;
    }
    if !typing || sym.is_modifier_key() || state & (ALT | SUPER) != 0 {
        return false;
    }
    take_key(code, true);
    if let Some(key) = editing_key(sym, state) {
        feed(input.window, key_event(key, true, state));
        if key == Key::Space && state & CONTROL == 0 {
            feed(input.window, Event::Text(" ".to_owned()));
        }
    } else if state & CONTROL != 0 {
        if matches!(sym, Keysym::v | Keysym::V) {
            crate::gui::paste();
        }
    } else if let Some(c) = sym.key_char().filter(|c| !c.is_control()) {
        feed(input.window, Event::Text(c.to_string()));
    }
    true
}

fn feed(window: isize, event: Event) {
    window::with(window, |w| w.gui.push(event));
    window::post_repaint(window);
}

fn key_event(key: Key, pressed: bool, state: u16) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed,
        // egui works this out itself.
        repeat: false,
        modifiers: modifiers(state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An XInput 2 motion event as libxcb hands it over.
    fn motion(x: i32, y: i32, buttons: u32) -> Vec<u8> {
        let mut wire = vec![0u8; 84];
        wire[0] = GENERIC;
        wire[4..8].copy_from_slice(&13u32.to_ne_bytes());
        wire[8..10].copy_from_slice(&6u16.to_ne_bytes());
        wire[24..28].copy_from_slice(&0x20_0001u32.to_ne_bytes());
        for (at, v) in [(32, x + 100), (36, y + 50), (40, x), (44, y)] {
            wire[at..at + 4].copy_from_slice(&(v << 16).to_ne_bytes());
        }
        wire[48..50].copy_from_slice(&1u16.to_ne_bytes());
        wire[72..76].copy_from_slice(&5u32.to_ne_bytes());
        wire[79] = 1;
        wire[80..84].copy_from_slice(&buttons.to_ne_bytes());
        wire.splice(32..32, [0xaa; 4]);
        wire
    }

    #[test]
    fn xinput_events_are_read_and_moved() {
        let mut bytes = motion(30, 40, 1 << 1);
        // SAFETY: laid out as libxcb's are, as long as it says.
        let mut raw = unsafe { Raw::new(bytes.as_mut_ptr()) };
        let input = raw.read().unwrap();
        assert_eq!(
            input,
            Input {
                kind: Kind::Move,
                window: 0x20_0001,
                x: 30,
                y: 40,
                detail: 0,
                state: 5 | 1 << 13,
                buttons: Some(2),
                xinput: true,
            }
        );
        raw.move_to(&input, (-5, 7));
        let moved = raw.read().unwrap();
        assert_eq!((moved.x, moved.y), (-5, 7));
        // The root position moves along, and libxcb's own bytes don't.
        assert_eq!(raw.u32(32) as i32 >> 16, 95);
        assert_eq!(&bytes[32..36], &[0xaa; 4]);
    }

    #[test]
    fn core_events_are_read_and_moved() {
        let mut bytes = vec![0u8; 36];
        bytes[0] = 4;
        bytes[1] = 3;
        bytes[12..16].copy_from_slice(&7u32.to_ne_bytes());
        bytes[24..26].copy_from_slice(&12i16.to_ne_bytes());
        bytes[26..28].copy_from_slice(&(-3i16).to_ne_bytes());
        bytes[28..30].copy_from_slice(&(1u16 << 8 | 4).to_ne_bytes());
        // SAFETY: as above.
        let mut raw = unsafe { Raw::new(bytes.as_mut_ptr()) };
        let input = raw.read().unwrap();
        assert_eq!((input.kind, input.detail), (Kind::Press, 3));
        assert_eq!((input.window, input.x, input.y), (7, 12, -3));
        assert_eq!(input.buttons, Some(1 << 1));
        raw.move_to(&input, AWAY);
        assert_eq!(raw.read().unwrap().x, AWAY.0);
        // Another button, and on release the mask follows.
        raw.set_button(&input, 1);
        assert_eq!(raw.read().unwrap().detail, 1);
        bytes[0] = 5;
        bytes[1] = 1;
        // SAFETY: as above.
        let mut raw = unsafe { Raw::new(bytes.as_mut_ptr()) };
        let input = raw.read().unwrap();
        raw.set_button(&input, 3);
        let read = raw.read().unwrap();
        assert_eq!((read.detail, read.buttons), (3, Some(1 << 3)));
        // Not a pointer or key event.
        bytes[0] = EXPOSE_EVENT;
        // SAFETY: as above.
        assert!(unsafe { Raw::new(bytes.as_mut_ptr()) }.read().is_none());
    }

    #[test]
    fn keys_type_what_the_modifiers_say() {
        let sym = |s: Keysym| s.raw();
        let a = [sym(Keysym::a), sym(Keysym::A)];
        let pick = |row: &[u32], state| pick_keysym(row, state).unwrap();
        assert_eq!(pick(&a, 0), Keysym::a);
        assert_eq!(pick(&a, SHIFT), Keysym::A);
        assert_eq!(pick(&a, LOCK), Keysym::A);
        assert_eq!(pick(&a, LOCK | SHIFT), Keysym::a);
        // Caps Lock leaves other keys alone.
        let one = [sym(Keysym::_1), sym(Keysym::exclam)];
        assert_eq!(pick(&one, LOCK), Keysym::_1);
        assert_eq!(pick(&one, SHIFT), Keysym::exclam);
        // The second layout, and the first where that has nothing.
        let two = [
            sym(Keysym::q),
            sym(Keysym::Q),
            sym(Keysym::Cyrillic_shorti),
            sym(Keysym::Cyrillic_SHORTI),
        ];
        assert_eq!(pick(&two, 1 << 13), Keysym::Cyrillic_shorti);
        assert_eq!(pick(&a, 1 << 13), Keysym::a);
        let euro = [sym(Keysym::e), sym(Keysym::E), 0, 0, sym(Keysym::EuroSign)];
        assert_eq!(pick(&euro, ALT_GR), Keysym::EuroSign);
        assert!(pick_keysym(&[0, 0], 0).is_none());
        // Shortcuts go by the Latin layout, whichever of the two that is.
        let (v, em) = (
            [Keysym::v, Keysym::V],
            [Keysym::Cyrillic_em, Keysym::Cyrillic_EM],
        );
        for (row, russian) in [([v, em], 1 << 13), ([em, v], 0)] {
            let row = row.concat().into_iter().map(sym).collect::<Vec<_>>();
            assert_eq!(pick_shortcut(&row, russian), Some(Keysym::Cyrillic_em));
            assert_eq!(pick_shortcut(&row, russian | CONTROL), Some(Keysym::v));
        }
    }

    #[test]
    fn a_taken_key_is_given_back_once() {
        assert!(!take_key(200, true));
        assert!(take_key(200, true));
        assert!(!take_key(72, false));
        assert!(take_key(200, false));
        assert!(!take_key(200, false));
    }
}
