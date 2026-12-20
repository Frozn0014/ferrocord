//! Diagnostic hooks on the host executable's own imports of the graphics
//! entry points (DXGI factory creation, D3D11/D3D12 device creation and
//! DirectComposition device creation).
//!
//! These only log and forward. They show which factory, device and
//! composition objects the app actually makes, and whether its factory shares
//! the vtable `hooks` patched. The executable's import table is resolved by
//! the time `install` runs, because the launcher loads us into the suspended
//! process before any of the app's own code has run.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Dxgi::IDXGIFactory2;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
use windows::core::{GUID, HRESULT, IUnknown, Interface};

use crate::guard::guarded;
use crate::hooks::FACTORY_VTABLE;
use crate::hooks::diag::{module_of, thread_id};
use crate::log::log;

type CreateFactory1Fn = unsafe extern "system" fn(*const GUID, *mut *mut c_void) -> HRESULT;
type CreateFactory2Fn = unsafe extern "system" fn(u32, *const GUID, *mut *mut c_void) -> HRESULT;
type D3D11CreateDeviceFn = unsafe extern "system" fn(
    *mut c_void,
    i32,
    *mut c_void,
    u32,
    *const i32,
    u32,
    u32,
    *mut *mut c_void,
    *mut i32,
    *mut *mut c_void,
) -> HRESULT;
type D3D12CreateDeviceFn =
    unsafe extern "system" fn(*mut c_void, i32, *const GUID, *mut *mut c_void) -> HRESULT;
type DCompCreateFn =
    unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;

static ORIGINAL_CREATE_FACTORY1: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_CREATE_FACTORY2: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_D3D11_CREATE_DEVICE: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_D3D12_CREATE_DEVICE: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_DCOMP_CREATE_DEVICE: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_DCOMP_CREATE_DEVICE2: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_DCOMP_CREATE_DEVICE3: AtomicUsize = AtomicUsize::new(0);

/// Patches the executable's import address table entries for the graphics
/// entry points.
pub fn install() {
    let hooks: [(&str, &str, usize, &AtomicUsize); 7] = [
        (
            "dxgi.dll",
            "CreateDXGIFactory1",
            hooked_create_factory1 as CreateFactory1Fn as usize,
            &ORIGINAL_CREATE_FACTORY1,
        ),
        (
            "dxgi.dll",
            "CreateDXGIFactory2",
            hooked_create_factory2 as CreateFactory2Fn as usize,
            &ORIGINAL_CREATE_FACTORY2,
        ),
        (
            "d3d11.dll",
            "D3D11CreateDevice",
            hooked_d3d11_create_device as D3D11CreateDeviceFn as usize,
            &ORIGINAL_D3D11_CREATE_DEVICE,
        ),
        (
            "d3d12.dll",
            "D3D12CreateDevice",
            hooked_d3d12_create_device as D3D12CreateDeviceFn as usize,
            &ORIGINAL_D3D12_CREATE_DEVICE,
        ),
        (
            "dcomp.dll",
            "DCompositionCreateDevice",
            hooked_dcomp_create_device as DCompCreateFn as usize,
            &ORIGINAL_DCOMP_CREATE_DEVICE,
        ),
        (
            "dcomp.dll",
            "DCompositionCreateDevice2",
            hooked_dcomp_create_device2 as DCompCreateFn as usize,
            &ORIGINAL_DCOMP_CREATE_DEVICE2,
        ),
        (
            "dcomp.dll",
            "DCompositionCreateDevice3",
            hooked_dcomp_create_device3 as DCompCreateFn as usize,
            &ORIGINAL_DCOMP_CREATE_DEVICE3,
        ),
    ];
    // SAFETY: a null name gives the executable's own module.
    let Ok(exe) = (unsafe { GetModuleHandleW(None) }) else {
        log!("import hooks: no executable module");
        return;
    };
    let mut patched = Vec::new();
    // SAFETY: `exe` is the loaded executable image; `for_each_import` only
    // reads its headers and import table.
    unsafe {
        for_each_import(exe, |dll, name, slot| {
            for (want_dll, want_name, hook, original) in &hooks {
                if dll.eq_ignore_ascii_case(want_dll) && name == *want_name {
                    let current = slot.read();
                    if current == *hook {
                        continue;
                    }
                    let mut old = PAGE_PROTECTION_FLAGS::default();
                    if VirtualProtect(slot as *const c_void, 8, PAGE_READWRITE, &mut old).is_err() {
                        log!("import hooks: couldn't unprotect {want_name}");
                        continue;
                    }
                    original.store(current, Ordering::Release);
                    slot.write(*hook);
                    let _ = VirtualProtect(slot as *const c_void, 8, old, &mut old);
                    patched.push(format!("{want_name} (was {})", module_of(current)));
                }
            }
        });
    }
    log!("import hooks on executable: {}", patched.join(", "));
}

/// Calls `f(dll, function, iat_slot)` for each by-name import of `module`.
///
/// # Safety
/// `module` must be a loaded PE32+ image.
unsafe fn for_each_import(module: HMODULE, mut f: impl FnMut(&str, &str, *mut usize)) {
    let base = module.0 as usize;
    // SAFETY: offsets follow the PE32+ layout of a mapped image.
    unsafe {
        let read_u32 = |at: usize| (at as *const u32).read_unaligned();
        let nt = base + read_u32(base + 0x3c) as usize;
        let optional = nt + 24;
        if (optional as *const u16).read_unaligned() != 0x20b {
            return;
        }
        let import_rva = read_u32(optional + 112 + 8) as usize;
        if import_rva == 0 {
            return;
        }
        let mut descriptor = base + import_rva;
        loop {
            let name_rva = read_u32(descriptor + 12) as usize;
            if name_rva == 0 {
                break;
            }
            let dll = c_str(base + name_rva);
            let mut lookup = read_u32(descriptor) as usize;
            let first_thunk = read_u32(descriptor + 16) as usize;
            if lookup == 0 {
                lookup = first_thunk;
            }
            let mut index = 0;
            loop {
                let entry = ((base + lookup) as *const u64).add(index).read_unaligned();
                if entry == 0 {
                    break;
                }
                if entry & (1 << 63) == 0 {
                    let name = c_str(base + (entry as usize & 0x7fff_ffff) + 2);
                    let slot = ((base + first_thunk) as *mut usize).add(index);
                    f(&dll, &name, slot);
                }
                index += 1;
            }
            descriptor += 20;
        }
    }
}

/// # Safety
/// `at` must point at a NUL-terminated string.
unsafe fn c_str(at: usize) -> String {
    // SAFETY: as the caller guarantees.
    unsafe {
        std::ffi::CStr::from_ptr(at as *const std::ffi::c_char)
            .to_string_lossy()
            .into_owned()
    }
}

/// An object's address, its vtable and the module that vtable lives in.
///
/// # Safety
/// `object` is a live COM object or null.
unsafe fn describe(object: *mut c_void) -> String {
    if object.is_null() {
        return "null".into();
    }
    // SAFETY: a live COM object's first field is its vtable pointer.
    let vtable = unsafe { *(object as *const usize) };
    format!("{object:p} vtable {vtable:#x} ({})", module_of(vtable))
}

/// Logs a factory the app made, and whether it shares the patched vtable.
///
/// # Safety
/// `factory` is a live DXGI factory or null.
unsafe fn log_factory(
    call: &str,
    flags: Option<u32>,
    riid: *const GUID,
    factory: *mut c_void,
    result: HRESULT,
) {
    let _ = guarded("factory import diagnostics", || {
        let patched = FACTORY_VTABLE.load(Ordering::Acquire);
        // SAFETY: as the caller guarantees.
        let object = unsafe { describe(factory) };
        let mut factory2 = "-".to_string();
        if !factory.is_null() {
            // SAFETY: `factory` is live; the cast takes its own reference.
            if let Some(unknown) = unsafe { IUnknown::from_raw_borrowed(&factory) }
                && let Ok(f2) = unknown.cast::<IDXGIFactory2>()
            {
                // SAFETY: as above.
                let vtable = unsafe { *(f2.as_raw() as *const usize) };
                factory2 = format!(
                    "IDXGIFactory2 {:p} vtable {vtable:#x} ({})",
                    f2.as_raw(),
                    if vtable == patched {
                        "SAME as patched"
                    } else {
                        "DIFFERENT from patched"
                    }
                );
            }
        }
        // SAFETY: `riid` is the caller's interface ID or null.
        let riid = unsafe { riid.as_ref() }.map_or("null".into(), |g| format!("{g:?}"));
        log!(
            "app {call}(flags {}, riid {riid}) on thread {} -> {:#010x}: {object}; {factory2}; \
             patched factory vtable {patched:#x}",
            flags.map_or("-".into(), |f| format!("{f:#x}")),
            thread_id(),
            result.0 as u32,
        );
    });
}

unsafe extern "system" fn hooked_create_factory1(
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: saved from the import slot before it was patched.
    let original: CreateFactory1Fn =
        unsafe { std::mem::transmute(ORIGINAL_CREATE_FACTORY1.load(Ordering::Acquire)) };
    let result = unsafe { original(riid, out) };
    let factory = if result.0 >= 0 && !out.is_null() {
        unsafe { *out }
    } else {
        std::ptr::null_mut()
    };
    unsafe { log_factory("CreateDXGIFactory1", None, riid, factory, result) };
    result
}

unsafe extern "system" fn hooked_create_factory2(
    flags: u32,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: saved from the import slot before it was patched.
    let original: CreateFactory2Fn =
        unsafe { std::mem::transmute(ORIGINAL_CREATE_FACTORY2.load(Ordering::Acquire)) };
    let result = unsafe { original(flags, riid, out) };
    let factory = if result.0 >= 0 && !out.is_null() {
        unsafe { *out }
    } else {
        std::ptr::null_mut()
    };
    unsafe { log_factory("CreateDXGIFactory2", Some(flags), riid, factory, result) };
    result
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn hooked_d3d11_create_device(
    adapter: *mut c_void,
    driver_type: i32,
    software: *mut c_void,
    flags: u32,
    feature_levels: *const i32,
    level_count: u32,
    sdk_version: u32,
    device: *mut *mut c_void,
    feature_level: *mut i32,
    context: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: saved from the import slot before it was patched.
    let original: D3D11CreateDeviceFn =
        unsafe { std::mem::transmute(ORIGINAL_D3D11_CREATE_DEVICE.load(Ordering::Acquire)) };
    let result = unsafe {
        original(
            adapter,
            driver_type,
            software,
            flags,
            feature_levels,
            level_count,
            sdk_version,
            device,
            feature_level,
            context,
        )
    };
    let _ = guarded("d3d11 import diagnostics", || {
        let made = if result.0 >= 0 && !device.is_null() {
            // SAFETY: on success the out pointer holds a live device.
            unsafe { describe(*device) }
        } else {
            "no device".into()
        };
        let level = if feature_level.is_null() {
            0
        } else {
            unsafe { *feature_level }
        };
        log!(
            "app D3D11CreateDevice(adapter {adapter:p}, driver {driver_type}, flags {flags:#x}) on \
             thread {} -> {:#010x}: {made}, feature level {level:#x}",
            thread_id(),
            result.0 as u32,
        );
    });
    result
}

unsafe extern "system" fn hooked_d3d12_create_device(
    adapter: *mut c_void,
    min_level: i32,
    riid: *const GUID,
    device: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: saved from the import slot before it was patched.
    let original: D3D12CreateDeviceFn =
        unsafe { std::mem::transmute(ORIGINAL_D3D12_CREATE_DEVICE.load(Ordering::Acquire)) };
    let result = unsafe { original(adapter, min_level, riid, device) };
    let _ = guarded("d3d12 import diagnostics", || {
        // A null out pointer is the documented "can this adapter do D3D12?" probe.
        let made = if device.is_null() {
            "capability probe (null out pointer)".to_string()
        } else if result.0 >= 0 {
            // SAFETY: on success the out pointer holds a live device.
            unsafe { describe(*device) }
        } else {
            "no device".into()
        };
        log!(
            "app D3D12CreateDevice(adapter {adapter:p}, min level {min_level:#x}) on thread {} -> \
             {:#010x}: {made}",
            thread_id(),
            result.0 as u32,
        );
    });
    result
}

unsafe fn dcomp(
    name: &str,
    original: &AtomicUsize,
    device: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: saved from the import slot before it was patched.
    let original: DCompCreateFn = unsafe { std::mem::transmute(original.load(Ordering::Acquire)) };
    let result = unsafe { original(device, iid, out) };
    let _ = guarded("dcomp import diagnostics", || {
        let made = if result.0 >= 0 && !out.is_null() {
            // SAFETY: on success the out pointer holds a live device.
            unsafe { describe(*out) }
        } else {
            "no device".into()
        };
        // SAFETY: `iid` is the caller's interface ID or null.
        let iid = unsafe { iid.as_ref() }.map_or("null".into(), |g| format!("{g:?}"));
        // SAFETY: `device` is the caller's rendering device or null.
        let rendering = unsafe { describe(device) };
        log!(
            "app {name}(rendering device {rendering}, iid {iid}) on thread {} -> {:#010x}: {made}",
            thread_id(),
            result.0 as u32,
        );
    });
    // SAFETY: `iid` is the caller's interface ID or null; on success `*out`
    // is a live object of that interface.
    unsafe {
        if result.0 >= 0
            && !out.is_null()
            && iid.as_ref() == Some(&probe::IID_IDCOMPOSITION_DESKTOP_DEVICE)
        {
            let _ = guarded("dcomp probe", || probe::hook_desktop_device(*out));
        }
    }
    result
}

/// Summary counters for the watchdog.
pub fn summary() -> String {
    probe::summary()
}

/// Log-only hooks on the app's DirectComposition desktop device and the
/// surfaces it makes, to see whether frames go through composition surfaces
/// (`BeginDraw`/`EndDraw`) rather than a swap chain.
mod probe {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use windows::Win32::Foundation::{HANDLE, HWND, POINT, RECT};
    use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
    use windows::core::{BOOL, GUID, HRESULT};

    use super::describe;
    use crate::guard::guarded;
    use crate::hooks::diag::{module_of, thread_id};
    use crate::log::log;

    pub const IID_IDCOMPOSITION_DESKTOP_DEVICE: GUID =
        GUID::from_u128(0x5f4633fe_1e08_4cb8_8c75_ce24333f5602);

    // IDCompositionDevice2: IUnknown (0-2), Commit 3, WaitForCommitCompletion
    // 4, GetFrameStatistics 5, CreateVisual 6, CreateSurfaceFactory 7,
    // CreateSurface 8, CreateVirtualSurface 9, ... CreateAnimation 23.
    // IDCompositionDesktopDevice adds CreateTargetForHwnd 24,
    // CreateSurfaceFromHandle 25, CreateSurfaceFromHwnd 26.
    const COMMIT: usize = 3;
    const CREATE_SURFACE_FACTORY: usize = 7;
    const CREATE_SURFACE: usize = 8;
    const CREATE_VIRTUAL_SURFACE: usize = 9;
    const CREATE_TARGET_FOR_HWND: usize = 24;
    const CREATE_SURFACE_FROM_HANDLE: usize = 25;
    // IDCompositionSurface: BeginDraw 3, EndDraw 4.
    const BEGIN_DRAW: usize = 3;
    const END_DRAW: usize = 4;

    type CommitFn = unsafe extern "system" fn(*mut c_void) -> HRESULT;
    type CreateSurfaceFn =
        unsafe extern "system" fn(*mut c_void, u32, u32, i32, i32, *mut *mut c_void) -> HRESULT;
    type CreateSurfaceFactoryFn =
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT;
    type CreateTargetFn =
        unsafe extern "system" fn(*mut c_void, HWND, BOOL, *mut *mut c_void) -> HRESULT;
    type CreateFromHandleFn =
        unsafe extern "system" fn(*mut c_void, HANDLE, *mut *mut c_void) -> HRESULT;
    type BeginDrawFn = unsafe extern "system" fn(
        *mut c_void,
        *const RECT,
        *const GUID,
        *mut *mut c_void,
        *mut POINT,
    ) -> HRESULT;
    type EndDrawFn = unsafe extern "system" fn(*mut c_void) -> HRESULT;

    static DEVICE_VTABLE: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL_COMMIT: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL_CREATE_SURFACE_FACTORY: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL_CREATE_SURFACE: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL_CREATE_VIRTUAL_SURFACE: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL_CREATE_TARGET: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL_CREATE_FROM_HANDLE: AtomicUsize = AtomicUsize::new(0);
    static SURFACE_VTABLE: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL_BEGIN_DRAW: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL_END_DRAW: AtomicUsize = AtomicUsize::new(0);

    static COMMITS: AtomicU64 = AtomicU64::new(0);
    static SURFACES: AtomicU64 = AtomicU64::new(0);
    static VIRTUAL_SURFACES: AtomicU64 = AtomicU64::new(0);
    static BEGIN_DRAWS: AtomicU64 = AtomicU64::new(0);
    static END_DRAWS: AtomicU64 = AtomicU64::new(0);

    pub fn summary() -> String {
        format!(
            "dcomp: commits {}, surfaces {}, virtual surfaces {}, BeginDraw {}, EndDraw {}",
            COMMITS.load(Ordering::Relaxed),
            SURFACES.load(Ordering::Relaxed),
            VIRTUAL_SURFACES.load(Ordering::Relaxed),
            BEGIN_DRAWS.load(Ordering::Relaxed),
            END_DRAWS.load(Ordering::Relaxed),
        )
    }

    /// # Safety
    /// `vtable` is a live vtable with at least `slot + 1` entries.
    unsafe fn patch(vtable: usize, slot: usize, hook: usize, original: &AtomicUsize) {
        // SAFETY: as the caller guarantees.
        unsafe {
            let entry = (vtable as *mut usize).add(slot);
            let current = entry.read();
            if current == hook {
                return;
            }
            let mut old = PAGE_PROTECTION_FLAGS::default();
            if VirtualProtect(entry as *const c_void, 8, PAGE_READWRITE, &mut old).is_err() {
                log!("dcomp probe: couldn't unprotect slot {slot} of {vtable:#x}");
                return;
            }
            original.store(current, Ordering::Release);
            entry.write(hook);
            let _ = VirtualProtect(entry as *const c_void, 8, old, &mut old);
        }
    }

    /// # Safety
    /// `device` is a live IDCompositionDesktopDevice.
    pub unsafe fn hook_desktop_device(device: *mut c_void) {
        // SAFETY: as the caller guarantees.
        unsafe {
            let vtable = *(device as *const usize);
            let known = DEVICE_VTABLE.load(Ordering::Acquire);
            if known == vtable {
                return;
            }
            if known != 0 {
                log!("dcomp probe: second device vtable {vtable:#x}; not hooking it");
                return;
            }
            DEVICE_VTABLE.store(vtable, Ordering::Release);
            patch(
                vtable,
                COMMIT,
                hooked_commit as CommitFn as usize,
                &ORIGINAL_COMMIT,
            );
            patch(
                vtable,
                CREATE_SURFACE_FACTORY,
                hooked_create_surface_factory as CreateSurfaceFactoryFn as usize,
                &ORIGINAL_CREATE_SURFACE_FACTORY,
            );
            patch(
                vtable,
                CREATE_SURFACE,
                hooked_create_surface as CreateSurfaceFn as usize,
                &ORIGINAL_CREATE_SURFACE,
            );
            patch(
                vtable,
                CREATE_VIRTUAL_SURFACE,
                hooked_create_virtual_surface as CreateSurfaceFn as usize,
                &ORIGINAL_CREATE_VIRTUAL_SURFACE,
            );
            patch(
                vtable,
                CREATE_TARGET_FOR_HWND,
                hooked_create_target as CreateTargetFn as usize,
                &ORIGINAL_CREATE_TARGET,
            );
            patch(
                vtable,
                CREATE_SURFACE_FROM_HANDLE,
                hooked_create_from_handle as CreateFromHandleFn as usize,
                &ORIGINAL_CREATE_FROM_HANDLE,
            );
            log!(
                "dcomp probe: desktop device vtable {vtable:#x} hooked (Commit was {}, \
                 CreateSurface was {})",
                module_of(ORIGINAL_COMMIT.load(Ordering::Acquire)),
                module_of(ORIGINAL_CREATE_SURFACE.load(Ordering::Acquire)),
            );
        }
    }

    /// # Safety
    /// `surface` is a live IDCompositionSurface (or virtual surface).
    unsafe fn hook_surface(surface: *mut c_void) {
        // SAFETY: as the caller guarantees.
        unsafe {
            let vtable = *(surface as *const usize);
            let known = SURFACE_VTABLE.load(Ordering::Acquire);
            if known == vtable {
                return;
            }
            if known != 0 {
                log!("dcomp probe: another surface vtable {vtable:#x}; not hooking it");
                return;
            }
            SURFACE_VTABLE.store(vtable, Ordering::Release);
            patch(
                vtable,
                BEGIN_DRAW,
                hooked_begin_draw as BeginDrawFn as usize,
                &ORIGINAL_BEGIN_DRAW,
            );
            patch(
                vtable,
                END_DRAW,
                hooked_end_draw as EndDrawFn as usize,
                &ORIGINAL_END_DRAW,
            );
            log!("dcomp probe: surface vtable {vtable:#x} hooked for BeginDraw/EndDraw");
        }
    }

    unsafe extern "system" fn hooked_commit(this: *mut c_void) -> HRESULT {
        let n = COMMITS.fetch_add(1, Ordering::Relaxed);
        if n < 3 {
            log!("dcomp Commit #{n} on thread {}", thread_id());
        }
        // SAFETY: saved from the slot before it was patched.
        let original: CommitFn =
            unsafe { std::mem::transmute(ORIGINAL_COMMIT.load(Ordering::Acquire)) };
        unsafe { original(this) }
    }

    unsafe extern "system" fn hooked_create_surface_factory(
        this: *mut c_void,
        rendering: *mut c_void,
        out: *mut *mut c_void,
    ) -> HRESULT {
        // SAFETY: saved from the slot before it was patched.
        let original: CreateSurfaceFactoryFn =
            unsafe { std::mem::transmute(ORIGINAL_CREATE_SURFACE_FACTORY.load(Ordering::Acquire)) };
        let result = unsafe { original(this, rendering, out) };
        let _ = guarded("dcomp probe", || {
            // SAFETY: live objects or null.
            let (r, made) = unsafe {
                (
                    describe(rendering),
                    if result.0 >= 0 && !out.is_null() {
                        describe(*out)
                    } else {
                        "none".into()
                    },
                )
            };
            log!(
                "dcomp CreateSurfaceFactory(rendering device {r}) on thread {} -> {:#010x}: {made}",
                thread_id(),
                result.0 as u32
            );
        });
        if result.0 >= 0 && !out.is_null() {
            // SAFETY: on success the out pointer holds a live surface factory.
            let _ = guarded("dcomp probe", || unsafe { hook_surface_factory(*out) });
        }
        result
    }

    // IDCompositionSurfaceFactory: IUnknown (0-2), CreateSurface 3,
    // CreateVirtualSurface 4.
    const FACTORY_CREATE_SURFACE: usize = 3;
    const FACTORY_CREATE_VIRTUAL_SURFACE: usize = 4;
    static SURFACE_FACTORY_VTABLE: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL_FACTORY_CREATE_SURFACE: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL_FACTORY_CREATE_VIRTUAL_SURFACE: AtomicUsize = AtomicUsize::new(0);

    /// # Safety
    /// `factory` is a live IDCompositionSurfaceFactory.
    unsafe fn hook_surface_factory(factory: *mut c_void) {
        // SAFETY: as the caller guarantees.
        unsafe {
            let vtable = *(factory as *const usize);
            let known = SURFACE_FACTORY_VTABLE.load(Ordering::Acquire);
            if known == vtable {
                return;
            }
            if known != 0 {
                log!("dcomp probe: another surface factory vtable {vtable:#x}; not hooking it");
                return;
            }
            SURFACE_FACTORY_VTABLE.store(vtable, Ordering::Release);
            patch(
                vtable,
                FACTORY_CREATE_SURFACE,
                hooked_factory_create_surface as CreateSurfaceFn as usize,
                &ORIGINAL_FACTORY_CREATE_SURFACE,
            );
            patch(
                vtable,
                FACTORY_CREATE_VIRTUAL_SURFACE,
                hooked_factory_create_virtual_surface as CreateSurfaceFn as usize,
                &ORIGINAL_FACTORY_CREATE_VIRTUAL_SURFACE,
            );
            log!("dcomp probe: surface factory vtable {vtable:#x} hooked");
        }
    }

    unsafe extern "system" fn hooked_factory_create_surface(
        this: *mut c_void,
        width: u32,
        height: u32,
        format: i32,
        alpha: i32,
        out: *mut *mut c_void,
    ) -> HRESULT {
        unsafe {
            create_surface(
                "SurfaceFactory::CreateSurface",
                &ORIGINAL_FACTORY_CREATE_SURFACE,
                &SURFACES,
                this,
                width,
                height,
                format,
                alpha,
                out,
            )
        }
    }

    unsafe extern "system" fn hooked_factory_create_virtual_surface(
        this: *mut c_void,
        width: u32,
        height: u32,
        format: i32,
        alpha: i32,
        out: *mut *mut c_void,
    ) -> HRESULT {
        let result = unsafe {
            create_surface(
                "SurfaceFactory::CreateVirtualSurface",
                &ORIGINAL_FACTORY_CREATE_VIRTUAL_SURFACE,
                &VIRTUAL_SURFACES,
                this,
                width,
                height,
                format,
                alpha,
                out,
            )
        };
        // Phoenix makes its window's surface here, not on the device.
        if result.0 >= 0 && !out.is_null() {
            // SAFETY: on success the out pointer holds the new surface.
            crate::mirror::surface_made(unsafe { *out });
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn create_surface(
        kind: &str,
        original: &AtomicUsize,
        counter: &AtomicU64,
        this: *mut c_void,
        width: u32,
        height: u32,
        format: i32,
        alpha: i32,
        out: *mut *mut c_void,
    ) -> HRESULT {
        // SAFETY: saved from the slot before it was patched.
        let original: CreateSurfaceFn =
            unsafe { std::mem::transmute(original.load(Ordering::Acquire)) };
        let result = unsafe { original(this, width, height, format, alpha, out) };
        let n = counter.fetch_add(1, Ordering::Relaxed);
        let surface = if result.0 >= 0 && !out.is_null() {
            // SAFETY: on success the out pointer holds a live surface.
            unsafe { *out }
        } else {
            std::ptr::null_mut()
        };
        if n < 8 {
            let _ = guarded("dcomp probe", || {
                // SAFETY: a live surface or null.
                let made = unsafe { describe(surface) };
                log!(
                    "dcomp {kind} #{n} {width}x{height} format {format} alpha {alpha} on thread \
                     {} -> {:#010x}: {made}",
                    thread_id(),
                    result.0 as u32
                );
            });
        }
        if !surface.is_null() {
            // SAFETY: a live surface.
            let _ = guarded("dcomp probe", || unsafe { hook_surface(surface) });
        }
        result
    }

    unsafe extern "system" fn hooked_create_surface(
        this: *mut c_void,
        width: u32,
        height: u32,
        format: i32,
        alpha: i32,
        out: *mut *mut c_void,
    ) -> HRESULT {
        unsafe {
            create_surface(
                "CreateSurface",
                &ORIGINAL_CREATE_SURFACE,
                &SURFACES,
                this,
                width,
                height,
                format,
                alpha,
                out,
            )
        }
    }

    unsafe extern "system" fn hooked_create_virtual_surface(
        this: *mut c_void,
        width: u32,
        height: u32,
        format: i32,
        alpha: i32,
        out: *mut *mut c_void,
    ) -> HRESULT {
        let result = unsafe {
            create_surface(
                "CreateVirtualSurface",
                &ORIGINAL_CREATE_VIRTUAL_SURFACE,
                &VIRTUAL_SURFACES,
                this,
                width,
                height,
                format,
                alpha,
                out,
            )
        };
        if result.0 >= 0 && !out.is_null() {
            // SAFETY: on success the out pointer holds the new surface.
            crate::mirror::surface_made(unsafe { *out });
        }
        result
    }

    unsafe extern "system" fn hooked_create_target(
        this: *mut c_void,
        hwnd: HWND,
        topmost: BOOL,
        out: *mut *mut c_void,
    ) -> HRESULT {
        // SAFETY: saved from the slot before it was patched.
        let original: CreateTargetFn =
            unsafe { std::mem::transmute(ORIGINAL_CREATE_TARGET.load(Ordering::Acquire)) };
        let result = unsafe { original(this, hwnd, topmost, out) };
        log!(
            "dcomp CreateTargetForHwnd(hwnd {:#x}, topmost {}) on thread {} -> {:#010x}",
            hwnd.0 as usize,
            topmost.as_bool(),
            thread_id(),
            result.0 as u32
        );
        if result.0 >= 0 && !out.is_null() {
            let hwnd = hwnd.0 as isize;
            let topmost = topmost.as_bool();
            // SAFETY: on success the out pointer holds a live target of
            // this device.
            let _ = guarded("layer target", || unsafe {
                crate::layer::on_target(this, hwnd, topmost, *out)
            });
        }
        result
    }

    unsafe extern "system" fn hooked_create_from_handle(
        this: *mut c_void,
        handle: HANDLE,
        out: *mut *mut c_void,
    ) -> HRESULT {
        // SAFETY: saved from the slot before it was patched.
        let original: CreateFromHandleFn =
            unsafe { std::mem::transmute(ORIGINAL_CREATE_FROM_HANDLE.load(Ordering::Acquire)) };
        let result = unsafe { original(this, handle, out) };
        log!(
            "dcomp CreateSurfaceFromHandle(handle {:#x}) on thread {} -> {:#010x}",
            handle.0 as usize,
            thread_id(),
            result.0 as u32
        );
        result
    }

    unsafe extern "system" fn hooked_begin_draw(
        this: *mut c_void,
        rect: *const RECT,
        iid: *const GUID,
        object: *mut *mut c_void,
        offset: *mut POINT,
    ) -> HRESULT {
        // SAFETY: saved from the slot before it was patched.
        let original: BeginDrawFn =
            unsafe { std::mem::transmute(ORIGINAL_BEGIN_DRAW.load(Ordering::Acquire)) };
        let result = unsafe { original(this, rect, iid, object, offset) };
        if result.0 >= 0 {
            // SAFETY: the caller's arguments, and what BeginDraw returned.
            let _ = guarded("mirror began", || unsafe {
                crate::mirror::began(this, rect, iid, object, offset)
            });
        }
        let n = BEGIN_DRAWS.fetch_add(1, Ordering::Relaxed);
        if n < 6 {
            let _ = guarded("dcomp probe", || {
                // SAFETY: the caller's arguments, valid or null.
                let (rect, iid, off, made) = unsafe {
                    (
                        rect.as_ref().map_or("whole surface".into(), |r| {
                            format!("({},{})-({},{})", r.left, r.top, r.right, r.bottom)
                        }),
                        iid.as_ref().map_or("null".into(), |g| format!("{g:?}")),
                        offset
                            .as_ref()
                            .map_or("-".into(), |p| format!("({},{})", p.x, p.y)),
                        if result.0 >= 0 && !object.is_null() {
                            describe(*object)
                        } else {
                            "none".into()
                        },
                    )
                };
                log!(
                    "dcomp BeginDraw #{n} on surface {this:p} thread {}: rect {rect}, iid {iid} \
                     -> {:#010x}: {made}, offset {off}",
                    thread_id(),
                    result.0 as u32
                );
            });
        }
        result
    }

    unsafe extern "system" fn hooked_end_draw(this: *mut c_void) -> HRESULT {
        END_DRAWS.fetch_add(1, Ordering::Relaxed);
        // Before EndDraw, while the texture BeginDraw gave is still ours.
        let drew = guarded("mirror copy", || crate::mirror::ending(this)).flatten();
        // SAFETY: saved from the slot before it was patched.
        let original: EndDrawFn =
            unsafe { std::mem::transmute(ORIGINAL_END_DRAW.load(Ordering::Acquire)) };
        let result = unsafe { original(this) };
        let _ = guarded("layer app drew", crate::layer::app_drew);
        if let Some(rect) = drew {
            let _ = guarded("tint app drew", || crate::tint::app_drew(rect));
            let _ = guarded("shift app drew", || crate::shift::app_drew(rect));
        }
        result
    }
}

unsafe extern "system" fn hooked_dcomp_create_device(
    device: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe {
        dcomp(
            "DCompositionCreateDevice",
            &ORIGINAL_DCOMP_CREATE_DEVICE,
            device,
            iid,
            out,
        )
    }
}

unsafe extern "system" fn hooked_dcomp_create_device2(
    device: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe {
        dcomp(
            "DCompositionCreateDevice2",
            &ORIGINAL_DCOMP_CREATE_DEVICE2,
            device,
            iid,
            out,
        )
    }
}

unsafe extern "system" fn hooked_dcomp_create_device3(
    device: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe {
        dcomp(
            "DCompositionCreateDevice3",
            &ORIGINAL_DCOMP_CREATE_DEVICE3,
            device,
            iid,
            out,
        )
    }
}
