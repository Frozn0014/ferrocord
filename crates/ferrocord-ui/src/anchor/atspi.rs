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

use futures_util::future::{join, join_all};
use zbus::{OwnedObjectPath, OwnedVariant};

use super::{
    Cells, Docks, Look, MEMBERS, MESSAGE_ACTIONS, Mark, ROWS_TRIED, Seen, Wanted, channel_id,
    log_popups, message_id, wanted,
};
use crate::dock::{self, Dock, Found, Locate, Rect, Tone, WORKSPACE_ID};
use crate::linux::x11;
use crate::log::log;

type Result<T> = std::result::Result<T, zbus::Error>;

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
/// `GetExtents` relative to the window.
const WINDOW_COORDS: u32 = 1;
/// How long one question may wait for the app.
const TIMEOUT: Duration = Duration::from_secs(1);
/// Controls remembered before starting over.
const REMEMBERED: usize = 20_000;

/// The roles that matter here, as AT-SPI numbers them.
mod role {
    pub const IMAGE: u32 = 27;
    pub const LABEL: u32 = 29;
    pub const LIST: u32 = 31;
    pub const MENU: u32 = 33;
    pub const MENU_ITEM: u32 = 35;
    pub const PANEL: u32 = 39;
    pub const BUTTON: u32 = 43;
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
    fixed: Fixed,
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
        Ok(tree.look(&wanted(), menu_for_ghost, x11::pointer()))
    }

    /// Where the menus and popups open in the window are.
    pub fn covering(&self, hwnd: isize) -> Result<Vec<Rect>> {
        if !self.been_up.get() {
            return Ok(Vec::new());
        }
        Ok(zbus::block_on(self.tree(hwnd, false))?.covers())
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
    /// there, which is all it takes to see what covers the app. shortcut: with several windows open, all are
    /// read as one; Phoenix has one main window.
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
            let read = join_all(level.iter().map(|(_, path)| self.node(&app, path))).await;
            let mut next = Vec::new();
            for ((parent, _), read) in level.into_iter().zip(read) {
                // Gone since its parent was read.
                let Ok((fixed, rect, children)) = read else {
                    continue;
                };
                let at = tree.nodes.len();
                let role = fixed.role;
                tree.nodes.push(Node {
                    fixed,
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
            self.property(app, path, ACCESSIBLE, "Name")
                .await
                .ok()
                .and_then(|v| String::try_from(v).ok())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let fixed = Fixed { role, id, name };
        self.fixed
            .borrow_mut()
            .insert(path.as_str().to_owned(), fixed.clone());
        Ok(fixed)
    }

    async fn node(
        &self,
        app: &str,
        path: &OwnedObjectPath,
    ) -> Result<(Fixed, Rect, Vec<(String, OwnedObjectPath)>)> {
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
        // One without a place on screen says so with an error or -1s.
        let (x, y, width, height) = rect.unwrap_or_default();
        Ok((
            fixed?,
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
        if menu_for_ghost
            && let Some(menu) = menu
            && self.is_message_menu(menu)
        {
            let bounds = self
                .by_id(WORKSPACE_ID)
                .map(|w| self.rect(w))
                .filter(|r| !r.is_tiny())
                .unwrap_or_else(|| self.window());
            docks.insert(
                Dock::MenuClear,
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
            // shortcut: the pickers aren't read here yet.
            cells: Some(Cells::default()),
        }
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
                fixed: Fixed {
                    role,
                    id: id.into(),
                    name: name.into(),
                },
                rect: Rect::new(x, y, w, h),
                parent,
                children: Vec::new(),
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
}
