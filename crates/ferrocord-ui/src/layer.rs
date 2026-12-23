//! The overlay as a DirectComposition layer of its own, for apps that draw
//! into composition surfaces instead of presenting a swap chain.
//!
//! Discord Phoenix renders into an `IDCompositionVirtualSurface`
//! (`BeginDraw`/`EndDraw`) and never calls `Present`, so the swap-chain hooks
//! in `hooks` never see a frame. Instead we put our own layer above the app's
//! content in its composition tree:
//!
//! ```text
//! target (the app's, on its window)
//! └── wrapper visual (ours)
//!     ├── the app's root visual
//!     └── our visual, above it, showing our own composition swap chain
//! ```
//!
//! When the app calls `IDCompositionTarget::SetRoot`, the hook hands the
//! target our wrapper instead, with the app's root as its first child. That
//! happens inside the app's own call, before the app commits, so the app's
//! commit carries our change too and we never commit on its device ourselves.
//! The swap chain is our own, on our own D3D11 device; `overlay` draws egui
//! into it and presents it whenever the overlay changes, independently of
//! the app's frames.
//!
//! Windows are adopted here too: with no `Present` to find them from, the
//! window the target belongs to is subclassed as soon as the target gets its
//! root (see `window::adopt`).

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::DirectComposition::{
    IDCompositionDesktopDevice, IDCompositionVisual, IDCompositionVisual2,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory2,
    IDXGISwapChain1,
};
use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
use windows::core::{HRESULT, IUnknown, Interface, Result};

use crate::guard::guarded;
use crate::log::log;

/// `IDCompositionTarget`: IUnknown (0-2), then `SetRoot`.
const SET_ROOT_SLOT: usize = 3;

type SetRootFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;

static ORIGINAL_SET_ROOT: AtomicUsize = AtomicUsize::new(0);
static TARGET_VTABLE: AtomicUsize = AtomicUsize::new(0);

/// One of the app's composition targets.
struct Target {
    hwnd: isize,
    topmost: bool,
    /// The device that made the target, which makes our visuals too.
    device: IDCompositionDesktopDevice,
    /// What we gave the target as its root in place of the app's.
    wrapper: Option<IDCompositionVisual2>,
    /// The app's root under the wrapper.
    app_root: Option<IDCompositionVisual>,
}

/// Our layer on one window.
struct Layer {
    swap_chain: IDXGISwapChain1,
    visual: IDCompositionVisual2,
    /// The target whose wrapper holds `visual`, if any.
    host: Option<usize>,
}

struct State {
    /// By target pointer.
    targets: HashMap<usize, Target>,
    /// By window handle.
    layers: HashMap<isize, Layer>,
    device: Option<ID3D11Device>,
}

/// COM objects behind a mutex; DirectComposition and our D3D11 device are
/// only used under it, or by `overlay` under its own lock.
struct Shared(State);
// SAFETY: every access goes through the mutex below.
unsafe impl Send for Shared {}

static STATE: Mutex<Option<Shared>> = Mutex::new(None);

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    let mut state = STATE.lock().ok()?;
    let shared = state.get_or_insert_with(|| {
        Shared(State {
            targets: HashMap::new(),
            layers: HashMap::new(),
            device: None,
        })
    });
    Some(f(&mut shared.0))
}

/// Our swap chain on `hwnd`, if the window has a layer.
pub fn swap_chain(hwnd: isize) -> Option<IDXGISwapChain1> {
    with_state(|s| s.layers.get(&hwnd).map(|l| l.swap_chain.clone())).flatten()
}

/// Whether any window has a layer.
pub fn active() -> bool {
    with_state(|s| !s.layers.is_empty()).unwrap_or(false)
}

/// Called when the app finished drawing into one of its surfaces: its
/// controls may have moved, so the docked buttons' anchors are looked up
/// again (which repaints the overlay if they did).
pub fn app_drew() {
    if active() {
        crate::anchor::refresh();
    }
}

/// Called by the DirectComposition hooks when the app made a target for
/// `hwnd`. Hooks the target's `SetRoot` and remembers it.
///
/// # Safety
/// `device` is the live IDCompositionDesktopDevice that made `target`, a live
/// IDCompositionTarget.
pub unsafe fn on_target(device: *mut c_void, hwnd: isize, topmost: bool, target: *mut c_void) {
    // SAFETY: as the caller guarantees.
    let Some(device) = (unsafe { IDCompositionDesktopDevice::from_raw_borrowed(&device) }) else {
        return;
    };
    let device = device.clone();
    // SAFETY: a live COM object's first field is its vtable pointer.
    let vtable = unsafe { *(target as *const usize) };
    match TARGET_VTABLE.load(Ordering::Acquire) {
        0 => {
            // SAFETY: an IDCompositionTarget vtable has a `SetRoot` slot.
            match unsafe { patch(vtable, SET_ROOT_SLOT, hooked_set_root as SetRootFn as usize) } {
                Ok(original) => {
                    ORIGINAL_SET_ROOT.store(original, Ordering::Release);
                    TARGET_VTABLE.store(vtable, Ordering::Release);
                    log!("layer: composition target vtable {vtable:#x} hooked for SetRoot");
                }
                Err(e) => {
                    log!("layer: couldn't hook SetRoot: {e}");
                    return;
                }
            }
        }
        known if known != vtable => {
            log!("layer: target vtable {vtable:#x} differs from {known:#x}; not using it");
            return;
        }
        _ => {}
    }
    with_state(|s| {
        s.targets.insert(
            target as usize,
            Target {
                hwnd,
                topmost,
                device,
                wrapper: None,
                app_root: None,
            },
        )
    });
    log!("layer: app target {target:p} on window {hwnd:#x} (topmost {topmost})");
}

/// Points one vtable slot at `hook`; returns what was there.
///
/// # Safety
/// `vtable` must be a live vtable with a slot `slot`.
unsafe fn patch(vtable: usize, slot: usize, hook: usize) -> Result<usize> {
    // SAFETY: as the caller guarantees; the page is made writable around the
    // write and restored afterwards.
    unsafe {
        let entry = (vtable as *mut usize).add(slot);
        let current = entry.read();
        let mut old = PAGE_PROTECTION_FLAGS::default();
        VirtualProtect(entry as *const c_void, 8, PAGE_READWRITE, &mut old)?;
        entry.write(hook);
        VirtualProtect(entry as *const c_void, 8, old, &mut old)?;
        Ok(current)
    }
}

unsafe extern "system" fn hooked_set_root(target: *mut c_void, visual: *mut c_void) -> HRESULT {
    // SAFETY: saved from the slot before it was patched.
    let original: SetRootFn =
        unsafe { std::mem::transmute(ORIGINAL_SET_ROOT.load(Ordering::Acquire)) };
    let replacement = guarded("layer SetRoot", || {
        // SAFETY: the app passed a live visual or null.
        unsafe { wrap_root(target as usize, visual) }
    })
    .flatten();
    let Some((wrapper, hwnd)) = replacement else {
        // SAFETY: the app's own call, unchanged.
        return unsafe { original(target, visual) };
    };
    // SAFETY: `wrapper` is a live visual of the target's device.
    let result = unsafe { original(target, wrapper.as_raw()) };
    if result.is_err() {
        log!("layer: SetRoot with our wrapper failed ({result:?}); giving the app's root back");
        // SAFETY: the app's own call, unchanged.
        return unsafe { original(target, visual) };
    }
    let _ = guarded("layer adopt", || crate::window::adopt(hwnd));
    result
}

/// Builds the wrapper for `target` around the app's `visual` and puts our
/// layer in it. Returns the wrapper to give the target, or `None` to pass the
/// app's call through untouched.
///
/// # Safety
/// `visual` is a live IDCompositionVisual or null.
unsafe fn wrap_root(target: usize, visual: *mut c_void) -> Option<(IDCompositionVisual2, isize)> {
    let mut state = STATE.lock().ok()?;
    let state = &mut state.as_mut()?.0;
    let info = state.targets.get(&target)?;
    let (hwnd, topmost, device) = (info.hwnd, info.topmost, info.device.clone());
    if info.wrapper.as_ref().map(|w| w.as_raw()) == Some(visual) {
        return None;
    }
    if visual.is_null() {
        // The app is clearing its root; our layer goes with it.
        if let Some(layer) = state.layers.get_mut(&hwnd)
            && layer.host == Some(target)
        {
            layer.host = None;
        }
        let info = state.targets.get_mut(&target)?;
        info.app_root = None;
        return None;
    }
    // SAFETY: as the caller guarantees.
    let app_root = unsafe { IDCompositionVisual::from_raw_borrowed(&visual) }?.clone();

    if !state.layers.contains_key(&hwnd) {
        let device3d = match state.device.clone() {
            Some(d) => d,
            None => match create_device() {
                Ok(d) => {
                    state.device = Some(d.clone());
                    d
                }
                Err(e) => {
                    log!("layer: couldn't create our D3D11 device: {e}");
                    return None;
                }
            },
        };
        match create_layer(&device, &device3d, hwnd) {
            Ok(layer) => {
                state.layers.insert(hwnd, layer);
            }
            Err(e) => {
                log!("layer: couldn't create the layer for window {hwnd:#x}: {e}");
                return None;
            }
        }
    }

    let existing = state.targets.get(&target)?.wrapper.clone();
    let layer = state.layers.get(&hwnd)?;
    let (ours, host) = (layer.visual.clone(), layer.host);
    // Ours goes in the topmost target's tree when the app gives that one a
    // root; otherwise in whichever target has one.
    let host_here = host.is_none() || host == Some(target) || topmost;
    let old_wrapper = host
        .filter(|&h| h != target && host_here)
        .and_then(|h| state.targets.get(&h))
        .and_then(|t| t.wrapper.clone());
    // SAFETY: DirectComposition calls on live objects of the app's device,
    // inside the app's own SetRoot.
    let result = (|| -> Result<IDCompositionVisual2> {
        unsafe {
            let wrapper = match existing {
                Some(w) => {
                    w.RemoveAllVisuals()?;
                    w
                }
                None => device.CreateVisual()?,
            };
            wrapper.AddVisual(&app_root, false, None::<&IDCompositionVisual>)?;
            if host_here {
                if let Some(old_wrapper) = &old_wrapper {
                    let _ = old_wrapper.RemoveVisual(&ours);
                }
                wrapper.AddVisual(&ours, true, &app_root)?;
            }
            Ok(wrapper)
        }
    })();
    if result.is_ok() && host_here {
        state.layers.get_mut(&hwnd)?.host = Some(target);
    }
    match result {
        Ok(wrapper) => {
            let info = state.targets.get_mut(&target)?;
            info.wrapper = Some(wrapper.clone());
            info.app_root = Some(app_root);
            let hosted = state.layers.get(&hwnd).and_then(|l| l.host) == Some(target);
            log!(
                "layer: wrapped the app's root {visual:p} on window {hwnd:#x} (topmost {topmost}); \
                 overlay layer {}",
                if hosted { "on top of it" } else { "elsewhere" }
            );
            Some((wrapper, hwnd))
        }
        Err(e) => {
            log!("layer: couldn't wrap the app's root: {e}");
            None
        }
    }
}

/// Our swap chain for `hwnd`, sized to its client area, set as the content
/// of a new visual of the app's device.
fn create_layer(
    device: &IDCompositionDesktopDevice,
    device3d: &ID3D11Device,
    hwnd: isize,
) -> Result<Layer> {
    let (width, height) = crate::window::client_size(hwnd);
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width.max(1) as u32,
        Height: height.max(1) as u32,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        // While messages scroll it's drawn more than once a refresh. With only
        // two, that could clear the one on screen.
        BufferCount: 3,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        ..Default::default()
    };
    // SAFETY: plain COM calls on our own objects and the app's device.
    unsafe {
        let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let swap_chain = crate::hooks::create_own(|| {
            factory.CreateSwapChainForComposition(device3d, &desc, None)
        })?;
        // Show nothing until the overlay first draws.
        crate::overlay::clear_layer(&swap_chain);
        let visual = device.CreateVisual()?;
        visual.SetContent(&swap_chain.cast::<IUnknown>()?)?;
        log!(
            "layer: swap chain {:p} {}x{} for window {hwnd:#x}",
            swap_chain.as_raw(),
            desc.Width,
            desc.Height
        );
        Ok(Layer {
            swap_chain,
            visual,
            host: None,
        })
    }
}

/// A device of our own, such as the layer's: hardware if there is one, otherwise WARP.
pub fn create_device() -> Result<ID3D11Device> {
    let mut last = None;
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device = None;
        // SAFETY: the out pointer is valid for the call.
        let result = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        };
        match result {
            Ok(()) => return Ok(device.expect("D3D11CreateDevice succeeded without a device")),
            Err(e) => last = Some(e),
        }
    }
    Err(last.expect("tried at least one driver"))
}
