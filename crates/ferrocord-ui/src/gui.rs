//! The overlay's egui side: one [`Gui`] per window, fed the pointer events
//! routed to the overlay and run each time the overlay is drawn.
//!
//! egui hands out texture changes as deltas, but a renderer can be rebuilt
//! (after the app's device is lost, the new swap chain gets a new one), so
//! the Gui keeps a CPU copy of every texture and the renderer uploads from
//! that whenever its copy is out of date.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Mutex;
use std::thread::LocalKey;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::epaint::{ClippedPrimitive, ImageData, TextureId};
use egui::{Color32, Context, CursorIcon, Event, Pos2, RawInput, Rect, Vec2, ViewportId};
use ferrocord_core::link::{Change, Update};

use crate::config::{self, Settings, Switches};
use crate::dock::Dock;
use crate::history::{self, Filter, History};
use crate::log::log;
use crate::text;
use crate::theme::{self as palette, Mapping, Rgb};

/// One egui texture, as the renderer needs it.
pub struct Texture {
    pub width: usize,
    pub height: usize,
    /// Premultiplied sRGB, row by row.
    pub pixels: Vec<Color32>,
    /// Sample with nearest-neighbour filtering when magnified.
    pub nearest: bool,
    /// Bumped on every change, so the renderer knows to upload it again.
    pub generation: u64,
}

/// What one run produced, for the renderer.
pub struct Frame {
    pub primitives: Vec<ClippedPrimitive>,
    pub pixels_per_point: f32,
    /// Textures to drop once this frame is drawn.
    pub free: Vec<TextureId>,
    /// When egui wants to run again without new input; `None` for never.
    pub repaint_after: Option<Duration>,
}

/// What the overlay adds to the messages on screen, in points.
#[derive(Default)]
pub struct Marks {
    /// Where the pencil goes by each edited message's "(edited)" label,
    /// with the message's id.
    pub edited: Vec<(String, Rect)>,
    /// The whole of each message with one of your keywords.
    pub keywords: Vec<Rect>,
    /// How many characters are selected and how many there are in the message
    /// box.
    pub typed: Option<(usize, usize)>,
}

/// A docked button and where it goes, in points.
pub struct Docked {
    pub dock: Dock,
    pub rect: Rect,
}

pub struct Gui {
    ctx: Context,
    start: Instant,
    events: Vec<Event>,
    textures: HashMap<TextureId, Texture>,
    next_generation: u64,
    cursor: CursorIcon,
    /// The scale of the last run, to turn client pixels into egui points.
    pixels_per_point: f32,
    /// Whether egui has Discord's font yet (see `font`).
    discord_font: bool,
    /// How many times in a row Tab was sent on from a title bar.
    skipped: u32,
    /// Tab left the last widget, and the first gets the keyboard in the next run.
    wrapping: Cell<bool>,
}

impl Gui {
    pub fn new() -> Self {
        let ctx = Context::default();
        ctx.set_visuals(egui::Visuals::dark());
        Gui {
            ctx,
            start: Instant::now(),
            events: Vec::new(),
            textures: HashMap::new(),
            next_generation: 0,
            cursor: CursorIcon::Default,
            pixels_per_point: 1.0,
            discord_font: false,
            skipped: 0,
            wrapping: Cell::new(false),
        }
    }

    /// Draws text in Discord's font once `font` has found it, keeping
    /// egui's own fonts for what it lacks.
    fn use_discord_font(&mut self) {
        if self.discord_font {
            return;
        }
        let Some(bytes) = crate::font::discord() else {
            return;
        };
        self.discord_font = true;
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "discord".to_owned(),
            std::sync::Arc::new(egui::FontData::from_static(bytes)),
        );
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.insert(0, "discord".to_owned());
        }
        self.ctx.set_fonts(fonts);
    }

    /// Client pixels to egui points.
    pub fn to_points(&self, x: i32, y: i32) -> Pos2 {
        Pos2::new(x as f32, y as f32) / self.pixels_per_point
    }

    /// Whether one of the overlay's windows was under the point (client
    /// pixels) in egui's last run. egui's background layer covers the whole
    /// screen, so it doesn't count: under it is the app.
    pub fn hit(&self, x: i32, y: i32) -> bool {
        self.ctx
            .layer_id_at(self.to_points(x, y))
            .is_some_and(|layer| layer.order != egui::Order::Background)
    }

    pub fn push(&mut self, event: Event) {
        self.events.push(event);
    }

    /// Whether one of the overlay's text fields has the keyboard, or a button
    /// Tab went on to from one, so key presses are for it rather than the app.
    pub fn typing(&self) -> bool {
        self.wrapping.get()
            || self.ctx.text_edit_focused()
            || self
                .ctx
                .memory(|memory| memory.focused_via())
                .is_some_and(|via| via != egui::FocusDirection::None)
    }

    /// The user is in this window now: saves a setting still being typed in
    /// another one, and takes the keyboard from it.
    pub fn take_over(&self) {
        let other = EDITING.with_borrow_mut(|editing| editing.take_if(|ctx| *ctx != self.ctx));
        if let Some(ctx) = other {
            ctx.memory_mut(|memory| memory.stop_text_input());
            commit_settings();
        }
    }

    /// Gives the keyboard back to the app, and saves a setting being typed.
    pub fn stop_typing(&self) {
        self.ctx.memory_mut(|memory| memory.stop_text_input());
        self.wrapping.set(false);
        commit_settings();
    }

    /// The cursor egui asked for in its last run.
    pub fn cursor(&self) -> CursorIcon {
        self.cursor
    }

    pub fn textures(&self) -> &HashMap<TextureId, Texture> {
        &self.textures
    }

    /// Runs egui over the queued events for a client area of `size` pixels,
    /// with the docked buttons that fit.
    pub fn run(
        &mut self,
        size: (u32, u32),
        pixels_per_point: f32,
        docks: &[Docked],
        marks: &Marks,
    ) -> Frame {
        self.pixels_per_point = pixels_per_point;
        self.use_discord_font();
        if self.typing()
            && let Some((text, at)) = PASTED.lock().ok().and_then(|mut pasted| pasted.take())
            && at.elapsed() < PASTE_WAIT
        {
            self.events.push(Event::Paste(text));
        }
        let is_tab = |event: &Event| {
            matches!(
                event,
                Event::Key {
                    key: egui::Key::Tab,
                    pressed: true,
                    ..
                }
            )
        };
        let tabbing = self.typing() && self.events.iter().any(is_tab);
        let mut input = RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(size.0 as f32, size.1 as f32) / pixels_per_point,
            )),
            time: Some(self.start.elapsed().as_secs_f64()),
            events: std::mem::take(&mut self.events),
            focused: true,
            max_texture_side: Some(8192),
            ..RawInput::default()
        };
        input
            .viewports
            .entry(ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(pixels_per_point);
        let features = crate::config::features();
        if !features.logged_messages() {
            MESSAGES_OPEN.set(false);
        }
        if !features.edit_pencils() {
            EDIT_HISTORY.set(None);
        }
        let mut output = self.ctx.run_pass(input, |ctx| {
            keyword_bars(ctx, &marks.keywords);
            edited_marks(ctx, &marks.edited);
            dock_buttons(ctx, docks, marks.typed);
            menu(ctx);
            messages_panel(ctx);
            edit_history(ctx);
            idle_prompt(ctx);
        });
        let skipping = self.skip_title_bar(tabbing);
        let focused = self.ctx.memory(|memory| memory.focused());
        self.wrapping.set(tabbing && focused.is_none());
        self.cursor = output.platform_output.cursor_icon;
        // Taken out, not moved: the delta checks on drop that it was emptied.
        for (id, deltas) in std::mem::take(&mut output.textures_delta.set) {
            for delta in deltas {
                self.apply(id, delta);
            }
        }
        let repaint_after = output
            .viewport_output
            .get(&ViewportId::ROOT)
            .map(|v| v.repaint_delay)
            .filter(|delay| *delay < Duration::from_secs(3600));
        let repaint_after = if skipping || self.wrapping.get() {
            Some(Duration::ZERO)
        } else {
            repaint_after
        };
        let primitives = self.ctx.tessellate(output.shapes, output.pixels_per_point);
        Frame {
            primitives,
            pixels_per_point: output.pixels_per_point,
            free: std::mem::take(&mut output.textures_delta.free)
                .into_iter()
                .collect(),
            repaint_after,
        }
    }

    /// Sends Tab on from a window's title bar, whose buttons hardly show that
    /// they have the keyboard. Returns whether another run is needed for that.
    /// `tabbing`: Tab was pressed in this run.
    fn skip_title_bar(&mut self, tabbing: bool) -> bool {
        let Some(via) = IN_TITLE_BAR.take() else {
            self.skipped = 0;
            return false;
        };
        self.skipped += 1;
        // Nothing but title bars: the app gets the keyboard.
        if self.skipped > MOST_SKIPPED {
            self.skipped = 0;
            self.stop_typing();
            return false;
        }
        // egui goes back only in the run after Shift+Tab.
        if tabbing && via == egui::FocusDirection::Previous {
            return true;
        }
        self.events.push(Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: match via {
                egui::FocusDirection::Previous => egui::Modifiers::SHIFT,
                _ => egui::Modifiers::NONE,
            },
        });
        true
    }

    /// Drops textures a drawn frame said to free.
    pub fn free(&mut self, ids: &[TextureId]) {
        for id in ids {
            self.textures.remove(id);
        }
    }

    fn apply(&mut self, id: TextureId, delta: egui::epaint::ImageDelta) {
        let ImageData::Color(image) = &delta.image;
        let nearest = delta.options.magnification == egui::TextureFilter::Nearest;
        self.next_generation += 1;
        let generation = self.next_generation;
        match (delta.pos, self.textures.get_mut(&id)) {
            (Some([x, y]), Some(texture)) => {
                // A patch: copy its rows into place.
                let width = image.width();
                for (row, pixels) in image.pixels().chunks(width).enumerate() {
                    let start = (y + row) * texture.width + x;
                    if let Some(dest) = texture.pixels.get_mut(start..start + width) {
                        dest.copy_from_slice(pixels);
                    }
                }
                texture.nearest = nearest;
                texture.generation = generation;
            }
            _ => {
                self.textures.insert(
                    id,
                    Texture {
                        width: image.width(),
                        height: image.height(),
                        pixels: image.pixels().to_vec(),
                        nearest,
                        generation,
                    },
                );
            }
        }
    }
}

impl Drop for Gui {
    /// A window closed while typing in it mustn't hold up saving for good.
    fn drop(&mut self) {
        stop_editing(&self.ctx);
    }
}

/// More title bar buttons than all the overlay's windows have.
const MOST_SKIPPED: u32 = 12;

/// The menu's pages.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Plugins,
    Server,
    Theme,
}

/// The clipboard's text, on its way to the text field that has the keyboard,
/// and when it came.
static PASTED: Mutex<Option<(String, Instant)>> = Mutex::new(None);
/// How long it may wait for that field. After that nobody wants it.
const PASTE_WAIT: Duration = Duration::from_secs(1);
/// The most characters pasted, a long message's worth: egui would hold up the
/// app laying out a whole file.
const PASTE_MOST: usize = 4000;

/// What to paste of the clipboard's text: no line break at the end, which a
/// text field would turn into a space.
fn pasteable(text: &str) -> String {
    let text: String = text.chars().take(PASTE_MOST).collect();
    text.trim_end_matches(['\r', '\n']).to_owned()
}

/// Pastes the clipboard's text into the text field that has the keyboard. Read
/// on a thread of its own: the app may be the one to hand it out, and its main
/// thread is where this is called.
pub fn paste() {
    std::thread::spawn(|| {
        if let Some(text) = crate::clipboard::text()
            && let Ok(mut pasted) = PASTED.lock()
        {
            *pasted = Some((pasteable(&text), Instant::now()));
            drop(pasted);
            crate::window::repaint_all();
        }
    });
}

thread_local! {
    /// The plugin switches, shared by every window's panel; the inner `None`
    /// if the config folder couldn't be found.
    static SWITCHES: RefCell<Option<Option<Switches>>> = const { RefCell::new(None) };
    static TAB: Cell<Tab> = const { Cell::new(Tab::Plugins) };
    /// What the plugin list is searched for.
    static SEARCH: RefCell<String> = const { RefCell::new(String::new()) };
    /// What the deleted and edited messages are searched for.
    static MESSAGE_SEARCH: RefCell<String> = const { RefCell::new(String::new()) };
    /// The plugin whose settings are open in the list.
    static SETTINGS_OF: Cell<Option<&'static str>> = const { Cell::new(None) };
    /// A keyword, and a TextReplace rule, not added yet.
    static NEW_KEYWORD: RefCell<String> = const { RefCell::new(String::new()) };
    static NEW_RULE: RefCell<(String, String)> =
        const { RefCell::new((String::new(), String::new())) };
    /// How many TextReplace rules were removed. Part of the ids of the rules'
    /// fields, so the rules after one don't get its fields' undo history.
    static RULES_REMOVED: Cell<usize> = const { Cell::new(0) };
    /// The window where a setting's text field has the keyboard, as of its
    /// last run. Nothing is saved meanwhile, whichever window runs.
    static EDITING: RefCell<Option<Context>> = const { RefCell::new(None) };
    /// Tab gave the keyboard to a window's title bar in this run, and which way
    /// it was going.
    static IN_TITLE_BAR: Cell<Option<egui::FocusDirection>> = const { Cell::new(None) };
    static FILTER: RefCell<Filter> = RefCell::new(Filter::default());
    /// The panel asked for the colours of the app's frame.
    static SAMPLE_REQUESTED: Cell<bool> = const { Cell::new(false) };
    /// The colours found, most common first, with the share of the frame
    /// each covers.
    static SAMPLES: RefCell<Vec<(Rgb, f32)>> = const { RefCell::new(Vec::new()) };
    /// The state of the panels: see [`Panel`].
    /// The menu starts closed; its title bar button opens it.
    static MENU_OPEN: Cell<bool> = const { Cell::new(false) };
    static MENU_AT: Cell<Option<Pos2>> = const { Cell::new(None) };
    /// The question whether to go back online was closed without a yes.
    static IDLE_DISMISSED: Cell<bool> = const { Cell::new(false) };
    static MESSAGES_OPEN: Cell<bool> = const { Cell::new(false) };
    static MESSAGES_AT: Cell<Option<Pos2>> = const { Cell::new(None) };
    /// The message whose edit history is open, and where to put the window
    /// on its next run (just opened by its pencil).
    static EDIT_HISTORY: RefCell<Option<(String, Option<Pos2>)>> = const { RefCell::new(None) };
}

/// Opens the menu where it was, with every plugin listed.
pub fn open_panel() {
    SEARCH.take();
    MENU_OPEN.set(true);
}

/// Whether the panel asked for the frame's colours since the last call. The
/// overlay reads the frame and answers with [`set_samples`].
pub fn take_sample_request() -> bool {
    SAMPLE_REQUESTED.replace(false)
}

pub fn set_samples(samples: Vec<(Rgb, f32)>) {
    SAMPLES.set(samples);
}

const RED: Color32 = Color32::from_rgb(0xf2, 0x3f, 0x43);

/// Runs `f` with the plugin switches, reread if the file changed; `None` if
/// the config folder couldn't be found.
fn with_switches<R>(f: impl FnOnce(Option<&mut Switches>) -> R) -> R {
    SWITCHES.with_borrow_mut(|switches| {
        let mut switches = switches
            .get_or_insert_with(|| config::default_path().map(Switches::load))
            .as_mut();
        if let Some(switches) = &mut switches {
            switches.refresh();
        }
        f(switches)
    })
}

/// Saves the settings changed in the menu.
fn commit_settings() {
    SWITCHES.with_borrow_mut(|switches| {
        if let Some(Some(switches)) = switches {
            switches.commit();
        }
    });
}

/// The server you're in: its id, and its name if it's known. Don't call this
/// inside `link::with`, which it takes itself.
fn current_server() -> Option<(String, Option<String>)> {
    crate::link::with(|history, connected| {
        let stats = history.stats.as_ref().filter(|_| connected)?;
        Some((stats.guild_id.clone(), stats.name.clone()))
    })
    .flatten()
}

/// One of the overlay's panel windows, shown and hidden by its docked
/// button.
struct Panel {
    title: &'static str,
    /// The egui id of its docked button.
    button: &'static str,
    /// Whether it's open. Closing it leaves the docked buttons.
    open: &'static LocalKey<Cell<bool>>,
    /// Where to put it on its next run: its docked button just opened it,
    /// and it goes under that.
    at: &'static LocalKey<Cell<Option<Pos2>>>,
}

static MENU: Panel = Panel {
    title: "Ferrocord",
    button: "ferrocord-dock-menu",
    open: &MENU_OPEN,
    at: &MENU_AT,
};

static MESSAGES: Panel = Panel {
    title: "Deleted & edited",
    button: "ferrocord-dock-messages",
    open: &MESSAGES_OPEN,
    at: &MESSAGES_AT,
};

/// Called where a window's contents start: notes if Tab gave the keyboard to
/// something above them, in the title bar.
fn note_title_bar(ui: &egui::Ui) {
    let focused = ui.memory(|memory| memory.focused().zip(memory.focused_via()));
    if let Some((id, via)) = focused
        && via != egui::FocusDirection::None
        && let Some(widget) = ui.ctx().read_response(id)
        && widget.layer_id == ui.layer_id()
        && widget.rect.center().y < ui.max_rect().top()
    {
        IN_TITLE_BAR.set(Some(via));
    }
}

/// A panel window, shown while it's open.
fn panel_window(ctx: &Context, panel: &Panel, add: impl FnOnce(&mut egui::Ui)) {
    let mut shown = panel.open.get();
    if !shown {
        return;
    }
    let mut window = egui::Window::new(panel.title)
        .open(&mut shown)
        .default_pos([16.0, 16.0])
        .default_width(PANEL_WIDTH)
        .resizable(false)
        .collapsible(true)
        // Above the docked buttons, which a panel may cover.
        .order(egui::Order::Foreground);
    if let Some(pos) = panel.at.take() {
        window = window.current_pos(pos);
    }
    window.show(ctx, |ui| {
        note_title_bar(ui);
        add(ui);
    });
    panel.open.set(shown);
}

/// The menu: turn the proxy's plugins on and off, and recolour the app.
fn menu(ctx: &Context) {
    stop_editing(ctx);
    panel_window(ctx, &MENU, |ui| {
        let update = crate::link::with(|history, _| history.update.clone()).flatten();
        if let Some(update) = update.filter(|_| config::features().check_updates) {
            update_notice(ui, &update);
        }
        let mut tab = TAB.get();
        ui.horizontal(|ui| {
            ui.selectable_value(&mut tab, Tab::Plugins, "Plugins");
            ui.selectable_value(&mut tab, Tab::Server, "Server");
            ui.selectable_value(&mut tab, Tab::Theme, "Theme");
        });
        TAB.set(tab);
        ui.separator();
        let list = match tab {
            Tab::Plugins => plugin_list,
            Tab::Server => server_switches,
            Tab::Theme => return theme_editor(ui),
        };
        with_switches(|switches| match switches {
            Some(switches) => list(ui, switches),
            None => {
                ui.label("Couldn't find Ferrocord's config folder.");
            }
        });
    });
    // Also when the menu was closed while typing.
    if EDITING.with_borrow(Option::is_none) {
        commit_settings();
    }
}

/// Forgets that a setting is being edited in this window.
fn stop_editing(ctx: &Context) {
    // It fails while the thread ends, when nothing is left to save.
    let _ = EDITING.try_with(|editing| {
        if let Ok(mut editing) = editing.try_borrow_mut()
            && editing.as_ref() == Some(ctx)
        {
            *editing = None;
        }
    });
}

/// Says that a newer Ferrocord is out, and how to get it.
fn update_notice(ui: &mut egui::Ui, update: &Update) {
    ui.colored_label(ONLINE, format!("Update available: {}", update.version));
    ui.small(format!(
        "Run `{} update` in a terminal in {}",
        if cfg!(windows) {
            r".\ferrocord"
        } else {
            "./ferrocord"
        },
        update.folder
    ));
    ui.separator();
}

/// Deleted and edited messages, in a window of their own.
fn messages_panel(ctx: &Context) {
    panel_window(ctx, &MESSAGES, |ui| {
        with_switches(|switches| messages(ui, switches.as_deref()))
    });
}

/// The panel's width, in points.
const PANEL_WIDTH: f32 = 320.0;

/// How the buttons beside Discord's own controls take clicks: Tab doesn't go to
/// them, since they don't show when they have the keyboard.
const BESIDE_APP: egui::Sense = egui::Sense::CLICK;

/// Discord's colours for icons, idle and hovered.
const ICON: Color32 = Color32::from_rgb(0xb5, 0xba, 0xc1);
const ICON_HOVER: Color32 = Color32::from_rgb(0xdb, 0xde, 0xe1);

fn dock_buttons(ctx: &Context, docks: &[Docked], typed: Option<(usize, usize)>) {
    for docked in docks {
        match docked.dock {
            Dock::Menu => menu_button(ctx, docked.rect),
            Dock::Messages => messages_button(ctx, docked.rect),
            Dock::Clear => clear_button(ctx, docked.rect),
            Dock::MenuClear => menu_clear_row(ctx, docked.rect),
            Dock::Typing => typing_button(ctx, docked.rect),
            Dock::MemberStats => member_stats(ctx, docked.rect),
            Dock::Call => call_timer(ctx, docked.rect),
            Dock::Counter => character_counter(ctx, docked.rect, typed),
            Dock::MenuEmoji => menu_emoji_row(ctx, docked.rect),
        }
    }
}

/// Discord's green for online, and the grey of offline and of muted text.
const ONLINE: Color32 = Color32::from_rgb(0x23, 0xa5, 0x5a);
const MUTED: Color32 = Color32::from_rgb(0x80, 0x84, 0x8e);
/// The least room left each side of the member counts.
const STATS_INSET: f32 = 16.0;
/// The counts' text size, as a share of their row's height, and at most.
const STATS_TEXT: f32 = 0.47;
const STATS_TEXT_MAX: f32 = 16.0;

/// How many of the server's members are online (a green dot), in all (a
/// grey ring) and in voice (a microphone), in the gap `rect` at the top of
/// the member list, which `shift` drew lower to make room and filled with
/// its background. The gap is the overlay's, so the pointer there doesn't
/// reach the app. Nothing while the proxy isn't connected or you're not in
/// a server.
fn member_stats(ctx: &Context, rect: Rect) {
    let Some(stats) =
        crate::link::with(|history, connected| connected.then(|| history.stats.clone()).flatten())
            .flatten()
    else {
        return;
    };
    let shown = |n: Option<u64>| n.map_or_else(|| "—".to_owned(), thousands);
    let hover = format!(
        "{} online · {} members · {} in voice",
        shown(stats.online),
        shown(stats.members),
        thousands(stats.voice)
    );
    let mut painter = None;
    egui::Area::new(egui::Id::unique("ferrocord-member-stats"))
        .fixed_pos(rect.min)
        .order(egui::Order::Middle)
        .constrain(false)
        .show(ctx, |ui| {
            let (response, p) = ui.allocate_painter(rect.size(), egui::Sense::hover());
            response.on_hover_text(hover);
            painter = Some(p);
        });
    let Some(painter) = painter else { return };
    let painter = painter.with_clip_rect(rect);
    let items: [(Option<u64>, Color32, Icon); 3] = [
        (stats.online, ONLINE, |p, r, c| {
            p.circle_filled(r.center(), r.width() * 0.4, c);
        }),
        (stats.members, MUTED, |p, r, c| {
            p.circle_stroke(r.center(), r.width() * 0.34, (r.width() * 0.16, c));
        }),
        (Some(stats.voice), MUTED, mic_icon),
    ];
    // Laid out once to measure, and again smaller if that's too wide for
    // the list less its insets.
    let room = rect.width() - 2.0 * STATS_INSET;
    let mut size = (rect.height() * STATS_TEXT).min(STATS_TEXT_MAX);
    let layout = |size: f32| {
        let font = egui::FontId::proportional(size);
        let galleys: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(i, (count, color, _))| {
                let text = if i == 0 { *color } else { ICON };
                painter.layout_no_wrap(shown(*count), font.clone(), text)
            })
            .collect();
        let (icon, after_icon, between) = (size * 0.85, size * 0.4, size * 1.3);
        let width = galleys
            .iter()
            .map(|g| icon + after_icon + g.size().x)
            .sum::<f32>()
            + between * (galleys.len() - 1) as f32;
        (galleys, icon, after_icon, between, width)
    };
    let mut laid = layout(size);
    if laid.4 > room && room > 0.0 {
        size *= room / laid.4;
        laid = layout(size);
    }
    let (galleys, icon, after_icon, between, width) = laid;
    let mut x = rect.center().x - width / 2.0;
    for ((_, color, draw), galley) in items.into_iter().zip(galleys) {
        let at = Rect::from_center_size(
            egui::pos2(x + icon / 2.0, rect.center().y),
            Vec2::splat(icon),
        );
        draw(&painter, at, color);
        x = at.right() + after_icon;
        let y = rect.center().y - galley.size().y / 2.0;
        let advance = galley.size().x;
        painter.galley(egui::pos2(x, y), galley, ICON);
        x += advance + between;
    }
}

/// Paints an icon filling a rectangle, in a colour.
type Icon = fn(&egui::Painter, Rect, Color32);

/// A microphone filling `rect`: a capsule in a cradle on a stand.
fn mic_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let s = rect.width();
    let at = |x: f32, y: f32| rect.center() + Vec2::new(x * s, y * s);
    let stroke = egui::Stroke::new(s * 0.1, color);
    painter.rect_filled(
        Rect::from_min_max(at(-0.17, -0.5), at(0.17, 0.12)),
        s * 0.17,
        color,
    );
    let cradle: Vec<Pos2> = (0..=8)
        .map(|i| {
            let a = std::f32::consts::PI * i as f32 / 8.0;
            at(-0.32 * a.cos(), -0.05 + 0.3 * a.sin())
        })
        .collect();
    painter.line(cradle, stroke);
    painter.line_segment([at(0.0, 0.25), at(0.0, 0.48)], stroke);
}

/// `n` with commas between each three digits, as Discord shows counts.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Now, in Unix milliseconds.
fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Discord's yellow and orange, for a message box filling up.
const YELLOW: Color32 = Color32::from_rgb(0xf0, 0xb2, 0x32);
const ORANGE: Color32 = Color32::from_rgb(0xf2, 0x7b, 0x3f);

/// A layer that only shows: the pointer goes through it to the app.
fn passive_painter(ctx: &Context, id: &'static str) -> egui::Painter {
    ctx.layer_painter(egui::LayerId::new(
        egui::Order::Background,
        egui::Id::unique(id),
    ))
}

/// How long you've been in the call.
fn call_timer(ctx: &Context, rect: Rect) {
    let since = crate::link::with(|history, connected| connected.then_some(history.call).flatten());
    let Some(since) = since.flatten() else { return };
    let elapsed = unix_millis().saturating_sub(since);
    let text = text::call_time(elapsed / 1000, config::features().call_time_human);
    let painter = passive_painter(ctx, "ferrocord-call-timer");
    let font = egui::FontId::proportional(12.0);
    let galley = painter.layout_no_wrap(text, font, ONLINE);
    let at = Rect::from_min_size(rect.min, Vec2::new(galley.size().x + 8.0, rect.height()));
    // Legible wherever it lands.
    painter.rect_filled(at, 4.0, MENU_BACKGROUND.gamma_multiply(0.8));
    let y = rect.center().y - galley.size().y / 2.0;
    painter.galley(Pos2::new(rect.left() + 4.0, y), galley, ONLINE);
    ctx.request_repaint_after(Duration::from_millis(1000 - elapsed % 1000));
}

/// How many characters the message box holds, and of how many.
fn character_counter(ctx: &Context, rect: Rect, typed: Option<(usize, usize)>) {
    let Some((selected, count)) = typed else {
        return;
    };
    let nitro = crate::link::with(|history, _| history.nitro).unwrap_or(false);
    let limit = text::message_limit(nitro);
    let Some(text) = text::character_count(selected, count, limit) else {
        return;
    };
    let color = match text::fill(count, limit) {
        _ if !config::features().counter_colors => MUTED,
        text::Fill::Fine => MUTED,
        text::Fill::Half => YELLOW,
        text::Fill::High => ORANGE,
        text::Fill::Full => RED,
    };
    passive_painter(ctx, "ferrocord-character-counter").text(
        rect.right_center(),
        egui::Align2::RIGHT_CENTER,
        text,
        egui::FontId::proportional(12.0),
        color,
    );
}

/// "Copy Emoji Markdown", joined to the menu a right-click on an emoji in the
/// picker opens.
fn menu_emoji_row(ctx: &Context, rect: Rect) {
    let Some(emoji) = crate::anchor::menu_emoji() else {
        return;
    };
    egui::Area::new(egui::Id::unique("ferrocord-menu-emoji"))
        .fixed_pos(rect.min)
        .order(egui::Order::Foreground)
        .constrain(false)
        .show(ctx, |ui| {
            let (response, painter) = ui.allocate_painter(rect.size(), BESIDE_APP);
            let rect = response.rect;
            painter.rect(
                rect,
                8.0,
                MENU_BACKGROUND,
                egui::Stroke::new(1.0, MENU_EDGE),
                egui::StrokeKind::Inside,
            );
            let item = rect.shrink(8.0);
            let lit = response.hovered();
            if lit {
                painter.rect_filled(item, 4.0, Color32::from_white_alpha(16));
            }
            painter.with_clip_rect(item).text(
                Pos2::new(item.left() + 8.0, item.center().y),
                egui::Align2::LEFT_CENTER,
                "Copy Emoji Markdown",
                egui::FontId::proportional(14.0),
                if lit { ICON_HOVER } else { ICON },
            );
            if response.clicked() {
                copy_emoji(emoji);
                crate::window::close_app_menus();
            }
        });
}

/// Copies an emoji's markdown, on a thread of its own: the proxy is asked.
fn copy_emoji(emoji: ferrocord_core::link::EmojiQuery) {
    std::thread::spawn(move || {
        let markdown = crate::link::emoji_markdown(&emoji)
            .inspect_err(|e| log!("couldn't ask the proxy about an emoji: {e}"))
            .unwrap_or_default();
        let copy_unicode = config::features().copy_unicode;
        let Some(text) = crate::anchor::emoji_text(&emoji, markdown, copy_unicode) else {
            log!("no markdown known for that emoji");
            return;
        };
        let Some(&hwnd) = crate::window::handles().first() else {
            return;
        };
        if let Err(e) = crate::clipboard::set_text(hwnd, &text) {
            log!("couldn't copy an emoji: {e}");
        }
    });
}

/// Asks whether to go back online after CustomIdle made you idle. Closing it
/// leaves you idle.
fn idle_prompt(ctx: &Context) {
    let held = crate::link::with(|history, connected| connected && history.idle).unwrap_or(false);
    if !held {
        IDLE_DISMISSED.set(false);
        return;
    }
    if IDLE_DISMISSED.get() {
        return;
    }
    egui::Area::new(egui::Id::unique("ferrocord-idle"))
        .anchor(egui::Align2::CENTER_TOP, [0.0, 40.0])
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::window(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Welcome back! You're still shown as idle.");
                    if ui.button("Exit idle").clicked() {
                        crate::link::exit_idle();
                        IDLE_DISMISSED.set(true);
                    }
                    if ui.button("Stay idle").clicked() {
                        IDLE_DISMISSED.set(true);
                    }
                });
            });
        });
}

/// Discord's menus: background, edge, and the red of a destructive item,
/// which fills it when hovered.
const MENU_BACKGROUND: Color32 = Color32::from_rgb(0x11, 0x12, 0x14);
const MENU_EDGE: Color32 = Color32::from_rgb(0x2b, 0x2d, 0x31);
const MENU_DANGER_HOVER: Color32 = Color32::from_rgb(0xda, 0x37, 0x3c);

/// `id` if it's a deleted message still kept on screen and the proxy is
/// there to clear it.
fn clearable(id: Option<String>) -> Option<String> {
    let id = id?;
    crate::link::with(|history, connected| connected && history.ghost_ids().any(|g| g == id))
        .unwrap_or(false)
        .then_some(id)
}

/// "Clear deleted message", joined to the menu a right-click on a deleted
/// message opens. Takes that message away and closes the menu.
fn menu_clear_row(ctx: &Context, rect: Rect) {
    let Some(id) = clearable(crate::anchor::menu_ghost()) else {
        return;
    };
    egui::Area::new(egui::Id::unique("ferrocord-menu-clear-ghosts"))
        .fixed_pos(rect.min)
        .order(egui::Order::Foreground)
        .constrain(false)
        .show(ctx, |ui| {
            let (response, painter) = ui.allocate_painter(rect.size(), BESIDE_APP);
            let rect = response.rect;
            painter.rect(
                rect,
                8.0,
                MENU_BACKGROUND,
                egui::Stroke::new(1.0, MENU_EDGE),
                egui::StrokeKind::Inside,
            );
            // One item, inside the menu's padding, like Discord's own.
            let item = rect.shrink(8.0);
            let lit = response.hovered();
            if lit {
                painter.rect_filled(item, 4.0, MENU_DANGER_HOVER);
            }
            let color = if lit { Color32::WHITE } else { RED };
            painter.text(
                Pos2::new(item.left() + 8.0, item.center().y),
                egui::Align2::LEFT_CENTER,
                "Clear deleted message",
                egui::FontId::proportional(14.0),
                color,
            );
            let icon = Rect::from_center_size(
                Pos2::new(item.right() - 8.0 - item.height() / 4.0, item.center().y),
                Vec2::splat(item.height() * 0.8),
            );
            bin_icon(&painter, icon, color);
            if response
                .on_hover_text("Remove this deleted message from the screen")
                .clicked()
            {
                crate::link::clear_ghost(id);
                crate::window::close_app_menus();
            }
        });
}

/// The message toolbar's background and edge, as Phoenix draws them.
const TOOLBAR: Color32 = Color32::from_rgb(0x31, 0x33, 0x38);
const TOOLBAR_EDGE: Color32 = Color32::from_rgb(0x26, 0x27, 0x2b);

/// Beside the toolbar over a deleted message kept on screen: takes that
/// message away.
fn clear_button(ctx: &Context, rect: Rect) {
    let Some(id) = clearable(crate::anchor::toolbar_ghost()) else {
        return;
    };
    egui::Area::new(egui::Id::unique("ferrocord-clear-ghosts"))
        .fixed_pos(rect.min)
        .order(egui::Order::Middle)
        .constrain(false)
        .show(ctx, |ui| {
            let (response, painter) = ui.allocate_painter(rect.size(), BESIDE_APP);
            let rect = response.rect;
            painter.rect(
                rect,
                8.0,
                TOOLBAR,
                egui::Stroke::new(1.0, TOOLBAR_EDGE),
                egui::StrokeKind::Inside,
            );
            let lit = response.hovered();
            let icon = rect.shrink(3.0);
            if lit {
                painter.rect_filled(icon, 4.0, Color32::from_white_alpha(16));
            }
            bin_icon(&painter, icon, if lit { RED } else { ICON });
            if response
                .on_hover_text("Clear deleted message: remove it from the screen")
                .clicked()
            {
                crate::link::clear_ghost(id);
            }
        });
}

/// A docked button at `rect` that shows and hides a panel window, lit while
/// it's open. Opening puts the panel just under the button, right edges
/// lined up; egui keeps it on screen. `draw` paints the icon in the colour
/// given; `on_open` runs when the button opens the panel.
fn dock_button(
    ctx: &Context,
    rect: Rect,
    hover: &str,
    panel: &Panel,
    draw: impl FnOnce(&egui::Painter, Rect, Color32),
    on_open: impl FnOnce(),
) {
    let showing = panel.open.get();
    egui::Area::new(egui::Id::unique(panel.button))
        .fixed_pos(rect.min)
        .order(egui::Order::Middle)
        .constrain(false)
        .show(ctx, |ui| {
            let (response, painter) = ui.allocate_painter(rect.size(), BESIDE_APP);
            let rect = response.rect;
            let lit = response.hovered() || showing;
            if lit {
                painter.rect_filled(rect, 4.0, Color32::from_white_alpha(16));
            }
            draw(&painter, rect, if lit { ICON_HOVER } else { ICON });
            if response.on_hover_text(hover).clicked() {
                panel.open.set(!showing);
                if !showing {
                    on_open();
                    panel.at.set(Some(Pos2::new(
                        rect.right() - PANEL_WIDTH,
                        rect.bottom() + 8.0,
                    )));
                }
            }
        });
}

/// The title bar's button for Ferrocord's menu.
fn menu_button(ctx: &Context, rect: Rect) {
    dock_button(ctx, rect, "Ferrocord", &MENU, menu_icon, || {
        SEARCH.take();
    });
}

/// The channel header's button for this channel's deleted and edited
/// messages, with how many there are.
fn messages_button(ctx: &Context, rect: Rect) {
    let count =
        crate::link::with(|history, _| history.select(&Filter::Current).count()).unwrap_or(0);
    let hover = match count {
        0 => "Nothing deleted or edited in this channel".to_owned(),
        1 => "1 deleted or edited message in this channel".to_owned(),
        n => format!("{n} deleted or edited messages in this channel"),
    };
    dock_button(
        ctx,
        rect,
        &hover,
        &MESSAGES,
        |painter, rect, color| {
            bin_icon(painter, rect, color);
            if count > 0 {
                badge(painter, rect, count);
            }
        },
        || {
            FILTER.set(Filter::Current);
            MESSAGE_SEARCH.take();
        },
    );
}

/// The menu button's icon: the logo, full colour while lit.
fn menu_icon(painter: &egui::Painter, button: Rect, color: Color32) {
    logo(painter, button, color == ICON_HOVER);
}

/// Ferrocord's logo, the steel nut of `crates/ferrocord/assets/icon.svg`,
/// in the middle of `button`: a hexagon, lighter above its middle, with a
/// white F. Drawn from the SVG's own coordinates (196 by 224) rather than
/// loaded, so it's sharp at any scale. A little faded unless `lit`, like
/// the app's own title bar buttons.
fn logo(painter: &egui::Painter, button: Rect, lit: bool) {
    const SIZE: Vec2 = Vec2::new(196.0, 224.0);
    const LIGHT: Color32 = Color32::from_rgb(0xc2, 0x54, 0x1b);
    const DARK: Color32 = Color32::from_rgb(0xa9, 0x47, 0x18);
    let scale = button.height() * 0.72 / SIZE.y;
    let origin = button.center() - SIZE * scale / 2.0;
    let at = |x: f32, y: f32| origin + Vec2::new(x, y) * scale;
    let fade = |c: Color32| if lit { c } else { c.gamma_multiply(0.85) };
    let none = egui::Stroke::NONE;
    let hexagon = [
        (98.0, 0.0),
        (196.0, 56.0),
        (196.0, 168.0),
        (98.0, 224.0),
        (0.0, 168.0),
        (0.0, 56.0),
    ];
    painter.add(egui::Shape::convex_polygon(
        hexagon.iter().map(|&(x, y)| at(x, y)).collect(),
        fade(LIGHT),
        none,
    ));
    let lower = [
        (0.0, 112.0),
        (196.0, 112.0),
        (196.0, 168.0),
        (98.0, 224.0),
        (0.0, 168.0),
    ];
    painter.add(egui::Shape::convex_polygon(
        lower.iter().map(|&(x, y)| at(x, y)).collect(),
        fade(DARK),
        none,
    ));
    // The F: its stem, top bar and middle bar.
    for (x0, y0, x1, y1) in [
        (58.0, 60.0, 90.0, 164.0),
        (58.0, 60.0, 140.0, 90.0),
        (90.0, 102.0, 130.0, 130.0),
    ] {
        painter.rect_filled(
            Rect::from_min_max(at(x0, y0), at(x1, y1)),
            0.0,
            fade(Color32::WHITE),
        );
    }
}

/// A waste bin, drawn in strokes in the middle of `button`: egui's built-in
/// fonts have no glyph for one.
fn bin_icon(painter: &egui::Painter, button: Rect, color: Color32) {
    let s = button.height() * 0.5;
    let c = button.center();
    let (top, bottom) = (c.y - s / 2.0, c.y + s / 2.0);
    let at = |x: f32, y: f32| Pos2::new(c.x + x * s, y);
    let stroke = egui::Stroke::new((s / 10.0).max(1.0), color);
    let lid = top + 0.2 * s;
    // Handle, lid, then the body narrowing to its foot, with two ribs.
    painter.line(
        vec![at(-0.15, lid), at(-0.15, top), at(0.15, top), at(0.15, lid)],
        stroke,
    );
    painter.line_segment([at(-0.45, lid), at(0.45, lid)], stroke);
    painter.line(
        vec![
            at(-0.33, lid),
            at(-0.27, bottom),
            at(0.27, bottom),
            at(0.33, lid),
        ],
        stroke,
    );
    for x in [-0.1, 0.1] {
        painter.line_segment([at(x, lid + 0.22 * s), at(x, bottom - 0.18 * s)], stroke);
    }
}

/// A red count in the button's top right corner, like Discord's own.
fn badge(painter: &egui::Painter, button: Rect, count: usize) {
    let text = if count > 99 {
        "99+".to_owned()
    } else {
        count.to_string()
    };
    let galley = painter.layout_no_wrap(
        text,
        egui::FontId::proportional(button.height() * 0.3),
        Color32::WHITE,
    );
    let height = galley.size().y + 2.0;
    let width = (galley.size().x + 6.0).max(height);
    let pill = Rect::from_min_size(
        Pos2::new(button.right() - width, button.top()),
        Vec2::new(width, height),
    );
    painter.rect_filled(pill, height / 2.0, RED);
    painter.galley(pill.center() - galley.size() / 2.0, galley, Color32::WHITE);
}

/// Deleted and edited messages, for the channel you're on or one you pick.
fn messages(ui: &mut egui::Ui, switches: Option<&Switches>) {
    let server = current_server().map(|(id, _)| id);
    let shown = crate::link::with(|history, connected| {
        FILTER.with_borrow_mut(|filter| {
            if !connected {
                ui.colored_label(RED, "Not connected to the Ferrocord proxy.")
                    .on_hover_text("The list fills in once the proxy is running.");
            } else if switches.is_some_and(|s| !s.enabled_somewhere("MessageLogger")) {
                ui.colored_label(RED, "MessageLogger is off, so nothing new is logged.");
            } else if *filter == Filter::Current
                && switches.is_some_and(|s| !s.enabled_in("MessageLogger", server.as_deref()))
            {
                ui.colored_label(RED, "MessageLogger is off here, so nothing new is logged.");
            }
            let ghosts = history.ghost_count();
            if connected && ghosts > 0 {
                let label = match ghosts {
                    1 => "Clear the deleted message kept on screen".to_owned(),
                    n => format!("Clear all {n} deleted messages kept on screen"),
                };
                if ui.button(label).clicked() {
                    crate::link::clear_ghosts(history.ghost_ids().map(str::to_owned).collect());
                }
            }
            channel_picker(ui, history, filter);
            ui.add_space(4.0);
            MESSAGE_SEARCH.with_borrow_mut(|search| {
                search_box(ui, search, "ferrocord-message-search", "Search messages");
                ui.add_space(4.0);
                entry_list(ui, history, filter, search);
            });
        })
    });
    if shown.is_none() {
        ui.label("The message list is unavailable.");
    }
    // "5 min ago" moves on its own.
    ui.ctx().request_repaint_after(Duration::from_secs(30));
}

fn channel_picker(ui: &mut egui::Ui, history: &History, filter: &mut Filter) {
    let current = match &history.channel {
        Some(channel) => format!("This channel ({})", history::label(channel)),
        None => "This channel".to_owned(),
    };
    let selected = match &*filter {
        Filter::Current => current.clone(),
        Filter::All => "All channels".to_owned(),
        Filter::Channel(id) => history
            .channels()
            .into_iter()
            .find(|(c, _)| c.id == *id)
            .map_or_else(|| format!("channel {id}"), |(c, _)| history::label(c)),
    };
    egui::ComboBox::from_id_salt("ferrocord-channel")
        .selected_text(selected)
        .width(ui.available_width())
        .truncate()
        .show_ui(ui, |ui| {
            ui.selectable_value(filter, Filter::Current, current);
            ui.selectable_value(filter, Filter::All, "All channels");
            ui.separator();
            for (channel, count) in history.channels() {
                let text = format!("{} ({count})", history::label(channel));
                ui.selectable_value(filter, Filter::Channel(channel.id.clone()), text);
            }
        });
}

fn entry_list(ui: &mut egui::Ui, history: &History, filter: &Filter, search: &str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let all = *filter == Filter::All;
    let mut any = false;
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .max_height(ui.ctx().content_rect().height() * 0.6)
        .show(ui, |ui| {
            for entry in history.search(filter, search) {
                any = true;
                ui.horizontal_wrapped(|ui| {
                    ui.strong(&entry.author);
                    let kind = match entry.change {
                        Change::Deleted { .. } => "deleted",
                        Change::Edited { .. } => "edited",
                    };
                    ui.weak(format!("{kind} · {}", history::ago(now, entry.ts)));
                    if all {
                        ui.weak(format!("in {}", history::label(&entry.channel)));
                    }
                });
                match &entry.change {
                    Change::Deleted { content } => {
                        ui.label(text_or_empty(content));
                    }
                    Change::Edited { old, new } => {
                        ui.label(egui::RichText::new(text_or_empty(old)).strikethrough());
                        ui.label(text_or_empty(new));
                    }
                }
                ui.separator();
            }
            if !any {
                ui.weak(if history.select(filter).next().is_some() {
                    "No message matches."
                } else {
                    "Nothing deleted or edited here since the proxy started."
                });
            }
        });
}

/// Messages with only an attachment or embed have no text.
fn text_or_empty(text: &str) -> &str {
    if text.trim().is_empty() {
        "(no text)"
    } else {
        text
    }
}

fn plugin_list(ui: &mut egui::Ui, switches: &mut Switches) {
    SEARCH.with_borrow_mut(|search| {
        search_box(ui, search, "ferrocord-search", "Search plugins");
        ui.add_space(4.0);
        plugin_switches(ui, switches, search);
    });
    ui.add_space(4.0);
    ui.separator();
    ui.label("Overlay");
    ui.add_space(2.0);
    let features = config::features();
    for &(key, label, description) in config::UI_SWITCHES {
        let mut on = features.ui_switch(key);
        if ui
            .checkbox(&mut on, label)
            .on_hover_text(description)
            .changed()
            && let Err(e) = config::set_ui_switch(key, on)
        {
            switches.error = Some(e);
        }
    }
    ui.small("Deleted-message, edit-history and keyword marks follow their plugins.");
    ui.add_space(4.0);
    ui.separator();
    let mut check = features.check_updates;
    if ui
        .checkbox(&mut check, "Check for updates")
        .on_hover_text("asks GitHub once a day for a new version, and says so in this menu")
        .changed()
        && let Err(e) = config::set_check_updates(check)
    {
        switches.error = Some(e);
    }
    quiet_hours(ui, &mut switches.settings);
    ui.add_space(4.0);
    ui.separator();
    ui.small("Changes reach the running proxy within two seconds.");
    ui.small("ReviveDeleted applies after the proxy restarts.");
    if let Some(error) = &switches.error {
        ui.colored_label(RED, error);
    }
    ui.small(switches.path().display().to_string())
        .on_hover_text("Ferrocord's config file");
}

/// When Ferrocord shows no notifications.
fn quiet_hours(ui: &mut egui::Ui, settings: &mut Settings) {
    ui.horizontal(|ui| {
        ui.checkbox(&mut settings.quiet, "Quiet hours")
            .on_hover_text(
                "no notifications from Ferrocord between these times, by this PC's clock; \
             logs and highlights carry on",
            );
        if !settings.quiet {
            return;
        }
        let time = ferrocord_core::parse_time;
        let same = time(&settings.quiet_from) == time(&settings.quiet_to);
        for (text, id, joined) in [
            (&mut settings.quiet_from, "ferrocord-quiet-from", ""),
            (&mut settings.quiet_to, "ferrocord-quiet-to", "to"),
        ] {
            if !joined.is_empty() {
                ui.label(joined);
            }
            let valid = !same && time(text).is_some();
            setting_field(ui, text, id, "22:00", 52.0, valid)
                .on_hover_text("24-hour time, such as 22:00. Two different times.");
        }
    });
}

/// A text field for one of the settings, red while what's in it can't be used.
/// What's typed is saved once no such field has the keyboard.
fn setting_field(
    ui: &mut egui::Ui,
    text: &mut String,
    id: impl std::hash::Hash + std::fmt::Debug,
    hint: &str,
    width: f32,
    valid: bool,
) -> egui::Response {
    let mut field = egui::TextEdit::singleline(text)
        .id_salt(id)
        .hint_text(hint)
        .desired_width(width);
    if !valid {
        field = field.text_color(RED);
    }
    let response = ui.add(field);
    if response.has_focus() {
        EDITING.set(Some(ui.ctx().clone()));
    }
    response
}

/// The width a field leaves for the button after it. A field any wider would
/// widen the window every frame.
fn button_room(ui: &egui::Ui, text: &str) -> f32 {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let text = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, Color32::WHITE);
    let spacing = ui.spacing();
    (text.size().x + 2.0 * spacing.button_padding.x).ceil() + spacing.item_spacing.x
}

/// Whether what was just clicked was pressed with the keyboard.
fn by_keyboard(ui: &egui::Ui) -> bool {
    ui.input(|input| input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space))
}

/// Whether Enter was just pressed in a text field.
fn entered(ui: &egui::Ui, field: &egui::Response) -> bool {
    field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter))
}

/// The plugins with settings in the menu.
const WITH_SETTINGS: &[&str] = &["TextReplace", "KeywordLogger", "CustomIdle"];

/// A plugin's settings, under its switch.
fn plugin_settings(ui: &mut egui::Ui, name: &str, settings: &mut Settings) {
    match name {
        "TextReplace" => replace_rules(ui, &mut settings.rules),
        "KeywordLogger" => keywords(ui, &mut settings.keywords),
        "CustomIdle" => {
            ui.horizontal(|ui| {
                ui.label("Idle after");
                let valid = config::idle_minutes(&settings.idle_timeout).is_some();
                setting_field(
                    ui,
                    &mut settings.idle_timeout,
                    "ferrocord-idle",
                    "10",
                    40.0,
                    valid,
                );
                ui.label("minutes (0 for never)");
            });
            ui.checkbox(&mut settings.remain_in_idle, "Ask before going back online");
        }
        _ => {}
    }
}

/// The words KeywordLogger looks for, and a field to add one.
fn keywords(ui: &mut egui::Ui, keywords: &mut Vec<String>) {
    let mut remove = None;
    ui.horizontal_wrapped(|ui| {
        for (i, word) in keywords.iter().enumerate() {
            let button = ui.small_button(format!("{word} ×"));
            if button.on_hover_text("Remove this keyword").clicked() {
                remove = Some(i);
            }
        }
    });
    let mut focus_new = false;
    if let Some(i) = remove {
        keywords.remove(i);
        // The next one's button gets the keyboard; the last one has no next.
        focus_new = i == keywords.len() && by_keyboard(ui);
    }
    NEW_KEYWORD.with_borrow_mut(|new| {
        ui.horizontal(|ui| {
            let width = ui.available_width() - button_room(ui, "Add");
            let field = ui.add(
                egui::TextEdit::singleline(new)
                    .id_salt("ferrocord-new-keyword")
                    .hint_text("New keyword")
                    .desired_width(width),
            );
            let some = !new.trim().is_empty();
            let add = ui.add_enabled(some, egui::Button::new("Add")).clicked();
            if some && (add || entered(ui, &field)) {
                keywords.push(std::mem::take(new));
                focus_new = true;
            }
            if focus_new {
                field.request_focus();
            }
        });
    });
}

/// TextReplace's rules in the order they apply, and fields to add one. A new
/// one has to be added by hand: half a rule would change what you send.
fn replace_rules(ui: &mut egui::Ui, rules: &mut Vec<(String, String)>) {
    // Two fields and a button beside each other.
    let width = ((ui.available_width() - 76.0) / 2.0).max(40.0);
    let mut remove = None;
    let removed = RULES_REMOVED.get();
    for (i, (find, replace)) in rules.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            setting_field(
                ui,
                find,
                ("ferrocord-find", i, removed),
                "Find",
                width,
                true,
            );
            // The other font has no arrow.
            ui.monospace("→");
            let id = ("ferrocord-replace", i, removed);
            setting_field(ui, replace, id, "(nothing)", width, true);
            if ui.small_button("×").on_hover_text("Remove").clicked() {
                remove = Some(i);
            }
        });
    }
    let mut focus_new = false;
    if let Some(i) = remove {
        rules.remove(i);
        RULES_REMOVED.set(removed + 1);
        // The next one's button gets the keyboard; the last one has no next.
        focus_new = i == rules.len() && by_keyboard(ui);
    }
    NEW_RULE.with_borrow_mut(|new| {
        ui.horizontal(|ui| {
            let mut add = |text: &mut String, id: &str, hint: &str| {
                ui.add(
                    egui::TextEdit::singleline(text)
                        .id_salt(id)
                        .hint_text(hint)
                        .desired_width(width),
                )
            };
            let find = add(&mut new.0, "ferrocord-new-find", "Find");
            let replace = add(&mut new.1, "ferrocord-new-replace", "Replace with");
            let some = !new.0.is_empty();
            let add = ui.add_enabled(some, egui::Button::new("Add")).clicked();
            if some && (add || entered(ui, &replace)) {
                rules.push(std::mem::take(new));
                focus_new = true;
            } else if entered(ui, &find) {
                // Enter goes on to the other field, not back to the app, which
                // would get what's typed next.
                replace.request_focus();
            } else if entered(ui, &replace) {
                focus_new = true;
            }
            if focus_new {
                find.request_focus();
            }
        });
    });
}

/// The switches the server you're in can have of its own.
fn server_switches(ui: &mut egui::Ui, switches: &mut Switches) {
    let Some((server, name)) = current_server() else {
        let connected = crate::link::with(|_, connected| connected).unwrap_or(false);
        ui.label(if connected {
            "Open a channel in a server to choose what's different there."
        } else {
            "Not connected to the Ferrocord proxy."
        });
        return;
    };
    ui.add(
        egui::Label::new(egui::RichText::new(name.as_deref().unwrap_or("This server")).strong())
            .truncate(),
    );
    ui.small("Only for this server. Default follows the Plugins page.");
    ui.add_space(4.0);
    egui::Grid::new("ferrocord-server").show(ui, |ui| {
        for &plugin in ferrocord_core::PER_SERVER {
            let description = ferrocord_core::CATALOG
                .iter()
                .flat_map(|category| category.plugins)
                .find(|(name, _)| *name == plugin)
                .map_or("", |(_, description)| description);
            ui.label(plugin).on_hover_text(description);
            let before = switches.own(plugin, &server);
            let mut own = before;
            let default = match switches.enabled(plugin) {
                true => "Default (on)",
                false => "Default (off)",
            };
            ui.selectable_value(&mut own, None, default);
            ui.selectable_value(&mut own, Some(true), "On");
            ui.selectable_value(&mut own, Some(false), "Off");
            ui.end_row();
            if own != before {
                switches.set_in(plugin, &server, own);
            }
        }
    });
    ui.add_space(4.0);
    ui.separator();
    ui.small("Changes reach the running proxy within two seconds.");
    if let Some(error) = &switches.error {
        ui.colored_label(RED, error);
    }
}

/// Narrows a list as you type. While it has the keyboard, the app
/// gets no key presses (see `input::typed`); Escape or a click elsewhere
/// gives it back.
fn search_box(ui: &mut egui::Ui, search: &mut String, id: &'static str, hint: &str) {
    ui.horizontal(|ui| {
        let clear = !search.is_empty();
        let room = if clear { button_room(ui, "×") } else { 0.0 };
        let field = ui.add(
            egui::TextEdit::singleline(search)
                .id(egui::Id::unique(id))
                .hint_text(hint)
                .desired_width(ui.available_width() - room),
        );
        if clear && ui.button("×").on_hover_text("Clear the search").clicked() {
            search.clear();
            field.request_focus();
        }
    });
}

/// Room for the rest of the menu around the plugin list, in points, with a
/// newer version and an error showing.
const AROUND_LIST: f32 = 444.0;

/// The plugins `search` finds, under their categories.
fn plugin_switches(ui: &mut egui::Ui, switches: &mut Switches, search: &str) {
    // Scrolls when the window is too short to show the whole list.
    let window = ui.ctx().content_rect().height();
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .max_height((window * 0.5).min(window - AROUND_LIST).max(100.0))
        .show(ui, |ui| {
            let mut any = false;
            for category in ferrocord_core::CATALOG {
                let found = category.search(search);
                if found.is_empty() {
                    continue;
                }
                if any {
                    ui.add_space(6.0);
                }
                any = true;
                ui.strong(category.name);
                for (name, description) in found {
                    let mut on = switches.enabled(name);
                    let open = SETTINGS_OF.get() == Some(name);
                    ui.horizontal(|ui| {
                        let response = ui.checkbox(&mut on, name).on_hover_text(description);
                        if response.changed() {
                            switches.set(name, on);
                        }
                        if WITH_SETTINGS.contains(&name)
                            && ui.selectable_label(open, "Settings").clicked()
                        {
                            SETTINGS_OF.set((!open).then_some(name));
                        }
                    });
                    if open {
                        ui.indent(name, |ui| {
                            plugin_settings(ui, name, &mut switches.settings);
                        });
                    }
                }
            }
            if !any {
                ui.weak("No plugin matches.");
            }
        });
}

/// Recolouring the app: which of its colours to change and what each
/// becomes, picked from the window or by hand. Edits show at once.
fn theme_editor(ui: &mut egui::Ui) {
    let (mut theme, problem, path) = crate::recolor::snapshot();
    let before = theme.clone();
    ui.checkbox(&mut theme.enabled, "Recolour the app");
    ui.horizontal(|ui| {
        ui.label("Reach");
        ui.add(egui::Slider::new(&mut theme.reach, palette::REACH_RANGE).fixed_decimals(2))
            .on_hover_text(
                "How far around each listed colour, and around each blend of two, \
                 other colours move along with it.",
            );
    });
    ui.add_space(4.0);
    ui.label(format!(
        "Colours ({}/{})",
        theme.colors.len(),
        palette::MAX_COLORS
    ));
    let mut remove = None;
    egui::ScrollArea::vertical()
        .id_salt("ferrocord-theme")
        .auto_shrink([false, true])
        .max_height(ui.ctx().content_rect().height() * 0.35)
        .show(ui, |ui| {
            if theme.colors.is_empty() {
                ui.weak("None yet. Pick some from the window below.");
            }
            for (i, mapping) in theme.colors.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.color_edit_button_srgb(&mut mapping.from)
                        .on_hover_text("The app's colour");
                    ui.color_edit_button_srgb(&mut mapping.to)
                        .on_hover_text("What it becomes");
                    ui.monospace(format!(
                        "{} → {}",
                        palette::hex(mapping.from),
                        palette::hex(mapping.to)
                    ));
                    if ui.small_button("×").on_hover_text("Remove").clicked() {
                        remove = Some(i);
                    }
                });
            }
        });
    if let Some(i) = remove {
        theme.colors.remove(i);
    }
    ui.add_space(4.0);
    if ui
        .button("Pick colours from this window")
        .on_hover_text("Lists the colours covering most of the app right now, before any theme.")
        .clicked()
    {
        SAMPLE_REQUESTED.set(true);
    }
    SAMPLES.with_borrow(|samples| {
        let new: Vec<_> = samples
            .iter()
            .filter(|(color, _)| !theme.colors.iter().any(|m| palette::close(m.from, *color)))
            .collect();
        if new.is_empty() {
            return;
        }
        ui.small("Click one to add it:");
        ui.horizontal_wrapped(|ui| {
            for &&(color, share) in &new {
                let full = theme.colors.len() >= palette::MAX_COLORS;
                let swatch = egui::Button::new("")
                    .fill(Color32::from_rgb(color[0], color[1], color[2]))
                    .min_size(Vec2::splat(22.0));
                let hover = format!(
                    "{} · {:.1}% of the window",
                    palette::hex(color),
                    share * 100.0
                );
                if ui.add_enabled(!full, swatch).on_hover_text(hover).clicked() {
                    theme.colors.push(Mapping {
                        from: color,
                        to: color,
                    });
                }
            }
        });
    });
    ui.add_space(4.0);
    ui.separator();
    ui.small("List the text colours too, even unchanged, so text edges blend cleanly.");
    ui.small("Hiding the panel (Ctrl+Shift+F12) keeps the theme on.");
    if let Some(problem) = problem {
        ui.colored_label(RED, problem);
    }
    if let Some(path) = path {
        ui.small(path.display().to_string())
            .on_hover_text("Saved under [ui.theme] in Ferrocord's config file");
    }
    if theme != before {
        crate::recolor::set(theme);
    }
}

/// Discord's gold for mentions of you, used for messages with your keywords.
const GOLD: Color32 = Color32::from_rgb(0xf0, 0xb2, 0x32);

/// A gold bar down the left of each message with one of your keywords, and
/// a faint gold wash over it, as Discord marks mentions of you. The text
/// itself is turned gold by `tint`.
fn keyword_bars(ctx: &Context, messages: &[Rect]) {
    if messages.is_empty() {
        return;
    }
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Background,
        egui::Id::unique("ferrocord-keywords"),
    ));
    for message in messages {
        painter.rect_filled(*message, 0.0, GOLD.gamma_multiply(0.06));
        let bar = Rect::from_min_size(message.min, Vec2::new(2.0, message.height()));
        painter.rect_filled(bar, 0.0, GOLD);
    }
}

/// A pencil by each edited message's "(edited)" label; clicking it opens
/// the message's edit history (see [`edit_history`]), which EditHistory no
/// longer writes into the message while the overlay is connected.
fn edited_marks(ctx: &Context, marks: &[(String, Rect)]) {
    if marks.is_empty() || !with_switches(|s| s.is_some_and(|s| s.enabled("EditHistory"))) {
        return;
    }
    for (id, rect) in marks {
        let known =
            crate::link::with(|history, _| history.versions(id).len() >= 2).unwrap_or(false);
        if !known {
            continue;
        }
        egui::Area::new(egui::Id::unique("ferrocord-edited").with(id.as_str()))
            .fixed_pos(rect.min)
            .order(egui::Order::Middle)
            .constrain(false)
            .show(ctx, |ui| {
                let (response, painter) = ui.allocate_painter(rect.size(), BESIDE_APP);
                let showing = EDIT_HISTORY
                    .with_borrow(|open| open.as_ref().is_some_and(|(open, _)| open == id));
                let lit = response.hovered() || showing;
                if lit {
                    painter.rect_filled(response.rect, 3.0, Color32::from_white_alpha(16));
                }
                pencil_icon(&painter, response.rect, if lit { ICON_HOVER } else { ICON });
                let below = response.rect.left_bottom() + Vec2::new(0.0, 4.0);
                if response.on_hover_text("Edit history").clicked() {
                    // A second click on the same pencil closes it.
                    EDIT_HISTORY.set((!showing).then(|| (id.clone(), Some(below))));
                }
            });
    }
}

/// Most of the window's height the edit history's list may take before it
/// scrolls.
const EDIT_HISTORY_HEIGHT: f32 = 0.6;

/// The window listing one message's versions, oldest first, opened by its
/// pencil. It stays open while the message scrolls away, and scrolls when
/// the history is longer than fits.
fn edit_history(ctx: &Context) {
    let Some((id, at)) = EDIT_HISTORY.take() else {
        return;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let (author, versions) = crate::link::with(|history, _| {
        let author = history
            .select(&Filter::All)
            .find(|e| e.message_id == id)
            .map(|e| e.author.clone());
        let versions: Vec<(String, Option<u64>)> = history
            .versions(&id)
            .into_iter()
            .map(|(text, at)| (text.to_owned(), at))
            .collect();
        (author, versions)
    })
    .unwrap_or_default();
    if versions.is_empty() {
        return;
    }
    let mut shown = true;
    let mut window = egui::Window::new("Edit history")
        .id(egui::Id::unique("ferrocord-edit-history"))
        .open(&mut shown)
        .default_width(PANEL_WIDTH)
        .resizable(false)
        .collapsible(false)
        .order(egui::Order::Foreground);
    if let Some(pos) = at {
        window = window.current_pos(pos);
    }
    window.show(ctx, |ui| {
        note_title_bar(ui);
        if let Some(author) = &author {
            ui.weak(format!(
                "{author} · {}",
                match versions.len() - 1 {
                    1 => "1 earlier version".to_owned(),
                    n => format!("{n} earlier versions"),
                }
            ));
        }
        egui::ScrollArea::vertical()
            .auto_shrink([false, true])
            .max_height(ui.ctx().content_rect().height() * EDIT_HISTORY_HEIGHT)
            .show(ui, |ui| {
                for (i, (text, replaced)) in versions.iter().enumerate() {
                    if i > 0 {
                        ui.separator();
                    }
                    match replaced {
                        Some(at) => ui.weak(format!("replaced {}", history::ago(now, *at))),
                        None => ui.weak("now"),
                    };
                    if text.trim().is_empty() {
                        ui.weak("(empty)");
                    } else {
                        ui.label(text);
                    }
                }
            });
    });
    if shown {
        // Placed once; from then on egui keeps it where it was dragged.
        EDIT_HISTORY.set(Some((id, None)));
    }
}

/// A pencil, tip at the bottom left.
fn pencil_icon(painter: &egui::Painter, button: Rect, color: Color32) {
    let s = button.height() * 0.6;
    let c = button.center();
    let at = |x: f32, y: f32| Pos2::new(c.x + x * s, c.y + y * s);
    let stroke = egui::Stroke::new((s / 9.0).max(1.0), color);
    // The body, a slanted rectangle, then its tip and the band by the eraser.
    painter.line(
        vec![
            at(-0.5, 0.5),
            at(-0.38, 0.12),
            at(0.24, -0.5),
            at(0.5, -0.24),
            at(-0.12, 0.38),
            at(-0.5, 0.5),
        ],
        stroke,
    );
    painter.line_segment([at(-0.38, 0.12), at(-0.12, 0.38)], stroke);
    painter.line_segment([at(0.1, -0.36), at(0.36, -0.1)], stroke);
}

/// Inside the message box: shows whether SilentTyping hides that you're
/// typing, and switches it: for the server you're in if that has a switch of
/// its own, else everywhere. The proxy reads the switch from its config
/// within a couple of seconds.
fn typing_button(ctx: &Context, rect: Rect) {
    const NAME: &str = "SilentTyping";
    let server = current_server().map(|(id, _)| id);
    let Some((silent, own)) = with_switches(|s| {
        s.map(|s| {
            let own = server.as_deref().filter(|id| s.own(NAME, id).is_some());
            (s.enabled_in(NAME, server.as_deref()), own)
        })
    }) else {
        return;
    };
    let place = if own.is_some() { " in this server" } else { "" };
    let hover = if silent {
        format!("SilentTyping is on{place}: others don't see you typing. Click to show it.")
    } else {
        format!("SilentTyping is off{place}: others see you typing. Click to hide it.")
    };
    egui::Area::new(egui::Id::unique("ferrocord-silent-typing"))
        .fixed_pos(rect.min)
        .order(egui::Order::Middle)
        .constrain(false)
        .show(ctx, |ui| {
            let (response, painter) = ui.allocate_painter(rect.size(), BESIDE_APP);
            let lit = response.hovered();
            let color = if lit { ICON_HOVER } else { ICON };
            typing_icon(&painter, response.rect, color, silent);
            if response.on_hover_text(hover).clicked() {
                with_switches(|s| match (s, own) {
                    (Some(s), Some(server)) => s.set_in(NAME, server, Some(!silent)),
                    (Some(s), None) => s.set(NAME, !silent),
                    (None, _) => {}
                });
            }
        });
}

/// A speech bubble with the three dots Discord shows while someone types,
/// struck through when typing is hidden.
fn typing_icon(painter: &egui::Painter, button: Rect, color: Color32, hidden: bool) {
    let s = button.height() * 0.62;
    let c = button.center();
    let stroke = egui::Stroke::new((s / 12.0).max(1.2), color);
    let bubble = Rect::from_center_size(c - Vec2::new(0.0, s * 0.06), Vec2::new(s, s * 0.7));
    painter.rect_stroke(bubble, s * 0.3, stroke, egui::StrokeKind::Middle);
    // The tail, under the bubble's left side.
    painter.line(
        vec![
            Pos2::new(bubble.left() + s * 0.22, bubble.bottom()),
            Pos2::new(bubble.left() + s * 0.12, bubble.bottom() + s * 0.2),
            Pos2::new(bubble.left() + s * 0.42, bubble.bottom()),
        ],
        stroke,
    );
    for dx in [-0.25, 0.0, 0.25] {
        painter.circle_filled(bubble.center() + Vec2::new(dx * s, 0.0), s * 0.07, color);
    }
    if hidden {
        // A gap the width of the stroke on each side keeps the slash clear
        // of the bubble.
        let (from, to) = (
            c + Vec2::new(-0.55, -0.55) * s,
            c + Vec2::new(0.55, 0.55) * s,
        );
        painter.line_segment(
            [from, to],
            egui::Stroke::new(stroke.width * 3.0, Color32::from_black_alpha(160)),
        );
        painter.line_segment([from, to], stroke);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One pass over the search box, or over nothing.
    fn pass(gui: &Gui, search: &mut String, shown: bool, events: Vec<Event>) {
        let input = RawInput {
            events,
            focused: true,
            ..RawInput::default()
        };
        let mut output = gui.ctx.run_pass(input, |ctx| {
            if shown {
                egui::Area::new(egui::Id::unique("test")).show(ctx, |ui| {
                    search_box(ui, search, "ferrocord-search", "Search");
                });
            }
        });
        output.textures_delta.clear();
    }

    fn focused(search: &mut String) -> Gui {
        let gui = Gui::new();
        pass(&gui, search, true, Vec::new());
        assert!(!gui.typing(), "the app keeps the keyboard at first");
        gui.ctx
            .memory_mut(|m| m.request_focus(egui::Id::unique("ferrocord-search")));
        pass(&gui, search, true, vec![Event::Text("tele".to_owned())]);
        assert!(gui.typing());
        gui
    }

    #[test]
    fn typing_reaches_the_search_box_until_it_lets_go() {
        let mut search = String::new();
        let gui = focused(&mut search);
        assert_eq!(search, "tele");
        gui.stop_typing();
        assert!(!gui.typing());
        pass(&gui, &mut search, true, vec![Event::Text("x".to_owned())]);
        assert_eq!(search, "tele");
    }

    #[test]
    fn a_newer_version_is_named_with_the_folder_to_update_it_in() {
        fn text(shape: &egui::Shape, all: &mut String) {
            match shape {
                egui::Shape::Text(t) => all.push_str(t.galley.text()),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| text(s, all)),
                _ => {}
            }
        }
        let gui = Gui::new();
        let update = Update {
            version: "0.5.0".to_owned(),
            folder: "/opt/ferrocord".to_owned(),
        };
        let mut shown = String::new();
        // Areas are laid out on their first pass and drawn from the second.
        for _ in 0..2 {
            let mut output = gui.ctx.run_pass(RawInput::default(), |ctx| {
                egui::Area::new(egui::Id::unique("test"))
                    .show(ctx, |ui| update_notice(ui, &update));
            });
            output.textures_delta.clear();
            shown.clear();
            output
                .shapes
                .iter()
                .for_each(|s| text(&s.shape, &mut shown));
        }
        assert!(shown.contains("Update available: 0.5.0"), "{shown}");
        assert!(shown.contains("ferrocord update` in a terminal in /opt/ferrocord"));
    }

    /// One pass over the menu, or over nothing.
    fn menu_pass(gui: &Gui, events: Vec<Event>) {
        let input = RawInput {
            events,
            focused: true,
            ..RawInput::default()
        };
        let mut output = gui.ctx.run_pass(input, menu);
        output.textures_delta.clear();
    }

    #[test]
    fn a_setting_is_saved_once_nobody_is_typing_in_it() {
        let name = format!("ferrocord-ui-menu-{}.toml", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, "[CustomIdle]\nidle_timeout = 5\n").unwrap();
        SWITCHES.set(Some(Some(Switches::load(path.clone()))));
        let saved = || {
            let doc = config::read(&path).unwrap();
            doc["CustomIdle"]["idle_timeout"].as_integer()
        };
        let edit = |text: &str| {
            let mut field = None;
            let gui = Gui::new();
            // Drawn twice: focused in the first pass, typed into in the second.
            for events in [vec![], vec![Event::Text(text.to_owned())]] {
                let input = RawInput {
                    events,
                    focused: true,
                    ..RawInput::default()
                };
                let mut output = gui.ctx.run_pass(input, |ctx| {
                    egui::Area::new(egui::Id::unique("test")).show(ctx, |ui| {
                        with_switches(|s| {
                            let text = &mut s.unwrap().settings.idle_timeout;
                            let response = setting_field(ui, text, "idle", "", 40.0, true);
                            if field.is_none() {
                                response.request_focus();
                                field = Some(response.id);
                            }
                        })
                    });
                });
                output.textures_delta.clear();
            }
            assert!(gui.typing());
            gui
        };
        let gui = edit("7");
        // Another window runs meanwhile.
        menu_pass(&Gui::new(), Vec::new());
        assert_eq!(saved(), Some(5));
        gui.stop_typing();
        let typed = saved().unwrap();
        assert!(typed == 57 || typed == 75, "{typed}");
        // The menu closes, so the field is gone.
        let gui = edit("1");
        assert_eq!(saved(), Some(typed));
        gui.take_over(); // the same window
        assert_eq!(saved(), Some(typed));
        menu_pass(&gui, Vec::new());
        assert_ne!(saved(), Some(typed));
        // The window closes.
        let typed = saved();
        drop(edit("2"));
        menu_pass(&Gui::new(), Vec::new());
        assert_ne!(saved(), typed);
        // A press in another window.
        let typed = saved();
        let gui = edit("3");
        Gui::new().take_over();
        assert_ne!(saved(), typed);
        assert!(!gui.typing());
        SWITCHES.set(None);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn enter_adds_a_rule_but_leaving_the_field_does_not() {
        let gui = Gui::new();
        let mut rules = Vec::new();
        let mut run = |events: Vec<Event>| {
            let input = RawInput {
                events,
                focused: true,
                ..RawInput::default()
            };
            let mut output = gui.ctx.run_pass(input, |ctx| {
                egui::Area::new(egui::Id::unique("test"))
                    .show(ctx, |ui| replace_rules(ui, &mut rules));
            });
            output.textures_delta.clear();
            rules.clone()
        };
        let key = |key: egui::Key| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        run(Vec::new());
        // Tab goes to the first field, then the second.
        run(vec![key(egui::Key::Tab)]);
        run(Vec::new());
        run(vec![Event::Text("teh".to_owned())]);
        gui.stop_typing();
        assert!(run(Vec::new()).is_empty());
        assert_eq!(NEW_RULE.with_borrow(|new| new.0.clone()), "teh");
        NEW_RULE.with_borrow_mut(|new| new.0.clear());
        run(vec![key(egui::Key::Tab)]);
        run(Vec::new());
        run(vec![Event::Text("teh".to_owned())]);
        run(vec![key(egui::Key::Tab)]);
        run(Vec::new());
        run(vec![Event::Paste("the".to_owned())]);
        // Tab goes on to Add, which keeps the keyboard for Enter.
        run(vec![key(egui::Key::Tab)]);
        run(Vec::new());
        assert!(!gui.ctx.text_edit_focused() && gui.typing());
        let rules = run(vec![key(egui::Key::Enter)]);
        assert_eq!(rules, [("teh".to_owned(), "the".to_owned())]);
        gui.stop_typing();
        assert!(!gui.typing());
        NEW_RULE.take();
    }

    /// Runs `add` in a window of the panels' width, and returns how wide it got.
    fn window_pass(gui: &Gui, keys: &[egui::Key], add: impl FnMut(&mut egui::Ui)) -> f32 {
        let events = keys.iter().map(|&key| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let input = RawInput {
            events: events.collect(),
            focused: true,
            ..RawInput::default()
        };
        let (mut add, mut width) = (add, 0.0);
        let mut output = gui.ctx.run_pass(input, |ctx| {
            let window = egui::Window::new("test")
                .default_width(PANEL_WIDTH)
                .resizable(false)
                .show(ctx, &mut add);
            width = window.map_or(0.0, |window| window.response.rect.width());
        });
        output.textures_delta.clear();
        width
    }

    #[test]
    fn tab_goes_from_a_field_to_its_button_and_the_window_keeps_its_width() {
        use egui::Key;
        let gui = Gui::new();
        let mut words = vec!["crab".to_owned()];
        let mut other = false;
        NEW_KEYWORD.set("rust".to_owned());
        let mut run = |keys: &[Key]| {
            window_pass(&gui, keys, |ui| {
                search_box(ui, &mut "x".to_owned(), "ferrocord-search", "Search");
                keywords(ui, &mut words);
                ui.checkbox(&mut other, "another plugin");
            })
        };
        run(&[]);
        let width = run(&[]);
        for _ in 0..20 {
            assert_eq!(run(&[]), width);
        }
        // The title bar's two, the search and its ×, the keyword's ×, the field
        // and Add.
        for _ in 0..7 {
            run(&[Key::Tab]);
            run(&[]);
        }
        assert!(gui.typing() && !gui.ctx.text_edit_focused(), "on Add");
        run(&[Key::Enter]);
        assert_eq!(words, ["crab", "rust"]);
        assert!(!other);
        assert!(gui.ctx.text_edit_focused());
    }

    #[test]
    fn tab_skips_title_bars_and_keeps_the_keyboard() {
        let mut gui = Gui::new();
        let search = egui::Id::unique("ferrocord-message-search");
        MESSAGES_OPEN.set(true);
        let run = |gui: &mut Gui| gui.run((1280, 720), 1.0, &[], &Marks::default());
        run(&mut gui);
        run(&mut gui);
        gui.ctx.memory_mut(|memory| memory.request_focus(search));
        run(&mut gui);
        for modifiers in [egui::Modifiers::NONE, egui::Modifiers::SHIFT] {
            gui.push(Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            });
            for _ in 0..MOST_SKIPPED {
                run(&mut gui);
                assert!(gui.typing());
            }
            assert!(gui.events.is_empty(), "it stopped somewhere");
            let focused = gui.ctx.memory(|memory| memory.focused()).unwrap();
            if modifiers == egui::Modifiers::NONE {
                // The channel list, the first thing in the panel.
                assert_ne!(focused, search);
                let top = |id| gui.ctx.read_response(id).unwrap().rect.top();
                assert!((0.0..40.0).contains(&(top(search) - top(focused))));
            } else {
                assert_eq!(focused, search, "and back");
            }
        }
        MESSAGES_OPEN.set(false);
    }

    #[test]
    fn enter_among_the_rules_never_goes_to_the_app() {
        use egui::Key;
        let gui = Gui::new();
        let mut rules = vec![("a".to_owned(), "b".to_owned()), ("c".into(), "d".into())];
        let mut run = |keys: &[Key]| {
            window_pass(&gui, keys, |ui| replace_rules(ui, &mut rules));
            assert!(keys.is_empty() || gui.typing());
            rules.len()
        };
        run(&[]);
        run(&[]);
        // The title bar's two, then the first rule's fields and ×.
        for _ in 0..5 {
            run(&[Key::Tab]);
            run(&[]);
        }
        assert_eq!(run(&[Key::Enter]), 1);
        run(&[]);
        assert_eq!(run(&[Key::Enter]), 0, "the next rule's button was next");
        // Now in Find, and Enter goes to and fro.
        for _ in 0..3 {
            run(&[]);
            run(&[Key::Enter]);
            assert!(gui.ctx.text_edit_focused());
        }
        NEW_RULE.take();
    }

    #[test]
    fn a_paste_is_cut_and_loses_its_last_line_break() {
        assert_eq!(pasteable("teh\r\n"), "teh");
        assert_eq!(pasteable(" a\nb "), " a\nb ");
        assert_eq!(
            pasteable(&"é".repeat(PASTE_MOST + 1)).chars().count(),
            PASTE_MOST
        );
    }

    /// Or the app would never get its keyboard back.
    #[test]
    fn closing_the_menu_gives_the_keyboard_back() {
        let mut search = String::new();
        let gui = focused(&mut search);
        pass(&gui, &mut search, false, Vec::new());
        pass(&gui, &mut search, false, Vec::new());
        assert!(!gui.typing());
    }
}
