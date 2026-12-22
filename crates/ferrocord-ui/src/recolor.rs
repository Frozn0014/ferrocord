//! Themes on screen: the live theme, kept in step with `config.toml`, and
//! the full-window pass that recolours each of the app's frames with it
//! before the overlay draws on top (see `theme` for the mapping itself).
//!
//! The pass reads the copy of the app's frame the overlay already keeps
//! (`overlay::Buffers::saved`) and writes every pixel of the back buffer, so
//! a redraw of the overlay alone recolours the same untouched frame again.
//! GPUI only presents when its UI changes, so the pass runs rarely.
//!
//! A thread of its own watches the file, every half second: it reloads the
//! theme when someone else changed it, and writes the panel's edits back,
//! so dragging a colour picker doesn't rewrite the file every frame.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

#[cfg(windows)]
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::*;
#[cfg(windows)]
use windows::core::{Result, s};

use crate::config;
use crate::log::log;
#[cfg(windows)]
use crate::render::{blob, compile, context_state};
use crate::theme::Theme;
#[cfg(windows)]
use crate::theme::{EPSILON, LINE_SIZE, MAX_LINES, TUBE};

/// How often the watcher looks at the file and saves edits.
const WATCH: Duration = Duration::from_millis(500);

struct Store {
    /// `None` if the config folder couldn't be found.
    path: Option<PathBuf>,
    theme: Theme,
    /// What's wrong with the theme in the file, or why it couldn't be read
    /// or written.
    problem: Option<String>,
    /// The file's modification time as last read or written by us.
    modified: Option<SystemTime>,
    /// Bumped on every change, so each swap chain knows to upload it again.
    generation: u64,
    /// Changed in the panel and not saved yet.
    dirty: bool,
    /// The theme packed for the shader, made when first needed.
    packed: Option<Arc<Vec<[f32; 4]>>>,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

fn with_store<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    let mut store = STORE.lock().unwrap_or_else(|e| e.into_inner());
    f(store.get_or_insert_with(|| {
        let path = config::default_path();
        let mut store = Store {
            path,
            theme: Theme::default(),
            problem: None,
            modified: None,
            generation: 0,
            dirty: false,
            packed: None,
        };
        store.reload();
        store
    }))
}

impl Store {
    fn reload(&mut self) {
        let Some(path) = &self.path else {
            self.problem = Some("Couldn't find Ferrocord's config folder.".to_owned());
            return;
        };
        self.modified = config::modified(path);
        match config::read(path) {
            Ok(doc) => {
                let (theme, problem) = Theme::from_config(&doc);
                self.problem = problem;
                if theme != self.theme {
                    self.theme = theme;
                    self.changed();
                }
            }
            Err(e) => self.problem = Some(e),
        }
    }

    fn save(&mut self) {
        let Some(path) = &self.path else { return };
        match config::update(path, |doc| self.theme.write_config(doc)) {
            Ok(()) => self.problem = None,
            Err(e) => self.problem = Some(e),
        }
        self.modified = config::modified(path);
        self.dirty = false;
    }

    fn changed(&mut self) {
        self.generation += 1;
        self.packed = None;
    }
}

/// The theme as it stands, what's wrong with it if anything, and the file it
/// lives in, for the panel.
pub fn snapshot() -> (Theme, Option<String>, Option<PathBuf>) {
    with_store(|s| (s.theme.clone(), s.problem.clone(), s.path.clone()))
}

/// Replaces the theme with the panel's edit. It shows at once and reaches
/// the file within half a second.
pub fn set(theme: Theme) {
    let changed = with_store(|s| {
        if s.theme == theme {
            return false;
        }
        s.theme = theme;
        s.dirty = true;
        s.changed();
        true
    });
    if changed {
        crate::window::repaint_all();
    }
}

/// The theme to draw with, as a generation and the shader's constants, or
/// `None` when frames are shown as they are.
pub fn current() -> Option<(u64, Arc<Vec<[f32; 4]>>)> {
    with_store(|s| {
        if !s.theme.active() {
            return None;
        }
        let packed = s
            .packed
            .get_or_insert_with(|| Arc::new(crate::theme::pack(&s.theme)))
            .clone();
        Some((s.generation, packed))
    })
}

/// Starts the watcher thread, once.
pub fn start() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if !STARTED.swap(true, Ordering::Relaxed) {
        std::thread::spawn(watch);
    }
}

fn watch() {
    loop {
        let result = std::panic::catch_unwind(|| {
            with_store(|s| {
                if s.dirty {
                    s.save();
                    return false;
                }
                let modified = s.path.as_deref().and_then(config::modified);
                if modified == s.modified {
                    return false;
                }
                let before = s.generation;
                s.reload();
                s.generation != before
            })
        });
        match result {
            Ok(true) => {
                log!("theme reloaded from the config file");
                crate::window::repaint_all();
            }
            Ok(false) => {}
            Err(_) => {
                log!("theme watcher panicked; stopping it");
                return;
            }
        }
        std::thread::sleep(WATCH);
    }
}

/// `theme::Field::map`, step for step; a change to one needs the same change
/// to the other. The theme's tests check the Rust side against a copy of this
/// loop reading the packed buffer. Linux has the same shader in
/// `linux/shaders.wgsl`.
#[cfg(windows)]
const SHADER: &str = r"
cbuffer Theme : register(b0) {
    uint count;
    float reach2;
    float premultiplied;
    float unused;
    float4 lines[MAX_LINES * LINE_SIZE];
};
Texture2D frame : register(t0);

float4 vs(uint id : SV_VertexID) : SV_POSITION {
    // One triangle covering the whole target.
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float3 recolor(float3 c) {
    float3 total = 0.0;
    float weights = 0.0;
    float nearest2 = 1e30;
    [loop] for (uint i = 0; i < count; i++) {
        uint at = i * LINE_SIZE;
        float4 start = lines[at];
        float3 along = lines[at + 1].xyz;
        float t = saturate(dot(c - start.xyz, along) * start.w);
        float3 off_line = c - (start.xyz + along * t);
        float3 off_box = c - clamp(c, start.xyz + min(along, 0.0), start.xyz + max(along, 0.0));
        float d2 = max(dot(off_box, off_box), TUBE * TUBE * dot(off_line, off_line));
        nearest2 = min(nearest2, d2);
        if (d2 < reach2) {
            float w = 1.0 / ((d2 + EPSILON) * (d2 + EPSILON));
            float3 own = saturate((c - start.xyz) * lines[at + 4].xyz);
            float3 blend = t + (own - t) * lines[at + 5].xyz;
            total += (lines[at + 2].xyz + lines[at + 3].xyz * blend) * w;
            weights += w;
        }
    }
    if (nearest2 >= reach2 || weights == 0.0) {
        return c;
    }
    float fade = 1.0 - nearest2 / reach2;
    fade *= fade;
    return saturate(c + total * (fade / weights));
}

float4 ps(float4 pos : SV_POSITION) : SV_TARGET {
    float4 pixel = frame.Load(int3(pos.xy, 0));
    // Composition swap chains hold premultiplied colour; others ignore alpha.
    float alpha = premultiplied > 0.5 ? pixel.a : 1.0;
    if (alpha <= 0.0) {
        return pixel;
    }
    return float4(recolor(saturate(pixel.rgb / alpha)) * alpha, pixel.a);
}
";

/// The recolour pass for one swap chain's device.
#[cfg(windows)]
pub struct Recolor {
    state: ID3DDeviceContextState,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    constants: ID3D11Buffer,
    /// What `constants` holds: the theme's generation and the alpha mode.
    uploaded: Option<(u64, bool)>,
}

/// The shader with the theme's constants filled in.
#[cfg(windows)]
fn source() -> String {
    format!(
        "#define MAX_LINES {MAX_LINES}\n#define LINE_SIZE {LINE_SIZE}\n\
         #define EPSILON {EPSILON:e}\n#define TUBE {TUBE:e}\n{SHADER}"
    )
}

#[cfg(windows)]
impl Recolor {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let source = source();
        // SAFETY: plain COM calls creating objects on the app's live device;
        // every descriptor outlives the call it's passed to.
        unsafe {
            let state = context_state(device)?;
            let vs_code = compile(&source, s!("vs"), s!("vs_4_0"))?;
            let ps_code = compile(&source, s!("ps"), s!("ps_4_0"))?;
            let mut vertex_shader = None;
            device.CreateVertexShader(blob(&vs_code), None, Some(&mut vertex_shader))?;
            let mut pixel_shader = None;
            device.CreatePixelShader(blob(&ps_code), None, Some(&mut pixel_shader))?;
            let mut constants = None;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: ((1 + MAX_LINES * LINE_SIZE) * 16) as u32,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut constants),
            )?;
            Ok(Recolor {
                state,
                vertex_shader: vertex_shader.expect("no vertex shader"),
                pixel_shader: pixel_shader.expect("no pixel shader"),
                constants: constants.expect("no constant buffer"),
                uploaded: None,
            })
        }
    }

    /// Recolours `source`, the app's untouched frame, into `target`, a view
    /// of the `size`-pixel back buffer, replacing every pixel.
    pub fn apply(
        &mut self,
        context: &ID3D11DeviceContext1,
        source: &ID3D11ShaderResourceView,
        target: &ID3D11RenderTargetView,
        size: (u32, u32),
        (generation, packed): &(u64, Arc<Vec<[f32; 4]>>),
        premultiplied: bool,
    ) {
        if self.uploaded != Some((*generation, premultiplied)) {
            let mut constants = packed.as_ref().clone();
            constants[0][2] = if premultiplied { 1.0 } else { 0.0 };
            // SAFETY: the buffer was made exactly this size (`pack` always
            // fills `1 + MAX_LINES * LINE_SIZE` entries).
            unsafe {
                context.UpdateSubresource(
                    &self.constants,
                    0,
                    None,
                    constants.as_ptr() as *const std::ffi::c_void,
                    0,
                    0,
                );
            }
            self.uploaded = Some((*generation, premultiplied));
        }
        let mut previous = None;
        // SAFETY: as in `render::Renderer::render`: our state object gives a
        // default pipeline and swapping the previous one back restores the
        // app's. Every object belongs to this device.
        unsafe {
            context.SwapDeviceContextState(&self.state, Some(&mut previous));
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex_shader, None);
            context.PSSetShader(&self.pixel_shader, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(source.clone())]));
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: size.0 as f32,
                Height: size.1 as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            context.Draw(3, 0);
            // Let go of the back buffer and the frame copy, so our state
            // object doesn't hold them across `ResizeBuffers`.
            context.OMSetRenderTargets(None, None);
            context.PSSetShaderResources(0, Some(&[None]));
            if let Some(previous) = previous {
                context.SwapDeviceContextState(&previous, None);
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// D3DCompile needs no device, so the shader is checked here rather than
    /// first failing inside the app.
    #[test]
    fn shader_compiles() {
        for (entry, target) in [(s!("vs"), s!("vs_4_0")), (s!("ps"), s!("ps_4_0"))] {
            compile(&source(), entry, target).unwrap();
        }
    }
}
