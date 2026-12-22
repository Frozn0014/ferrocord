//! The member list drawn again lower down, to make room above it for the
//! member counts (see `dock::Shift`).
//!
//! Phoenix has no layout we can change, but `mirror` keeps a copy of what
//! it draws. On our layer, over the member list, this pass draws the copy
//! of the list moved down, and fills the gap it opens at the top with the
//! list's own background, read from the copy just inside its left edge
//! (where rows never reach). The overlay draws the counts in the gap, and
//! `input` moves pointer input over the list up again before the app sees
//! it, so a click lands on the member drawn under it. The list's bottom
//! rows are pushed out of view; scrolling brings them up.
//!
//! The app draws its menus where they fall, so each menu open over the list
//! (`anchor::open_menus`) is left out of the move, and keeps its input; the
//! band under it, whose rows the menu hides, gets the background. The
//! list isn't moved while the overlay is hidden, the counts aren't known,
//! or the copy can't be read.

use std::collections::HashMap;
use std::sync::Mutex;

#[cfg(windows)]
use windows::Win32::Foundation::{HANDLE, RECT};
#[cfg(windows)]
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::*;
#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::IDXGIKeyedMutex;
#[cfg(windows)]
use windows::core::{Interface, Result, s};

use crate::dock::Shift;
#[cfg(windows)]
use crate::dock::{MAX_HOLES, Rect};
use crate::log::log;
#[cfg(windows)]
use crate::mirror::{self, Shared};
#[cfg(windows)]
use crate::render::{blob, compile, context_state};

/// How long a repaint waits for the app to finish copying into the mirror.
/// Longer than `tint`'s: without this pass the list would jump back up.
#[cfg(windows)]
const OVERLAY_WAIT_MS: u32 = 16;
/// How far inside the list's left edge and top its background is read.
pub const BACKGROUND_INSET: i32 = 2;

#[cfg(windows)]
const SHADER: &str = r"
cbuffer Shift : register(b0) {
    int4 area;
    int by;
    int inset;
    int2 unused;
    // Menus over the list, left as the app drew them; unused ones empty.
    int4 holes[4];
};
Texture2D frame : register(t0);

float4 vs(uint id : SV_VertexID) : SV_POSITION {
    // One triangle covering the whole target.
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float4 ps(float4 pos : SV_POSITION) : SV_TARGET {
    int2 p = int2(pos.xy);
    // The target starts clear, so a discarded pixel shows the app.
    if (p.x < area.x || p.y < area.y || p.x >= area.z || p.y >= area.w) discard;
    int2 from = int2(p.x, p.y - by);
    bool from_menu = false;
    for (int i = 0; i < 4; i++) {
        int4 h = holes[i];
        if (p.x >= h.x && p.y >= h.y && p.x < h.z && p.y < h.w) discard;
        from_menu = from_menu || (from.x >= h.x && from.y >= h.y && from.x < h.z && from.y < h.w);
    }
    // The copy is premultiplied, like the target, so it's drawn as it is.
    // The gap, and the band under a menu whose list rows the menu hid, get
    // the list's background rather than the menu again.
    if (p.y < area.y + by || from_menu) return frame.Load(int3(area.x + inset, area.y + inset, 0));
    return frame.Load(int3(from, 0));
}
";

/// The parts moved in each window now, for `input`.
static SHIFTED: Mutex<Option<HashMap<isize, Shift>>> = Mutex::new(None);

/// What's moved in the window now, if anything.
pub fn current(hwnd: isize) -> Option<Shift> {
    SHIFTED.lock().ok()?.as_ref()?.get(&hwnd).copied()
}

/// Says what was drawn moved in the window, if anything.
pub fn set(hwnd: isize, shift: Option<Shift>) {
    let Ok(mut shifted) = SHIFTED.lock() else {
        return;
    };
    let map = shifted.get_or_insert_with(HashMap::new);
    let old = match shift {
        Some(shift) => map.insert(hwnd, shift),
        None => map.remove(&hwnd),
    };
    // Logged when it starts or stops, not as the list resizes.
    if old.is_some() != shift.is_some() {
        match shift {
            Some(s) => log!(
                "member list in window {hwnd:#x} moved down {} pixels for the counts",
                s.by
            ),
            None => log!("member list in window {hwnd:#x} back in place"),
        }
    }
}

/// Called after the app drew `drawn` (client pixels): if that's in a moved
/// part, the overlay draws the part again from the new pixels.
#[cfg(windows)]
pub fn app_drew(drawn: RECT) {
    let drawn = Rect {
        left: drawn.left,
        top: drawn.top,
        right: drawn.right,
        bottom: drawn.bottom,
    };
    let hit: Vec<isize> = SHIFTED
        .lock()
        .ok()
        .and_then(|s| {
            s.as_ref().map(|m| {
                m.iter()
                    .filter(|(_, s)| s.area.overlaps(&drawn))
                    .map(|(&h, _)| h)
                    .collect()
            })
        })
        .unwrap_or_default();
    for hwnd in hit {
        crate::window::post_repaint(hwnd);
    }
}

/// The copy of the app's drawing, opened on our device.
#[cfg(windows)]
struct Opened {
    shared: Shared,
    view: ID3D11ShaderResourceView,
    mutex: IDXGIKeyedMutex,
}

/// The pass, for our layer's device.
#[cfg(windows)]
pub struct ShiftPass {
    state: ID3DDeviceContextState,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    constants: ID3D11Buffer,
    opened: Option<Opened>,
}

#[cfg(windows)]
impl ShiftPass {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        // SAFETY: plain COM calls creating objects on our live device; every
        // descriptor outlives the call it's passed to.
        unsafe {
            let state = context_state(device)?;
            let vs_code = compile(SHADER, s!("vs"), s!("vs_4_0"))?;
            let ps_code = compile(SHADER, s!("ps"), s!("ps_4_0"))?;
            let mut vertex_shader = None;
            device.CreateVertexShader(blob(&vs_code), None, Some(&mut vertex_shader))?;
            let mut pixel_shader = None;
            device.CreatePixelShader(blob(&ps_code), None, Some(&mut pixel_shader))?;
            let mut constants = None;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 32 + 16 * MAX_HOLES as u32,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut constants),
            )?;
            Ok(ShiftPass {
                state,
                vertex_shader: vertex_shader.expect("no vertex shader"),
                pixel_shader: pixel_shader.expect("no pixel shader"),
                constants: constants.expect("no constant buffer"),
                opened: None,
            })
        }
    }

    /// Draws `shift` into `target`, our layer's `size`-pixel back buffer,
    /// cleared just before. Returns whether it did; not when the app's
    /// drawing isn't available.
    pub fn draw(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext1,
        target: &ID3D11RenderTargetView,
        size: (u32, u32),
        shift: Shift,
    ) -> bool {
        let Some(shared) = mirror::shared() else {
            return false;
        };
        if self.opened.as_ref().is_none_or(|o| o.shared != shared) {
            self.opened = match open(device, shared) {
                Ok(opened) => Some(opened),
                Err(e) => {
                    log!(
                        "couldn't open the copy of the app's drawing, so the member list stays: {e}"
                    );
                    None
                }
            };
        }
        let Some(opened) = &self.opened else {
            return false;
        };
        let a = shift.area;
        let mut constants = vec![
            a.left,
            a.top,
            a.right,
            a.bottom,
            shift.by,
            BACKGROUND_INSET,
            0,
            0,
        ];
        for h in shift.holes {
            constants.extend([h.left, h.top, h.right, h.bottom]);
        }
        // SAFETY: as in `tint::Tint::draw`: our state object gives a default
        // pipeline and swapping the previous one back restores it. Every
        // object belongs to our device, and the buffer was made exactly the
        // size of `constants`. The mirror is used only while its key is held.
        unsafe {
            if !mirror::acquire(&opened.mutex, OVERLAY_WAIT_MS) {
                return false;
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
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);
            if let Some(previous) = previous {
                context.SwapDeviceContextState(&previous, None);
            }
            let _ = opened.mutex.ReleaseSync(0);
        }
        true
    }
}

#[cfg(windows)]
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

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// D3DCompile needs no device, so the shader is checked here rather than
    /// first failing inside the app.
    #[test]
    fn shader_compiles() {
        for (entry, target) in [(s!("vs"), s!("vs_4_0")), (s!("ps"), s!("ps_4_0"))] {
            compile(SHADER, entry, target).unwrap();
        }
    }
}
