//! Ferrocord's in-process UI layer.
//!
//! Loaded into a GPUI app (Discord Phoenix, or `tools/gpui-testbed` while
//! developing), it draws on the app's window one of two ways. Where the app
//! presents a swap chain (the testbed), it hooks `Present` and `ResizeBuffers`
//! and draws on the back buffer before each frame goes out. Where the app
//! draws into DirectComposition surfaces instead (Phoenix), it puts a
//! composition layer of its own above the app's content (`layer`) and draws
//! there. Either way it subclasses the
//! app's windows to take the pointer input meant for what it draws. The UI
//! itself is egui. A named pipe to the proxy (`link`) carries what the proxy
//! knows, such as deleted and edited messages. A theme (`theme`, `recolor`)
//! can recolour the app's frames. Buttons dock next to the app's own
//! controls, found through UI Automation (`anchor`, `dock`). Deleted
//! messages kept on screen get red text, drawn from a copy of what the app
//! drew (`mirror`, `tint`). See
//! `docs/ui-overlay-plan.md`.
//!
//! That's Windows. On Linux, where Phoenix draws with Vulkan, `linux` does
//! the same job in its own way and shares the rest. On other targets this
//! builds to an empty library, so the workspace still checks there.

#[cfg(any(windows, target_os = "linux"))]
mod anchor;
#[cfg(windows)]
mod clipboard;
#[cfg(target_os = "linux")]
use linux::clipboard;
mod config;
mod dock;
mod font;
#[cfg(any(windows, target_os = "linux"))]
mod guard;
#[cfg(any(windows, target_os = "linux"))]
mod gui;
mod history;
#[cfg(windows)]
mod hooks;
#[cfg(windows)]
mod imports;
#[cfg(windows)]
mod input;
#[cfg(windows)]
mod layer;
#[cfg(any(windows, target_os = "linux"))]
mod layout;
#[cfg(any(windows, target_os = "linux"))]
mod link;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(windows, target_os = "linux"))]
mod log;
#[cfg(windows)]
mod mirror;
#[cfg(windows)]
mod overlay;
#[cfg(any(windows, target_os = "linux"))]
mod pictures;
#[cfg(any(windows, target_os = "linux"))]
mod recolor;
#[cfg(windows)]
mod render;
mod routing;
#[cfg(any(windows, target_os = "linux"))]
mod shift;
mod text;
mod theme;
#[cfg(windows)]
mod tint;
#[cfg(windows)]
mod window;
#[cfg(target_os = "linux")]
use linux::window;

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

    /// Starts the threads that install the hooks, connect to the proxy,
    /// watch the theme and find docked buttons' anchors.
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
            crate::recolor::start();
            crate::anchor::start();
            crate::font::load();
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
