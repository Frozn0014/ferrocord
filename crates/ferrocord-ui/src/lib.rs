//! Ferrocord's in-process UI layer.
//!
//! Loaded into a GPUI app (Discord Phoenix, or `tools/gpui-testbed` while
//! developing), it hooks the D3D11 swap chain's `Present` and `ResizeBuffers`
//! and draws on the back buffer before each frame goes out, and subclasses the
//! app's windows to take the pointer input meant for what it draws. The UI
//! itself is egui. A named pipe to the proxy (`link`) carries what the proxy
//! knows, such as deleted and edited messages. See `docs/ui-overlay-plan.md`.
//!
//! Everything is Windows-only. On other targets this builds to an empty
//! library, so the workspace still checks there.

mod config;
#[cfg(windows)]
mod guard;
#[cfg(windows)]
mod gui;
mod history;
#[cfg(windows)]
mod hooks;
#[cfg(windows)]
mod input;
#[cfg(windows)]
mod link;
#[cfg(windows)]
mod log;
#[cfg(windows)]
mod overlay;
#[cfg(windows)]
mod render;
mod routing;
#[cfg(windows)]
mod window;

#[cfg(windows)]
mod entry {
    use std::ffi::c_void;

    use windows::Win32::Foundation::{HINSTANCE, HMODULE};
    use windows::Win32::System::LibraryLoader::{
        DisableThreadLibraryCalls, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
        GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
    };
    use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
    use windows::core::{BOOL, PCWSTR};

    /// Starts the threads that install the hooks and connect to the proxy.
    /// Nothing else runs under the loader lock.
    #[unsafe(no_mangle)]
    extern "system" fn DllMain(module: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
        if reason == DLL_PROCESS_ATTACH {
            // SAFETY: `module` is this DLL's handle, as the loader passed it.
            unsafe {
                let _ = DisableThreadLibraryCalls(HMODULE(module.0));
            }
            pin();
            std::thread::spawn(crate::hooks::install);
            crate::link::start();
        }
        BOOL(1)
    }

    /// Keeps the DLL loaded for the life of the process: the patched vtable
    /// points into it, so unloading it would crash the next `Present`.
    fn pin() {
        let mut module = HMODULE::default();
        // SAFETY: with FROM_ADDRESS the "name" is any address inside this
        // module; `pin` itself is one.
        unsafe {
            let _ = GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                PCWSTR(pin as *const () as *const u16),
                &mut module,
            );
        }
    }
}
