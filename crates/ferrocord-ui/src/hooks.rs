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
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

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
    DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory2, IDXGIFactory6, IDXGIFactory7,
    IDXGIFactoryMedia,
};
use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
use windows::core::{HRESULT, Interface, Result};

use crate::guard::guarded;
use crate::log::log;

/// `IDXGISwapChain` vtable slots: IUnknown (3), IDXGIObject (4),
/// IDXGIDeviceSubObject (1), then `Present` and, five later, `ResizeBuffers`.
const PRESENT_SLOT: usize = 8;
const PRESENT1_SLOT: usize = 22;
const RESIZE_BUFFERS_SLOT: usize = 13;
const CREATE_SWAP_CHAIN_SLOT: usize = 10;
const CREATE_SWAP_CHAIN_FOR_HWND_SLOT: usize = 15;
const CREATE_SWAP_CHAIN_FOR_CORE_WINDOW_SLOT: usize = 16;
const CREATE_SWAP_CHAIN_FOR_COMPOSITION_SLOT: usize = 24;
const CREATE_SWAP_CHAIN_FOR_SURFACE_HANDLE_SLOT: usize = 3;

type PresentFn = unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT;
type Present1Fn = unsafe extern "system" fn(
    *mut c_void,
    u32,
    windows::Win32::Graphics::Dxgi::DXGI_PRESENT,
    *const windows::Win32::Graphics::Dxgi::DXGI_PRESENT_PARAMETERS,
) -> HRESULT;
type ResizeBuffersFn = unsafe extern "system" fn(*mut c_void, u32, u32, u32, i32, u32) -> HRESULT;
type CreateSwapChainFn = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *const DXGI_SWAP_CHAIN_DESC,
    *mut *mut c_void,
) -> HRESULT;
type CreateSwapChainForHwndFn = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    windows::Win32::Foundation::HWND,
    *const DXGI_SWAP_CHAIN_DESC1,
    *const windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    *mut c_void,
    *mut *mut c_void,
) -> HRESULT;
type CreateSwapChainForCompositionFn = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *const DXGI_SWAP_CHAIN_DESC1,
    *mut c_void,
    *mut *mut c_void,
) -> HRESULT;
type CreateSwapChainForCoreWindowFn = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *const DXGI_SWAP_CHAIN_DESC1,
    *mut c_void,
    *mut *mut c_void,
) -> HRESULT;
type CreateSwapChainForSurfaceHandleFn = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    windows::Win32::Foundation::HANDLE,
    *const DXGI_SWAP_CHAIN_DESC1,
    *mut c_void,
    *mut *mut c_void,
) -> HRESULT;

static ORIGINAL_PRESENT: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_PRESENT1: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_RESIZE_BUFFERS: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_CREATE_SWAP_CHAIN: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_CREATE_SWAP_CHAIN_FOR_HWND: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_CREATE_SWAP_CHAIN_FOR_COMPOSITION: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_CREATE_SWAP_CHAIN_FOR_CORE_WINDOW: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_CREATE_SWAP_CHAIN_FOR_SURFACE_HANDLE: AtomicUsize = AtomicUsize::new(0);

/// Set while we create a swap chain of our own (the throwaway one, or the
/// composition layer's), so the factory hooks can tell it apart from the
/// app's in the log.
static CREATING_DUMMY: AtomicBool = AtomicBool::new(false);

/// Runs `f`, which creates a swap chain of ours, marked as ours in the log.
pub fn create_own<T>(f: impl FnOnce() -> T) -> T {
    CREATING_DUMMY.store(true, Ordering::Release);
    let result = f();
    CREATING_DUMMY.store(false, Ordering::Release);
    result
}

/// Calls the real `ResizeBuffers`, skipping our hook, on a swap chain of the
/// kind the hooks patched.
///
/// # Safety
/// `this` must be a live swap chain whose vtable the hooks patched.
pub unsafe fn resize_original(this: *mut c_void, width: u32, height: u32) -> HRESULT {
    // SAFETY: as in `present_original`. Zero buffers and an unknown format
    // keep the current ones.
    unsafe {
        let original: ResizeBuffersFn =
            std::mem::transmute(ORIGINAL_RESIZE_BUFFERS.load(Ordering::Acquire));
        original(this, 0, width, height, 0, 0)
    }
}
/// The patched vtables, for the diagnostic watchdog to re-read.
pub(crate) static FACTORY_VTABLE: AtomicUsize = AtomicUsize::new(0);
static MEDIA_FACTORY_VTABLE: AtomicUsize = AtomicUsize::new(0);
static CHAIN_VTABLE: AtomicUsize = AtomicUsize::new(0);
/// Diagnostic counters.
static FACTORY_HITS: AtomicU64 = AtomicU64::new(0);
static APP_CHAINS: AtomicU64 = AtomicU64::new(0);
static PRESENT_CALLS: AtomicU64 = AtomicU64::new(0);
static PRESENT1_CALLS: AtomicU64 = AtomicU64::new(0);

/// Installs the hooks. Runs on its own thread, started from `DllMain`.
pub fn install() {
    match patch_vtable() {
        Ok(()) => log!("hooks installed"),
        Err(e) => log!("couldn't install hooks: {e}"),
    }
    let _ = guarded("diagnostics", || diag::log_graphics_modules("at install"));
    let _ = guarded("import hooks", crate::imports::install);
    signal_launcher_ready();
    std::thread::spawn(diag::watchdog);
}

/// Lets the suspended launcher resume Phoenix only after Present is patched.
fn signal_launcher_ready() {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};

    let Some(name) = std::env::var_os("FERROCORD_UI_READY_EVENT") else {
        log!("no launcher ready event in the environment (not launched suspended)");
        return;
    };
    let wide: Vec<u16> = name.encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is NUL-terminated and lives through both calls. The
    // launcher created this event before loading the DLL.
    unsafe {
        match OpenEventW(
            EVENT_MODIFY_STATE,
            false,
            windows::core::PCWSTR(wide.as_ptr()),
        ) {
            Ok(event) => {
                let _ = SetEvent(event);
                let _ = CloseHandle(event);
                log!("signalled launcher ready event");
            }
            Err(e) => log!("couldn't open launcher ready event: {e}"),
        }
    }
}

fn patch_vtable() -> Result<()> {
    let device = create_device()?;
    // GPUI creates its own DXGI factory (currently IDXGIFactory6). Hook both
    // the base and current interface vtables; factories obtained from an
    // adapter can have a different concrete vtable from CreateDXGIFactory2.
    let factory: IDXGIFactory2 = unsafe {
        windows::Win32::Graphics::Dxgi::CreateDXGIFactory2(
            windows::Win32::Graphics::Dxgi::DXGI_CREATE_FACTORY_FLAGS(0),
        )?
    };
    let factory6: IDXGIFactory6 = factory.cast()?;
    let factory7: IDXGIFactory7 = factory.cast()?;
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
    // Hook the factory itself so each real application swap chain can be
    // patched as it is created, even when DXGI gives it a different vtable
    // from this throwaway chain.
    unsafe {
        hook_factory(factory.as_raw())?;
        hook_factory(factory6.as_raw())?;
        hook_factory(factory7.as_raw())?;
        if let Ok(media) = factory.cast::<IDXGIFactoryMedia>() {
            hook_factory_media(media.as_raw())?;
        }
    }
    CREATING_DUMMY.store(true, Ordering::Release);
    let swap_chain = unsafe { factory.CreateSwapChainForComposition(&device, &desc, None) };
    CREATING_DUMMY.store(false, Ordering::Release);
    let swap_chain = swap_chain?;

    // SAFETY: a COM object's first field is its vtable pointer, and every
    // IDXGISwapChain vtable has at least `RESIZE_BUFFERS_SLOT + 1` entries.
    unsafe {
        let vtable = *(swap_chain.as_raw() as *const *mut usize);
        hook_swap_chain_vtable(vtable)?;
        CHAIN_VTABLE.store(vtable as usize, Ordering::Release);
        log!(
            "swap-chain vtable {vtable:p} patched: Present {:#x} ({}), Present1 {:#x} ({}), \
             ResizeBuffers {:#x}",
            ORIGINAL_PRESENT.load(Ordering::Acquire),
            diag::module_of(ORIGINAL_PRESENT.load(Ordering::Acquire)),
            ORIGINAL_PRESENT1.load(Ordering::Acquire),
            diag::module_of(ORIGINAL_PRESENT1.load(Ordering::Acquire)),
            ORIGINAL_RESIZE_BUFFERS.load(Ordering::Acquire)
        );
    }
    Ok(())
}

unsafe fn hook_factory(factory: *mut c_void) -> Result<()> {
    // SAFETY: an IDXGIFactory2 object has the documented base vtable slots.
    unsafe {
        let vtable = *(factory as *const *mut usize);
        let create = replace_slot(
            vtable.add(CREATE_SWAP_CHAIN_SLOT),
            (hooked_create_swap_chain as CreateSwapChainFn) as usize,
        )?;
        let hwnd = replace_slot(
            vtable.add(CREATE_SWAP_CHAIN_FOR_HWND_SLOT),
            (hooked_create_swap_chain_for_hwnd as CreateSwapChainForHwndFn) as usize,
        )?;
        let core_window = replace_slot(
            vtable.add(CREATE_SWAP_CHAIN_FOR_CORE_WINDOW_SLOT),
            (hooked_create_swap_chain_for_core_window as CreateSwapChainForCoreWindowFn) as usize,
        )?;
        let composition = replace_slot(
            vtable.add(CREATE_SWAP_CHAIN_FOR_COMPOSITION_SLOT),
            (hooked_create_swap_chain_for_composition as CreateSwapChainForCompositionFn) as usize,
        )?;
        ORIGINAL_CREATE_SWAP_CHAIN.store(create, Ordering::Release);
        ORIGINAL_CREATE_SWAP_CHAIN_FOR_HWND.store(hwnd, Ordering::Release);
        ORIGINAL_CREATE_SWAP_CHAIN_FOR_CORE_WINDOW.store(core_window, Ordering::Release);
        ORIGINAL_CREATE_SWAP_CHAIN_FOR_COMPOSITION.store(composition, Ordering::Release);
        FACTORY_VTABLE.store(vtable as usize, Ordering::Release);
        log!(
            "DXGI factory {factory:p} vtable {vtable:p} hooked for HWND, CoreWindow, and \
             composition chains (original ForHwnd in {}, ForComposition in {})",
            diag::module_of(hwnd),
            diag::module_of(composition)
        );
    }
    Ok(())
}

unsafe fn hook_factory_media(factory: *mut c_void) -> Result<()> {
    // SAFETY: an IDXGIFactoryMedia object has the IUnknown base slots followed
    // by CreateSwapChainForCompositionSurfaceHandle at slot 3.
    unsafe {
        let vtable = *(factory as *const *mut usize);
        let original = replace_slot(
            vtable.add(CREATE_SWAP_CHAIN_FOR_SURFACE_HANDLE_SLOT),
            (hooked_create_swap_chain_for_surface_handle as CreateSwapChainForSurfaceHandleFn)
                as usize,
        )?;
        ORIGINAL_CREATE_SWAP_CHAIN_FOR_SURFACE_HANDLE.store(original, Ordering::Release);
        MEDIA_FACTORY_VTABLE.store(vtable as usize, Ordering::Release);
        log!("DXGI media factory vtable {vtable:p} hooked for composition surfaces");
    }
    Ok(())
}

unsafe fn hook_swap_chain_vtable(vtable: *mut usize) -> Result<()> {
    // SAFETY: the caller passes the vtable of a live IDXGISwapChain object.
    unsafe {
        let present = replace_slot(
            vtable.add(PRESENT_SLOT),
            (hooked_present as PresentFn) as usize,
        )?;
        let present1 = replace_slot(
            vtable.add(PRESENT1_SLOT),
            (hooked_present1 as Present1Fn) as usize,
        )?;
        let resize = replace_slot(
            vtable.add(RESIZE_BUFFERS_SLOT),
            (hooked_resize_buffers as ResizeBuffersFn) as usize,
        )?;
        // One set of originals serves every patched vtable. Flag it if a
        // second vtable brings different ones, since the hooks would then
        // forward one vtable's calls to the other's functions.
        let previous = ORIGINAL_PRESENT.load(Ordering::Acquire);
        if previous != 0 && previous != present {
            log!(
                "WARNING: vtable {vtable:p} has a different original Present {present:#x} ({}) \
                 from the one already stored {previous:#x} ({})",
                diag::module_of(present),
                diag::module_of(previous)
            );
        }
        ORIGINAL_PRESENT.store(present, Ordering::Release);
        ORIGINAL_PRESENT1.store(present1, Ordering::Release);
        ORIGINAL_RESIZE_BUFFERS.store(resize, Ordering::Release);
    }
    Ok(())
}

/// What a factory hook saw, for the log.
struct Creation {
    method: &'static str,
    factory: *mut c_void,
    device: *mut c_void,
    /// The window, CoreWindow or surface handle the chain is for, if any.
    target: usize,
    desc: Option<DescSummary>,
    result: HRESULT,
}

/// Width, height, format, swap effect, buffer count and alpha mode.
type DescSummary = (u32, u32, i32, i32, u32, i32);

fn desc1_summary(desc: *const DXGI_SWAP_CHAIN_DESC1) -> Option<DescSummary> {
    // SAFETY: DXGI's caller passed a valid descriptor or null.
    let d = unsafe { desc.as_ref()? };
    Some((
        d.Width,
        d.Height,
        d.Format.0,
        d.SwapEffect.0,
        d.BufferCount,
        d.AlphaMode.0,
    ))
}

/// Logs a factory call and, when it made a chain, patches the chain's vtable.
///
/// # Safety
/// `output` is the factory call's out pointer; `creation` holds the call's
/// own arguments.
unsafe fn hook_created_swap_chain(creation: Creation, output: *mut *mut c_void) {
    FACTORY_HITS.fetch_add(1, Ordering::Relaxed);
    let dummy = CREATING_DUMMY.load(Ordering::Acquire);
    let origin = if dummy {
        "ferrocord"
    } else {
        APP_CHAINS.fetch_add(1, Ordering::Relaxed);
        "APPLICATION"
    };
    let chain = if creation.result.0 >= 0 && !output.is_null() {
        // SAFETY: on success the factory wrote an interface pointer.
        unsafe { *output }
    } else {
        std::ptr::null_mut()
    };
    let _ = guarded("factory diagnostics", || {
        // SAFETY: `device` and `chain` are live COM objects or null.
        let device_kind = unsafe { diag::device_kind(creation.device) };
        let desc = creation
            .desc
            .map(|(w, h, f, e, n, a)| {
                format!("{w}x{h} format {f} effect {e} buffers {n} alpha {a}")
            })
            .unwrap_or_else(|| "-".into());
        let chain_info = if chain.is_null() {
            "no chain".to_string()
        } else {
            // SAFETY: as above.
            unsafe { diag::describe_chain(chain) }
        };
        log!(
            "factory hit [{origin}] {} on factory {:p} (thread {}): device {:p} ({device_kind}), \
             target {:#x}, desc {desc}, result {:#010x}, {chain_info}",
            creation.method,
            creation.factory,
            diag::thread_id(),
            creation.device,
            creation.target,
            creation.result.0 as u32,
        );
    });
    if chain.is_null() {
        return;
    }
    // SAFETY: a live COM object's first field is its vtable pointer.
    unsafe {
        let vtable = *(chain as *const *mut usize);
        match hook_swap_chain_vtable(vtable) {
            Ok(()) => log!("[{origin}] swap-chain vtable {vtable:p} hooked"),
            Err(e) => log!("[{origin}] couldn't hook swap-chain vtable {vtable:p}: {e}"),
        }
    }
}

unsafe extern "system" fn hooked_create_swap_chain(
    this: *mut c_void,
    device: *mut c_void,
    desc: *const DXGI_SWAP_CHAIN_DESC,
    output: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: saved from this factory's slot before it was patched.
    let original: CreateSwapChainFn =
        unsafe { std::mem::transmute(ORIGINAL_CREATE_SWAP_CHAIN.load(Ordering::Acquire)) };
    let result = unsafe { original(this, device, desc, output) };
    // SAFETY: DXGI's caller passed a valid descriptor or null.
    let d = unsafe { desc.as_ref() };
    let creation = Creation {
        method: "CreateSwapChain",
        factory: this,
        device,
        target: d.map_or(0, |d| d.OutputWindow.0 as usize),
        desc: d.map(|d| {
            (
                d.BufferDesc.Width,
                d.BufferDesc.Height,
                d.BufferDesc.Format.0,
                d.SwapEffect.0,
                d.BufferCount,
                -1,
            )
        }),
        result,
    };
    unsafe { hook_created_swap_chain(creation, output) };
    result
}

unsafe extern "system" fn hooked_create_swap_chain_for_hwnd(
    this: *mut c_void,
    device: *mut c_void,
    hwnd: windows::Win32::Foundation::HWND,
    desc: *const DXGI_SWAP_CHAIN_DESC1,
    fullscreen: *const windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    restrict: *mut c_void,
    output: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: saved from this factory's slot before it was patched.
    let original: CreateSwapChainForHwndFn =
        unsafe { std::mem::transmute(ORIGINAL_CREATE_SWAP_CHAIN_FOR_HWND.load(Ordering::Acquire)) };
    let result = unsafe { original(this, device, hwnd, desc, fullscreen, restrict, output) };
    let creation = Creation {
        method: "CreateSwapChainForHwnd",
        factory: this,
        device,
        target: hwnd.0 as usize,
        desc: desc1_summary(desc),
        result,
    };
    unsafe { hook_created_swap_chain(creation, output) };
    result
}

unsafe extern "system" fn hooked_create_swap_chain_for_composition(
    this: *mut c_void,
    device: *mut c_void,
    desc: *const DXGI_SWAP_CHAIN_DESC1,
    restrict: *mut c_void,
    output: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: saved from this factory's slot before it was patched.
    let original: CreateSwapChainForCompositionFn = unsafe {
        std::mem::transmute(ORIGINAL_CREATE_SWAP_CHAIN_FOR_COMPOSITION.load(Ordering::Acquire))
    };
    let result = unsafe { original(this, device, desc, restrict, output) };
    let creation = Creation {
        method: "CreateSwapChainForComposition",
        factory: this,
        device,
        target: 0,
        desc: desc1_summary(desc),
        result,
    };
    unsafe { hook_created_swap_chain(creation, output) };
    result
}

unsafe extern "system" fn hooked_create_swap_chain_for_core_window(
    this: *mut c_void,
    device: *mut c_void,
    window: *mut c_void,
    desc: *const DXGI_SWAP_CHAIN_DESC1,
    restrict: *mut c_void,
    output: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: saved from this factory's slot before it was patched.
    let original: CreateSwapChainForCoreWindowFn = unsafe {
        std::mem::transmute(ORIGINAL_CREATE_SWAP_CHAIN_FOR_CORE_WINDOW.load(Ordering::Acquire))
    };
    let result = unsafe { original(this, device, window, desc, restrict, output) };
    let creation = Creation {
        method: "CreateSwapChainForCoreWindow",
        factory: this,
        device,
        target: window as usize,
        desc: desc1_summary(desc),
        result,
    };
    unsafe { hook_created_swap_chain(creation, output) };
    result
}

unsafe extern "system" fn hooked_create_swap_chain_for_surface_handle(
    this: *mut c_void,
    device: *mut c_void,
    surface: windows::Win32::Foundation::HANDLE,
    desc: *const DXGI_SWAP_CHAIN_DESC1,
    restrict: *mut c_void,
    output: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: saved from this factory's slot before it was patched.
    let original: CreateSwapChainForSurfaceHandleFn = unsafe {
        std::mem::transmute(ORIGINAL_CREATE_SWAP_CHAIN_FOR_SURFACE_HANDLE.load(Ordering::Acquire))
    };
    let result = unsafe { original(this, device, surface, desc, restrict, output) };
    let creation = Creation {
        method: "CreateSwapChainForCompositionSurfaceHandle",
        factory: this,
        device,
        target: surface.0 as usize,
        desc: desc1_summary(desc),
        result,
    };
    unsafe { hook_created_swap_chain(creation, output) };
    result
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
            } else if hook == (hooked_present1 as Present1Fn) as usize {
                ORIGINAL_PRESENT1.load(Ordering::Acquire)
            } else if hook == (hooked_resize_buffers as ResizeBuffersFn) as usize {
                ORIGINAL_RESIZE_BUFFERS.load(Ordering::Acquire)
            } else if hook == (hooked_create_swap_chain as CreateSwapChainFn) as usize {
                ORIGINAL_CREATE_SWAP_CHAIN.load(Ordering::Acquire)
            } else if hook
                == (hooked_create_swap_chain_for_hwnd as CreateSwapChainForHwndFn) as usize
            {
                ORIGINAL_CREATE_SWAP_CHAIN_FOR_HWND.load(Ordering::Acquire)
            } else if hook
                == (hooked_create_swap_chain_for_core_window as CreateSwapChainForCoreWindowFn)
                    as usize
            {
                ORIGINAL_CREATE_SWAP_CHAIN_FOR_CORE_WINDOW.load(Ordering::Acquire)
            } else if hook
                == (hooked_create_swap_chain_for_surface_handle
                    as CreateSwapChainForSurfaceHandleFn) as usize
            {
                ORIGINAL_CREATE_SWAP_CHAIN_FOR_SURFACE_HANDLE.load(Ordering::Acquire)
            } else {
                ORIGINAL_CREATE_SWAP_CHAIN_FOR_COMPOSITION.load(Ordering::Acquire)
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
    PRESENT_CALLS.fetch_add(1, Ordering::Relaxed);
    diag::first_present("Present", this);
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

unsafe extern "system" fn hooked_present1(
    this: *mut c_void,
    sync_interval: u32,
    flags: windows::Win32::Graphics::Dxgi::DXGI_PRESENT,
    parameters: *const windows::Win32::Graphics::Dxgi::DXGI_PRESENT_PARAMETERS,
) -> HRESULT {
    PRESENT1_CALLS.fetch_add(1, Ordering::Relaxed);
    diag::first_present("Present1", this);
    if flags.0 & DXGI_PRESENT_TEST.0 == 0 {
        let _ = guarded("Present1 hook", || crate::overlay::before_present(this));
    }
    // SAFETY: DXGI called us with a live swap chain; the original slot was
    // captured before this object's vtable was patched.
    let original: Present1Fn =
        unsafe { std::mem::transmute(ORIGINAL_PRESENT1.load(Ordering::Acquire)) };
    let result = unsafe { original(this, sync_interval, flags, parameters) };
    if result == DXGI_ERROR_DEVICE_REMOVED || result == DXGI_ERROR_DEVICE_RESET {
        let _ = guarded("Present1 hook", || crate::overlay::forget(this as usize));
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

/// Diagnostics for finding which path the app creates and presents its
/// visible frames through. Everything here only reads and logs.
pub(crate) mod diag {
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Dxgi::{IDXGISwapChain, IDXGISwapChain1};
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW, GetModuleHandleW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    };
    use windows::core::{BOOL, GUID, HSTRING, IUnknown, Interface, PCWSTR};

    use super::*;
    use crate::log::log;

    const IID_ID3D11_DEVICE: GUID = GUID::from_u128(0xdb6f6ddb_ac77_4e88_8253_819df9bbf140);
    const IID_ID3D12_COMMAND_QUEUE: GUID = GUID::from_u128(0x0ec870a6_5d7e_4c22_8cfc_5baae07616ed);
    const IID_ID3D12_DEVICE: GUID = GUID::from_u128(0x189819f1_1db6_4b57_be54_1821339b85f7);

    pub fn thread_id() -> u32 {
        // SAFETY: no preconditions.
        unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
    }

    /// `module+offset` for a code address, or `?` when no module holds it.
    pub fn module_of(address: usize) -> String {
        if address == 0 {
            return "null".into();
        }
        let mut module = HMODULE::default();
        // SAFETY: with FROM_ADDRESS the "name" is any address; UNCHANGED_REFCOUNT
        // takes no reference.
        let found = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                PCWSTR(address as *const u16),
                &mut module,
            )
        };
        if found.is_err() {
            return format!("{address:#x} in no module");
        }
        let mut buf = [0u16; 260];
        // SAFETY: `buf` is a valid output buffer.
        let len = unsafe { GetModuleFileNameW(Some(module), &mut buf) } as usize;
        let path = String::from_utf16_lossy(&buf[..len]);
        let name = path.rsplit('\\').next().unwrap_or(&path).to_string();
        format!("{name}+{:#x}", address - module.0 as usize)
    }

    /// Which D3D interface the factory's `device` argument is.
    ///
    /// # Safety
    /// `device` is a live COM object or null.
    pub unsafe fn device_kind(device: *mut c_void) -> String {
        if device.is_null() {
            return "null".into();
        }
        // SAFETY: the caller guarantees `device` is live.
        let Some(unknown) = (unsafe { IUnknown::from_raw_borrowed(&device) }) else {
            return "null".into();
        };
        let mut kinds = Vec::new();
        for (iid, name) in [
            (IID_ID3D11_DEVICE, "ID3D11Device"),
            (IID_ID3D12_COMMAND_QUEUE, "ID3D12CommandQueue"),
            (IID_ID3D12_DEVICE, "ID3D12Device"),
        ] {
            let mut out: *mut c_void = std::ptr::null_mut();
            // SAFETY: `out` is a valid out pointer; a success hands us a
            // reference, released right away.
            if unsafe { unknown.query(&iid, &mut out) }.is_ok() && !out.is_null() {
                drop(unsafe { IUnknown::from_raw(out) });
                kinds.push(name);
            }
        }
        if kinds.is_empty() {
            "unknown interface".into()
        } else {
            kinds.join("+")
        }
    }

    /// The chain's vtable and where its Present slots lead.
    ///
    /// # Safety
    /// `chain` is a live IDXGISwapChain.
    pub unsafe fn describe_chain(chain: *mut c_void) -> String {
        // SAFETY: the caller guarantees a live swap chain.
        unsafe {
            let vtable = *(chain as *const *const usize);
            let present = *vtable.add(PRESENT_SLOT);
            let present1 = *vtable.add(PRESENT1_SLOT);
            let hwnd = IDXGISwapChain::from_raw_borrowed(&chain)
                .and_then(|c| c.cast::<IDXGISwapChain1>().ok())
                .and_then(|c| c.GetHwnd().ok())
                .map_or("none".to_string(), |h| format!("{:#x}", h.0 as usize));
            format!(
                "chain {chain:p} vtable {vtable:p} (known chain vtable {:#x}), Present -> {}, \
                 Present1 -> {}, chain hwnd {hwnd}",
                CHAIN_VTABLE.load(Ordering::Acquire),
                module_of(present),
                module_of(present1),
            )
        }
    }

    static LAST_CHAIN: AtomicUsize = AtomicUsize::new(0);
    static SEEN_CHAINS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    /// Logs the first Present on each of the first few chains.
    pub fn first_present(method: &str, chain: *mut c_void) {
        let key = chain as usize;
        if LAST_CHAIN.swap(key, Ordering::Relaxed) == key {
            return;
        }
        let Ok(mut seen) = SEEN_CHAINS.lock() else {
            return;
        };
        if seen.contains(&key) || seen.len() >= 16 {
            return;
        }
        seen.push(key);
        drop(seen);
        let _ = guarded("present diagnostics", || {
            // SAFETY: DXGI called the hook with this live chain.
            let info = unsafe { describe_chain(chain) };
            log!("first {method} on thread {}: {info}", thread_id());
        });
    }

    /// Logs which graphics modules are loaded.
    pub fn log_graphics_modules(when: &str) {
        let names = [
            "dxgi.dll",
            "d3d11.dll",
            "d3d12.dll",
            "d3d12core.dll",
            "dcomp.dll",
            "d2d1.dll",
            "dwrite.dll",
            "vulkan-1.dll",
            "opengl32.dll",
            "libEGL.dll",
            "libGLESv2.dll",
            "atidxx64.dll",
            "amdxx64.dll",
            "amdxc64.dll",
            "amdihk64.dll",
            "amdenc64.dll",
            "nvwgf2umx.dll",
            "nvd3dumx.dll",
            "igd10iumd64.dll",
            "igd12umd64.dll",
            "GameOverlayRenderer64.dll",
            "RTSSHooks64.dll",
            "DiscordHook64.dll",
        ];
        let loaded: Vec<&str> = names
            .iter()
            .copied()
            // SAFETY: GetModuleHandleW takes no reference.
            .filter(|name| unsafe { GetModuleHandleW(&HSTRING::from(*name)) }.is_ok())
            .collect();
        log!("graphics modules {when}: {}", loaded.join(", "));
    }

    /// Checks one patched slot still points at our hook.
    fn check_slot(label: &str, vtable: usize, slot: usize, hook: usize, report: &mut Vec<String>) {
        if vtable == 0 {
            return;
        }
        // SAFETY: the vtable was live when patched and lives in a loaded
        // module's read-only data, which stays mapped.
        let current = unsafe { *(vtable as *const usize).add(slot) };
        if current != hook {
            report.push(format!(
                "{label} slot {slot} of vtable {vtable:#x} now -> {}",
                module_of(current)
            ));
        }
    }

    unsafe extern "system" fn enum_window(hwnd: HWND, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the Vec passed to EnumWindows below.
        let list = unsafe { &mut *(list.0 as *mut Vec<String>) };
        let mut pid = 0;
        // SAFETY: plain window queries on a live handle.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != std::process::id() || !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut class = [0u16; 128];
            let len = GetClassNameW(hwnd, &mut class) as usize;
            let mut rect = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rect);
            list.push(format!(
                "{:#x} \"{}\" {}x{}",
                hwnd.0 as usize,
                String::from_utf16_lossy(&class[..len]),
                rect.right - rect.left,
                rect.bottom - rect.top
            ));
        }
        BOOL(1)
    }

    fn log_windows() {
        let mut list: Vec<String> = Vec::new();
        // SAFETY: the callback only touches `list`, which outlives the call.
        unsafe {
            let _ = EnumWindows(Some(enum_window), LPARAM(&mut list as *mut _ as isize));
        }
        log!("visible top-level windows: {}", list.join("; "));
    }

    /// Reports, a few times after startup, how far the hooks got.
    pub fn watchdog() {
        let mut elapsed = 0;
        for at in [3u64, 10, 30, 90, 300] {
            std::thread::sleep(Duration::from_secs(at - elapsed));
            elapsed = at;
            let _ = guarded("watchdog", || {
                let mut report = Vec::new();
                let factory = FACTORY_VTABLE.load(Ordering::Acquire);
                check_slot(
                    "factory CreateSwapChain",
                    factory,
                    CREATE_SWAP_CHAIN_SLOT,
                    (hooked_create_swap_chain as CreateSwapChainFn) as usize,
                    &mut report,
                );
                check_slot(
                    "factory ForHwnd",
                    factory,
                    CREATE_SWAP_CHAIN_FOR_HWND_SLOT,
                    (hooked_create_swap_chain_for_hwnd as CreateSwapChainForHwndFn) as usize,
                    &mut report,
                );
                check_slot(
                    "factory ForComposition",
                    factory,
                    CREATE_SWAP_CHAIN_FOR_COMPOSITION_SLOT,
                    (hooked_create_swap_chain_for_composition as CreateSwapChainForCompositionFn)
                        as usize,
                    &mut report,
                );
                check_slot(
                    "media factory ForSurfaceHandle",
                    MEDIA_FACTORY_VTABLE.load(Ordering::Acquire),
                    CREATE_SWAP_CHAIN_FOR_SURFACE_HANDLE_SLOT,
                    (hooked_create_swap_chain_for_surface_handle
                        as CreateSwapChainForSurfaceHandleFn) as usize,
                    &mut report,
                );
                let chain = CHAIN_VTABLE.load(Ordering::Acquire);
                check_slot(
                    "chain Present",
                    chain,
                    PRESENT_SLOT,
                    (hooked_present as PresentFn) as usize,
                    &mut report,
                );
                check_slot(
                    "chain Present1",
                    chain,
                    PRESENT1_SLOT,
                    (hooked_present1 as Present1Fn) as usize,
                    &mut report,
                );
                check_slot(
                    "chain ResizeBuffers",
                    chain,
                    RESIZE_BUFFERS_SLOT,
                    (hooked_resize_buffers as ResizeBuffersFn) as usize,
                    &mut report,
                );
                let slots = if report.is_empty() {
                    "all patched slots intact".to_string()
                } else {
                    format!("SLOTS OVERWRITTEN: {}", report.join("; "))
                };
                log!(
                    "watchdog +{at}s: factory hits {} (app {}), Present {}, Present1 {}; {}; {slots}",
                    FACTORY_HITS.load(Ordering::Relaxed),
                    APP_CHAINS.load(Ordering::Relaxed),
                    PRESENT_CALLS.load(Ordering::Relaxed),
                    PRESENT1_CALLS.load(Ordering::Relaxed),
                    crate::imports::summary(),
                );
                if at <= 30 {
                    log_graphics_modules(&format!("at +{at}s"));
                    log_windows();
                }
            });
        }
    }
}
