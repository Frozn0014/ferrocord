//! A copy of what the app has drawn, kept up to date as it draws, so the
//! overlay can draw parts of it again changed (`tint`).
//!
//! Phoenix draws into one composition virtual surface the size of its
//! window. For each update, `BeginDraw` hands it a texture from
//! DirectComposition's atlas and the offset where the updated rectangle
//! starts in it; the app draws there, then calls `EndDraw`. Just before that
//! `EndDraw` reaches DirectComposition, we copy the rectangle from the atlas
//! into our copy at the same place, so the copy always holds the whole
//! window as it last looked. The surface's pixels line up with the window's
//! client area.
//!
//! The copy lives on the app's device, where the atlas is, and is shared
//! with the overlay's own device through a keyed mutex: whichever side holds
//! key 0 may use it. The app's side waits briefly at most and skips a copy
//! rather than stall the app.
//!
//! shortcut: only the first virtual surface the app makes is copied, which
//! is its main window's. A second window (a pop-out) isn't.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
    D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIKeyedMutex, IDXGIResource};
use windows::core::{GUID, HRESULT, Interface, Result};

use crate::log::log;

/// How long the app's side waits for the overlay to let go of the copy.
const APP_WAIT_MS: u32 = 20;
/// `WAIT_TIMEOUT`, which `AcquireSync` returns as a success code.
const WAIT_TIMEOUT: HRESULT = HRESULT(0x102);

/// The app's main virtual surface, the one copied.
static MAIN_SURFACE: AtomicUsize = AtomicUsize::new(0);

/// The copy, on the app's device.
struct Mirror {
    texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    /// The app's device, which the atlas textures belong to.
    device: usize,
    width: u32,
    height: u32,
    /// For the overlay's device to open the copy.
    handle: usize,
    /// Bumped whenever the copy is made again, so the overlay opens it anew.
    generation: u64,
}

// SAFETY: the texture and mutex are only used under `MIRROR`'s lock, on the
// app's render thread; the overlay opens its own interfaces from `handle`.
unsafe impl Send for Mirror {}

static MIRROR: Mutex<Option<Mirror>> = Mutex::new(None);

/// What the overlay needs to open the copy on its own device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shared {
    pub handle: usize,
    pub generation: u64,
}

/// The copy to open, if there is one yet.
pub fn shared() -> Option<Shared> {
    let mirror = MIRROR.lock().ok()?;
    mirror.as_ref().map(|m| Shared {
        handle: m.handle,
        generation: m.generation,
    })
}

/// `AcquireSync` with its result as given, so a timeout is told apart from
/// success.
///
/// # Safety
/// `mutex` is a live keyed mutex.
pub unsafe fn acquire(mutex: &IDXGIKeyedMutex, ms: u32) -> bool {
    // SAFETY: as the caller guarantees; a plain vtable call.
    let result = unsafe { (Interface::vtable(mutex).AcquireSync)(mutex.as_raw(), 0, ms) };
    result.is_ok() && result != WAIT_TIMEOUT
}

/// One update the app is drawing, between `BeginDraw` and `EndDraw`.
#[derive(Clone, Copy)]
struct Pending {
    surface: usize,
    texture: usize,
    offset: POINT,
    rect: RECT,
}

thread_local! {
    static PENDING: Cell<Option<Pending>> = const { Cell::new(None) };
}

/// `IID_ID3D11Texture2D`.
const IID_TEXTURE_2D: GUID = ID3D11Texture2D::IID;

/// Called when the app made a virtual surface. The first is its main
/// window's.
pub fn surface_made(surface: *mut c_void) {
    let _ = MAIN_SURFACE.compare_exchange(0, surface as usize, Ordering::AcqRel, Ordering::Relaxed);
}

/// Called after a successful `BeginDraw` on a surface.
///
/// # Safety
/// The arguments are those `BeginDraw` was called with and returned.
pub unsafe fn began(
    surface: *mut c_void,
    rect: *const RECT,
    iid: *const GUID,
    object: *mut *mut c_void,
    offset: *const POINT,
) {
    if surface as usize != MAIN_SURFACE.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: as the caller guarantees; each is checked for null first.
    let pending = unsafe {
        if rect.is_null()
            || iid.is_null()
            || object.is_null()
            || offset.is_null()
            || *iid != IID_TEXTURE_2D
            || (*object).is_null()
        {
            None
        } else {
            Some(Pending {
                surface: surface as usize,
                texture: *object as usize,
                offset: *offset,
                rect: *rect,
            })
        }
    };
    PENDING.set(pending);
}

/// Called just before `EndDraw` reaches DirectComposition: copies what the
/// app drew. Returns the rectangle it drew, in client pixels.
pub fn ending(surface: *mut c_void) -> Option<RECT> {
    let pending = PENDING.take()?;
    if pending.surface != surface as usize {
        return None;
    }
    // SAFETY: the texture `BeginDraw` gave is alive until `EndDraw`, which
    // hasn't run yet.
    let raw = pending.texture as *mut c_void;
    let texture = unsafe { ID3D11Texture2D::from_raw_borrowed(&raw) }?;
    if let Err(e) = copy(texture, pending.offset, pending.rect) {
        log_once(&format!("couldn't copy what the app drew: {e}"));
    }
    Some(pending.rect)
}

fn copy(atlas: &ID3D11Texture2D, offset: POINT, rect: RECT) -> Result<()> {
    if rect.left < 0 || rect.top < 0 || rect.right <= rect.left || rect.bottom <= rect.top {
        return Ok(());
    }
    // SAFETY: plain COM calls on the app's live device and textures, on the
    // thread that's drawing with them; the box lies inside the atlas (it's
    // what DirectComposition handed out) and inside the copy (grown first).
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        atlas.GetDesc(&mut desc);
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            log_once(&format!(
                "the app draws in format {}; not copying it",
                desc.Format.0
            ));
            return Ok(());
        }
        let device: ID3D11Device = atlas.GetDevice()?;
        let context = device.GetImmediateContext()?;
        let mut mirror = MIRROR.lock().unwrap_or_else(|e| e.into_inner());
        let (width, height) = (rect.right as u32, rect.bottom as u32);
        let fits = mirror.as_ref().is_some_and(|m| {
            m.device == device.as_raw() as usize && m.width >= width && m.height >= height
        });
        if !fits {
            *mirror = Some(grow(&device, &context, mirror.take(), width, height)?);
        }
        let mirror = mirror.as_ref().expect("made above");
        if !acquire(&mirror.mutex, APP_WAIT_MS) {
            // The overlay held on too long; this update is missing from the
            // copy until the app draws there again.
            return Ok(());
        }
        context.CopySubresourceRegion(
            &mirror.texture,
            0,
            rect.left as u32,
            rect.top as u32,
            0,
            atlas,
            0,
            Some(&D3D11_BOX {
                left: offset.x as u32,
                top: offset.y as u32,
                front: 0,
                right: (offset.x + rect.right - rect.left) as u32,
                bottom: (offset.y + rect.bottom - rect.top) as u32,
                back: 1,
            }),
        );
        mirror.mutex.ReleaseSync(0)?;
        Ok(())
    }
}

/// A copy at least `width` by `height` on `device`, holding what `old` held
/// if it was on the same device.
///
/// # Safety
/// Called on the app's render thread with its live device and context.
unsafe fn grow(
    device: &ID3D11Device,
    context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    old: Option<Mirror>,
    width: u32,
    height: u32,
) -> Result<Mirror> {
    let same_device = old
        .as_ref()
        .filter(|m| m.device == device.as_raw() as usize);
    // Some room to spare, so a window growing a little at a time doesn't
    // make a new copy every frame.
    let round = |n: u32| n.div_ceil(256) * 256;
    let width = round(width.max(same_device.map_or(0, |m| m.width)));
    let height = round(height.max(same_device.map_or(0, |m| m.height)));
    // SAFETY: as the caller guarantees.
    unsafe {
        let mut texture = None;
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
            },
            None,
            Some(&mut texture),
        )?;
        let texture = texture.expect("CreateTexture2D succeeded without a texture");
        let mutex: IDXGIKeyedMutex = texture.cast()?;
        let handle = texture.cast::<IDXGIResource>()?.GetSharedHandle()?.0 as usize;
        if let Some(old) = same_device
            && acquire(&old.mutex, APP_WAIT_MS)
        {
            if acquire(&mutex, APP_WAIT_MS) {
                context.CopySubresourceRegion(&texture, 0, 0, 0, 0, &old.texture, 0, None);
                mutex.ReleaseSync(0)?;
            }
            old.mutex.ReleaseSync(0)?;
        }
        let generation = old.as_ref().map_or(1, |m| m.generation + 1);
        log!("copying what the app draws, up to {width}x{height}");
        Ok(Mirror {
            texture,
            mutex,
            device: device.as_raw() as usize,
            width,
            height,
            handle,
            generation,
        })
    }
}

/// Logs a failure only when it differs from the last one.
fn log_once(message: &str) {
    static LAST: Mutex<String> = Mutex::new(String::new());
    let Ok(mut last) = LAST.lock() else { return };
    if *last != message {
        log!("{message}");
        *last = message.to_owned();
    }
}
