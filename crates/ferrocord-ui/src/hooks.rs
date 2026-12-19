//! Hooks on DXGI's swap chain.
//!
//! GPUI's swap chain comes from `CreateSwapChainForComposition`. Every swap
//! chain DXGI makes that way shares one vtable inside dxgi.dll, so we make a
//! throwaway one, find the `Present` and `ResizeBuffers` slots in its vtable
//! and point them at our functions. That covers the app's swap chain too,
//! whether it was created before or after us.
//!
//! The hooks never let a panic or error reach the app: each body runs under
//! `catch_unwind`, and after a panic they only forward to the original.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT_TEST, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIAdapter, IDXGIDevice, IDXGIFactory2,
};
use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
use windows::core::{HRESULT, Interface, Result};

use crate::guard::guarded;
use crate::log::log;

/// `IDXGISwapChain` vtable slots: IUnknown (3), IDXGIObject (4),
/// IDXGIDeviceSubObject (1), then `Present` and, five later, `ResizeBuffers`.
const PRESENT_SLOT: usize = 8;
const RESIZE_BUFFERS_SLOT: usize = 13;

type PresentFn = unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT;
type ResizeBuffersFn = unsafe extern "system" fn(*mut c_void, u32, u32, u32, i32, u32) -> HRESULT;

static ORIGINAL_PRESENT: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_RESIZE_BUFFERS: AtomicUsize = AtomicUsize::new(0);

/// Installs the hooks. Runs on its own thread, started from `DllMain`.
pub fn install() {
    match patch_vtable() {
        Ok(()) => log!("hooks installed"),
        Err(e) => log!("couldn't install hooks: {e}"),
    }
}

fn patch_vtable() -> Result<()> {
    let device = create_device()?;
    let factory: IDXGIFactory2 = unsafe {
        let adapter: IDXGIAdapter = device.cast::<IDXGIDevice>()?.GetAdapter()?;
        adapter.GetParent()?
    };
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: 64,
        Height: 64,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        ..Default::default()
    };
    // SAFETY: plain COM calls on objects we own.
    let swap_chain = unsafe { factory.CreateSwapChainForComposition(&device, &desc, None)? };

    // SAFETY: a COM object's first field is its vtable pointer, and every
    // IDXGISwapChain vtable has at least `RESIZE_BUFFERS_SLOT + 1` entries.
    unsafe {
        let vtable = *(swap_chain.as_raw() as *const *mut usize);
        let present = replace_slot(
            vtable.add(PRESENT_SLOT),
            (hooked_present as PresentFn) as usize,
        )?;
        let resize = replace_slot(
            vtable.add(RESIZE_BUFFERS_SLOT),
            (hooked_resize_buffers as ResizeBuffersFn) as usize,
        )?;
        ORIGINAL_PRESENT.store(present, Ordering::Release);
        ORIGINAL_RESIZE_BUFFERS.store(resize, Ordering::Release);
        log!("vtable {vtable:p}: Present {present:#x}, ResizeBuffers {resize:#x}");
    }
    Ok(())
}

/// A device to create the throwaway swap chain with: hardware if there is
/// one, otherwise WARP.
fn create_device() -> Result<ID3D11Device> {
    let try_driver = |driver: D3D_DRIVER_TYPE| -> Result<ID3D11Device> {
        let mut device = None;
        // SAFETY: the out pointer is valid for the call.
        unsafe {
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
            )?;
        }
        Ok(device.expect("D3D11CreateDevice succeeded without a device"))
    };
    try_driver(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| try_driver(D3D_DRIVER_TYPE_WARP))
}

/// Points one vtable slot at `hook` and returns what was there. If it already
/// points at `hook` (the DLL was loaded twice), returns the stored original.
///
/// # Safety
/// `slot` must be a valid vtable entry.
unsafe fn replace_slot(slot: *mut usize, hook: usize) -> Result<usize> {
    // SAFETY: the caller guarantees `slot` is valid; the page is made
    // writable around the write and restored afterwards.
    unsafe {
        let current = slot.read();
        if current == hook {
            let original = if hook == (hooked_present as PresentFn) as usize {
                ORIGINAL_PRESENT.load(Ordering::Acquire)
            } else {
                ORIGINAL_RESIZE_BUFFERS.load(Ordering::Acquire)
            };
            return Ok(original);
        }
        let mut old = PAGE_PROTECTION_FLAGS::default();
        VirtualProtect(
            slot as *const c_void,
            size_of::<usize>(),
            PAGE_READWRITE,
            &mut old,
        )?;
        slot.write(hook);
        VirtualProtect(slot as *const c_void, size_of::<usize>(), old, &mut old)?;
        Ok(current)
    }
}

unsafe extern "system" fn hooked_present(
    this: *mut c_void,
    sync_interval: u32,
    flags: u32,
) -> HRESULT {
    // A test present shows nothing, so there's nothing to draw on.
    if flags & DXGI_PRESENT_TEST.0 == 0 {
        let _ = guarded("Present hook", || crate::overlay::before_present(this));
    }
    // SAFETY: DXGI called us with a live swap chain.
    let result = unsafe { present_original(this, sync_interval, flags) };
    if result == DXGI_ERROR_DEVICE_REMOVED || result == DXGI_ERROR_DEVICE_RESET {
        // The app will rebuild its device and swap chain; let go of the old.
        let _ = guarded("Present hook", || crate::overlay::forget(this as usize));
    }
    result
}

/// Calls the real `Present`, skipping the overlay. For redrawing the overlay
/// over a frame the app already presented.
///
/// # Safety
/// `this` must be a live swap chain of the kind the hooks patched.
pub unsafe fn present_original(this: *mut c_void, sync_interval: u32, flags: u32) -> HRESULT {
    // SAFETY: set before the slot was patched, and it's the function the
    // slot held, with the same signature. `this` is a live swap chain whose
    // vtable we patched, so the hooks are installed and the original is set.
    unsafe {
        let original: PresentFn = std::mem::transmute(ORIGINAL_PRESENT.load(Ordering::Acquire));
        original(this, sync_interval, flags)
    }
}

unsafe extern "system" fn hooked_resize_buffers(
    this: *mut c_void,
    buffer_count: u32,
    width: u32,
    height: u32,
    format: i32,
    flags: u32,
) -> HRESULT {
    // `ResizeBuffers` fails while anyone holds a view of the old buffers.
    let _ = guarded("ResizeBuffers hook", || crate::overlay::before_resize(this));
    // SAFETY: as in `hooked_present`.
    unsafe {
        let original: ResizeBuffersFn =
            std::mem::transmute(ORIGINAL_RESIZE_BUFFERS.load(Ordering::Acquire));
        original(this, buffer_count, width, height, format, flags)
    }
}
