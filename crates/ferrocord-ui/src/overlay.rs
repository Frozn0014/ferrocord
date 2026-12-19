//! What gets drawn. Phase 1: one solid rectangle in the top-left corner,
//! cleared straight into the back buffer with `ClearView`, which needs no
//! shaders and leaves the app's pipeline state alone.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::c_void;
use std::sync::Mutex;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext1, ID3D11RenderTargetView,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain;
use windows::core::{Interface, Result};

use crate::log::log;

/// The box's colour: Ferrocord orange, opaque. The swap chain is
/// premultiplied-alpha, so a translucent colour would need its RGB scaled by
/// its alpha.
const COLOR: [f32; 4] = [0.91, 0.35, 0.05, 1.0];
const BOX: RECT = RECT {
    left: 16,
    top: 16,
    right: 256,
    bottom: 56,
};

/// What we keep per swap chain, keyed by its pointer.
struct Target {
    view: ID3D11RenderTargetView,
    context: ID3D11DeviceContext1,
    width: u32,
    height: u32,
}

/// Holds COM objects that are only touched from the app's render thread, but
/// a `static` needs `Send`.
struct Targets(HashMap<usize, Target>);
// SAFETY: GPUI presents and resizes each window's swap chain on its UI
// thread; the mutex serialises access anyway.
unsafe impl Send for Targets {}

static TARGETS: Mutex<Option<Targets>> = Mutex::new(None);

/// Called by the `Present` hook with the swap chain about to present.
pub fn before_present(swap_chain: *mut c_void) {
    let Ok(mut targets) = TARGETS.lock() else {
        return;
    };
    let targets = &mut targets.get_or_insert_with(|| Targets(HashMap::new())).0;
    let key = swap_chain as usize;
    let target = match targets.entry(key) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => match create_target(swap_chain) {
            Ok(target) => {
                log!(
                    "drawing on swap chain {key:#x} ({}x{})",
                    target.width,
                    target.height
                );
                entry.insert(target)
            }
            Err(e) => {
                log!("couldn't set up swap chain {key:#x}: {e}");
                return;
            }
        },
    };
    let rect = RECT {
        right: BOX.right.min(target.width as i32),
        bottom: BOX.bottom.min(target.height as i32),
        ..BOX
    };
    // SAFETY: the view belongs to this swap chain's current back buffer
    // (flip-model buffer 0), and the context is its device's.
    unsafe {
        target
            .context
            .ClearView(&target.view, &COLOR, Some(&[rect]));
    }
}

/// Called by the `ResizeBuffers` hook: drops our view of the old buffers.
pub fn before_resize(swap_chain: *mut c_void) {
    if let Ok(mut targets) = TARGETS.lock()
        && let Some(targets) = targets.as_mut()
    {
        targets.0.remove(&(swap_chain as usize));
    }
}

fn create_target(swap_chain: *mut c_void) -> Result<Target> {
    // SAFETY: the hook was handed a live swap chain, which stays alive for
    // this call.
    let swap_chain = unsafe { IDXGISwapChain::from_raw_borrowed(&swap_chain) }
        .expect("Present was called with a null swap chain");
    // SAFETY: plain COM calls on the app's live objects.
    unsafe {
        let device: ID3D11Device = swap_chain.GetDevice()?;
        let context: ID3D11DeviceContext1 = device.GetImmediateContext()?.cast()?;
        let buffer: ID3D11Texture2D = swap_chain.GetBuffer(0)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        buffer.GetDesc(&mut desc);
        let mut view = None;
        device.CreateRenderTargetView(&buffer, None, Some(&mut view))?;
        Ok(Target {
            view: view.expect("CreateRenderTargetView succeeded without a view"),
            context,
            width: desc.Width,
            height: desc.Height,
        })
    }
}
