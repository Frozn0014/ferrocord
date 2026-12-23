//! Keeps the marks on the messages while those scroll.
//!
//! While they scroll, the app moves them each frame, but says where they are
//! only every tenth of a second or so. So this has a thread of its own that
//! sees by each frame's pixels how far they went since (`frames`), and draws
//! the marks that far from where the app says. What the app says, when it
//! does, corrects that. Without the pixels the marks go by the app's word
//! alone.

use std::collections::{HashMap, VecDeque};
use std::sync::Condvar;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::Accessibility::{
    IUIAutomationElement, TreeScope_Descendants, UIA_GroupControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect};
use windows::core::Result;

use super::frames::{Frames, Strips};
use super::{
    Client, HEARTBEAT, MESSAGE_ACTIONS, Mark, SCROLL_ENDS, STATE, Seen, Wanted, bounds, channel_id,
    message_id, put, wanted,
};
use crate::dock::{self, Found, Rect, Tone};
use crate::log::log;
use crate::window;

/// How often to follow messages that scroll, besides after each frame.
const POLL: Duration = Duration::from_millis(8);
/// How old what's known of the lists may be while they scroll, and otherwise.
const SCROLLING_AGE: Duration = Duration::from_millis(100);
const RESTING_AGE: Duration = Duration::from_secs(1);

/// How many of the last frames what the app says may be about.
const FRAMES_LATE: usize = 6;

/// Wakes this thread, with [`STATE`].
pub(super) static WAKE: Condvar = Condvar::new();

/// A marked message's text or label, in screen pixels.
#[derive(Clone, Debug)]
struct Placed {
    mark: Mark,
    rect: Rect,
    /// The whole message, its author line included.
    whole: Rect,
}

/// The toolbar over a message, in screen pixels.
#[derive(Clone, Debug)]
struct Toolbar {
    rect: Rect,
    message: Rect,
    /// The message's id, if it's a deleted one kept on screen.
    ghost: Option<String>,
}

/// What the overlay needs of one list of messages: the channel's, or a
/// thread's beside it. All where the app says it is.
pub(super) struct Page {
    list: IUIAutomationElement,
    /// Where the list is, in screen pixels.
    area: Rect,
    pub(super) channel: Option<String>,
    /// Every message by its id, and where its top is.
    messages: Vec<(IUIAutomationElement, String, i32)>,
    marks: Vec<(IUIAutomationElement, Placed)>,
    toolbars: Vec<Toolbar>,
    ahead: Ahead,
}

/// How far messages are from where the app says.
#[derive(Default)]
struct Ahead {
    by: i32,
    /// The last frame's pixels.
    strips: Option<Strips>,
    /// How far they moved in each of the last frames, the latest first.
    steps: VecDeque<i32>,
    moved_at: Option<Instant>,
}

impl Ahead {
    /// Takes the next frame. Says whether the messages moved in it.
    fn frame(&mut self, strips: Option<Strips>) -> bool {
        let step = match (&self.strips, &strips) {
            (Some(old), Some(new)) => old.moved(new, self.steps.front().copied().unwrap_or(0)),
            _ => None,
        };
        self.strips = strips;
        match step {
            Some(step) => {
                self.steps.push_front(step);
                self.steps.truncate(FRAMES_LATE);
                self.by += step;
            }
            // The app's next word is all there is to go by.
            None => self.steps.clear(),
        }
        let moved = step.is_some_and(|s| s != 0);
        if moved {
            self.moved_at = Some(Instant::now());
        }
        moved
    }

    /// The app now says they're `by` further down than it did.
    fn told(&mut self, by: i32) {
        if by == 0 {
            return;
        }
        let left = self.by - by;
        // That's about this frame or one of the last few. If it fits one,
        // they are where they were thought to be.
        let mut since = 0;
        let fits = (left == 0)
            || self.steps.iter().any(|step| {
                since += step;
                (since - left).abs() <= 1
            });
        self.by = if fits { left } else { 0 };
    }

    /// Once they've been still a while, the app's word is right. Says whether
    /// it wasn't what was thought.
    fn settle(&mut self) -> bool {
        self.moved_at.is_none_or(|t| t.elapsed() >= SCROLL_ENDS)
            && std::mem::take(&mut self.by) != 0
    }
}

impl Page {
    /// Asks where one of the messages is now, and moves all along with it.
    /// Says whether that changed where they're thought to be; `None` if the
    /// list has to be read again.
    fn nudge(&mut self) -> Option<bool> {
        let middle = self.area.top + self.area.height() / 2;
        // The one least likely to leave the tree next.
        let nearest = self
            .messages
            .iter()
            .min_by_key(|(_, _, top)| (top - middle).abs());
        let Some((element, _, top)) = nearest else {
            return Some(false);
        };
        let by = now(element).ok()?.top - top;
        let thought = self.ahead.by;
        self.ahead.told(by);
        for (_, _, top) in &mut self.messages {
            *top += by;
        }
        for (_, placed) in &mut self.marks {
            placed.rect = placed.rect.offset(0, by);
            placed.whole = placed.whole.offset(0, by);
        }
        for toolbar in &mut self.toolbars {
            toolbar.rect = toolbar.rect.offset(0, by);
            toolbar.message = toolbar.message.offset(0, by);
        }
        Some(self.ahead.by + by != thought)
    }

    /// Takes over what's known of the messages' movement from `old`, the same
    /// list read before.
    fn take_ahead(&mut self, old: Page) {
        if old.area != self.area {
            return;
        }
        let by = self.messages.iter().find_map(|(_, id, top)| {
            let (_, _, was) = old.messages.iter().find(|(_, other, _)| other == id)?;
            Some(top - was)
        });
        self.ahead = old.ahead;
        match by {
            Some(by) => self.ahead.told(by),
            None => self.ahead.by = 0,
        }
    }
}

/// What the overlay draws on the messages of all lists, and where the Clear
/// button goes if the pointer is on a deleted one. `bars` are those over the
/// messages, which don't scroll.
pub(super) fn arranged(pages: &[Page], bars: &[Rect]) -> (Seen, Option<Found>) {
    let mut cursor = POINT::default();
    // SAFETY: a plain call that fills in the point.
    let pointer = unsafe { GetCursorPos(&mut cursor) }
        .is_ok()
        .then_some((cursor.x, cursor.y));
    let mut seen = Seen::default();
    let mut clear = None;
    for page in pages {
        let by = page.ahead.by;
        let marks: Vec<_> = page
            .marks
            .iter()
            .map(|(_, p)| Placed {
                mark: p.mark.clone(),
                rect: p.rect.offset(0, by),
                whole: p.whole.offset(0, by),
            })
            .collect();
        let toolbars: Vec<_> = page
            .toolbars
            .iter()
            .map(|t| Toolbar {
                rect: t.rect.offset(0, by),
                message: t.message.offset(0, by),
                ghost: t.ghost.clone(),
            })
            .collect();
        let found = arrange(page.area, &marks, &toolbars, bars, pointer, &mut seen);
        clear = clear.or(found);
    }
    seen.toolbars.extend(bars);
    (seen, clear)
}

/// The same for one list, added to `seen`.
fn arrange(
    list: Rect,
    marks: &[Placed],
    toolbars: &[Toolbar],
    bars: &[Rect],
    pointer: Option<(i32, i32)>,
    seen: &mut Seen,
) -> Option<Found> {
    let mut ghosts = Vec::new();
    let mut keywords = Vec::new();
    for Placed { mark, rect, whole } in marks {
        match mark {
            Mark::Edited(id) => {
                // Only labels wholly in view: not under the header.
                if !rect.is_tiny() && list.intersect(rect) == Some(*rect) {
                    seen.edited.push((id.clone(), *rect));
                }
            }
            Mark::Content(Tone::Deleted, id) => {
                ghosts.push(*rect);
                // For telling whether a right-click was on it.
                seen.ghost_messages.push((id.clone(), *whole));
            }
            Mark::Content(Tone::Keyword, _) => {
                keywords.push(*rect);
                seen.keyword_messages.extend(whole.intersect(&list));
            }
        }
    }
    // Marks stay off the toolbars, and off the bars over the messages.
    let mut over: Vec<Rect> = toolbars.iter().map(|t| t.rect).collect();
    seen.toolbars.extend(&over);
    over.extend(bars);
    // Deleted first: a deleted message with a keyword stays red.
    for (contents, tone) in [(&ghosts, Tone::Deleted), (&keywords, Tone::Keyword)] {
        for area in dock::ghost_areas(contents, Some(list), &over) {
            seen.tinted.push((area, tone));
        }
    }
    let (places, ids): (Vec<_>, Vec<_>) = toolbars
        .iter()
        .filter_map(|t| Some(((t.rect, t.message), t.ghost.as_ref()?)))
        .unzip();
    let clear = dock::message_actions(&places, Some(list), pointer?)?;
    seen.toolbar_ghost = places
        .iter()
        .position(|(toolbar, _)| *toolbar == clear.anchor)
        .map(|i| ids[i].clone());
    Some(clear)
}

/// Where an element is now, asked of the app. An error if it's gone.
fn now(element: &IUIAutomationElement) -> Result<Rect> {
    // SAFETY: a plain COM call; a stale element fails with an error.
    unsafe { element.CurrentBoundingRectangle() }.map(rect)
}

fn rect(r: RECT) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

impl Client {
    /// Every list of messages in the window. One question, however much
    /// they hold.
    pub(super) fn pages(&self, root: &IUIAutomationElement) -> Result<Vec<Page>> {
        let wanted = wanted();
        let mut pages = Vec::new();
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            // Not found comes back as an error too.
            let Ok(lists) =
                root.FindAllBuildCache(TreeScope_Descendants, &self.lists, &self.whole_list)
            else {
                return Ok(pages);
            };
            for i in 0..lists.Length()? {
                let page = page(lists.GetElement(i)?, &wanted)?;
                if page.channel.is_some() {
                    pages.push(page);
                }
            }
        }
        Ok(pages)
    }

    /// The same lists again, as they are now. An error if one is gone.
    fn again(&self, pages: &[Page]) -> Result<Vec<Page>> {
        let wanted = wanted();
        pages
            .iter()
            .map(|p| {
                // SAFETY: a plain COM call; a stale element fails with an error.
                let list = unsafe { p.list.BuildUpdatedCache(&self.whole_list)? };
                page(list, &wanted)
            })
            .collect()
    }
}

/// Reads a list out of what was cached with it, without asking the app.
fn page(list: IUIAutomationElement, wanted: &Wanted) -> Result<Page> {
    // SAFETY: its bounds were asked for.
    let area = unsafe { bounds(&list)? };
    let mut page = Page {
        list: list.clone(),
        area,
        channel: None,
        messages: Vec::new(),
        marks: Vec::new(),
        toolbars: Vec::new(),
        ahead: Ahead::default(),
    };
    read(&list, None, wanted, &mut page)?;
    Ok(page)
}

/// Reads what's under `element`. `message`: the one that's in, if any.
fn read(
    element: &IUIAutomationElement,
    message: Option<(&str, Rect)>,
    wanted: &Wanted,
    page: &mut Page,
) -> Result<()> {
    // SAFETY: plain COM calls on what was cached; all that's read was asked
    // for.
    unsafe {
        // None comes back as an error too.
        let Ok(children) = element.GetCachedChildren() else {
            return Ok(());
        };
        for i in 0..children.Length()? {
            let child = children.GetElement(i)?;
            let id = String::from_utf16_lossy(&child.CachedAutomationId()?);
            let rect = bounds(&child)?;
            if let Some(message) = message_id(&id) {
                page.channel = channel_id(&id).map(str::to_owned).or(page.channel.take());
                page.messages
                    .push((child.clone(), message.to_owned(), rect.top));
                read(&child, Some((message, rect)), wanted, page)?;
                continue;
            }
            if let Some((message, whole)) = message {
                if let Some(mark) = wanted.mark(&id) {
                    page.marks
                        .push((child.clone(), Placed { mark, rect, whole }));
                } else if child.CachedControlType()? == UIA_GroupControlTypeId
                    && String::from_utf16_lossy(&child.CachedName()?) == MESSAGE_ACTIONS
                {
                    page.toolbars.push(Toolbar {
                        rect,
                        message: whole,
                        ghost: wanted.ghosts.iter().find(|g| *g == message).cloned(),
                    });
                    continue;
                }
            }
            read(&child, message, wanted, page)?;
        }
    }
    Ok(())
}

/// What this thread knows of one window.
struct Followed {
    /// Where the window was.
    frame: Rect,
    root: IUIAutomationElement,
    pages: Vec<Page>,
    read_at: Instant,
}

/// Follows messages for as long as the app runs.
pub(super) fn run() {
    let result = std::panic::catch_unwind(|| {
        let client = match Client::new() {
            Ok(client) => client,
            Err(e) => {
                log!("couldn't follow messages as they scroll: {e}");
                return;
            }
        };
        let mut frames = match Frames::new() {
            Ok(frames) => Some(frames),
            Err(e) => {
                log!("couldn't read the app's frames, so marks trail as messages scroll: {e}");
                None
            }
        };
        let mut followed = HashMap::new();
        loop {
            wait();
            if !window::visible() {
                continue;
            }
            let open = window::handles();
            followed.retain(|h, _| open.contains(h));
            // The frames are the main window's.
            let mut frames = frames.as_mut().filter(|_| open.len() == 1);
            for hwnd in open {
                follow(&client, frames.as_deref_mut(), hwnd, &mut followed);
            }
        }
    });
    if result.is_err() {
        log!("the thread following messages panicked; they're only looked at now and then");
    }
}

/// Waits until the app drew something, or while messages scroll for a
/// moment.
fn wait() {
    let start = Instant::now();
    let Ok(mut state) = STATE.lock() else {
        std::thread::sleep(HEARTBEAT);
        return;
    };
    loop {
        let limit = if state.scrolling() { POLL } else { HEARTBEAT };
        let waited = start.elapsed();
        if std::mem::take(&mut state.drew) || waited >= limit {
            return;
        }
        match WAKE.wait_timeout(state, limit - waited) {
            Ok((woken, _)) => state = woken,
            Err(_) => return,
        }
    }
}

/// Moves the marks on the window's messages to where those are now.
fn follow(
    client: &Client,
    mut frames: Option<&mut Frames>,
    hwnd: isize,
    all: &mut HashMap<isize, Followed>,
) {
    // Something open over the app may have emptied the tree, with all still
    // on screen. The full looks see to that.
    let Some((scrolling, bars)) = STATE.lock().ok().and_then(|s| {
        (!s.menus.contains_key(&hwnd)).then(|| {
            let bars = s.bars.get(&hwnd).cloned().unwrap_or_default();
            (s.scrolling(), bars)
        })
    }) else {
        return;
    };
    let mut frame = RECT::default();
    // SAFETY: a plain call that fills in the rectangle.
    if unsafe { GetWindowRect(HWND(hwnd as _), &mut frame) }.is_err() {
        return;
    }
    let frame = rect(frame);
    let mut moved = false;
    let mut old = None;
    if let Some(known) = all.get_mut(&hwnd).filter(|k| k.frame == frame) {
        // With nothing to mark, there's no need to look at each frame.
        let mut frames = frames.as_mut().filter(|_| !wanted().is_empty());
        for page in &mut known.pages {
            let strips = frames
                .as_mut()
                .and_then(|f| f.read(in_client(hwnd, page.area)?));
            moved |= page.ahead.frame(strips);
        }
        let nudged: Option<Vec<bool>> = known.pages.iter_mut().map(Page::nudge).collect();
        moved |= nudged.as_ref().is_some_and(|n| n.contains(&true));
        let mut settled = false;
        for page in &mut known.pages {
            settled |= page.ahead.settle();
        }
        if moved {
            scrolled();
        }
        if moved || settled {
            let (seen, clear) = arranged(&known.pages, &bars);
            put(hwnd, seen, clear);
        }
        let age = if scrolling || moved {
            SCROLLING_AGE
        } else {
            RESTING_AGE
        };
        if nudged.is_some() && known.read_at.elapsed() < age {
            return;
        }
        old = all.remove(&hwnd);
    }
    let read = || -> Result<Followed> {
        let root = match &old {
            Some(known) => known.root.clone(),
            // SAFETY: a plain COM call; a stale window fails with an error.
            None => unsafe { client.uia.ElementFromHandle(HWND(hwnd as _))? },
        };
        let again = old
            .as_ref()
            .filter(|k| (scrolling || moved) && !k.pages.is_empty())
            .and_then(|k| client.again(&k.pages).ok());
        let pages = match again {
            Some(pages) => pages,
            None => client.pages(&root)?,
        };
        Ok(Followed {
            frame,
            root,
            pages,
            read_at: Instant::now(),
        })
    };
    // One that failed is tried again on the next frame.
    if let Ok(mut known) = read() {
        for old in old.into_iter().flat_map(|k| k.pages) {
            if let Some(page) = known.pages.iter_mut().find(|p| p.channel == old.channel) {
                page.take_ahead(old);
            }
        }
        // With no list there may be a dialog: as above.
        if !known.pages.is_empty() {
            let (seen, clear) = arranged(&known.pages, &bars);
            put(hwnd, seen, clear);
        }
        all.insert(hwnd, known);
    }
}

/// `rect`, on screen, in the window's client pixels.
fn in_client(hwnd: isize, rect: Rect) -> Option<Rect> {
    let mut origin = POINT::default();
    // SAFETY: a plain call with a valid in/out pointer; a stale handle fails.
    unsafe { ClientToScreen(HWND(hwnd as _), &mut origin) }
        .as_bool()
        .then(|| rect.offset(-origin.x, -origin.y))
}

/// Notes that messages moved just now.
fn scrolled() {
    if let Ok(mut state) = STATE.lock() {
        state.scrolled = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: Rect = Rect {
        left: 100,
        top: 100,
        right: 900,
        bottom: 700,
    };

    fn placed(mark: Mark, top: i32) -> Placed {
        Placed {
            mark,
            rect: Rect::new(150, top, 700, 20),
            whole: Rect::new(100, top - 20, 800, 40),
        }
    }

    #[test]
    fn marks_are_cut_to_the_list_as_they_scroll() {
        let arrange = |keyword: &Placed, edited: &Placed| {
            let mut seen = Seen::default();
            arrange(
                LIST,
                &[keyword.clone(), edited.clone()],
                &[],
                &[],
                None,
                &mut seen,
            );
            seen
        };
        let keyword = placed(Mark::Content(Tone::Keyword, "1".into()), 300);
        let edited = placed(Mark::Edited("2".into()), 400);
        let seen = arrange(&keyword, &edited);
        assert_eq!(seen.tinted, [(keyword.rect, Tone::Keyword)]);
        assert_eq!(seen.keyword_messages, [keyword.whole]);
        assert_eq!(seen.edited, [("2".to_owned(), edited.rect)]);
        // Both now half under the header.
        let keyword = placed(keyword.mark, 90);
        let edited = placed(edited.mark, 90);
        let seen = arrange(&keyword, &edited);
        assert_eq!(seen.tinted, [(Rect::new(150, 100, 700, 10), Tone::Keyword)]);
        assert_eq!(seen.keyword_messages, [Rect::new(100, 100, 800, 10)]);
        assert!(seen.edited.is_empty());
    }

    #[test]
    fn clear_goes_by_the_deleted_message_under_the_pointer() {
        let toolbar = |top, ghost: Option<&str>| Toolbar {
            rect: Rect::new(800, top - 10, 80, 30),
            message: Rect::new(100, top, 800, 40),
            ghost: ghost.map(str::to_owned),
        };
        let toolbars = [toolbar(300, Some("1")), toolbar(400, None)];
        let at = |y| {
            let mut seen = Seen::default();
            let clear = arrange(LIST, &[], &toolbars, &[], Some((200, y)), &mut seen);
            (seen.toolbar_ghost, clear.map(|f| f.anchor))
        };
        assert_eq!(at(320), (Some("1".to_owned()), Some(toolbars[0].rect)));
        assert_eq!(at(420), (None, None));
    }

    #[test]
    fn what_the_app_says_late_changes_nothing() {
        let mut ahead = Ahead {
            by: 60,
            steps: VecDeque::from([10, 20, 30]),
            ..Default::default()
        };
        // Where they were two frames ago.
        ahead.told(30);
        assert_eq!(ahead.by, 30);
        // Where they are now.
        ahead.told(30);
        assert_eq!(ahead.by, 0);
        // Somewhere they never were: it knows better.
        ahead.told(-200);
        assert_eq!(ahead.by, 0);
    }
}
