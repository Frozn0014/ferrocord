//! The clipboard's text. On X11 the clipboard is whichever window last said
//! it has something: others ask that window for it. So what the overlay
//! copies is handed out by a thread of ours, from a hidden window, until
//! something else is copied or Discord closes.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt, CreateWindowAux, EventMask, PropMode, SELECTION_NOTIFY_EVENT,
    SelectionNotifyEvent, SelectionRequestEvent, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME, NONE};

use crate::log::log;

type Error = Box<dyn std::error::Error + Send + Sync>;

/// How long the window that has the clipboard may take to answer.
const ANSWER: Duration = Duration::from_millis(500);
/// The most text read, in the property's units of four bytes. A longer one
/// comes in parts, which isn't worth supporting for a link.
const MOST: u32 = 1 << 20;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD,
        TARGETS,
        UTF8_STRING,
        TEXT: b"text/plain;charset=utf-8",
        FERROCORD_CLIPBOARD,
    }
}

struct Clipboard {
    connection: RustConnection,
    window: u32,
    atoms: Atoms,
    /// What we have on the clipboard, while it's ours.
    ours: Mutex<Option<String>>,
    /// One answer at a time: whether the text asked for is in our property.
    answers: Mutex<Receiver<bool>>,
}

static CLIPBOARD: OnceLock<Option<Clipboard>> = OnceLock::new();

fn clipboard() -> Option<&'static Clipboard> {
    let mut answered = None;
    let clipboard = CLIPBOARD
        .get_or_init(|| {
            let (tell, answers) = channel();
            match connect(answers) {
                Ok(clipboard) => {
                    answered = Some(tell);
                    Some(clipboard)
                }
                Err(e) => {
                    log!("no clipboard: {e}");
                    None
                }
            }
        })
        .as_ref()?;
    if let Some(answered) = answered {
        std::thread::spawn(move || serve(clipboard, &answered));
    }
    Some(clipboard)
}

fn connect(answers: Receiver<bool>) -> Result<Clipboard, Error> {
    let (connection, screen) = x11rb::connect(None)?;
    let root = connection
        .setup()
        .roots
        .get(screen)
        .ok_or("no such screen")?
        .root;
    let window = connection.generate_id()?;
    connection
        .create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )?
        .check()?;
    let atoms = Atoms::new(&connection)?.reply()?;
    Ok(Clipboard {
        connection,
        window,
        atoms,
        ours: Mutex::new(None),
        answers: Mutex::new(answers),
    })
}

/// Hands out what we copied, and passes on answers to what we asked.
fn serve(clipboard: &Clipboard, answered: &Sender<bool>) {
    loop {
        match clipboard.connection.wait_for_event() {
            Ok(Event::SelectionRequest(request)) => {
                // The window asking may be gone by now.
                let _ = clipboard.hand_out(&request);
            }
            Ok(Event::SelectionClear(_)) => {
                if let Ok(mut ours) = clipboard.ours.lock() {
                    *ours = None;
                }
            }
            Ok(Event::SelectionNotify(answer)) => {
                let _ = answered.send(answer.property != NONE);
            }
            Ok(_) => {}
            Err(e) => {
                log!("the clipboard's connection ended: {e}");
                return;
            }
        }
    }
}

impl Clipboard {
    fn hand_out(&self, request: &SelectionRequestEvent) -> Result<(), Error> {
        let atoms = &self.atoms;
        // An old client may leave the property to us.
        let property = if request.property == NONE {
            request.target
        } else {
            request.property
        };
        let text = self.ours.lock().ok().and_then(|ours| ours.clone());
        let given = match text {
            Some(_) if request.target == atoms.TARGETS => {
                let targets = [atoms.TARGETS, atoms.UTF8_STRING, atoms.TEXT];
                self.connection.change_property32(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    AtomEnum::ATOM,
                    &targets,
                )?;
                true
            }
            Some(text) if [atoms.UTF8_STRING, atoms.TEXT].contains(&request.target) => {
                self.connection.change_property8(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    request.target,
                    text.as_bytes(),
                )?;
                true
            }
            _ => false,
        };
        let answer = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if given { property } else { NONE },
        };
        self.connection
            .send_event(false, request.requestor, EventMask::NO_EVENT, answer)?
            .ignore_error();
        self.connection.flush()?;
        Ok(())
    }

    fn read(&self) -> Result<Option<String>, Error> {
        let atoms = &self.atoms;
        let answers = self.answers.lock().map_err(|_| "a panic")?;
        // One that came too late for the last read.
        while answers.try_recv().is_ok() {}
        let into: Atom = atoms.FERROCORD_CLIPBOARD;
        self.connection.convert_selection(
            self.window,
            atoms.CLIPBOARD,
            atoms.UTF8_STRING,
            into,
            CURRENT_TIME,
        )?;
        self.connection.flush()?;
        if !answers.recv_timeout(ANSWER).unwrap_or(false) {
            return Ok(None);
        }
        let found = self
            .connection
            .get_property(true, self.window, into, AtomEnum::ANY, 0, MOST)?
            .reply()?;
        Ok((found.type_ == atoms.UTF8_STRING && found.bytes_after == 0)
            .then(|| String::from_utf8_lossy(&found.value).into_owned()))
    }
}

/// The text on the clipboard, if it holds any.
pub fn text() -> Option<String> {
    let clipboard = clipboard()?;
    if let Some(ours) = clipboard.ours.lock().ok()?.clone() {
        return Some(ours);
    }
    clipboard.read().ok().flatten()
}

/// Puts `text` on the clipboard. `_owner` is one of the app's windows, which
/// Windows wants to know.
pub fn set_text(_owner: isize, text: &str) -> Result<(), Error> {
    let clipboard = clipboard().ok_or("no X server")?;
    // First: whoever is told asks at once.
    *clipboard.ours.lock().map_err(|_| "a panic")? = Some(text.to_owned());
    clipboard
        .connection
        .set_selection_owner(clipboard.window, clipboard.atoms.CLIPBOARD, CURRENT_TIME)?
        .check()?;
    Ok(())
}
