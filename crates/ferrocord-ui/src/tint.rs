//! Deleted messages kept on screen (ghosts) drawn with red text, and
//! messages with your keywords with gold text.
//!
//! The proxy leaves a ghost's text as it was; markdown has no colour of its
//! own. `anchor` finds where each ghost's text is through UI Automation, and
//! `mirror` keeps a copy of what the app drew. On our layer, over each
//! ghost's text, this pass draws the copy again with the text in red. Each
//! pixel that's part text is replaced whole, opaque, by the same pixel with
//! its text part (per colour channel, for ClearType) turned from the text
//! colour to red, so none of the white shows through; the rest stay clear
//! so the app shows through. Coloured parts (links, mentions, emoji) keep
//! their colour.
//!
//! shortcut: the text and background colours are the dark theme's; a light
//! theme would need its own.
//!
//! UI Automation lags the app a little, so while a ghost scrolls its red
//! trails behind it until the next look (a fifth of a second at most).

use windows::Win32::Foundation::{HANDLE, HWND, POINT, RECT};
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::IDXGIKeyedMutex;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::core::{Interface, Result, s};

use crate::dock::{Rect, Tone};
use crate::log::log;
use crate::mirror::{self, Shared};
use crate::render::{blob, compile, context_state};

/// At most this many rectangles are drawn red at once.
const MAX_RECTS: usize = 64;
/// How long a repaint waits for the app to finish copying into the mirror.
const OVERLAY_WAIT_MS: u32 = 4;

/// The colour each [`Tone`] turns text: Discord's own red for danger, and
/// the gold it marks mentions of you with.
fn color(tone: Tone) -> [f32; 3] {
    let [r, g, b] = match tone {
        Tone::Deleted => [0xf2, 0x3f, 0x43],
        Tone::Keyword => [0xf0, 0xb2, 0x32],
    };
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0]
}

const SHADER: &str = r"
cbuffer Rects : register(b0) {
    uint count;
    int4 rects[MAX_RECTS];
    float4 colors[MAX_RECTS];
};
Texture2D frame : register(t0);

float4 vs(uint id : SV_VertexID) : SV_POSITION {
    // One triangle covering the whole target.
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float3 unpremultiply(float4 c) {
    return c.a > 0.0 ? saturate(c.rgb / c.a) : float3(0.0, 0.0, 0.0);
}

float4 ps(float4 pos : SV_POSITION) : SV_TARGET {
    int2 p = int2(pos.xy);
    // The first rectangle holding the pixel gives its colour.
    float3 red = float3(0.0, 0.0, 0.0);
    bool inside = false;
    [loop] for (uint i = 0; i < count; i++) {
        int4 r = rects[i];
        if (p.x >= r.x && p.y >= r.y && p.x < r.z && p.y < r.w) {
            red = colors[i].rgb;
            inside = true;
            break;
        }
    }
    // The target starts clear, so a discarded pixel shows the app.
    if (!inside) discard;
    float4 c = frame.Load(int3(p, 0));
    if (c.a <= 0.0) discard;
    float3 rgb = saturate(c.rgb / c.a);
    // How much of each channel is text: its edges blend text into the
    // background, and ClearType blends each channel by its own amount.
    float3 cover = saturate((rgb - BACKGROUND) / (TEXT - BACKGROUND));
    if (max(cover.r, max(cover.g, cover.b)) <= 0.0) discard;
    // Coloured things (links, mentions, emoji) keep their colour. ClearType
    // colours the edges of grey text too, one side bluish and the other
    // orange, but those even out over the pixels beside them, so colour is
    // judged over three pixels in a row.
    float3 around = (unpremultiply(frame.Load(int3(p - int2(1, 0), 0)))
        + rgb
        + unpremultiply(frame.Load(int3(p + int2(1, 0), 0)))) / 3.0;
    float chroma = max(around.r, max(around.g, around.b))
        - min(around.r, min(around.g, around.b));
    cover *= saturate(1.0 - (chroma - 0.25) * 4.0);
    // The same pixel with its text part turned from the text colour to red,
    // opaque: it replaces the app's pixel, so none of the white shows.
    return float4(saturate(rgb + (red - TEXT) * cover), 1.0);
}
";

/// Discord's dark theme: message text and the chat's background. Darker
/// backgrounds (a hovered message, code blocks) count as background too.
const TEXT: [u8; 3] = [0xdb, 0xde, 0xe1];
const BACKGROUND: [u8; 3] = [0x31, 0x33, 0x38];

fn source() -> String {
    let float3 = |c: [u8; 3]| {
        format!(
            "float3({:.4}, {:.4}, {:.4})",
            c[0] as f32 / 255.0,
            c[1] as f32 / 255.0,
            c[2] as f32 / 255.0
        )
    };
    format!(
        "#define MAX_RECTS {MAX_RECTS}\n#define TEXT {}\n#define BACKGROUND {}\n{SHADER}",
        float3(TEXT),
        float3(BACKGROUND)
    )
}

/// The copy of the app's drawing, opened on our device.
struct Opened {
    shared: Shared,
    view: ID3D11ShaderResourceView,
    mutex: IDXGIKeyedMutex,
}

/// The pass, for our layer's device.
pub struct Tint {
    state: ID3DDeviceContextState,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    constants: ID3D11Buffer,
    opened: Option<Opened>,
}

impl Tint {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let source = source();
        // SAFETY: plain COM calls creating objects on our live device; every
        // descriptor outlives the call it's passed to.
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
                    ByteWidth: ((1 + 2 * MAX_RECTS) * 16) as u32,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut constants),
            )?;
            Ok(Tint {
                state,
                vertex_shader: vertex_shader.expect("no vertex shader"),
                pixel_shader: pixel_shader.expect("no pixel shader"),
                constants: constants.expect("no constant buffer"),
                opened: None,
            })
        }
    }

    /// Draws the window's ghosts with red text into `target`, our layer's
    /// `size`-pixel back buffer, cleared just before. Nothing if there are
    /// none on screen or the app's drawing isn't available.
    pub fn draw(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext1,
        target: &ID3D11RenderTargetView,
        size: (u32, u32),
        hwnd: isize,
    ) {
        let rects = client_rects(hwnd);
        if rects.is_empty() {
            return;
        }
        let Some(shared) = mirror::shared() else {
            return;
        };
        if self.opened.as_ref().is_none_or(|o| o.shared != shared) {
            self.opened = match open(device, shared) {
                Ok(opened) => Some(opened),
                Err(e) => {
                    log!("couldn't open the copy of the app's drawing, so no red text: {e}");
                    None
                }
            };
        }
        let Some(opened) = &self.opened else {
            return;
        };
        // The count, then the rectangles, then their colours, each in
        // 16-byte registers as HLSL packs the buffer.
        let mut constants = vec![[0i32; 4]; 1 + 2 * MAX_RECTS];
        constants[0][0] = rects.len().min(MAX_RECTS) as i32;
        let (places, colors) = constants[1..].split_at_mut(MAX_RECTS);
        for ((place, color_slot), (r, tone)) in places.iter_mut().zip(colors).zip(&rects) {
            *place = [r.left, r.top, r.right, r.bottom];
            let [red, green, blue] = color(*tone);
            *color_slot = [
                red.to_bits() as i32,
                green.to_bits() as i32,
                blue.to_bits() as i32,
                0,
            ];
        }
        // SAFETY: as in `recolor::Recolor::apply`: our state object gives a
        // default pipeline and swapping the previous one back restores it.
        // Every object belongs to our device, and the buffer was made exactly
        // the size of `constants`. The mirror is used only while its key is
        // held.
        unsafe {
            if !mirror::acquire(&opened.mutex, OVERLAY_WAIT_MS) {
                return;
            }
            context.UpdateSubresource(
                &self.constants,
                0,
                None,
                constants.as_ptr() as *const std::ffi::c_void,
                0,
                0,
            );
            let mut previous = None;
            context.SwapDeviceContextState(&self.state, Some(&mut previous));
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex_shader, None);
            context.PSSetShader(&self.pixel_shader, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(opened.view.clone())]));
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
            // Let go of the mirror in the pipeline we used it in.
            context.PSSetShaderResources(0, Some(&[None]));
            // And of the back buffer, so it can be resized.
            context.OMSetRenderTargets(None, None);
            if let Some(previous) = previous {
                context.SwapDeviceContextState(&previous, None);
            }
            let _ = opened.mutex.ReleaseSync(0);
        }
    }
}

fn open(device: &ID3D11Device, shared: Shared) -> Result<Opened> {
    // SAFETY: plain COM calls on our live device; the handle is the app's
    // shared copy, which stays alive while the app holds it.
    unsafe {
        let mut texture: Option<ID3D11Texture2D> = None;
        device.OpenSharedResource(HANDLE(shared.handle as _), &mut texture)?;
        let texture = texture.expect("OpenSharedResource succeeded without a texture");
        let mutex: IDXGIKeyedMutex = texture.cast()?;
        let mut view = None;
        device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
        Ok(Opened {
            shared,
            view: view.expect("CreateShaderResourceView succeeded without a view"),
            mutex,
        })
    }
}

/// Where the window's client area starts on screen.
fn origin(hwnd: isize) -> Option<POINT> {
    let mut origin = POINT::default();
    // SAFETY: a plain call with a valid in/out pointer; a stale handle fails.
    unsafe { ClientToScreen(HWND(hwnd as _), &mut origin) }
        .as_bool()
        .then_some(origin)
}

/// The parts of the window's messages to recolour, in client pixels.
fn client_rects(hwnd: isize) -> Vec<(Rect, Tone)> {
    let tinted = crate::anchor::tinted(hwnd);
    let Some(origin) = origin(hwnd).filter(|_| !tinted.is_empty()) else {
        return Vec::new();
    };
    // What a menu or popup covers isn't the message any more.
    let covers = crate::anchor::open_menus(hwnd);
    tinted
        .iter()
        .filter(|(r, _)| !crate::anchor::covered(&covers, r))
        .map(|(r, tone)| (r.offset(-origin.x, -origin.y), *tone))
        .collect()
}

/// Called after the app drew `drawn` (client pixels): if it drew over a
/// recoloured message, the overlay draws it again from the new pixels.
pub fn app_drew(drawn: RECT) {
    if !crate::anchor::any_tinted() {
        return;
    }
    let drawn = Rect {
        left: drawn.left,
        top: drawn.top,
        right: drawn.right,
        bottom: drawn.bottom,
    };
    for hwnd in crate::window::handles() {
        if client_rects(hwnd).iter().any(|(r, _)| r.overlaps(&drawn)) {
            crate::window::post_repaint(hwnd);
        }
    }
}

#[cfg(test)]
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
