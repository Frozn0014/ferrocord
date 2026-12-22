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
//!
//! With a theme on, the frame goes out recoloured: instead of copying the
//! saved frame back as it is, the recolour pass (`recolor`) reads it and
//! writes the recoloured image into the back buffer, both when the app
//! presents and when we redraw. The overlay draws on top of that.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::c_void;
use std::sync::Mutex;
use std::time::Duration;

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device,
    ID3D11DeviceContext1, ID3D11RenderTargetView, ID3D11ShaderResourceView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
};
use windows::Win32::Graphics::Dxgi::{IDXGISwapChain, IDXGISwapChain1};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::core::{Interface, Result};

use crate::dock::{
    Dock, MAX_HOLES, Place, Shift, above_right, after, edited_mark, inside_right, menu_row,
    place_left, shifted_strip,
};
use crate::gui::{Docked, Marks};
use crate::log::log;
use crate::recolor::Recolor;
use crate::render::Renderer;
use crate::shift::ShiftPass;
use crate::theme::Rgb;
use crate::tint::Tint;
use crate::window;

/// The swap chain's current buffers, remade after each resize.
struct Buffers {
    /// Buffer 0, which in the flip model is always the current back buffer.
    buffer: ID3D11Texture2D,
    view: ID3D11RenderTargetView,
    /// The app's last frame, before the overlay was drawn on it.
    saved: ID3D11Texture2D,
    /// `saved` for the recolour pass to read; `None` if it couldn't be made,
    /// and themes then stay off on this swap chain.
    saved_view: Option<ID3D11ShaderResourceView>,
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
    /// `None` if it couldn't be made; themes then stay off on this swap
    /// chain.
    recolor: Option<Recolor>,
    /// Whether the swap chain's colour is premultiplied by alpha (a
    /// composition swap chain) rather than alpha being ignored.
    premultiplied: bool,
    /// `None` between a resize and the next frame.
    buffers: Option<Buffers>,
    /// Said in the log that no window matched this swap chain.
    unmatched_logged: bool,
    /// Our own composition layer's swap chain (see `layer`) rather than the
    /// app's: it starts clear each time instead of from the app's frame.
    layer: bool,
    /// Red text for deleted messages kept on screen; only on our layer, and
    /// `None` if it couldn't be made.
    tint: Option<Tint>,
    /// The member list drawn lower down; only on our layer, and `None` if
    /// it couldn't be made.
    shift: Option<ShiftPass>,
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
            Entry::Vacant(entry) => match create_target(swap_chain, false) {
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
        // The app drew something new, so its controls may have moved.
        crate::anchor::refresh();
        unsafe { target.context.CopyResource(&buffers.saved, &buffers.buffer) };
        recolor_frame(target);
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
    // Whatever this draw does, input follows what it drew.
    let ready = window::visible() && target.renderer.is_some() && target.buffers.is_some();
    if !ready {
        crate::shift::set(hwnd, None);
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
    // Only what's switched on, by its plugin or its own switch.
    let features = crate::config::features();
    let mut docks = docked(hwnd, pixels_per_point);
    docks.retain(|d| match d.dock {
        Dock::Menu => true,
        Dock::Messages => features.logged_messages(),
        Dock::Clear | Dock::MenuClear => features.kept_deleted(),
        Dock::Typing => features.typing_button,
        Dock::MemberStats => features.member_counts,
        Dock::Call => features.call_timer,
        Dock::Counter => features.character_counter,
        Dock::MenuEmoji => features.copy_emoji,
    });
    let mut marks = marks(hwnd, pixels_per_point);
    if !features.edit_pencils() {
        marks.edited.clear();
    }
    if !features.keyword_logger {
        marks.keywords.clear();
    }
    if !features.mention_avatars {
        marks.mentions.clear();
    }
    // Under the overlay's own UI: the member list moved down, and the
    // counts only where that made room for them.
    let wanted = features
        .member_counts
        .then(|| member_shift(hwnd, pixels_per_point));
    let shifted = wanted.flatten().filter(|&shift| {
        target.shift.as_mut().is_some_and(|pass| {
            pass.draw(&target.device, &target.context, &buffers.view, size, shift)
        })
    });
    crate::shift::set(hwnd, shifted);
    if shifted.is_none() {
        docks.retain(|d| d.dock != Dock::MemberStats);
    }
    if let Some(tint) = target.tint.as_mut().filter(|_| features.kept_deleted()) {
        tint.draw(&target.device, &target.context, &buffers.view, size, hwnd);
    }
    let delay = window::with(hwnd, |w| {
        let frame = w.gui.run(size, pixels_per_point, &docks, &marks);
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
    .flatten();
    if !target.layer && crate::gui::take_sample_request() {
        match read_frame(target) {
            Ok(pixels) => crate::gui::set_samples(crate::theme::dominant(pixels, 16, 0.001)),
            Err(e) => log!("couldn't read the frame's colours: {e}"),
        }
        // Show what was found.
        return Some(Duration::ZERO);
    }
    delay
}

/// Where the window's docked buttons go, in egui points, from what UI
/// Automation last found. A dock with no room is left out.
fn docked(hwnd: isize, pixels_per_point: f32) -> Vec<Docked> {
    let found = crate::anchor::found(hwnd);
    if found.is_empty() {
        return Vec::new();
    }
    // What was found is in screen pixels; the window may have moved since.
    let mut origin = POINT::default();
    // SAFETY: a plain call with a valid in/out pointer; a stale handle fails.
    if !unsafe { ClientToScreen(HWND(hwnd as _), &mut origin) }.as_bool() {
        return Vec::new();
    }
    // Nothing goes over a menu or popup: what it would sit by is hidden.
    let covers: Vec<crate::dock::Rect> = crate::anchor::open_menus(hwnd)
        .iter()
        .map(|c| c.offset(-origin.x, -origin.y))
        .collect();
    let mut docks: Vec<Docked> = found
        .iter()
        .filter_map(|(&dock, found)| {
            let (size, gap) = dock.size_and_gap();
            let size = (size * pixels_per_point).round() as i32;
            let gap = (gap * pixels_per_point).round() as i32;
            let width = (dock.text_width() * pixels_per_point).round() as i32;
            let found = found.offset(-origin.x, -origin.y);
            let spot = match dock.place() {
                Place::Beside => place_left(&found, size, size, gap)?,
                Place::MenuRow => menu_row(&found, size, gap)?,
                Place::InsideRight => inside_right(&found, size, gap)?,
                Place::Shifted => shifted_strip(&found, size, gap)?,
                Place::After => after(&found, width, size, gap)?,
                Place::AboveRight => above_right(&found, width, size, gap)?,
            };
            if crate::anchor::covered(&covers, &spot) {
                return None;
            }
            let min = egui::pos2(spot.left as f32, spot.top as f32) / pixels_per_point;
            let max = egui::pos2(spot.right as f32, spot.bottom as f32) / pixels_per_point;
            Some(Docked {
                dock,
                rect: egui::Rect::from_min_max(min, max),
            })
        })
        .collect();
    // The same order every run, for egui.
    docks.sort_by_key(|d| Dock::ALL.iter().position(|&a| a == d.dock));
    docks
}

/// The member list moved down to make room for the member counts, in
/// client pixels, while the counts are known. A menu the app opened over
/// the list is left where it fell.
fn member_shift(hwnd: isize, pixels_per_point: f32) -> Option<Shift> {
    let known = crate::link::with(|history, connected| connected && history.stats.is_some());
    if known != Some(true) {
        return None;
    }
    let found = crate::anchor::found(hwnd).remove(&Dock::MemberStats)?;
    let mut origin = POINT::default();
    // SAFETY: a plain call with a valid in/out pointer; a stale handle fails.
    if !unsafe { ClientToScreen(HWND(hwnd as _), &mut origin) }.as_bool() {
        return None;
    }
    let found = found.offset(-origin.x, -origin.y);
    let (height, inset) = Dock::MemberStats.size_and_gap();
    let by = (height * pixels_per_point).round() as i32;
    let inset = (inset * pixels_per_point).round() as i32;
    shifted_strip(&found, by, inset)?;
    let mut holes = [crate::dock::Rect::default(); MAX_HOLES];
    for (hole, menu) in holes.iter_mut().zip(crate::anchor::open_menus(hwnd)) {
        *hole = menu.offset(-origin.x, -origin.y);
    }
    Some(Shift {
        area: found.anchor,
        by,
        holes,
    })
}

/// The pencil by each edited message's "(edited)" label, in points.
const EDITED_MARK: f32 = 16.0;
const EDITED_GAP: f32 = 4.0;

/// What the overlay adds to the window's messages, in egui points, from what
/// UI Automation last saw.
fn marks(hwnd: isize, pixels_per_point: f32) -> Marks {
    let seen = crate::anchor::seen(hwnd);
    let mut origin = POINT::default();
    // SAFETY: a plain call with a valid in/out pointer; a stale handle fails.
    if seen == Default::default()
        || !unsafe { ClientToScreen(HWND(hwnd as _), &mut origin) }.as_bool()
    {
        return Marks::default();
    }
    let points = |r: crate::dock::Rect| {
        egui::Rect::from_min_max(
            egui::pos2((r.left - origin.x) as f32, (r.top - origin.y) as f32) / pixels_per_point,
            egui::pos2((r.right - origin.x) as f32, (r.bottom - origin.y) as f32)
                / pixels_per_point,
        )
    };
    let covers = crate::anchor::open_menus(hwnd);
    let shown = |r: &crate::dock::Rect| !crate::anchor::covered(&covers, r);
    let size = (EDITED_MARK * pixels_per_point).round() as i32;
    let gap = (EDITED_GAP * pixels_per_point).round() as i32;
    Marks {
        edited: seen
            .edited
            .iter()
            .filter(|(_, label)| shown(label))
            .filter_map(|(id, label)| {
                edited_mark(*label, size, gap, &seen.toolbars).map(|r| (id.clone(), points(r)))
            })
            .collect(),
        keywords: seen
            .keyword_messages
            .iter()
            .filter(|r| shown(r))
            .map(|r| points(*r))
            .collect(),
        typed: seen.typed,
        mentions: seen
            .mentions
            .iter()
            .filter(|(r, _)| shown(r))
            .map(|(r, image)| (points(*r), image.clone()))
            .collect(),
    }
}

/// Writes the app's saved frame into the back buffer recoloured, if a theme
/// is on. Returns whether it did; if not, the back buffer is untouched.
fn recolor_frame(target: &mut Target) -> bool {
    let Some(theme) = crate::recolor::current() else {
        return false;
    };
    let (Some(recolor), Some(buffers)) = (target.recolor.as_mut(), target.buffers.as_ref()) else {
        return false;
    };
    let Some(source) = &buffers.saved_view else {
        return false;
    };
    let size = (buffers.width, buffers.height);
    recolor.apply(
        &target.context,
        source,
        &buffers.view,
        size,
        &theme,
        target.premultiplied,
    );
    true
}

/// The colours of the app's last frame, before any theme or overlay, every
/// other pixel each way. Transparent pixels are left out. Copying the frame
/// to the CPU waits for the GPU, so this only runs when the panel asks.
fn read_frame(target: &Target) -> Result<Vec<Rgb>> {
    let Some(buffers) = target.buffers.as_ref() else {
        return Ok(Vec::new());
    };
    // SAFETY: plain COM calls on this swap chain's device. The mapped memory
    // is read within the texture's rows (`RowPitch` apart, `width` four-byte
    // pixels each) and unmapped before returning.
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        buffers.saved.GetDesc(&mut desc);
        let bgr = match desc.Format {
            DXGI_FORMAT_B8G8R8A8_UNORM => true,
            DXGI_FORMAT_R8G8B8A8_UNORM => false,
            other => {
                log!("can't read colours from a frame in format {}", other.0);
                return Ok(Vec::new());
            }
        };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..desc
        };
        let mut staging = None;
        target
            .device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
        let staging = staging.expect("CreateTexture2D succeeded without a texture");
        target.context.CopyResource(&staging, &buffers.saved);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        target
            .context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let (width, height) = (desc.Width as usize, desc.Height as usize);
        let mut pixels = Vec::with_capacity(width.div_ceil(2) * height.div_ceil(2));
        for y in (0..height).step_by(2) {
            let row = (mapped.pData as *const u8).add(y * mapped.RowPitch as usize);
            for x in (0..width).step_by(2) {
                let [c0, g, c2, a] = (row.add(x * 4) as *const [u8; 4]).read_unaligned();
                if target.premultiplied && a != 255 {
                    continue;
                }
                pixels.push(if bgr { [c2, g, c0] } else { [c0, g, c2] });
            }
        }
        target.context.Unmap(&staging, 0);
        Ok(pixels)
    }
}

/// Redraws the overlay on `hwnd` over the app's last frame and presents it.
pub fn repaint(hwnd: isize) {
    if let Some(swap_chain) = crate::layer::swap_chain(hwnd) {
        repaint_layer(hwnd, &swap_chain);
        return;
    }
    let Some(Some(key)) = window::with(hwnd, |w| w.swap_chain) else {
        return;
    };
    let drawn = with_targets(|targets| {
        let target = targets.get_mut(&key)?;
        if !recolor_frame(target) {
            let buffers = target.buffers.as_ref()?;
            // SAFETY: as in `before_present`, the other way round.
            unsafe { target.context.CopyResource(&buffers.buffer, &buffers.saved) };
        }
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

/// Gets the target for our layer's swap chain ready to draw on: made if new,
/// resized to `size` if that changed, buffers made, cleared to transparent.
/// Returns `None` if it couldn't be.
fn prepare_layer<'a>(
    targets: &'a mut HashMap<usize, Target>,
    swap_chain: &IDXGISwapChain1,
    size: Option<(u32, u32)>,
) -> Option<&'a mut Target> {
    let key = swap_chain.as_raw() as usize;
    let target = match targets.entry(key) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => match create_target(swap_chain.as_raw(), true) {
            Ok(target) => entry.insert(target),
            Err(e) => {
                log!("couldn't set up the layer's swap chain {key:#x}: {e}");
                return None;
            }
        },
    };
    // SAFETY: a plain query on our own live swap chain.
    let current = unsafe { swap_chain.GetDesc1() }
        .ok()
        .map(|d| (d.Width, d.Height));
    if let Some((width, height)) = size
        && current.is_some_and(|c| c != (width, height))
    {
        // Our hold on the buffers has to go before they can be resized.
        target.buffers = None;
        // The layer's device is ours alone, so its state can be cleared;
        // flushing makes D3D11 actually destroy the released views.
        // SAFETY: plain calls on our own device's context.
        unsafe {
            target.context.ClearState();
            target.context.Flush();
        }
        // SAFETY: our own live swap chain, made through the patched factory.
        let result = unsafe { crate::hooks::resize_original(swap_chain.as_raw(), width, height) };
        if result.is_err() {
            log!("couldn't resize the layer to {width}x{height}: {result:?}");
        } else {
            log!("layer resized to {width}x{height}");
        }
    }
    if target.buffers.is_none() {
        match create_buffers(target) {
            Ok(buffers) => target.buffers = Some(buffers),
            Err(e) => {
                log!("couldn't get the layer's buffers: {e}");
                return None;
            }
        }
    }
    let buffers = target.buffers.as_ref()?;
    // SAFETY: a plain call on our device's context with our own view.
    unsafe {
        target
            .context
            .ClearRenderTargetView(&buffers.view, &[0.0, 0.0, 0.0, 0.0])
    };
    Some(target)
}

/// Presents our layer's swap chain. Our layer is a composition swap chain,
/// whose `Present` sends no window messages, so this runs under the lock,
/// which keeps our device's context to one thread at a time.
fn present_layer(swap_chain: &IDXGISwapChain1) {
    // SAFETY: our own live swap chain, made through the patched factory.
    let result = unsafe { crate::hooks::present_original(swap_chain.as_raw(), 0, 0) };
    if result.is_err() {
        log!("presenting the layer failed: {result:?}");
    }
}

/// Clears our new layer's swap chain and presents it, so the layer shows
/// nothing until the overlay first draws.
pub fn clear_layer(swap_chain: &IDXGISwapChain1) {
    with_targets(|targets| {
        if prepare_layer(targets, swap_chain, None).is_some() {
            present_layer(swap_chain);
        }
    });
}

/// Redraws the overlay into our layer on `hwnd` and presents it. Runs on the
/// window's thread, like the other repaints.
fn repaint_layer(hwnd: isize, swap_chain: &IDXGISwapChain1) {
    let (width, height) = window::client_size(hwnd);
    let size = (width.max(1) as u32, height.max(1) as u32);
    let key = swap_chain.as_raw() as usize;
    window::with(hwnd, |w| w.swap_chain = Some(key));
    let delay = with_targets(|targets| {
        let target = prepare_layer(targets, swap_chain, Some(size))?;
        let delay = draw(target, hwnd);
        present_layer(swap_chain);
        delay
    })
    .flatten();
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

fn create_target(swap_chain: *mut c_void, layer: bool) -> Result<Target> {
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
    let recolor = Recolor::new(&device)
        .inspect_err(|e| log!("couldn't set up the recolour pass: {e}"))
        .ok();
    let tint = layer
        .then(|| {
            Tint::new(&device)
                .inspect_err(|e| log!("couldn't set up red text for deleted messages: {e}"))
                .ok()
        })
        .flatten();
    let shift = layer
        .then(|| {
            ShiftPass::new(&device)
                .inspect_err(|e| log!("couldn't set up moving the member list: {e}"))
                .ok()
        })
        .flatten();
    // SAFETY: a plain COM call on the app's live swap chain.
    let premultiplied = unsafe {
        swap_chain
            .cast::<IDXGISwapChain1>()
            .and_then(|s| s.GetDesc1())
            .is_ok_and(|desc| desc.AlphaMode == DXGI_ALPHA_MODE_PREMULTIPLIED)
    };
    Ok(Target {
        swap_chain: swap_chain.clone(),
        device,
        context,
        renderer,
        recolor,
        premultiplied,
        buffers: None,
        unmatched_logged: false,
        layer,
        tint,
        shift,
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
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            ..desc
        };
        // Readable by shaders for the recolour pass; if the device won't
        // have that, a plain copy still serves the overlay.
        let mut saved = None;
        let readable = target
            .device
            .CreateTexture2D(&saved_desc, None, Some(&mut saved))
            .inspect_err(|e| log!("frame copy can't be read by shaders, so no themes: {e}"))
            .is_ok();
        if !readable {
            let plain = D3D11_TEXTURE2D_DESC {
                BindFlags: 0,
                ..saved_desc
            };
            target
                .device
                .CreateTexture2D(&plain, None, Some(&mut saved))?;
        }
        let saved = saved.expect("CreateTexture2D succeeded without a texture");
        let mut saved_view = None;
        if readable {
            let _ = target
                .device
                .CreateShaderResourceView(&saved, None, Some(&mut saved_view))
                .inspect_err(|e| log!("couldn't make a view of the frame copy: {e}"));
        }
        Ok(Buffers {
            buffer,
            view: view.expect("CreateRenderTargetView succeeded without a view"),
            saved,
            saved_view,
            width: desc.Width,
            height: desc.Height,
        })
    }
}
