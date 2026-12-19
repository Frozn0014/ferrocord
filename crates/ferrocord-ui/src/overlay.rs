//! What gets drawn, and when.
//!
//! The panel is a solid rectangle cleared straight into the back buffer with
//! `ClearView`, which needs no shaders and leaves the app's pipeline state
//! alone. It's lighter while hovered and darker while dragged.
//!
//! GPUI only presents when its own UI changes, so the overlay can't wait for
//! the app's next frame to show a hover or a drag. Before drawing on a frame
//! we copy the app's untouched image aside; to redraw the overlay we copy it
//! back, draw, and present again ourselves. That runs from the window's
//! procedure on the app's UI thread, never in the middle of one of its frames
//! (see `window::on_repaint_message`).

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::c_void;
use std::sync::Mutex;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext1,
    ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain;
use windows::core::{Interface, Result};

use crate::log::log;
use crate::routing::Panel;
use crate::window;

/// The panel's colours: Ferrocord orange, opaque. The swap chain is
/// premultiplied-alpha, so a translucent colour would need its RGB scaled by
/// its alpha.
const COLOR: [f32; 4] = [0.91, 0.35, 0.05, 1.0];
const COLOR_HOVERED: [f32; 4] = [1.0, 0.50, 0.20, 1.0];
const COLOR_DRAGGING: [f32; 4] = [0.70, 0.25, 0.03, 1.0];

/// What we keep per swap chain, keyed by its pointer.
struct Target {
    swap_chain: IDXGISwapChain,
    context: ID3D11DeviceContext1,
    /// Buffer 0, which in the flip model is always the current back buffer.
    buffer: ID3D11Texture2D,
    view: ID3D11RenderTargetView,
    /// The app's last frame, before the overlay was drawn on it.
    saved: ID3D11Texture2D,
    width: u32,
    height: u32,
    /// Said in the log that no window matched this swap chain.
    unmatched_logged: bool,
}

/// Holds COM objects that are only touched from the app's render thread, but
/// a `static` needs `Send`.
struct Targets(HashMap<usize, Target>);
// SAFETY: GPUI presents and resizes each window's swap chain on its UI
// thread; the mutex serialises access anyway.
unsafe impl Send for Targets {}

static TARGETS: Mutex<Option<Targets>> = Mutex::new(None);

fn with_targets<R>(f: impl FnOnce(&mut HashMap<usize, Target>) -> R) -> Option<R> {
    let mut targets = TARGETS.lock().ok()?;
    Some(f(&mut targets
        .get_or_insert_with(|| Targets(HashMap::new()))
        .0))
}

/// Called by the `Present` hook with the swap chain about to present.
pub fn before_present(swap_chain: *mut c_void) {
    let key = swap_chain as usize;
    with_targets(|targets| {
        if let Entry::Vacant(entry) = targets.entry(key) {
            match create_target(swap_chain) {
                Ok(target) => {
                    log!(
                        "new swap chain {key:#x} ({}x{})",
                        target.width,
                        target.height
                    );
                    entry.insert(target);
                }
                Err(e) => {
                    log!("couldn't set up swap chain {key:#x}: {e}");
                    return;
                }
            }
        }
        let (width, height) = (targets[&key].width, targets[&key].height);
        let Some((hwnd, replaced)) = match_window(key, width, height) else {
            let target = targets.get_mut(&key).expect("inserted above");
            if !std::mem::replace(&mut target.unmatched_logged, true) {
                log!("swap chain {key:#x} matches no window; not drawing on it");
            }
            return;
        };
        if let Some(old) = replaced {
            // The window's device was lost and it made a new swap chain.
            targets.remove(&old);
        }
        let target = &targets[&key];
        // SAFETY: both textures belong to this swap chain's device and have
        // the same size and format.
        unsafe { target.context.CopyResource(&target.saved, &target.buffer) };
        if let Some(panel) = window::with(hwnd, |w| *w.router.panel()) {
            draw(target, &panel);
        }
    });
}

/// Finds the window presenting swap chain `key`, whose buffers are `width` by
/// `height`, and records the match. Also returns the swap chain the window
/// had before, if this one replaces it.
fn match_window(key: usize, width: u32, height: u32) -> Option<(isize, Option<usize>)> {
    let windows = window::all();
    if let Some(&hwnd) = windows
        .iter()
        .find(|&&h| window::with(h, |w| w.swap_chain) == Some(Some(key)))
    {
        return Some((hwnd, None));
    }
    let fits = |hwnd: isize| window::client_size(hwnd) == (width as i32, height as i32);
    // GPUI draws from inside the window's procedure, so the window whose
    // procedure is running is the one presenting. Checking the size guards
    // against a new window drawing its first frame from inside another's.
    let found = match window::current().filter(|&h| fits(h) && windows.contains(&h)) {
        Some(hwnd) => hwnd,
        None => {
            window::attach_thread_windows();
            let free: Vec<isize> = window::all()
                .into_iter()
                .filter(|&h| window::with(h, |w| w.swap_chain.is_none()) == Some(true) && fits(h))
                .collect();
            let [hwnd] = free[..] else { return None };
            hwnd
        }
    };
    let old = window::with(found, |w| w.swap_chain.replace(key)).flatten();
    log!("swap chain {key:#x} belongs to window {found:#x}");
    Some((found, old))
}

fn draw(target: &Target, panel: &Panel) {
    if !window::visible() {
        return;
    }
    let color = if panel.dragging() {
        &COLOR_DRAGGING
    } else if panel.hovered {
        &COLOR_HOVERED
    } else {
        &COLOR
    };
    let rect = RECT {
        left: panel.rect.left,
        top: panel.rect.top,
        right: panel.rect.right.min(target.width as i32),
        bottom: panel.rect.bottom.min(target.height as i32),
    };
    if rect.left >= rect.right || rect.top >= rect.bottom {
        return;
    }
    // SAFETY: the view belongs to this swap chain's current back buffer, and
    // the context is its device's.
    unsafe { target.context.ClearView(&target.view, color, Some(&[rect])) };
}

/// Redraws the overlay on `hwnd` over the app's last frame and presents it.
pub fn repaint(hwnd: isize) {
    let Some(Some(key)) = window::with(hwnd, |w| w.swap_chain) else {
        return;
    };
    let Some(panel) = window::with(hwnd, |w| *w.router.panel()) else {
        return;
    };
    let swap_chain = with_targets(|targets| {
        let target = targets.get(&key)?;
        // SAFETY: as in `before_present`, the other way round.
        unsafe { target.context.CopyResource(&target.buffer, &target.saved) };
        draw(target, &panel);
        Some(target.swap_chain.clone())
    })
    .flatten();
    // Present outside the lock: it can send window messages.
    if let Some(swap_chain) = swap_chain {
        // SAFETY: the swap chain is alive (we hold a reference) and presented
        // through the patched vtable, which is how it got a target.
        let result = unsafe { crate::hooks::present_original(swap_chain.as_raw(), 0, 0) };
        if result.is_err() {
            log!("repaint present failed: {result:?}");
        }
    }
}

/// Called by the `ResizeBuffers` hook: drops our hold on the old buffers.
pub fn before_resize(swap_chain: *mut c_void) {
    forget(swap_chain as usize);
}

/// Drops everything we hold for a swap chain.
pub fn forget(swap_chain: usize) {
    with_targets(|targets| targets.remove(&swap_chain));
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
        let saved_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            ..desc
        };
        let mut saved = None;
        device.CreateTexture2D(&saved_desc, None, Some(&mut saved))?;
        Ok(Target {
            swap_chain: swap_chain.clone(),
            context,
            buffer,
            view: view.expect("CreateRenderTargetView succeeded without a view"),
            saved: saved.expect("CreateTexture2D succeeded without a texture"),
            width: desc.Width,
            height: desc.Height,
            unmatched_logged: false,
        })
    }
}
