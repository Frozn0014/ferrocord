//! The overlay's egui side: one [`Gui`] per window, fed the pointer events
//! routed to the overlay and run each time the overlay is drawn.
//!
//! egui hands out texture changes as deltas, but a renderer can be rebuilt
//! (after the app's device is lost, the new swap chain gets a new one), so
//! the Gui keeps a CPU copy of every texture and the renderer uploads from
//! that whenever its copy is out of date.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use egui::epaint::{ClippedPrimitive, ImageData, TextureId};
use egui::{Color32, Context, CursorIcon, Event, Pos2, RawInput, Rect, Vec2, ViewportId};

use crate::config::{self, Switches};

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

    /// Runs egui over the queued events for a client area of `size` pixels.
    pub fn run(&mut self, size: (u32, u32), pixels_per_point: f32) -> Frame {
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
        let mut output = self.ctx.run_pass(input, panel);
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

thread_local! {
    /// The plugin switches, shared by every window's panel; the inner `None`
    /// if the config folder couldn't be found.
    static SWITCHES: RefCell<Option<Option<Switches>>> = const { RefCell::new(None) };
}

/// The first panel: turn the proxy's plugins on and off.
fn panel(ctx: &Context) {
    egui::Window::new("Ferrocord")
        .default_pos([16.0, 16.0])
        .default_width(300.0)
        .resizable(false)
        .collapsible(true)
        .show(ctx, |ui| {
            SWITCHES.with_borrow_mut(|switches| {
                let Some(switches) = switches
                    .get_or_insert_with(|| config::default_path().map(Switches::load))
                    .as_mut()
                else {
                    ui.label("Couldn't find Ferrocord's config folder.");
                    return;
                };
                switches.refresh();
                plugin_list(ui, switches);
            });
        });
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
        ui.colored_label(Color32::from_rgb(0xf2, 0x3f, 0x43), error);
    }
    ui.small(switches.path().display().to_string())
        .on_hover_text("Ferrocord's config file");
}
