//! The overlay's egui side: one [`Gui`] per window, fed the pointer events
//! routed to the overlay and run each time the overlay is drawn.
//!
//! egui hands out texture changes as deltas, but a renderer can be rebuilt
//! (after the app's device is lost, the new swap chain gets a new one), so
//! the Gui keeps a CPU copy of every texture and the renderer uploads from
//! that whenever its copy is out of date.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::epaint::{ClippedPrimitive, ImageData, TextureId};
use egui::{Color32, Context, CursorIcon, Event, Pos2, RawInput, Rect, Vec2, ViewportId};
use ferrocord_core::link::Change;

use crate::config::{self, Switches};
use crate::dock::Dock;
use crate::history::{self, Filter, History};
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
        }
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

    /// The cursor egui asked for in its last run.
    pub fn cursor(&self) -> CursorIcon {
        self.cursor
    }

    pub fn textures(&self) -> &HashMap<TextureId, Texture> {
        &self.textures
    }

    /// Runs egui over the queued events for a client area of `size` pixels,
    /// with the docked buttons that fit.
    pub fn run(&mut self, size: (u32, u32), pixels_per_point: f32, docks: &[Docked]) -> Frame {
        self.pixels_per_point = pixels_per_point;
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
        let mut output = self.ctx.run_pass(input, |ctx| {
            dock_buttons(ctx, docks);
            panel(ctx);
        });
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

/// The panel's pages.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Plugins,
    Messages,
    Theme,
}

thread_local! {
    /// The plugin switches, shared by every window's panel; the inner `None`
    /// if the config folder couldn't be found.
    static SWITCHES: RefCell<Option<Option<Switches>>> = const { RefCell::new(None) };
    static TAB: Cell<Tab> = const { Cell::new(Tab::Plugins) };
    static FILTER: RefCell<Filter> = RefCell::new(Filter::default());
    /// The panel asked for the colours of the app's frame.
    static SAMPLE_REQUESTED: Cell<bool> = const { Cell::new(false) };
    /// The colours found, most common first, with the share of the frame
    /// each covers.
    static SAMPLES: RefCell<Vec<(Rgb, f32)>> = const { RefCell::new(Vec::new()) };
    /// Whether the panel is open. Closing it leaves the docked buttons.
    static PANEL_OPEN: Cell<bool> = const { Cell::new(true) };
    /// Where to put the panel on its next run: a docked button just opened
    /// it, and it goes next to that.
    static PANEL_AT: Cell<Option<Pos2>> = const { Cell::new(None) };
}

/// Opens the panel where it was.
pub fn open_panel() {
    PANEL_OPEN.set(true);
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

/// The panel: turn the proxy's plugins on and off, and browse deleted and
/// edited messages.
fn panel(ctx: &Context) {
    let mut open = PANEL_OPEN.get();
    if !open {
        return;
    }
    let mut window = egui::Window::new("Ferrocord")
        .open(&mut open)
        .default_pos([16.0, 16.0])
        .default_width(PANEL_WIDTH)
        .resizable(false)
        .collapsible(true);
    if let Some(pos) = PANEL_AT.take() {
        window = window.current_pos(pos);
    }
    window.show(ctx, |ui| {
        let mut tab = TAB.get();
        ui.horizontal(|ui| {
            ui.selectable_value(&mut tab, Tab::Plugins, "Plugins");
            ui.selectable_value(&mut tab, Tab::Messages, "Deleted & edited");
            ui.selectable_value(&mut tab, Tab::Theme, "Theme");
        });
        TAB.set(tab);
        ui.separator();
        if tab == Tab::Theme {
            theme_editor(ui);
            return;
        }
        SWITCHES.with_borrow_mut(|switches| {
            let mut switches = switches
                .get_or_insert_with(|| config::default_path().map(Switches::load))
                .as_mut();
            if let Some(switches) = &mut switches {
                switches.refresh();
            }
            match (tab, switches) {
                (Tab::Plugins, Some(switches)) => plugin_list(ui, switches),
                (Tab::Plugins, None) => {
                    ui.label("Couldn't find Ferrocord's config folder.");
                }
                (Tab::Messages, switches) => messages(ui, switches.as_deref()),
                (Tab::Theme, _) => {} // Shown above.
            }
        });
    });
    PANEL_OPEN.set(open);
}

/// The panel's width, in points.
const PANEL_WIDTH: f32 = 320.0;

/// Discord's colours for icons, idle and hovered.
const ICON: Color32 = Color32::from_rgb(0xb5, 0xba, 0xc1);
const ICON_HOVER: Color32 = Color32::from_rgb(0xdb, 0xde, 0xe1);

fn dock_buttons(ctx: &Context, docks: &[Docked]) {
    for docked in docks {
        match docked.dock {
            Dock::Messages => messages_button(ctx, docked.rect),
        }
    }
}

/// The channel header's button for this channel's deleted and edited
/// messages, with how many there are. It opens the panel on that page, just
/// under the button, and closes it again.
fn messages_button(ctx: &Context, rect: Rect) {
    let count =
        crate::link::with(|history, _| history.select(&Filter::Current).count()).unwrap_or(0);
    let showing = PANEL_OPEN.get() && TAB.get() == Tab::Messages;
    egui::Area::new(egui::Id::unique("ferrocord-dock-messages"))
        .fixed_pos(rect.min)
        .order(egui::Order::Foreground)
        .constrain(false)
        .show(ctx, |ui| {
            let (response, painter) = ui.allocate_painter(rect.size(), egui::Sense::click());
            let rect = response.rect;
            let lit = response.hovered() || showing;
            if lit {
                painter.rect_filled(rect, 4.0, Color32::from_white_alpha(16));
            }
            bin_icon(&painter, rect, if lit { ICON_HOVER } else { ICON });
            if count > 0 {
                badge(&painter, rect, count);
            }
            let hover = match count {
                0 => "Nothing deleted or edited in this channel".to_owned(),
                1 => "1 deleted or edited message in this channel".to_owned(),
                n => format!("{n} deleted or edited messages in this channel"),
            };
            if response.on_hover_text(hover).clicked() {
                if showing {
                    PANEL_OPEN.set(false);
                } else {
                    PANEL_OPEN.set(true);
                    TAB.set(Tab::Messages);
                    FILTER.set(Filter::Current);
                    // Under the button, right edges lined up; egui keeps it
                    // on screen.
                    PANEL_AT.set(Some(Pos2::new(
                        rect.right() - PANEL_WIDTH,
                        rect.bottom() + 8.0,
                    )));
                }
            }
        });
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
    let shown = crate::link::with(|history, connected| {
        FILTER.with_borrow_mut(|filter| {
            if !connected {
                ui.colored_label(RED, "Not connected to the Ferrocord proxy.")
                    .on_hover_text("The list fills in once the proxy is running.");
            } else if switches.is_some_and(|s| !s.enabled("MessageLogger")) {
                ui.colored_label(RED, "MessageLogger is off, so nothing new is logged.");
            }
            channel_picker(ui, history, filter);
            ui.add_space(4.0);
            entry_list(ui, history, filter);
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

fn entry_list(ui: &mut egui::Ui, history: &History, filter: &Filter) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let all = *filter == Filter::All;
    let mut any = false;
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .max_height(ui.ctx().content_rect().height() * 0.6)
        .show(ui, |ui| {
            for entry in history.select(filter) {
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
                ui.weak("Nothing deleted or edited here since the proxy started.");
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
    ui.label("Plugins");
    ui.add_space(2.0);
    // Scrolls when the window is too short to show the whole list.
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .max_height(ui.ctx().content_rect().height() * 0.6)
        .show(ui, |ui| {
            for &(name, description) in ferrocord_core::CATALOG {
                let mut on = switches.enabled(name);
                let response = ui.checkbox(&mut on, name).on_hover_text(description);
                if response.changed() {
                    switches.set(name, on);
                }
            }
        });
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
