//! Reads the app's controls on Linux, over AT-SPI (D-Bus).
//!
//! AccessKit gives each control the same name, kind and id here as in UI
//! Automation (the id as `AccessibleId`), so this finds what the Windows
//! client finds, by the same rules. What differs is the asking: AT-SPI has no
//! search, only questions about one control at a time. So a look walks the
//! whole tree, level by level with every question of a level asked at once,
//! and then picks from what it read. A control's kind and id don't change, so
//! those are asked once and remembered.
//!
//! Positions are in the window's own pixels.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use ferrocord_core::link::Mentions;
use futures_util::future::{join, join_all};
use zbus::{OwnedObjectPath, OwnedVariant};

use super::actions::{
    COMPOSER, GIF_COPY_LINK, MENTION_LINE, STEP_POLL, just_clicked, mention_image, named_emoji,
    wait_for,
};
use super::{
    Cells, Docks, GifClick, Look, MEMBERS, MESSAGE_ACTIONS, Mark, ROWS_TRIED, Seen, Wanted,
    channel_id, log_popups, menu_emoji, message_id, wanted,
};
use crate::dock::{self, Dock, Found, Locate, Rect, Tone, WORKSPACE_ID};
use crate::linux::{clipboard, x11};
use crate::log::log;
use crate::window;

type Result<T> = std::result::Result<T, zbus::Error>;

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const ACTION: &str = "org.a11y.atspi.Action";
const TEXT: &str = "org.a11y.atspi.Text";
const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
/// `GetExtents` relative to the window.
const WINDOW_COORDS: u32 = 1;
/// How long one question may wait for the app.
const TIMEOUT: Duration = Duration::from_secs(1);
/// The grid of the emoji picker, and the panel of the GIF picker. What's in
/// them has no ids.
const EMOJI_GRID: &str = "emoji-picker-grid";
const GIF_RESULTS: &str = "gif-results";
/// Discord's warnings about an untrusted link and a risky download: the
/// dialog's title, and the button that goes on.
const LINK_WARNING: (&str, &str) = ("Leaving Discord", "Visit Site");
const DOWNLOAD_WARNING: (&str, &str) = ("Potentially Dangerous Download", "Continue to download");
/// The start of the id of a message's text.
const MESSAGE_TEXT: &str = "message-content-";
/// Controls remembered before starting over.
const REMEMBERED: usize = 20_000;

/// The roles that matter here, as AT-SPI numbers them.
mod role {
    pub const DIALOG: u32 = 16;
    pub const IMAGE: u32 = 27;
    pub const LABEL: u32 = 29;
    pub const LIST: u32 = 31;
    pub const MENU: u32 = 33;
    pub const MENU_ITEM: u32 = 35;
    pub const PANEL: u32 = 39;
    pub const BUTTON: u32 = 43;
    pub const TABLE_CELL: u32 = 56;
    pub const TITLE_BAR: u32 = 104;
    pub const GROUPING: u32 = 98;
}

/// What never changes about a control.
#[derive(Clone, Debug, Default, PartialEq)]
struct Fixed {
    role: u32,
    id: String,
    name: String,
}

#[derive(Debug, Default)]
struct Node {
    path: OwnedObjectPath,
    fixed: Fixed,
    /// For what's told apart by a name that can change: an emoji in the
    /// picker, whose cells are used again as it scrolls, a mention, and a
    /// dialog and its buttons.
    name: String,
    rect: Rect,
    parent: Option<usize>,
    children: Vec<usize>,
}

/// The app's controls, the window first, each before its children.
#[derive(Debug, Default)]
struct Tree {
    nodes: Vec<Node>,
}

pub struct Client {
    bus: zbus::Connection,
    /// The app's name on the bus, once it has registered.
    app: RefCell<Option<String>>,
    fixed: RefCell<HashMap<String, Fixed>>,
    /// Whether the app itself has been up, past its loading and login
    /// screens. Those look like popups over it: there's no pane yet.
    been_up: Cell<bool>,
    /// The warning on screen was already answered.
    answered: Cell<bool>,
}

impl Client {
    pub fn new() -> Result<Client> {
        zbus::block_on(async {
            let address = crate::linux::accessibility_bus().await?;
            let bus = zbus::connection::Builder::address(address.as_str())
                .method_timeout(TIMEOUT)
                .build()
                .await?;
            log!("connected to the accessibility bus");
            Ok(Client {
                bus,
                app: RefCell::new(None),
                fixed: RefCell::new(HashMap::new()),
                been_up: Cell::new(false),
                answered: Cell::new(false),
            })
        })
    }

    /// Finds the docks' anchors and the messages to mark, like the Windows
    /// client's `find`.
    pub fn find(&self, hwnd: isize, menu_for_ghost: bool) -> Result<Look> {
        let tree = zbus::block_on(self.tree(hwnd, true))?;
        if tree.by_id(WORKSPACE_ID).is_some() {
            self.been_up.set(true);
        }
        if !self.been_up.get() {
            return Ok(Look {
                docks: Docks::new(),
                seen: Some(Seen::default()),
                channel: None,
                menus: Vec::new(),
                cells: Some(Cells::default()),
            });
        }
        self.trust(&tree);
        let mut look = tree.look(&wanted(), menu_for_ghost, x11::pointer());
        if crate::config::features().character_counter
            && let Some(seen) = &mut look.seen
        {
            seen.typed = tree
                .by_id(COMPOSER)
                .and_then(|at| zbus::block_on(self.typed(&tree.nodes[at].path)).ok());
        }
        Ok(look)
    }

    /// Where the menus and popups open in the window are.
    pub fn covering(&self, hwnd: isize) -> Result<Vec<Rect>> {
        if !self.been_up.get() {
            return Ok(Vec::new());
        }
        let covers = zbus::block_on(self.tree(hwnd, false))?.covers();
        if covers.is_empty() {
            self.answered.set(false);
        } else if self.trusting() {
            self.trust(&zbus::block_on(self.tree(hwnd, true))?);
        }
        Ok(covers)
    }

    /// Whether a warning on screen now would be answered.
    fn trusting(&self) -> bool {
        let features = crate::config::features();
        (features.trust_links || features.trust_files) && just_clicked()
    }

    /// Answers the warning about an untrusted link or download that a click
    /// just brought up, once.
    fn trust(&self, tree: &Tree) {
        if !self.trusting() {
            return;
        }
        let features = crate::config::features();
        let button = [
            (LINK_WARNING, features.trust_links),
            (DOWNLOAD_WARNING, features.trust_files),
        ]
        .into_iter()
        .find_map(|(warning, on)| tree.warning(warning).filter(|_| on));
        match button {
            None => self.answered.set(false),
            Some(_) if self.answered.replace(true) => {}
            Some(button) => match zbus::block_on(self.press(&tree.nodes[button].path)) {
                Ok(()) => log!("answered a warning about a link or download"),
                Err(e) => log!("couldn't answer a warning: {e}"),
            },
        }
    }

    /// Presses a button, as far as the app can tell.
    async fn press(&self, path: &OwnedObjectPath) -> Result<()> {
        let app = self.app().await?;
        let pressed: bool = self.call(&app, path, ACTION, "DoAction", &0i32).await?;
        if pressed {
            Ok(())
        } else {
            Err(zbus::Error::Failure("it can't be pressed".into()))
        }
    }

    /// How many characters are selected and how many there are in the message
    /// box, as Discord counts them (UTF-16 units). The text itself isn't kept.
    async fn typed(&self, composer: &OwnedObjectPath) -> Result<(usize, usize)> {
        let app = self.app().await?;
        let units = |text: String| text.encode_utf16().count();
        let read = async |from: i32, to: i32| {
            self.call::<_, String>(&app, composer, TEXT, "GetText", &(from, to))
                .await
                .map(units)
        };
        let count = read(0, -1).await?;
        let mut selected = 0;
        if count > 0 {
            // Without a selection it gives an empty one, or an error.
            let (from, to): (i32, i32) = self
                .call(&app, composer, TEXT, "GetSelection", &0i32)
                .await
                .unwrap_or_default();
            if from < to {
                selected = read(from, to).await.unwrap_or(0);
            }
        }
        Ok((selected, count))
    }

    /// Copies the GIF's link through the app's own menu, which the click
    /// opened (see `x11`), closes the picker and pastes the link into the
    /// message box. What the clipboard said before is put back.
    pub(super) fn paste_gif(&self, GifClick { hwnd }: GifClick) -> std::result::Result<(), String> {
        let before = clipboard::text();
        // So the link shows even if it's what was copied last.
        clipboard::set_text(hwnd, "").map_err(|e| format!("clipboard: {e}"))?;
        let result = self.copy_and_paste(hwnd);
        // The app reads the clipboard once it gets to the key press.
        std::thread::sleep(Duration::from_millis(300));
        let ours = clipboard::text().is_none_or(|now| now.is_empty() || now.starts_with("http"));
        if let Some(before) = before.filter(|_| ours) {
            let _ = clipboard::set_text(hwnd, &before);
        }
        result
    }

    fn copy_and_paste(&self, hwnd: isize) -> std::result::Result<(), String> {
        let tree = || zbus::block_on(self.tree(hwnd, true)).ok();
        let copy = wait_for(|| {
            let tree = tree()?;
            let at = tree.all(|f| f.id.ends_with(GIF_COPY_LINK)).next()?;
            Some(tree.nodes[at].path.clone())
        })
        .ok_or("the GIF has no Copy Link")?;
        zbus::block_on(self.press(&copy)).map_err(|e| format!("Copy Link: {e}"))?;
        let link = wait_for(|| {
            clipboard::text()
                .map(|text| text.trim().to_owned())
                .filter(|text| text.starts_with("https://") && !text.contains(char::is_whitespace))
        })
        .ok_or("Copy Link copied no link")?;
        // The message box gets the keyboard back once the picker is gone.
        wait_for(|| {
            if tree()?.covers().is_empty() {
                return Some(());
            }
            window::close_app_menus();
            std::thread::sleep(4 * STEP_POLL);
            None
        })
        .ok_or("the picker didn't close")?;
        clipboard::set_text(hwnd, &format!("{link} ")).map_err(|e| format!("clipboard: {e}"))?;
        std::thread::sleep(STEP_POLL);
        x11::press_paste(hwnd);
        Ok(())
    }

    async fn call<B, R>(
        &self,
        to: &str,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
    ) -> Result<R>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: serde::de::DeserializeOwned + zbus::zvariant::Type,
    {
        self.bus
            .call_method(Some(to), path, Some(interface), method, body)
            .await?
            .body()
            .deserialize()
    }

    async fn property(
        &self,
        to: &str,
        path: &str,
        interface: &str,
        name: &str,
    ) -> Result<OwnedVariant> {
        self.call(
            to,
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            &(interface, name),
        )
        .await
    }

    async fn children(&self, to: &str, path: &str) -> Result<Vec<(String, OwnedObjectPath)>> {
        self.call(to, path, ACCESSIBLE, "GetChildren", &()).await
    }

    /// This process's name on the accessibility bus.
    async fn app(&self) -> Result<String> {
        if let Some(app) = self.app.borrow().clone() {
            return Ok(app);
        }
        for (name, _) in self.children(REGISTRY, ROOT).await? {
            let pid: Result<u32> = self
                .call(
                    "org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "GetConnectionUnixProcessID",
                    &name,
                )
                .await;
            if pid.is_ok_and(|pid| pid == std::process::id()) {
                log!("the app's controls are at {name}");
                *self.app.borrow_mut() = Some(name.clone());
                return Ok(name);
            }
        }
        Err(zbus::Error::Failure("the app isn't registered yet".into()))
    }

    /// The window's tree: the `whole` of it, or only its top and the menus
    /// there, which is all it takes to see what covers the app.
    /// shortcut: with several windows open, all are read as one; Phoenix has
    /// one main window.
    async fn tree(&self, _hwnd: isize, whole: bool) -> Result<Tree> {
        let app = self.app().await?;
        let windows = match self.children(&app, ROOT).await {
            Ok(windows) => windows,
            Err(e) => {
                // It may have registered anew.
                *self.app.borrow_mut() = None;
                return Err(e);
            }
        };
        if self.fixed.borrow().len() > REMEMBERED {
            self.fixed.borrow_mut().clear();
        }
        let mut tree = Tree::default();
        let mut level: Vec<(Option<usize>, OwnedObjectPath)> =
            windows.into_iter().map(|(_, path)| (None, path)).collect();
        while !level.is_empty() {
            let read = join_all(level.iter().map(|(parent, path)| {
                let parent = parent.map(|at: usize| &tree.nodes[at].fixed);
                self.node(&app, path, parent)
            }))
            .await;
            let mut next = Vec::new();
            for ((parent, path), read) in level.into_iter().zip(read) {
                // Gone since its parent was read.
                let Ok((fixed, name, rect, children)) = read else {
                    continue;
                };
                let at = tree.nodes.len();
                let role = fixed.role;
                tree.nodes.push(Node {
                    path,
                    fixed,
                    name,
                    rect,
                    parent,
                    children: Vec::new(),
                });
                if let Some(parent) = parent {
                    tree.nodes[parent].children.push(at);
                }
                if whole || parent.is_none() || role == role::MENU || role == role::MENU_ITEM {
                    next.extend(children.into_iter().map(|(_, path)| (Some(at), path)));
                }
            }
            level = next;
        }
        Ok(tree)
    }

    async fn fixed(&self, app: &str, path: &OwnedObjectPath) -> Result<Fixed> {
        let known = self.fixed.borrow().get(path.as_str()).cloned();
        if let Some(known) = known {
            return Ok(known);
        }
        let role = self.call(app, path, ACCESSIBLE, "GetRole", &());
        let id = self.property(app, path, ACCESSIBLE, "AccessibleId");
        let (role, id) = join(role, id).await;
        let role = role?;
        let id = id
            .ok()
            .and_then(|v| String::try_from(v).ok())
            .unwrap_or_default();
        // Names are only told apart for these, and hold message text
        // elsewhere.
        let name = if matches!(role, role::LIST | role::PANEL | role::GROUPING) {
            self.name(app, path).await
        } else {
            String::new()
        };
        let fixed = Fixed { role, id, name };
        self.fixed
            .borrow_mut()
            .insert(path.as_str().to_owned(), fixed.clone());
        Ok(fixed)
    }

    async fn name(&self, app: &str, path: &OwnedObjectPath) -> String {
        self.property(app, path, ACCESSIBLE, "Name")
            .await
            .ok()
            .and_then(|v| String::try_from(v).ok())
            .unwrap_or_default()
    }

    async fn node(
        &self,
        app: &str,
        path: &OwnedObjectPath,
        parent: Option<&Fixed>,
    ) -> Result<(Fixed, String, Rect, Vec<(String, OwnedObjectPath)>)> {
        // Text and pictures, half of the tree, hold nothing.
        let leaf = self
            .fixed
            .borrow()
            .get(path.as_str())
            .is_some_and(|f| matches!(f.role, role::LABEL | role::IMAGE));
        let children = async {
            if leaf {
                return Ok(Vec::new());
            }
            self.children(app, path).await
        };
        let fixed = self.fixed(app, path);
        let rect = self.call::<_, (i32, i32, i32, i32)>(
            app,
            path,
            COMPONENT,
            "GetExtents",
            &WINDOW_COORDS,
        );
        let ((fixed, rect), children) = join(join(fixed, rect), children).await;
        let fixed = fixed?;
        let named =
            parent.is_some_and(|p| p.id.starts_with(MESSAGE_TEXT) || p.role == role::DIALOG);
        let name = match fixed.role {
            role::BUTTON if named => self.name(app, path).await,
            role::TABLE_CELL | role::DIALOG => self.name(app, path).await,
            _ => String::new(),
        };
        // One without a place on screen says so with an error or -1s.
        let (x, y, width, height) = rect.unwrap_or_default();
        Ok((
            fixed,
            name,
            Rect::new(x, y, width.max(0), height.max(0)),
            children?,
        ))
    }
}

impl Tree {
    fn all(&self, test: impl Fn(&Fixed) -> bool) -> impl Iterator<Item = usize> {
        self.nodes
            .iter()
            .enumerate()
            .filter(move |(_, n)| test(&n.fixed))
            .map(|(i, _)| i)
    }

    fn by_id(&self, id: &str) -> Option<usize> {
        self.all(|f| f.id == id).next()
    }

    fn rect(&self, at: usize) -> Rect {
        self.nodes[at].rect
    }

    fn rects(&self, of: &[usize]) -> Vec<Rect> {
        of.iter().map(|&i| self.rect(i)).collect()
    }

    fn parent(&self, at: usize) -> Option<usize> {
        self.nodes[at].parent
    }

    /// The window's own rectangle: everything in it, as its frame has none.
    fn window(&self) -> Rect {
        self.nodes
            .iter()
            .map(|n| n.rect)
            .filter(|r| !r.is_tiny())
            .reduce(|a, b| a.union(&b))
            .unwrap_or_default()
    }

    /// The top level: the windows' own children.
    fn top(&self) -> Vec<usize> {
        self.nodes
            .iter()
            .filter(|n| n.parent.is_none())
            .flat_map(|n| n.children.iter().copied())
            .collect()
    }

    /// The button that goes on, in a warning that's open: a dialog's title
    /// and that button's name. Its id isn't in the tree. Both have to match,
    /// so no other dialog is ever answered.
    fn warning(&self, (title, button): (&str, &str)) -> Option<usize> {
        let named = |i: usize, role: u32, name: &str| {
            let node = &self.nodes[i];
            node.fixed.role == role && node.name == name
        };
        let dialog = self.over_app().find(|&i| named(i, role::DIALOG, title))?;
        let children = &self.nodes[dialog].children;
        children
            .iter()
            .copied()
            .find(|&i| named(i, role::BUTTON, button))
    }

    /// What's open over the app: menus, dialogs, profile cards. They sit at
    /// the top of the tree, beside the pane holding the app and the window's
    /// own buttons. (On Windows the app's own controls leave the tree
    /// meanwhile. Here they stay.)
    fn over_app(&self) -> impl Iterator<Item = usize> {
        self.top().into_iter().filter(|&i| {
            let fixed = &self.nodes[i].fixed;
            fixed.id != WORKSPACE_ID && fixed.role != role::BUTTON && fixed.role != role::TITLE_BAR
        })
    }

    /// The buttons of the bars Discord puts over the messages, such as "5 new
    /// messages". They're among the window's own buttons.
    fn bars(&self) -> impl Iterator<Item = Rect> {
        let list = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.fixed.id.starts_with(MESSAGE_TEXT))
            .find_map(|(i, _)| self.message_list(self.parent(i)?));
        self.top()
            .into_iter()
            .filter(|&i| self.nodes[i].fixed.role == role::BUTTON)
            .map(|i| self.rect(i))
            .filter(move |r| !r.is_tiny() && list.is_some_and(|l| l.overlaps(r)))
    }

    /// Where those are, the biggest first: only so many are left out of the
    /// member list's shift.
    fn covers(&self) -> Vec<Rect> {
        let window = self.window();
        let mut covers = Vec::new();
        let mut described = Vec::new();
        for i in self.over_app() {
            let Node { fixed, rect, .. } = &self.nodes[i];
            let whole = if fixed.role == role::MENU {
                self.whole(i)
            } else {
                *rect
            };
            described.push(format!("{} {:?} {rect:?}", fixed.role, fixed.id));
            if !whole.is_tiny() {
                covers.extend(whole.intersect(&window));
            }
        }
        if !covers.is_empty() {
            log_popups(&described);
        }
        covers.sort_by_key(|r| std::cmp::Reverse(r.width() as i64 * r.height() as i64));
        covers
    }

    /// A menu and everything in it, as its own bounds can stop short of its
    /// last rows.
    fn whole(&self, menu: usize) -> Rect {
        let mut whole = self.rect(menu);
        let mut parts = self.nodes[menu].children.clone();
        while let Some(part) = parts.pop() {
            let r = self.rect(part);
            if !r.is_tiny() {
                whole = whole.union(&r);
            }
            parts.extend(&self.nodes[part].children);
        }
        whole
    }

    /// The list a message (`chat-messages-…` group) is in: its parent is the
    /// list item, and that one's parent the list.
    fn message_list(&self, message: usize) -> Option<Rect> {
        let list = self.parent(self.parent(message)?)?;
        (self.nodes[list].fixed.role == role::LIST).then(|| self.rect(list))
    }

    /// The channel whose messages are on screen, from one of the last rows
    /// of a list.
    fn channel(&self) -> Option<String> {
        self.all(|f| f.role == role::LIST).find_map(|list| {
            let rows = self.nodes[list].children.iter().rev().take(ROWS_TRIED);
            // The first message shares its row with the channel's welcome.
            rows.flat_map(|&row| &self.nodes[row].children)
                .find_map(|&m| channel_id(&self.nodes[m].fixed.id))
                .map(str::to_owned)
        })
    }

    fn look(&self, wanted: &Wanted, menu_for_ghost: bool, pointer: (i32, i32)) -> Look {
        let mut docks = Docks::new();
        for dock in Dock::ALL {
            let Locate::Id(id) = dock.locate() else {
                continue;
            };
            let Some(anchor) = self.by_id(id) else {
                continue;
            };
            let Some(parent) = self.parent(anchor) else {
                continue;
            };
            docks.insert(
                dock,
                Found {
                    anchor: self.rect(anchor),
                    obstacles: self.rects(&self.nodes[parent].children),
                    bounds: self.rect(parent),
                },
            );
        }
        if let Some(workspace) = self.by_id(WORKSPACE_ID) {
            let children: Vec<_> = self.nodes[workspace]
                .children
                .iter()
                .map(|&i| (self.rect(i), self.nodes[i].fixed.role == role::BUTTON))
                .collect();
            if let Some(found) = dock::title_bar(self.rect(workspace), &children) {
                docks.insert(Dock::Menu, found);
            }
        }
        let members = self
            .all(|f| f.role == role::LIST && f.name == MEMBERS)
            .map(|i| self.rect(i))
            .find(|r| !r.is_tiny());
        if let Some(list) = members {
            docks.insert(
                Dock::MemberStats,
                Found {
                    anchor: list,
                    obstacles: Vec::new(),
                    bounds: list,
                },
            );
        }
        let menu = self
            .over_app()
            .find(|&i| self.nodes[i].fixed.role == role::MENU);
        let row = menu.and_then(|menu| {
            if self.is_message_menu(menu) {
                menu_for_ghost.then_some(Dock::MenuClear)
            } else {
                menu_emoji().map(|_| Dock::MenuEmoji)
            }
        });
        if let (Some(menu), Some(row)) = (menu, row) {
            let bounds = self
                .by_id(WORKSPACE_ID)
                .map(|w| self.rect(w))
                .filter(|r| !r.is_tiny())
                .unwrap_or_else(|| self.window());
            docks.insert(
                row,
                Found {
                    anchor: self.rect(menu),
                    obstacles: Vec::new(),
                    bounds,
                },
            );
        }
        let seen = self.seen(wanted, pointer, &mut docks);
        Look {
            docks,
            seen: Some(seen),
            channel: self.channel(),
            menus: self.covers(),
            cells: Some(self.cells()),
        }
    }

    /// What the open emoji or GIF picker shows, for the plugins that are on.
    fn cells(&self) -> Cells {
        let features = crate::config::features();
        let mut cells = Cells::default();
        if features.copy_emoji
            && let Some(grid) = self.by_id(EMOJI_GRID)
        {
            let shown = self.rect(grid);
            for i in self.all(|f| f.role == role::TABLE_CELL) {
                // It has more rows than show.
                if let Some(rect) = self.rect(i).intersect(&shown)
                    && let Some(emoji) = named_emoji(&self.nodes[i].name)
                {
                    cells.emojis.push((emoji, rect));
                }
            }
        }
        if features.gif_paste
            && let Some(results) = self.by_id(GIF_RESULTS)
        {
            let shown = self.rect(results);
            let clip = |i: usize| self.rect(i).intersect(&shown);
            for &gif in &self.nodes[results].children {
                // A GIF has a star on it. A category, which only opens, hasn't.
                let stars = &self.nodes[gif].children;
                let star = stars
                    .iter()
                    .find(|&&s| self.nodes[s].fixed.role == role::BUTTON);
                if let Some(&star) = star {
                    cells.gifs.extend(clip(gif));
                    cells.stars.extend(clip(star));
                }
            }
        }
        cells
    }

    /// Where the mentions on screen are, each with its picture.
    fn mentions(&self, toolbars: &[Rect]) -> Vec<(Rect, String)> {
        let known: HashMap<String, Mentions> =
            crate::link::with(|history, _| history.mentions()).unwrap_or_default();
        self.mentions_of(&known, toolbars)
    }

    fn mentions_of(
        &self,
        known: &HashMap<String, Mentions>,
        toolbars: &[Rect],
    ) -> Vec<(Rect, String)> {
        // One that wraps is taller, and its `@` isn't at its left edge.
        let tallest = (MENTION_LINE as f32 * x11::scale()) as i32;
        let mut out = Vec::new();
        for (text, node) in self.nodes.iter().enumerate() {
            let Some(mentions) = node
                .fixed
                .id
                .strip_prefix(MESSAGE_TEXT)
                .and_then(|id| known.get(id))
            else {
                continue;
            };
            let list = self.parent(text).and_then(|m| self.message_list(m));
            for &i in &node.children {
                let rect = self.rect(i);
                if !rect.is_tiny()
                    && rect.height() <= tallest
                    && let Some(image) = mention_image(&self.nodes[i].name, mentions)
                    && list.is_none_or(|l| l.intersect(&rect) == Some(rect))
                    && !toolbars.iter().any(|t| t.overlaps(&rect))
                {
                    out.push((rect, image.to_owned()));
                }
            }
        }
        out
    }

    /// Whether a menu is the one a right-click on a message opens.
    fn is_message_menu(&self, menu: usize) -> bool {
        self.nodes[menu].children.iter().any(|&i| {
            let id = &self.nodes[i].fixed.id;
            id.ends_with("-root-copy-text") || id.ends_with("-root-reply")
        })
    }

    /// The messages the overlay marks, and the toolbar of a deleted one
    /// under the pointer.
    fn seen(&self, wanted: &Wanted, pointer: (i32, i32), docks: &mut Docks) -> Seen {
        let mut seen = Seen::default();
        let mut list = None;
        let mut ghost_toolbars = Vec::new();
        let mut ghost_ids = Vec::new();
        let ghosts: HashSet<&str> = wanted.ghosts.iter().map(String::as_str).collect();
        for toolbar in self
            .all(|f| matches!(f.role, role::PANEL | role::GROUPING) && f.name == MESSAGE_ACTIONS)
        {
            let Some(message) = self.parent(toolbar) else {
                continue;
            };
            list = list.or_else(|| self.message_list(message));
            let rect = self.rect(toolbar);
            if let Some(id) = message_id(&self.nodes[message].fixed.id)
                && ghosts.contains(id)
            {
                ghost_toolbars.push((rect, self.rect(message)));
                ghost_ids.push(id.to_owned());
            }
            seen.toolbars.push(rect);
        }
        seen.toolbars.extend(self.bars());
        let marked: Vec<_> = self
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| Some((i, wanted.mark(&n.fixed.id)?)))
            .collect();
        if let Some(&(first, _)) = marked.first() {
            list = list.or_else(|| self.message_list(self.parent(first)?));
        }
        let mut contents = [
            (Tone::Deleted, Vec::new()),
            // After: a deleted message with a keyword stays red.
            (Tone::Keyword, Vec::new()),
        ];
        for (i, mark) in marked {
            let rect = self.rect(i);
            match mark {
                Mark::Edited(id) => {
                    // Only labels wholly in view: not under the header.
                    if !rect.is_tiny() && list.is_none_or(|l| l.intersect(&rect) == Some(rect)) {
                        seen.edited.push((id, rect));
                    }
                }
                Mark::Content(tone, id) => {
                    // The whole message, its author line included.
                    let whole = self.parent(i).map_or(rect, |p| self.rect(p));
                    match tone {
                        Tone::Deleted => {
                            contents[0].1.push(rect);
                            seen.ghost_messages.push((id, whole));
                        }
                        Tone::Keyword => {
                            contents[1].1.push(rect);
                            seen.keyword_messages
                                .extend(list.map_or(Some(whole), |l| whole.intersect(&l)));
                        }
                    }
                }
            }
        }
        for (tone, rects) in contents {
            for area in dock::ghost_areas(&rects, list, &seen.toolbars) {
                seen.tinted.push((area, tone));
            }
        }
        if crate::config::features().mention_avatars {
            seen.mentions = self.mentions(&seen.toolbars);
        }
        if let Some(found) = dock::message_actions(&ghost_toolbars, list, pointer) {
            seen.toolbar_ghost = ghost_toolbars
                .iter()
                .position(|(toolbar, _)| *toolbar == found.anchor)
                .map(|i| ghost_ids[i].clone());
            docks.insert(Dock::Clear, found);
        }
        seen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A control's parent, role, id, name and rectangle.
    type Control = (Option<usize>, u32, &'static str, &'static str, [i32; 4]);

    /// A tree from its controls, parents first.
    fn tree(nodes: &[Control]) -> Tree {
        let mut tree = Tree::default();
        for (i, &(parent, role, id, name, [x, y, w, h])) in nodes.iter().enumerate() {
            tree.nodes.push(Node {
                name: name.into(),
                fixed: Fixed {
                    role,
                    id: id.into(),
                    name: name.into(),
                },
                rect: Rect::new(x, y, w, h),
                parent,
                ..Node::default()
            });
            if let Some(parent) = parent {
                tree.nodes[parent].children.push(i);
            }
        }
        tree
    }

    /// Phoenix with one message on screen, and what else sits at the top.
    fn phoenix(over: &[Control]) -> Tree {
        let mut nodes = vec![
            (None, 23, "", "", [-1, -1, 0, 0]),
            (Some(0), role::PANEL, WORKSPACE_ID, "", [0, 0, 1280, 720]),
            (Some(1), role::LIST, "", "Messages", [375, 82, 624, 588]),
            (Some(2), 32, "", "", [375, 270, 640, 360]),
            (Some(3), 29, "", "", [391, 426, 399, 22]),
            (Some(3), 109, "chat-messages-12-34", "", [375, 582, 624, 48]),
            (Some(5), 73, "message-content-34", "", [447, 606, 528, 22]),
            (Some(1), role::LIST, "", MEMBERS, [1016, 82, 264, 638]),
            (Some(0), role::BUTTON, "win-close", "", [1248, 0, 32, 32]),
        ];
        nodes.extend_from_slice(over);
        tree(&nodes)
    }

    fn wanted() -> Wanted {
        Wanted {
            ghosts: vec!["34".into()],
            ..Wanted::default()
        }
    }

    #[test]
    fn a_deleted_message_and_the_channel_are_found() {
        let look = phoenix(&[]).look(&wanted(), false, (0, 0));
        assert!(look.menus.is_empty());
        assert_eq!(look.channel.as_deref(), Some("12"));
        assert_eq!(
            look.docks[&Dock::MemberStats].anchor,
            Rect::new(1016, 82, 264, 638)
        );
        let seen = look.seen.unwrap();
        assert_eq!(seen.tinted, [(Rect::new(447, 606, 528, 22), Tone::Deleted)]);
        assert_eq!(seen.ghost_messages[0].1, Rect::new(375, 582, 624, 48));
    }

    #[test]
    fn a_menu_covers_the_app_with_all_its_rows() {
        let tree = phoenix(&[
            (Some(0), role::MENU, "", "", [940, 435, 169, 200]),
            (
                Some(9),
                role::MENU_ITEM,
                "cm3-root-reply",
                "",
                [949, 669, 151, 34],
            ),
            // An announcer with no size.
            (Some(0), 111, "", "", [0, 0, 0, 0]),
        ]);
        assert_eq!(tree.covers(), [Rect::new(940, 435, 169, 268)]);
        let look = tree.look(&wanted(), true, (0, 0));
        // The app's controls stay in the tree under it.
        assert!(look.seen.is_some_and(|s| !s.tinted.is_empty()));
        assert!(look.docks.contains_key(&Dock::MenuClear));
        // Only for a deleted message's menu.
        assert!(
            !tree
                .look(&wanted(), false, (0, 0))
                .docks
                .contains_key(&Dock::MenuClear)
        );
    }

    #[test]
    fn a_popup_covers_the_app() {
        let tree = phoenix(&[(Some(0), 16, "", "", [555, 36, 560, 461])]);
        assert_eq!(tree.covers(), [Rect::new(555, 36, 560, 461)]);
    }

    #[test]
    fn pickers_are_read_where_they_show() {
        let tree = phoenix(&[
            (Some(0), 16, "", "", [485, 160, 498, 486]),
            (Some(9), 55, EMOJI_GRID, "", [534, 272, 448, 325]),
            (
                Some(10),
                role::TABLE_CELL,
                "",
                ":skull: :skeleton:",
                [542, 304, 48, 48],
            ),
            // Scrolled half out, and all the way.
            (Some(10), role::TABLE_CELL, "", ":tea:", [542, 580, 48, 48]),
            (Some(10), role::TABLE_CELL, "", ":sob:", [542, 628, 48, 48]),
            (Some(9), role::PANEL, GIF_RESULTS, "", [486, 272, 496, 373]),
            (Some(14), role::BUTTON, "", "", [498, 284, 230, 230]),
            (Some(15), role::BUTTON, "", "", [692, 288, 32, 32]),
            // A category.
            (Some(14), role::BUTTON, "", "", [740, 284, 230, 110]),
        ]);
        let cells = tree.cells();
        let names: Vec<_> = cells
            .emojis
            .iter()
            .map(|(e, r)| (e.name.as_str(), r.height()))
            .collect();
        assert_eq!(names, [("skull", 48), ("tea", 17)]);
        assert_eq!(cells.gifs, [Rect::new(498, 284, 230, 230)]);
        assert_eq!(cells.stars, [Rect::new(692, 288, 32, 32)]);
    }

    #[test]
    fn only_the_two_warnings_are_answered() {
        let dialog = |title: &'static str, button: &'static str| {
            phoenix(&[
                (Some(0), role::DIALOG, "", title, [400, 222, 480, 276]),
                (Some(9), role::BUTTON, "", "Go Back", [425, 433, 211, 40]),
                (Some(9), role::BUTTON, "", button, [644, 433, 211, 40]),
            ])
        };
        let link = dialog("Leaving Discord", "Visit Site");
        assert_eq!(link.warning(LINK_WARNING), Some(11));
        assert_eq!(link.warning(DOWNLOAD_WARNING), None);
        let file = dialog("Potentially Dangerous Download", "Continue to download");
        assert_eq!(file.warning(DOWNLOAD_WARNING), Some(11));
        for (title, button) in [
            ("Leave 'Leaving Discord'", "Visit Site"),
            ("Leaving Discord", "Leave Server"),
        ] {
            assert_eq!(dialog(title, button).warning(LINK_WARNING), None);
        }
    }

    #[test]
    fn marks_stay_off_the_bar_over_the_messages() {
        let bar = [400, 83, 457, 32];
        let tree = phoenix(&[(
            Some(0),
            role::BUTTON,
            "",
            "Jump to first unread message",
            bar,
        )]);
        let bars: Vec<Rect> = tree.bars().collect();
        assert_eq!(bars, [Rect::new(400, 83, 457, 32)]);
    }

    #[test]
    fn mentions_get_their_pictures() {
        let tree = phoenix(&[
            (Some(6), role::BUTTON, "", "@ferris", [537, 606, 58, 21]),
            // Someone the message doesn't mention, and one that wraps.
            (Some(6), role::BUTTON, "", "@crab", [600, 606, 58, 21]),
            (Some(6), role::BUTTON, "", "@ferris", [447, 606, 528, 44]),
        ]);
        let known = HashMap::from([(
            "34".to_owned(),
            Mentions {
                message_id: "34".into(),
                mentions: vec![ferrocord_core::link::Mention {
                    names: vec!["ferris".into()],
                    image: "avatars/9/h".into(),
                }],
            },
        )]);
        let at = Rect::new(537, 606, 58, 21);
        assert_eq!(
            tree.mentions_of(&known, &[]),
            [(at, "avatars/9/h".to_owned())]
        );
        assert!(tree.mentions_of(&known, &[at]).is_empty());
    }
}
