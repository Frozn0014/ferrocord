//! What gets drawn, and when.
//!
//! Each window's egui UI is run and drawn into the back buffer just before
//! the frame goes out (see `render`).
//!
//! GPUI only presents when its own UI changes, so the overlay can't wait for
//! the app's next frame to show a hover or a click. Before drawing on a frame
//! we copy the app's untouched image aside; to redraw the overlay we copy it
//! back, draw, and present again ourselves. That runs from the window's
//! procedure on the app's UI thread, never in the middle of one of its frames
//! (see `window::on_repaint_message`).

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::c_void;
use std::sync::Mutex;
use std::time::Duration;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext1,
    ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::core::{Interface, Result};

use crate::log::log;
use crate::render::Renderer;
use crate::window;

/// The swap chain's current buffers, remade after each resize.
struct Buffers {
    /// Buffer 0, which in the flip model is always the current back buffer.
    buffer: ID3D11Texture2D,
    view: ID3D11RenderTargetView,
    /// The app's last frame, before the overlay was drawn on it.
    saved: ID3D11Texture2D,
    width: u32,
    height: u32,
}

/// What we keep per swap chain, keyed by its pointer.
struct Target {
    swap_chain: IDXGISwapChain,
    device: ID3D11Device,
    context: ID3D11DeviceContext1,
    /// `None` if it couldn't be made; the overlay then stays off on this
    /// swap chain.
    renderer: Option<Renderer>,
    /// `None` between a resize and the next frame.
    buffers: Option<Buffers>,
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
    let drawn = with_targets(|targets| {
        let target = match targets.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => match create_target(swap_chain) {
                Ok(target) => entry.insert(target),
                Err(e) => {
                    log!("couldn't set up swap chain {key:#x}: {e}");
                    return None;
                }
            },
        };
        if target.buffers.is_none() {
            match create_buffers(target) {
                Ok(buffers) => {
                    log!(
                        "swap chain {key:#x} buffers {}x{}",
                        buffers.width,
                        buffers.height
                    );
                    target.buffers = Some(buffers);
                }
                Err(e) => {
                    log!("couldn't get swap chain {key:#x}'s buffers: {e}");
                    return None;
                }
            }
        }
        let buffers = target.buffers.as_ref().expect("made above");
        let (width, height) = (buffers.width, buffers.height);
        let Some((hwnd, replaced)) = match_window(key, width, height) else {
            if !std::mem::replace(&mut target.unmatched_logged, true) {
                log!("swap chain {key:#x} matches no window; not drawing on it");
            }
            return None;
        };
        // SAFETY: both textures belong to this swap chain's device and have
        // the same size and format.
        unsafe { target.context.CopyResource(&buffers.saved, &buffers.buffer) };
        let delay = draw(target, hwnd);
        if let Some(old) = replaced {
            // The window's device was lost and it made a new swap chain.
            targets.remove(&old);
        }
        Some((hwnd, delay))
    })
    .flatten();
    if let Some((hwnd, Some(delay))) = drawn {
        window::schedule_repaint(hwnd, delay);
    }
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

/// Runs the window's UI and draws it on the back buffer. Returns when egui
/// wants to run again on its own.
fn draw(target: &mut Target, hwnd: isize) -> Option<Duration> {
    if !window::visible() {
        return None;
    }
    let (Some(renderer), Some(buffers)) = (target.renderer.as_mut(), target.buffers.as_ref())
    else {
        return None;
    };
    let size = (buffers.width, buffers.height);
    // SAFETY: a plain call; a stale handle gives 0.
    let dpi = unsafe { GetDpiForWindow(HWND(hwnd as _)) };
    let pixels_per_point = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
    window::with(hwnd, |w| {
        let frame = w.gui.run(size, pixels_per_point);
        if let Err(e) = renderer.render(
            &target.context,
            &buffers.view,
            size,
            &frame,
            w.gui.textures(),
        ) {
            log!("drawing the overlay failed: {e}");
        }
        w.gui.free(&frame.free);
        frame.repaint_after
    })
    .flatten()
}

/// Redraws the overlay on `hwnd` over the app's last frame and presents it.
pub fn repaint(hwnd: isize) {
    let Some(Some(key)) = window::with(hwnd, |w| w.swap_chain) else {
        return;
    };
    let drawn = with_targets(|targets| {
        let target = targets.get_mut(&key)?;
        let buffers = target.buffers.as_ref()?;
        // SAFETY: as in `before_present`, the other way round.
        unsafe { target.context.CopyResource(&buffers.buffer, &buffers.saved) };
        let delay = draw(target, hwnd);
        Some((target.swap_chain.clone(), delay))
    })
    .flatten();
    let Some((swap_chain, delay)) = drawn else {
        return;
    };
    // Present outside the lock: it can send window messages.
    // SAFETY: the swap chain is alive (we hold a reference) and presented
    // through the patched vtable, which is how it got a target.
    let result = unsafe { crate::hooks::present_original(swap_chain.as_raw(), 0, 0) };
    if result.is_err() {
        log!("repaint present failed: {result:?}");
    }
    if let Some(delay) = delay {
        window::schedule_repaint(hwnd, delay);
    }
}

/// Called by the `ResizeBuffers` hook: drops our hold on the old buffers,
/// which `ResizeBuffers` needs. The renderer stays.
pub fn before_resize(swap_chain: *mut c_void) {
    with_targets(|targets| {
        if let Some(target) = targets.get_mut(&(swap_chain as usize)) {
            target.buffers = None;
        }
    });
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
    let (device, context) = unsafe {
        let device: ID3D11Device = swap_chain.GetDevice()?;
        let context: ID3D11DeviceContext1 = device.GetImmediateContext()?.cast()?;
        (device, context)
    };
    let renderer = Renderer::new(&device)
        .inspect_err(|e| log!("couldn't set up the renderer: {e}"))
        .ok();
    Ok(Target {
        swap_chain: swap_chain.clone(),
        device,
        context,
        renderer,
        buffers: None,
        unmatched_logged: false,
    })
}

fn create_buffers(target: &Target) -> Result<Buffers> {
    // SAFETY: plain COM calls on the app's live objects.
    unsafe {
        let buffer: ID3D11Texture2D = target.swap_chain.GetBuffer(0)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        buffer.GetDesc(&mut desc);
        let mut view = None;
        target
            .device
            .CreateRenderTargetView(&buffer, None, Some(&mut view))?;
        let saved_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            ..desc
        };
        let mut saved = None;
        target
            .device
            .CreateTexture2D(&saved_desc, None, Some(&mut saved))?;
        Ok(Buffers {
            buffer,
            view: view.expect("CreateRenderTargetView succeeded without a view"),
            saved: saved.expect("CreateTexture2D succeeded without a texture"),
            width: desc.Width,
            height: desc.Height,
        })
    }
}
