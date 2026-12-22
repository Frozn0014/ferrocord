//! The overlay inside Discord Phoenix on Linux.
//!
//! `ferrocord launch` starts Discord with this library in `LD_PRELOAD`. It
//! comes to life only in the program that draws the window
//! (`discord-phoenix`); in anything else, such as the scripts that start
//! that program, it does nothing. There it replaces two of the executable's
//! own imports (`got`), which reach everything it needs:
//!
//! - `dlsym`: Phoenix finds Vulkan and libxcb through it. `vulkan` wraps the
//!   calls that make and present frames, and draws on each frame before it
//!   goes out. `x11` wraps the ones that hand over input events.
//! - `getenv`: `bus` points Phoenix's D-Bus clients at a relay that switches
//!   accessibility on for this one app, so `anchor` can read its controls.
//!
//! No other library's calls change, and neither does the environment
//! Discord's child processes (a browser it opens, say) get.
//!
//! On a Wayland desktop Phoenix is kept on X11, through XWayland: Wayland
//! has no way in for input that isn't tied to the app's own connection.

mod bus;
pub use bus::accessibility_bus;
pub mod clipboard;
mod draw;
pub mod got;
mod vulkan;
pub mod window;
pub mod x11;

use std::ffi::{CStr, c_char, c_void};

use crate::log::log;

/// The program that draws Discord's window. `FERROCORD_UI_HOST` names
/// another, for the testbed.
const HOST: &str = "discord-phoenix";

/// Runs as the library loads, before the program's `main`.
#[used]
#[unsafe(link_section = ".init_array")]
static ENTRY: extern "C" fn() = entry;

extern "C" fn entry() {
    let _ = std::panic::catch_unwind(|| {
        let host = std::env::var("FERROCORD_UI_HOST").unwrap_or_else(|_| HOST.to_owned());
        let ours = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.file_name()?.to_str()? == host))
            .unwrap_or(false);
        if ours {
            start();
        }
    });
}

fn start() {
    drop_preload();
    // SAFETY: `dlsym_hook` and `getenv_hook` have the signatures of the
    // functions they replace, and nothing else runs yet.
    let patched = unsafe {
        got::patch(&[
            (c"dlsym", dlsym_hook as *const c_void),
            (c"getenv", getenv_hook as *const c_void),
        ])
    };
    match patched {
        Ok(()) => log!("hooks installed"),
        Err(e) => {
            log!("couldn't install the hooks, so no overlay: {e}");
            return;
        }
    }
    bus::start();
    crate::link::start();
    crate::recolor::start();
    crate::anchor::start();
    crate::font::load();
}

/// Takes this library out of `LD_PRELOAD`, so what Discord starts doesn't
/// load it. Anything else preloaded stays.
fn drop_preload() {
    let Ok(preload) = std::env::var("LD_PRELOAD") else {
        return;
    };
    let rest: Vec<&str> = preload
        .split([':', ' '])
        .filter(|p| !p.is_empty() && !p.ends_with("/libferrocord_ui.so"))
        .collect();
    // SAFETY: the program's `main` hasn't run and we've started no threads,
    // so nothing else reads the environment now.
    unsafe {
        if rest.is_empty() {
            std::env::remove_var("LD_PRELOAD");
        } else {
            std::env::set_var("LD_PRELOAD", rest.join(":"));
        }
    }
}

/// In place of the executable's `dlsym`: hands out our wrappers for the few
/// functions the overlay hooks.
unsafe extern "C" fn dlsym_hook(handle: *mut c_void, name: *const c_char) -> *mut c_void {
    // SAFETY: the caller's own arguments.
    let real = unsafe { libc::dlsym(handle, name) };
    if real.is_null() || name.is_null() {
        return real;
    }
    // SAFETY: `dlsym` takes a NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name) };
    // SAFETY: `real` is the function of that name.
    unsafe { vulkan::wrap_export(name, real).or_else(|| x11::wrap(name, real)) }.unwrap_or(real)
}

/// In place of the executable's `getenv`.
unsafe extern "C" fn getenv_hook(name: *const c_char) -> *mut c_char {
    if !name.is_null() {
        // SAFETY: `getenv` takes a NUL-terminated name.
        match unsafe { CStr::from_ptr(name) }.to_bytes() {
            b"DBUS_SESSION_BUS_ADDRESS" => {
                if let Some(address) = bus::relay_address() {
                    return address.as_ptr().cast_mut();
                }
            }
            // SAFETY: a plain call.
            b"WAYLAND_DISPLAY" if !unsafe { libc::getenv(c"DISPLAY".as_ptr()) }.is_null() => {
                return std::ptr::null_mut();
            }
            _ => {}
        }
    }
    // SAFETY: the caller's own argument.
    unsafe { libc::getenv(name) }
}
