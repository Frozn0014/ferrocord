//! What the overlay reads from the app's pickers, dialogs and message box,
//! and what it presses there for you: AlwaysTrust, CopyEmojiMarkdown,
//! GifPaste, CharacterCounter and MentionAvatars.
//!
//! All of it goes by the `AutomationId`s Phoenix gives its controls, and by
//! names where there are none. One that isn't there means that plugin does
//! nothing.
//!
//! The Linux half is in `atspi`.

use std::sync::atomic::AtomicBool;

use ferrocord_core::link::{EmojiQuery, Mentions};
#[cfg(windows)]
use windows::Win32::Foundation::{LPARAM, WPARAM};
#[cfg(windows)]
use windows::Win32::Graphics::Gdi::ScreenToClient;
#[cfg(windows)]
use windows::Win32::UI::Accessibility::{
    IUIAutomationInvokePattern, IUIAutomationTextPattern, IUIAutomationValuePattern,
    PropertyConditionFlags_MatchSubstring, TreeScope, TreeScope_Element, UIA_CONTROLTYPE_ID,
    UIA_EditControlTypeId, UIA_InvokePatternId, UIA_TextPatternId, UIA_ValuePatternId,
    UIA_WindowControlTypeId,
};
#[cfg(windows)]
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VIRTUAL_KEY, VK_CONTROL, VK_V,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, PostMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP,
};

use super::*;
#[cfg(windows)]
use crate::clipboard;

/// Discord's warnings about an untrusted link and a risky download: the
/// dialog's title, and the button that goes on. Neither has an id.
/// shortcut: English, like [`MESSAGE_ACTIONS`].
pub(super) const LINK_WARNING: (&str, &str) = ("Leaving Discord", "Visit Site");
pub(super) const DOWNLOAD_WARNING: (&str, &str) =
    ("Potential Dangerous Download", "Continue to download");
/// The grid of the emoji picker, and the panel of the GIF picker. What's in
/// them has no ids.
pub(super) const EMOJI_GRID: &str = "emoji-picker-grid";
pub(super) const GIF_RESULTS: &str = "gif-results";
pub(super) const GIF_COPY_LINK: &str = "gif-picker-copy-link";
pub(super) const COMPOSER: &str = "chat-composer";

/// How soon after a click a warning has to open to be taken as its doing.
const CLICK_LEADS: Duration = Duration::from_secs(5);
/// How long the right-clicked emoji waits for its menu to open.
const MENU_OPENS: Duration = Duration::from_secs(1);
/// How long each step of pasting a GIF's link may take.
const STEP: Duration = Duration::from_millis(1000);
/// How often a step looks whether it's done.
pub(super) const STEP_POLL: Duration = Duration::from_millis(30);
/// The tallest a mention on one line is, in pixels per 96 DPI: one that
/// wraps is taller, and its `@` isn't at its left edge.
pub(super) const MENTION_LINE: i32 = 40;

/// What's in the emoji or GIF picker, in screen pixels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cells {
    pub(super) emojis: Vec<(EmojiQuery, Rect)>,
    pub(super) gifs: Vec<Rect>,
    pub(super) stars: Vec<Rect>,
}

impl Cells {
    fn emoji_at(&self, x: i32, y: i32) -> Option<&EmojiQuery> {
        self.emojis
            .iter()
            .find(|(_, r)| holds(r, x, y))
            .map(|(e, _)| e)
    }

    fn gif_at(&self, x: i32, y: i32) -> bool {
        let hit = |rects: &[Rect]| rects.iter().any(|r| holds(r, x, y));
        hit(&self.gifs) && !hit(&self.stars)
    }
}

fn holds(r: &Rect, x: i32, y: i32) -> bool {
    r.left <= x && x < r.right && r.top <= y && y < r.bottom
}

/// The emoji a picker cell shows, from a name like `:skull: :skeleton:`,
/// which lists each name it goes by. Other names, such as a category's, give
/// none.
pub(super) fn named_emoji(names: &str) -> Option<EmojiQuery> {
    let first = names.split_whitespace().next()?;
    let name = first.strip_prefix(':')?.strip_suffix(':')?;
    (!name.is_empty()).then(|| EmojiQuery {
        id: None,
        name: name.to_owned(),
    })
}

/// What to copy for an emoji: a custom one's markdown, or a standard one as
/// it is, or by its `:name:` if that's all the app says.
pub fn emoji_text(
    emoji: &EmojiQuery,
    markdown: Option<String>,
    copy_unicode: bool,
) -> Option<String> {
    markdown.or_else(|| {
        (emoji.id.is_none() && copy_unicode).then(|| {
            if emoji.name.is_ascii() {
                format!(":{}:", emoji.name)
            } else {
                emoji.name.clone()
            }
        })
    })
}

/// The picture for a mention that reads `text`, such as `@Ferris`.
pub(super) fn mention_image<'a>(text: &str, message: &'a Mentions) -> Option<&'a str> {
    let name = text.trim().strip_prefix('@')?;
    message
        .mentions
        .iter()
        .find(|m| m.names.iter().any(|n| n == name))
        .map(|m| m.image.as_str())
}

/// The emoji the open menu was opened on.
pub fn menu_emoji() -> Option<EmojiQuery> {
    STATE
        .lock()
        .ok()
        .and_then(|s| s.menu_emoji.as_ref().map(|(emoji, _)| emoji.clone()))
}

/// Notes which emoji a right-click was on, if any.
pub(super) fn emoji_right_clicked(state: &mut State, x: i32, y: i32) {
    state.menu_emoji = state
        .cells
        .values()
        .find_map(|cells| cells.emoji_at(x, y))
        .map(|emoji| (emoji.clone(), Instant::now()));
}

/// Forgets the right-clicked emoji once its menu is gone.
pub(super) fn menu_closed(state: &mut State) {
    if state
        .menu_emoji
        .as_ref()
        .is_some_and(|(_, at)| at.elapsed() > MENU_OPENS)
    {
        state.menu_emoji = None;
    }
}

/// Whether a warning opening now is a click's doing.
pub(super) fn just_clicked() -> bool {
    STATE
        .lock()
        .is_ok_and(|s| s.clicked.is_some_and(|at| at.elapsed() < CLICK_LEADS))
}

/// A click on a GIF in the picker, in screen pixels.
#[derive(Clone, Copy)]
pub(super) struct GifClick {
    pub(super) hwnd: isize,
    #[cfg(windows)]
    x: i32,
    #[cfg(windows)]
    y: i32,
}

#[cfg(windows)]
/// The next click goes to the app: it's one of ours.
static PASS_CLICK: AtomicBool = AtomicBool::new(false);
/// Pasting a GIF's link didn't work once, so clicks go to the app from then
/// on. Otherwise a change in Phoenix would leave no way to send a GIF.
static GIFS_FAILED: AtomicBool = AtomicBool::new(false);

/// Called with each left press at `x`, `y` (screen pixels). Takes one on a
/// GIF, whose link then goes into the message box in place of the GIF being
/// sent; the press isn't for the app then. (On Linux it is, but as a right
/// press, which opens the menu with the link.)
pub fn take_gif_click(hwnd: isize, x: i32, y: i32) -> bool {
    #[cfg(windows)]
    if PASS_CLICK.swap(false, Ordering::Relaxed) {
        return false;
    }
    if GIFS_FAILED.load(Ordering::Relaxed) || !crate::config::features().gif_paste {
        return false;
    }
    let Ok(mut state) = STATE.lock() else {
        return false;
    };
    let hit = state.cells.get(&hwnd).is_some_and(|c| c.gif_at(x, y));
    if hit {
        state.gif_click = Some(GifClick {
            hwnd,
            #[cfg(windows)]
            x,
            #[cfg(windows)]
            y,
        });
    }
    hit
}

fn take_click() -> Option<GifClick> {
    STATE.lock().ok()?.gif_click.take()
}

/// Puts the link of a GIF that was clicked into the message box.
pub(super) fn paste_gif(client: &Client) {
    let Some(click) = take_click() else { return };
    if let Err(why) = client.paste_gif(click) {
        log!("couldn't paste a GIF's link, so clicks send GIFs again: {why}");
        GIFS_FAILED.store(true, Ordering::Relaxed);
    }
    // One made meanwhile, as in a double click, has nothing left to be on.
    take_click();
}

#[cfg(windows)]
/// Presses and releases a mouse button at a screen position, for the app
/// alone: the pointer stays where it is.
fn post_click(hwnd: isize, x: i32, y: i32, (down, up): (u32, u32), held: usize) {
    let window = HWND(hwnd as _);
    let mut point = POINT { x, y };
    // SAFETY: plain calls; a stale handle just fails.
    unsafe {
        if !ScreenToClient(window, &mut point).as_bool() {
            return;
        }
        let at = LPARAM((((point.y as u16 as u32) << 16) | point.x as u16 as u32) as isize);
        let _ = PostMessageW(Some(window), down, WPARAM(held), at);
        let _ = PostMessageW(Some(window), up, WPARAM(0), at);
    }
}

#[cfg(windows)]
fn press_paste() -> bool {
    let key = |key: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let down = KEYBD_EVENT_FLAGS::default();
    let keys = [
        key(VK_CONTROL, down),
        key(VK_V, down),
        key(VK_V, KEYEVENTF_KEYUP),
        key(VK_CONTROL, KEYEVENTF_KEYUP),
    ];
    // SAFETY: a plain call with whole, valid inputs.
    unsafe { SendInput(&keys, size_of::<INPUT>() as i32) as usize == keys.len() }
}

/// Tries `step` until it gives something, for at most [`STEP`].
pub(super) fn wait_for<R>(mut step: impl FnMut() -> Option<R>) -> Option<R> {
    let end = Instant::now() + STEP;
    loop {
        if let Some(done) = step() {
            return Some(done);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(STEP_POLL);
    }
}

#[cfg(windows)]
/// Matches one of Discord's warnings, and in it the button that goes on.
struct Warning {
    dialog: IUIAutomationCondition,
    button: IUIAutomationCondition,
}

#[cfg(windows)]
/// The conditions and state this module's searches need.
pub(super) struct Finders {
    /// Also fetches names, which the other searches have no use for.
    named: IUIAutomationCacheRequest,
    /// Also fetches the children, to tell a GIF by its star.
    with_children: IUIAutomationCacheRequest,
    link_warning: Warning,
    download_warning: Warning,
    emoji_grid: IUIAutomationCondition,
    gif_results: IUIAutomationCondition,
    buttons: IUIAutomationCondition,
    gif_copy_link: IUIAutomationCondition,
    composer: IUIAutomationCondition,
    edit: IUIAutomationCondition,
    /// Matches what has an `@` in its name.
    at_names: IUIAutomationCondition,
    /// The warning on screen was already answered.
    answered: Cell<bool>,
}

#[cfg(windows)]
impl Finders {
    pub(super) fn new(uia: &IUIAutomation) -> Result<Finders> {
        // SAFETY: plain COM calls building conditions.
        unsafe {
            let named = uia.CreateCacheRequest()?;
            named.AddProperty(UIA_BoundingRectanglePropertyId)?;
            named.AddProperty(UIA_AutomationIdPropertyId)?;
            named.AddProperty(UIA_NamePropertyId)?;
            let id = |id: &str| {
                uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(id))
            };
            let part = |property, part: &str| {
                uia.CreatePropertyConditionEx(
                    property,
                    &VARIANT::from(part),
                    PropertyConditionFlags_MatchSubstring,
                )
            };
            let with_children = uia.CreateCacheRequest()?;
            with_children.AddProperty(UIA_BoundingRectanglePropertyId)?;
            with_children.AddProperty(UIA_ControlTypePropertyId)?;
            with_children.SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0))?;
            let kind = |kind: UIA_CONTROLTYPE_ID| {
                uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(kind.0))
            };
            let called = |of: UIA_CONTROLTYPE_ID, name: &str| {
                uia.CreateAndCondition(
                    &uia.CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(name))?,
                    &kind(of)?,
                )
            };
            let warning = |(title, button)| -> Result<Warning> {
                Ok(Warning {
                    dialog: called(UIA_WindowControlTypeId, title)?,
                    button: called(UIA_ButtonControlTypeId, button)?,
                })
            };
            Ok(Finders {
                named,
                with_children,
                link_warning: warning(LINK_WARNING)?,
                download_warning: warning(DOWNLOAD_WARNING)?,
                emoji_grid: id(EMOJI_GRID)?,
                gif_results: id(GIF_RESULTS)?,
                buttons: kind(UIA_ButtonControlTypeId)?,
                gif_copy_link: part(UIA_AutomationIdPropertyId, GIF_COPY_LINK)?,
                composer: id(COMPOSER)?,
                edit: kind(UIA_EditControlTypeId)?,
                at_names: part(UIA_NamePropertyId, "@")?,
                answered: Cell::new(false),
            })
        }
    }
}

#[cfg(windows)]
fn invoke(element: &IUIAutomationElement) -> Result<()> {
    // SAFETY: plain COM calls; a stale element fails with an error.
    unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)?
            .Invoke()
    }
}

#[cfg(windows)]
impl Client {
    /// Answers the warning about an untrusted link or download that a click
    /// just brought up, once. Called while something covers the app.
    pub(super) fn trust(&self, root: &IUIAutomationElement) {
        let features = crate::config::features();
        if !features.trust_links && !features.trust_files {
            return;
        }
        if !just_clicked() {
            return;
        }
        let finders = &self.finders;
        let mut asking = false;
        for (warning, on) in [
            (&finders.link_warning, features.trust_links),
            (&finders.download_warning, features.trust_files),
        ] {
            if !on {
                continue;
            }
            // Both have to match, so no other dialog is ever answered.
            // SAFETY: plain COM calls; not found comes back as an error.
            let Ok(button) = (unsafe {
                root.FindFirst(TreeScope_Children, &warning.dialog)
                    .and_then(|dialog| dialog.FindFirst(TreeScope_Children, &warning.button))
            }) else {
                continue;
            };
            asking = true;
            if finders.answered.replace(true) {
                continue;
            }
            match invoke(&button) {
                Ok(()) => log!("answered a warning about a link or download"),
                Err(e) => log!("couldn't answer a warning: {e}"),
            }
        }
        if !asking {
            finders.answered.set(false);
        }
    }

    /// Nothing covers the app, so the next warning is a new one.
    pub(super) fn uncovered(&self) {
        self.finders.answered.set(false);
    }

    /// The elements `condition` matches, with their id, name and bounds.
    fn named(
        &self,
        root: &IUIAutomationElement,
        condition: &IUIAutomationCondition,
    ) -> Result<Vec<(IUIAutomationElement, String, String, Rect)>> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            let Ok(found) =
                root.FindAllBuildCache(TreeScope_Descendants, condition, &self.finders.named)
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            for i in 0..found.Length()? {
                let element = found.GetElement(i)?;
                let id = String::from_utf16_lossy(&element.CachedAutomationId()?);
                let name = String::from_utf16_lossy(&element.CachedName()?);
                let rect = bounds(&element)?;
                if !rect.is_tiny() {
                    out.push((element, id, name, rect));
                }
            }
            Ok(out)
        }
    }

    /// What the open emoji or GIF picker shows, for the plugins that are on.
    pub(super) fn cells(&self, root: &IUIAutomationElement) -> Result<Cells> {
        let features = crate::config::features();
        let mut cells = Cells::default();
        let finders = &self.finders;
        // SAFETY: a plain COM call; not found comes back as an error.
        let find = |condition: &IUIAutomationCondition| unsafe {
            root.FindFirstBuildCache(TreeScope_Descendants, condition, &self.cache)
        };
        if features.copy_emoji
            && let Ok(grid) = find(&finders.emoji_grid)
        {
            // SAFETY: its bounds were asked for.
            let shown = unsafe { bounds(&grid)? };
            // The cells' buttons: a row is named after all it holds.
            for (_, _, name, rect) in self.named(&grid, &finders.buttons)? {
                // It has more rows than show.
                if let Some(rect) = rect.intersect(&shown)
                    && let Some(emoji) = named_emoji(&name)
                {
                    cells.emojis.push((emoji, rect));
                }
            }
        }
        if features.gif_paste
            && let Ok(results) = find(&finders.gif_results)
        {
            // SAFETY: plain COM calls; a stale element fails with an error,
            // and what's read was asked for.
            unsafe {
                let shown = bounds(&results)?;
                let gifs = results.FindAllBuildCache(
                    TreeScope_Children,
                    &finders.buttons,
                    &finders.with_children,
                )?;
                for i in 0..gifs.Length()? {
                    let gif = gifs.GetElement(i)?;
                    // A GIF has a star on it. A category, which only opens,
                    // hasn't, and having no children is an error too.
                    let Ok(parts) = gif.GetCachedChildren() else {
                        continue;
                    };
                    for j in 0..parts.Length()? {
                        let part = parts.GetElement(j)?;
                        if part.CachedControlType()? == UIA_ButtonControlTypeId {
                            cells.gifs.extend(bounds(&gif)?.intersect(&shown));
                            cells.stars.extend(bounds(&part)?.intersect(&shown));
                            break;
                        }
                    }
                }
            }
        }
        Ok(cells)
    }

    /// The window's own buttons, among them those of the bars Discord puts
    /// over the messages, such as "5 new messages".
    pub(super) fn window_buttons(&self, root: &IUIAutomationElement) -> Result<Vec<Rect>> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            let found =
                root.FindAllBuildCache(TreeScope_Children, &self.finders.buttons, &self.cache)?;
            (0..found.Length()?)
                .map(|i| bounds(&found.GetElement(i)?))
                .collect()
        }
    }

    /// How many characters are selected and how many there are in the message
    /// box, as Discord counts them (UTF-16 units). The text itself isn't kept.
    pub(super) fn typed(&self, root: &IUIAutomationElement) -> Option<(usize, usize)> {
        // SAFETY: plain COM calls; a stale element fails with an error.
        unsafe {
            let composer = root
                .FindFirst(TreeScope_Descendants, &self.finders.composer)
                .ok()?;
            let edit = composer
                .FindFirst(TreeScope_Subtree, &self.finders.edit)
                .unwrap_or(composer);
            let count = edit
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .and_then(|value| value.CurrentValue())
                .ok()?
                .len();
            let selected = || -> Result<usize> {
                let ranges = edit
                    .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)?
                    .GetSelection()?;
                let mut selected = 0;
                for i in 0..ranges.Length()? {
                    selected += ranges.GetElement(i)?.GetText(-1)?.len();
                }
                Ok(selected)
            };
            Some((selected().unwrap_or(0), count))
        }
    }

    /// Where the mentions on screen are, each with its picture.
    pub(super) fn mentions(
        &self,
        root: &IUIAutomationElement,
        walker: &IUIAutomationTreeWalker,
        toolbars: &[Rect],
    ) -> Result<Vec<(Rect, String)>> {
        let known: HashMap<String, Mentions> =
            crate::link::with(|history, _| history.mentions()).unwrap_or_default();
        let mut out = Vec::new();
        if known.is_empty() {
            return Ok(out);
        }
        // SAFETY: a plain call; no window gives 0.
        let dpi = unsafe {
            root.CurrentNativeWindowHandle().map_or(96, |h| {
                windows::Win32::UI::HiDpi::GetDpiForWindow(h).max(96)
            })
        };
        let tallest = MENTION_LINE * dpi as i32 / 96;
        for (element, _, name, rect) in self.named(root, &self.finders.at_names)? {
            if !name.trim_start().starts_with('@') || rect.height() > tallest {
                continue;
            }
            // The message's text is a few levels up.
            let mut up = element;
            for _ in 0..4 {
                // SAFETY: plain COM calls; a stale element fails with an error.
                let Ok(parent) = (unsafe { walker.GetParentElementBuildCache(&up, &self.cache) })
                else {
                    break;
                };
                // SAFETY: as above; the id was asked for.
                let id = String::from_utf16_lossy(&unsafe { parent.CachedAutomationId()? });
                if let Some(message) = id.strip_prefix("message-content-") {
                    if let Some(image) = known.get(message).and_then(|m| mention_image(&name, m)) {
                        // SAFETY: as above.
                        let whole =
                            unsafe { walker.GetParentElementBuildCache(&parent, &self.cache) };
                        let list = self.message_list(walker, &whole?)?;
                        if list.is_none_or(|l| l.intersect(&rect) == Some(rect))
                            && !toolbars.iter().any(|t| t.overlaps(&rect))
                        {
                            out.push((rect, image.to_owned()));
                        }
                    }
                    break;
                }
                up = parent;
            }
        }
        Ok(out)
    }

    /// Copies the clicked GIF's link through the app's own menu, closes the
    /// picker and pastes the link into the message box. What the clipboard
    /// said before is put back.
    fn paste_gif(&self, click: GifClick) -> std::result::Result<(), String> {
        let GifClick { hwnd, x, y } = click;
        // SAFETY: a plain COM call; a stale window fails with an error.
        let root = unsafe { self.uia.ElementFromHandle(HWND(hwnd as _)) }
            .map_err(|e| format!("no window: {e}"))?;
        let cells = self.cells(&root).unwrap_or_default();
        if !cells.gif_at(x, y) {
            // The picker scrolled since; what's there now gets the click.
            if !cells.gifs.is_empty() {
                PASS_CLICK.store(true, Ordering::Relaxed);
                post_click(hwnd, x, y, (WM_LBUTTONDOWN, WM_LBUTTONUP), 1);
            }
            return Ok(());
        }
        let before = clipboard::text();
        let result = self.copy_and_paste(&root, click);
        // The app reads the clipboard once it gets to the key press.
        std::thread::sleep(Duration::from_millis(300));
        let ours = clipboard::text().is_some_and(|now| now.starts_with("http"));
        if let Some(before) = before.filter(|_| ours) {
            let _ = clipboard::set_text(hwnd, &before);
        }
        result
    }

    fn copy_and_paste(
        &self,
        root: &IUIAutomationElement,
        GifClick { hwnd, x, y }: GifClick,
    ) -> std::result::Result<(), String> {
        let finders = &self.finders;
        let find = |condition: &IUIAutomationCondition| {
            // SAFETY: a plain COM call; not found comes back as an error.
            unsafe { root.FindFirst(TreeScope_Descendants, condition) }.ok()
        };
        let sequence = clipboard::sequence();
        post_click(hwnd, x, y, (WM_RBUTTONDOWN, WM_RBUTTONUP), 2);
        let copy = wait_for(|| find(&finders.gif_copy_link)).ok_or("the GIF has no Copy Link")?;
        invoke(&copy).map_err(|e| format!("Copy Link: {e}"))?;
        let link = wait_for(|| {
            (clipboard::sequence() != sequence)
                .then(clipboard::text)
                .flatten()
                .map(|text| text.trim().to_owned())
                .filter(|text| text.starts_with("https://") && !text.contains(char::is_whitespace))
        })
        .ok_or("Copy Link copied no link")?;
        let composer = wait_for(|| {
            // Not whether anything is open: a tooltip may be, by now.
            if find(&finders.gif_results).is_none() {
                return find(&finders.composer);
            }
            window::close_app_menus();
            std::thread::sleep(4 * STEP_POLL);
            None
        })
        .ok_or("the picker didn't close")?;
        // SAFETY: plain calls. Phoenix gives the box the focus by itself when
        // the picker closes, so a refusal is fine.
        let in_front = unsafe {
            let _ = composer.SetFocus();
            GetForegroundWindow().0 as isize == hwnd
        };
        if !in_front {
            return Err("another window is in front".into());
        }
        clipboard::set_text(hwnd, &format!("{link} ")).map_err(|e| format!("clipboard: {e}"))?;
        press_paste()
            .then_some(())
            .ok_or_else(|| "Windows refused the key press".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrocord_core::link::Mention;

    #[test]
    fn an_emoji_goes_by_its_first_name() {
        let name = |names| named_emoji(names).map(|e| e.name);
        assert_eq!(name(":skull: :skeleton:").as_deref(), Some("skull"));
        assert_eq!(name(":crab~1:").as_deref(), Some("crab~1"));
        assert_eq!(name(" "), None);
        assert_eq!(name("::"), None);
        assert_eq!(name("Frequently Used"), None);
    }

    #[test]
    fn standard_emojis_copy_as_themselves() {
        let emoji = |id: Option<&str>, name: &str| EmojiQuery {
            id: id.map(str::to_owned),
            name: name.to_owned(),
        };
        let markdown = Some("<:crab:1>".to_owned());
        assert_eq!(
            emoji_text(&emoji(Some("1"), "crab"), markdown.clone(), true),
            markdown
        );
        assert_eq!(
            emoji_text(&emoji(None, "crab"), None, true).as_deref(),
            Some(":crab:")
        );
        assert_eq!(
            emoji_text(&emoji(None, "🦀"), None, true).as_deref(),
            Some("🦀")
        );
        assert_eq!(emoji_text(&emoji(None, "crab"), None, false), None);
        // A custom one the proxy doesn't know has no markdown to give.
        assert_eq!(emoji_text(&emoji(Some("1"), "crab"), None, true), None);
    }

    #[test]
    fn a_gifs_star_is_not_the_gif() {
        let cells = Cells {
            gifs: vec![Rect::new(0, 0, 100, 100)],
            stars: vec![Rect::new(80, 0, 20, 20)],
            ..Cells::default()
        };
        assert!(cells.gif_at(50, 50));
        assert!(!cells.gif_at(90, 10));
        assert!(!cells.gif_at(150, 50));
    }

    #[test]
    fn mentions_match_any_of_the_names_whole() {
        let message = Mentions {
            message_id: "1".into(),
            mentions: vec![Mention {
                names: vec!["Crab".into(), "ferris".into()],
                image: "avatars/9/h".into(),
            }],
        };
        assert_eq!(mention_image("@ferris", &message), Some("avatars/9/h"));
        assert_eq!(mention_image("@ferris hello", &message), None);
        assert_eq!(mention_image("ferris", &message), None);
    }
}
