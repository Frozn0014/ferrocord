//! Wraps the Vulkan calls Phoenix makes and presents its frames with.
//!
//! Phoenix (GPUI on wgpu) asks for every Vulkan function by name, starting
//! from `vkGetInstanceProcAddr`, so handing out our own version of a few of
//! them is enough: those that make a window's surface and swapchain, to know
//! which frames are whose, and `vkQueuePresentKHR`, to draw on each frame
//! before it goes out. Everything else goes straight to the driver.
//!
//! Vulkan has the app present from one thread at a time per queue, so what
//! we submit there can't clash with its own work. Phoenix does it all on its
//! main thread, where it also reads input, so the panels' state (`gui`) is
//! on one thread too.
//!
//! The app has to present for the overlay to change on screen; see
//! `window::post_repaint` for how it's made to.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread::ThreadId;
use std::time::Duration;

use ash::vk;

use super::draw::{Changes, Image, Painter, Pixels, Slot, supported};
use super::window;
use crate::guard::guarded;
use crate::layout::Layout;
use crate::log::log;

static GET_INSTANCE_PROC: OnceLock<vk::PFN_vkGetInstanceProcAddr> = OnceLock::new();

struct Queue {
    device: vk::Device,
    family: u32,
}

struct Device {
    device: ash::Device,
    physical: vk::PhysicalDevice,
    memory: vk::PhysicalDeviceMemoryProperties,
    families: Vec<vk::QueueFamilyProperties>,
    get_proc: vk::PFN_vkGetDeviceProcAddr,
    painters: Vec<Painter>,
    /// Semaphores of swapchains gone, which the last present may still wait
    /// on; destroyed a few swapchains later.
    retired: Vec<vk::Semaphore>,
}

struct Swapchain {
    device: vk::Device,
    window: isize,
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
    pixels: Pixels,
    /// Whether its images may be copied from and to.
    readable: bool,
    /// One per image, made for the first frame drawn on.
    slots: Vec<Slot>,
    /// The app's last frame, without what we drew on it.
    copy: Option<Image>,
    /// Whether `copy` holds the frame that's on screen.
    copied: bool,
    /// Where the app presents it, and from which thread: the only one the
    /// overlay may present from too.
    presents: Option<(vk::Queue, ThreadId)>,
    /// Signalled by the next image the overlay takes for itself.
    spare: Option<vk::Semaphore>,
    /// Said in the log that it can't be drawn on.
    failed: bool,
    /// A frame's colours are being read back for the theme panel.
    sampling: bool,
}

#[derive(Default)]
struct State {
    instances: HashMap<vk::Instance, ash::Instance>,
    physical: HashMap<vk::PhysicalDevice, vk::Instance>,
    devices: HashMap<vk::Device, Device>,
    queues: HashMap<vk::Queue, Queue>,
    surfaces: HashMap<vk::SurfaceKHR, isize>,
    swapchains: HashMap<vk::SwapchainKHR, Swapchain>,
}

impl State {
    /// A swapchain and what draws on it, once something has.
    fn painter(&mut self, swapchain: vk::SwapchainKHR) -> Option<(&mut Swapchain, &Painter)> {
        let chain = self.swapchains.get_mut(&swapchain)?;
        let device = self.devices.get(&chain.device)?;
        let painter = device
            .painters
            .iter()
            .find(|p| p.pixels().format == chain.pixels.format)?;
        Some((chain, painter))
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Held during every call on a queue, ours and the app's: a queue takes one
/// at a time, and only the app knows when it's making its own. Taken after
/// [`STATE`], and never the other way round.
static QUEUES: Mutex<()> = Mutex::new(());

fn queues() -> MutexGuard<'static, ()> {
    QUEUES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs `f` on what we know of the app's Vulkan objects. Never across a
/// call into the app.
fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(state.get_or_insert_with(State::default))
}

/// Our version of a function the app got from `libvulkan` itself.
///
/// # Safety
/// `real` must be the library's function of that name.
pub unsafe fn wrap_export(name: &CStr, real: *mut c_void) -> Option<*mut c_void> {
    match name.to_bytes() {
        b"vkGetInstanceProcAddr" => {
            // SAFETY: as the caller says.
            let real =
                unsafe { std::mem::transmute::<*mut c_void, vk::PFN_vkGetInstanceProcAddr>(real) };
            if GET_INSTANCE_PROC.set(real).is_ok() {
                log!("the app draws with Vulkan");
            }
            Some(get_instance_proc as *mut c_void)
        }
        _ => None,
    }
}

type Void = vk::PFN_vkVoidFunction;

/// Our version of a function, by name.
fn ours(name: &CStr) -> Void {
    let f: *const () = match name.to_bytes() {
        b"vkGetInstanceProcAddr" => get_instance_proc as *const (),
        b"vkGetDeviceProcAddr" => get_device_proc as *const (),
        b"vkCreateInstance" => create_instance as *const (),
        b"vkDestroyInstance" => destroy_instance as *const (),
        b"vkEnumeratePhysicalDevices" => enumerate_physical_devices as *const (),
        b"vkCreateDevice" => create_device as *const (),
        b"vkDestroyDevice" => destroy_device as *const (),
        b"vkGetDeviceQueue" => get_device_queue as *const (),
        b"vkGetDeviceQueue2" => get_device_queue2 as *const (),
        b"vkCreateXcbSurfaceKHR" => create_xcb_surface as *const (),
        b"vkCreateXlibSurfaceKHR" => create_xlib_surface as *const (),
        b"vkDestroySurfaceKHR" => destroy_surface as *const (),
        b"vkCreateSwapchainKHR" => create_swapchain as *const (),
        b"vkDestroySwapchainKHR" => destroy_swapchain as *const (),
        b"vkQueuePresentKHR" => queue_present as *const (),
        b"vkQueueSubmit" => queue_submit as *const (),
        b"vkQueueSubmit2" => queue_submit2 as *const (),
        b"vkQueueSubmit2KHR" => queue_submit2_khr as *const (),
        b"vkQueueWaitIdle" => queue_wait_idle as *const (),
        b"vkDeviceWaitIdle" => device_wait_idle as *const (),
        _ => return None,
    };
    // SAFETY: Vulkan hands out every function as this type, to be cast back.
    unsafe { std::mem::transmute::<*const (), Void>(f) }
}

/// The driver's function of an instance.
unsafe fn instance_fn(instance: vk::Instance, name: &CStr) -> Void {
    let get = GET_INSTANCE_PROC.get()?;
    // SAFETY: a plain call.
    unsafe { get(instance, name.as_ptr()) }
}

/// The driver's function of a device.
unsafe fn device_fn(device: vk::Device, name: &CStr) -> Void {
    let get = with(|s| s.devices.get(&device).map(|d| d.get_proc))?;
    // SAFETY: a plain call on a live device.
    unsafe { get(device, name.as_ptr()) }
}

/// Calls the real function behind one of ours, as `$pfn`. Ours are only
/// handed out where the real one exists, so without it something is badly
/// wrong and the call fails as if the device were lost.
macro_rules! real {
    ($found:expr, $pfn:ty, ($($arg:expr),*), $otherwise:expr) => {
        match $found {
            // SAFETY: the function was asked for by this name, and gets the
            // app's own arguments or valid ones of ours.
            Some(f) => unsafe { std::mem::transmute::<unsafe extern "system" fn(), $pfn>(f)($($arg),*) },
            None => $otherwise,
        }
    };
}

unsafe extern "system" fn get_instance_proc(instance: vk::Instance, name: *const c_char) -> Void {
    // SAFETY: the app's own arguments; the name is NUL-terminated.
    unsafe {
        let name = CStr::from_ptr(name);
        let real = instance_fn(instance, name)?;
        ours(name).or(Some(real))
    }
}

unsafe extern "system" fn get_device_proc(device: vk::Device, name: *const c_char) -> Void {
    // SAFETY: as above.
    unsafe {
        let name = CStr::from_ptr(name);
        let real = device_fn(device, name)?;
        ours(name).or(Some(real))
    }
}

unsafe extern "system" fn create_instance(
    info: *const vk::InstanceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Instance,
) -> vk::Result {
    // SAFETY: a plain lookup; this one takes no instance.
    let found = unsafe { instance_fn(vk::Instance::null(), c"vkCreateInstance") };
    let result = real!(
        found,
        vk::PFN_vkCreateInstance,
        (info, allocator, out),
        vk::Result::ERROR_INITIALIZATION_FAILED
    );
    if result == vk::Result::SUCCESS
        && let Some(&get) = GET_INSTANCE_PROC.get()
    {
        guarded("a new Vulkan instance", || {
            let functions = ash::StaticFn {
                get_instance_proc_addr: get,
            };
            // SAFETY: the call succeeded, so `out` holds a live instance.
            let instance = unsafe { ash::Instance::load(&functions, *out) };
            with(|s| s.instances.insert(instance.handle(), instance));
        });
    }
    result
}

unsafe extern "system" fn destroy_instance(
    instance: vk::Instance,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    // SAFETY: a live instance until the call below.
    let found = unsafe { instance_fn(instance, c"vkDestroyInstance") };
    with(|s| {
        s.instances.remove(&instance);
        s.physical.retain(|_, i| *i != instance);
    });
    real!(found, vk::PFN_vkDestroyInstance, (instance, allocator), ())
}

unsafe extern "system" fn enumerate_physical_devices(
    instance: vk::Instance,
    count: *mut u32,
    devices: *mut vk::PhysicalDevice,
) -> vk::Result {
    // SAFETY: a live instance.
    let found = unsafe { instance_fn(instance, c"vkEnumeratePhysicalDevices") };
    let result = real!(
        found,
        vk::PFN_vkEnumeratePhysicalDevices,
        (instance, count, devices),
        vk::Result::ERROR_INITIALIZATION_FAILED
    );
    if !devices.is_null() && result.as_raw() >= 0 {
        // SAFETY: the call filled that many.
        let found = unsafe { std::slice::from_raw_parts(devices, *count as usize) };
        with(|s| s.physical.extend(found.iter().map(|&d| (d, instance))));
    }
    result
}

unsafe extern "system" fn create_device(
    physical: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Device,
) -> vk::Result {
    let instance = with(|s| {
        let instance = s.physical.get(&physical);
        instance
            .or_else(|| s.instances.keys().next())
            .copied()
            .unwrap_or_default()
    });
    // SAFETY: a live instance.
    let found = unsafe { instance_fn(instance, c"vkCreateDevice") };
    let result = real!(
        found,
        vk::PFN_vkCreateDevice,
        (physical, info, allocator, out),
        vk::Result::ERROR_INITIALIZATION_FAILED
    );
    if result == vk::Result::SUCCESS {
        guarded("a new Vulkan device", || {
            with(|s| {
                let Some(instance) = s.instances.get(&instance) else {
                    return;
                };
                // SAFETY: the call succeeded, so `out` holds a live device
                // of this instance.
                let made = unsafe {
                    let device = ash::Device::load(instance.fp_v1_0(), *out);
                    Device {
                        device,
                        physical,
                        memory: instance.get_physical_device_memory_properties(physical),
                        families: instance.get_physical_device_queue_family_properties(physical),
                        get_proc: instance.fp_v1_0().get_device_proc_addr,
                        painters: Vec::new(),
                        retired: Vec::new(),
                    }
                };
                s.devices.insert(made.device.handle(), made);
            })
        });
    }
    result
}

unsafe extern "system" fn destroy_device(
    device: vk::Device,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    // SAFETY: a live device until the call below.
    let found = unsafe { device_fn(device, c"vkDestroyDevice") };
    let gone = with(|s| {
        s.queues.retain(|_, q| q.device != device);
        s.swapchains.retain(|_, c| c.device != device);
        s.devices.remove(&device)
    });
    guarded("a Vulkan device going", || {
        if let Some(gone) = gone {
            // SAFETY: the app is done with the device, so it's idle once our
            // own work is; everything destroyed is ours.
            unsafe {
                let _ = gone.device.device_wait_idle();
                for semaphore in gone.retired {
                    gone.device.destroy_semaphore(semaphore, None);
                }
            }
            for painter in gone.painters {
                painter.destroy();
            }
        }
    });
    real!(found, vk::PFN_vkDestroyDevice, (device, allocator), ())
}

fn queue_made(device: vk::Device, family: u32, queue: vk::Queue) {
    with(|s| s.queues.insert(queue, Queue { device, family }));
}

unsafe extern "system" fn get_device_queue(
    device: vk::Device,
    family: u32,
    index: u32,
    out: *mut vk::Queue,
) {
    // SAFETY: a live device; the app's own arguments.
    let found = unsafe { device_fn(device, c"vkGetDeviceQueue") };
    real!(
        found,
        vk::PFN_vkGetDeviceQueue,
        (device, family, index, out),
        ()
    );
    // SAFETY: the call wrote the queue.
    queue_made(device, family, unsafe { *out });
}

unsafe extern "system" fn get_device_queue2(
    device: vk::Device,
    info: *const vk::DeviceQueueInfo2<'_>,
    out: *mut vk::Queue,
) {
    // SAFETY: a live device; the app's own arguments.
    let found = unsafe { device_fn(device, c"vkGetDeviceQueue2") };
    real!(found, vk::PFN_vkGetDeviceQueue2, (device, info, out), ());
    // SAFETY: the call read the info and wrote the queue.
    unsafe { queue_made(device, (*info).queue_family_index, *out) };
}

fn surface_made(result: vk::Result, surface: *const vk::SurfaceKHR, window: isize) {
    if result == vk::Result::SUCCESS {
        // SAFETY: the call succeeded, so it wrote the surface.
        let surface = unsafe { *surface };
        with(|s| s.surfaces.insert(surface, window));
    }
}

unsafe extern "system" fn create_xcb_surface(
    instance: vk::Instance,
    info: *const vk::XcbSurfaceCreateInfoKHR<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::SurfaceKHR,
) -> vk::Result {
    // SAFETY: a live instance.
    let found = unsafe { instance_fn(instance, c"vkCreateXcbSurfaceKHR") };
    let result = real!(
        found,
        vk::PFN_vkCreateXcbSurfaceKHR,
        (instance, info, allocator, out),
        vk::Result::ERROR_INITIALIZATION_FAILED
    );
    // SAFETY: the app's own, valid info.
    surface_made(result, out, unsafe { (*info).window } as isize);
    result
}

unsafe extern "system" fn create_xlib_surface(
    instance: vk::Instance,
    info: *const vk::XlibSurfaceCreateInfoKHR<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::SurfaceKHR,
) -> vk::Result {
    // SAFETY: a live instance.
    let found = unsafe { instance_fn(instance, c"vkCreateXlibSurfaceKHR") };
    let result = real!(
        found,
        vk::PFN_vkCreateXlibSurfaceKHR,
        (instance, info, allocator, out),
        vk::Result::ERROR_INITIALIZATION_FAILED
    );
    // SAFETY: the app's own, valid info.
    surface_made(result, out, unsafe { (*info).window } as isize);
    result
}

unsafe extern "system" fn destroy_surface(
    instance: vk::Instance,
    surface: vk::SurfaceKHR,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    // SAFETY: a live instance.
    let found = unsafe { instance_fn(instance, c"vkDestroySurfaceKHR") };
    let gone = with(|s| {
        let window = s.surfaces.remove(&surface)?;
        // The app may have made the window another surface already.
        (!s.surfaces.values().any(|w| *w == window)).then_some(window)
    });
    if let Some(window) = gone {
        window::forget(window);
    }
    real!(
        found,
        vk::PFN_vkDestroySurfaceKHR,
        (instance, surface, allocator),
        ()
    )
}

unsafe extern "system" fn create_swapchain(
    device: vk::Device,
    info: *const vk::SwapchainCreateInfoKHR<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::SwapchainKHR,
) -> vk::Result {
    // SAFETY: a live device.
    let found = unsafe { device_fn(device, c"vkCreateSwapchainKHR") };
    // SAFETY: the app's own, valid info.
    let theirs = unsafe { *info };
    let mut asked = theirs;
    if window_of(theirs.surface).is_some() && copyable(device, theirs.surface) {
        // To keep the app's frame, and to put it back.
        asked.image_usage |= COPIED;
    }
    let mut result = real!(
        found,
        vk::PFN_vkCreateSwapchainKHR,
        (device, &asked, allocator, out),
        vk::Result::ERROR_INITIALIZATION_FAILED
    );
    if result != vk::Result::SUCCESS && asked.image_usage != theirs.image_usage {
        asked = theirs;
        result = real!(
            found,
            vk::PFN_vkCreateSwapchainKHR,
            (device, info, allocator, out),
            vk::Result::ERROR_INITIALIZATION_FAILED
        );
    }
    if result == vk::Result::SUCCESS {
        // SAFETY: the call succeeded, so it wrote the swapchain.
        let made = unsafe { *out };
        guarded("a new swapchain", || swapchain_made(device, &asked, made));
    }
    result
}

fn window_of(surface: vk::SurfaceKHR) -> Option<isize> {
    with(|s| s.surfaces.get(&surface).copied())
}

/// How the overlay uses the app's images beyond drawing on them.
const COPIED: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::TRANSFER_SRC.as_raw() | vk::ImageUsageFlags::TRANSFER_DST.as_raw(),
);

/// Whether the surface's images may be copied from and to.
fn copyable(device: vk::Device, surface: vk::SurfaceKHR) -> bool {
    let Some((physical, instance)) = with(|s| {
        let physical = s.devices.get(&device)?.physical;
        Some((physical, *s.physical.get(&physical)?))
    }) else {
        return false;
    };
    let mut found = vk::SurfaceCapabilitiesKHR::default();
    let name = c"vkGetPhysicalDeviceSurfaceCapabilitiesKHR";
    // SAFETY: a live instance.
    let get = unsafe { instance_fn(instance, name) };
    let result = real!(
        get,
        vk::PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR,
        (physical, surface, &mut found),
        vk::Result::ERROR_UNKNOWN
    );
    result == vk::Result::SUCCESS && found.supported_usage_flags.contains(COPIED)
}

fn swapchain_made(
    device: vk::Device,
    info: &vk::SwapchainCreateInfoKHR<'_>,
    made: vk::SwapchainKHR,
) {
    let Some(window) = window_of(info.surface) else {
        log!("a swapchain for a window the overlay doesn't know; not drawing on it");
        return;
    };
    // SAFETY: a live device; first the count is asked for, then that many.
    let get = unsafe { device_fn(device, c"vkGetSwapchainImagesKHR") };
    let mut count = 0;
    let mut images = Vec::new();
    for _ in 0..2 {
        images.resize(count as usize, vk::Image::null());
        let into = if images.is_empty() {
            std::ptr::null_mut()
        } else {
            images.as_mut_ptr()
        };
        let result = real!(
            get,
            vk::PFN_vkGetSwapchainImagesKHR,
            (device, made, &mut count, into),
            vk::Result::ERROR_UNKNOWN
        );
        if result.as_raw() < 0 {
            log!("couldn't get a swapchain's images: {result}");
            return;
        }
    }
    images.truncate(count as usize);
    let (width, height) = (info.image_extent.width, info.image_extent.height);
    let drawable = supported(info.image_format).is_some()
        && info
            .image_usage
            .contains(vk::ImageUsageFlags::COLOR_ATTACHMENT);
    let new = window::made(window);
    if new || !drawable {
        log!(
            "window {window:#x} draws {width}x{height} frames in format {}, alpha {:#x}, {}{}",
            info.image_format.as_raw(),
            info.composite_alpha.as_raw(),
            images.len(),
            if drawable {
                " images"
            } else {
                " images; the overlay can't draw on those"
            }
        );
    }
    with(|s| {
        s.swapchains.insert(
            made,
            Swapchain {
                device,
                window,
                images,
                extent: info.image_extent,
                pixels: Pixels {
                    format: info.image_format,
                    premultiplied: info.composite_alpha
                        == vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
                },
                readable: info.image_usage.contains(COPIED),
                slots: Vec::new(),
                copy: None,
                copied: false,
                presents: None,
                spare: None,
                failed: !drawable,
                sampling: false,
            },
        )
    });
}

unsafe extern "system" fn destroy_swapchain(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    // SAFETY: a live device.
    let found = unsafe { device_fn(device, c"vkDestroySwapchainKHR") };
    guarded("a swapchain going", || {
        with(|s| {
            if let Some(gone) = s.swapchains.remove(&swapchain)
                && let Some(device) = s.devices.get_mut(&device)
            {
                release(device, gone);
            }
        })
    });
    real!(
        found,
        vk::PFN_vkDestroySwapchainKHR,
        (device, swapchain, allocator),
        ()
    )
}

/// How long to wait for the GPU to finish a frame of ours.
const FRAME_WAIT: u64 = 2_000_000_000;
/// Semaphores kept from swapchains gone, in case a present still waits.
const RETIRED: usize = 16;

fn release(device: &mut Device, gone: Swapchain) {
    let Some(painter) = device
        .painters
        .iter()
        .find(|p| p.pixels().format == gone.pixels.format)
    else {
        return;
    };
    let fences: Vec<_> = gone.slots.iter().map(|s| s.fence).collect();
    if !fences.is_empty() {
        // SAFETY: our own fences.
        let waited = unsafe { device.device.wait_for_fences(&fences, true, FRAME_WAIT) };
        if waited.is_err() {
            // Still in use, or the device is lost: leaked rather than freed.
            return;
        }
    }
    for slot in gone.slots {
        device.retired.extend(painter.destroy_slot(slot));
    }
    device.retired.extend(gone.spare);
    if let Some(copy) = gone.copy {
        painter.destroy_image(copy);
    }
    let old = device.retired.len().saturating_sub(RETIRED);
    for semaphore in device.retired.drain(..old) {
        // SAFETY: ours; several swapchains have come and gone since.
        unsafe { device.device.destroy_semaphore(semaphore, None) };
    }
}

unsafe extern "system" fn queue_present(
    queue: vk::Queue,
    info: *const vk::PresentInfoKHR<'_>,
) -> vk::Result {
    let device = with(|s| s.queues.get(&queue).map(|q| q.device)).unwrap_or_default();
    // SAFETY: a live device, which the queue is of.
    let found = unsafe { device_fn(device, c"vkQueuePresentKHR") };
    // SAFETY: the app's own, valid info.
    let theirs = unsafe { &*info };
    let drawn = guarded("drawing on a frame", || draw(queue, theirs)).flatten();
    let _queues = queues();
    let Some(drawn) = drawn else {
        return real!(
            found,
            vk::PFN_vkQueuePresentKHR,
            (queue, info),
            vk::Result::ERROR_DEVICE_LOST
        );
    };
    // Our drawing waited for theirs; the present waits for ours.
    let mut ours = *theirs;
    ours.wait_semaphore_count = 1;
    ours.p_wait_semaphores = &drawn;
    // SAFETY: the chain the app passed, which it leaves alone meanwhile.
    let undo = unsafe { drop_regions(&mut ours) };
    let result = real!(
        found,
        vk::PFN_vkQueuePresentKHR,
        (queue, &ours),
        vk::Result::ERROR_DEVICE_LOST
    );
    if let Some((link, was)) = undo {
        // SAFETY: as `drop_regions` found it.
        unsafe { (*link).p_next = was };
    }
    result
}

/// Our version of a call on a queue: the app's own, one at a time with ours.
macro_rules! on_queue {
    ($ours:ident, $name:literal, $pfn:ty, ($($arg:ident: $type:ty),*)) => {
        unsafe extern "system" fn $ours(queue: vk::Queue $(, $arg: $type)*) -> vk::Result {
            let device = with(|s| s.queues.get(&queue).map(|q| q.device)).unwrap_or_default();
            // SAFETY: a live device, which the queue is of.
            let found = unsafe { device_fn(device, $name) };
            let _queues = queues();
            real!(found, $pfn, (queue $(, $arg)*), vk::Result::ERROR_DEVICE_LOST)
        }
    };
}

on_queue!(
    queue_submit,
    c"vkQueueSubmit",
    vk::PFN_vkQueueSubmit,
    (count: u32, submits: *const vk::SubmitInfo<'_>, fence: vk::Fence)
);
on_queue!(
    queue_submit2,
    c"vkQueueSubmit2",
    vk::PFN_vkQueueSubmit2,
    (count: u32, submits: *const vk::SubmitInfo2<'_>, fence: vk::Fence)
);
on_queue!(
    queue_submit2_khr,
    c"vkQueueSubmit2KHR",
    vk::PFN_vkQueueSubmit2,
    (count: u32, submits: *const vk::SubmitInfo2<'_>, fence: vk::Fence)
);
on_queue!(
    queue_wait_idle,
    c"vkQueueWaitIdle",
    vk::PFN_vkQueueWaitIdle,
    ()
);

unsafe extern "system" fn device_wait_idle(device: vk::Device) -> vk::Result {
    // SAFETY: a live device.
    let found = unsafe { device_fn(device, c"vkDeviceWaitIdle") };
    let _queues = queues();
    real!(
        found,
        vk::PFN_vkDeviceWaitIdle,
        (device),
        vk::Result::ERROR_DEVICE_LOST
    )
}

/// What became of a frame the overlay wanted to present itself.
pub enum Repeated {
    /// It's on its way to the screen.
    Done,
    /// Every image is in use; it's worth another try in a moment.
    Busy,
    /// Not from here: only the app can draw the window now.
    No,
}

/// Shows the app's last frame again with the overlay as it is now, for when
/// the app itself has nothing new to show. Only where the app reads its
/// events: between those it isn't in the middle of a frame.
pub fn repeat(window: isize) -> Repeated {
    let here = std::thread::current().id();
    let Some((device, swapchain, queue)) = with(|s| {
        let (&handle, chain) = s
            .swapchains
            .iter()
            .find(|(_, c)| c.window == window && c.copied && !c.failed)?;
        let (queue, thread) = chain.presents?;
        (thread == here).then_some((chain.device, handle, queue))
    }) else {
        return Repeated::No;
    };
    // SAFETY: a live device, as it has a swapchain.
    let (acquire, present) = unsafe {
        (
            device_fn(device, c"vkAcquireNextImageKHR"),
            device_fn(device, c"vkQueuePresentKHR"),
        )
    };
    let spare = with(|s| {
        let (chain, painter) = s.painter(swapchain)?;
        if chain.spare.is_none() {
            chain.spare = painter.semaphore().ok();
        }
        chain.spare
    });
    let Some(spare) = spare else {
        return Repeated::No;
    };
    let mut index = 0;
    let acquired = real!(
        acquire,
        vk::PFN_vkAcquireNextImageKHR,
        (device, swapchain, 0, spare, vk::Fence::null(), &mut index),
        vk::Result::ERROR_DEVICE_LOST
    );
    match acquired {
        vk::Result::SUCCESS | vk::Result::SUBOPTIMAL_KHR => {}
        vk::Result::NOT_READY | vk::Result::TIMEOUT => return Repeated::Busy,
        // The window was resized, say: the app is about to draw it anew.
        _ => return Repeated::No,
    }
    let (swapchains, indices) = ([swapchain], [index]);
    let info = vk::PresentInfoKHR::default()
        .swapchains(&swapchains)
        .image_indices(&indices);
    let Some(drawn) = draw_on(queue, &info, true) else {
        // Its image can't be given back, so don't take another.
        with(|s| {
            if let Some(chain) = s.swapchains.get_mut(&swapchain) {
                chain.presents = None;
                chain.copied = false;
            }
        });
        log!("couldn't show the overlay's changes; they'll wait for the app's own frames");
        return Repeated::No;
    };
    let waits = [drawn];
    let info = info.wait_semaphores(&waits);
    let _queues = queues();
    // If this fails, so will the app's next, and it knows what to do.
    let _ = real!(
        present,
        vk::PFN_vkQueuePresentKHR,
        (queue, &info),
        vk::Result::ERROR_DEVICE_LOST
    );
    Repeated::Done
}

/// Takes the list of what the app changed out of a present: we may have
/// changed more. Returns how to put it back, if it was inside the app's own
/// chain.
unsafe fn drop_regions(
    info: &mut vk::PresentInfoKHR<'_>,
) -> Option<(
    *mut vk::BaseInStructure<'static>,
    *const vk::BaseInStructure<'static>,
)> {
    let mut link: *mut vk::BaseInStructure<'static> = std::ptr::null_mut();
    let mut next: *const vk::BaseInStructure<'static> = info.p_next.cast();
    // SAFETY: a chain of structures that each start with their type and a
    // pointer to the next.
    unsafe {
        while !next.is_null() {
            if (*next).s_type == vk::StructureType::PRESENT_REGIONS_KHR {
                if link.is_null() {
                    info.p_next = (*next).p_next.cast();
                    return None;
                }
                (*link).p_next = (*next).p_next;
                return Some((link, next));
            }
            link = next.cast_mut();
            next = (*next).p_next;
        }
    }
    None
}

/// Draws the overlay on the frames about to be presented. Returns the
/// semaphore the present has to wait on instead of the app's, or `None` if
/// nothing was submitted.
fn draw(queue: vk::Queue, info: &vk::PresentInfoKHR<'_>) -> Option<vk::Semaphore> {
    draw_on(queue, info, false)
}

/// `repeat` for a frame of ours: the app's last one goes on the image first,
/// and drawing waits for the image rather than for the app.
fn draw_on(queue: vk::Queue, info: &vk::PresentInfoKHR<'_>, repeat: bool) -> Option<vk::Semaphore> {
    let count = info.swapchain_count as usize;
    // SAFETY: arrays of the lengths the app says.
    let (swapchains, indices, waits) = unsafe {
        (
            slice(info.p_swapchains, count),
            slice(info.p_image_indices, count),
            slice(info.p_wait_semaphores, info.wait_semaphore_count as usize),
        )
    };
    with(|s| {
        let family = s.queues.get(&queue)?;
        let device = s.devices.get_mut(&family.device)?;
        let graphics = device
            .families
            .get(family.family as usize)
            .is_some_and(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS));
        if !graphics {
            return None;
        }
        let mut acquired = [vk::Semaphore::null()];
        let mut commands = Vec::new();
        let mut fence = vk::Fence::null();
        let mut drawn = vk::Semaphore::null();
        // One frame per present, which is all Phoenix does: each frame has
        // its own fence and semaphore, and a submission takes one.
        let (&handle, &index) = (swapchains.first()?, indices.first()?);
        let chain = s.swapchains.get_mut(&handle).filter(|c| !c.failed)?;
        if !repeat {
            chain.copied = false;
            chain.presents = Some((queue, std::thread::current().id()));
        }
        if count == 1 {
            let spare = chain.spare;
            match draw_frame(device, family.family, chain, index as usize, repeat) {
                Ok(slot) => {
                    let (slot, spare_now) = slot?;
                    if repeat && let Some(spare) = spare {
                        // The slot's last use is over, so its own is free to
                        // be the next spare.
                        acquired = [spare];
                        *spare_now = Some(std::mem::replace(&mut slot.acquired, spare));
                    }
                    commands.push(slot.commands);
                    fence = slot.fence;
                    drawn = slot.drawn;
                }
                Err(e) => {
                    log!("couldn't draw on window {:#x}: {e}", chain.window);
                    chain.failed = true;
                }
            }
        }
        if commands.is_empty() {
            return None;
        }
        let waits = if repeat { &acquired } else { waits };
        let stages = vec![vk::PipelineStageFlags::ALL_COMMANDS; waits.len()];
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(waits)
            .wait_dst_stage_mask(&stages)
            .command_buffers(&commands)
            .signal_semaphores(std::slice::from_ref(&drawn));
        // SAFETY: on the queue the app is presenting on, which it doesn't
        // use from elsewhere meanwhile; the fence isn't in use.
        let submitted = unsafe {
            let _queues = queues();
            device
                .device
                .reset_fences(&[fence])
                .and_then(|()| device.device.queue_submit(queue, &[submit], fence))
        };
        if let Err(e) = submitted {
            log!("couldn't submit the overlay's drawing: {e}");
            chain.failed = true;
            return None;
        }
        Some(drawn)
    })
}

/// An array Vulkan was passed: null if it's empty.
unsafe fn slice<'a, T>(data: *const T, len: usize) -> &'a [T] {
    if data.is_null() || len == 0 {
        &[]
    } else {
        // SAFETY: as the caller says.
        unsafe { std::slice::from_raw_parts(data, len) }
    }
}

/// Records the drawing on image `index` of the swapchain. `None` if there's
/// nothing to draw.
fn draw_frame<'a>(
    device: &mut Device,
    family: u32,
    chain: &'a mut Swapchain,
    index: usize,
    repeat: bool,
) -> Result<Option<(&'a mut Slot, &'a mut Option<vk::Semaphore>)>, String> {
    let window = chain.window;
    let extent = chain.extent;
    let at = match device.painters.iter().position(|p| {
        p.pixels().format == chain.pixels.format
            && p.pixels().premultiplied == chain.pixels.premultiplied
    }) {
        Some(at) => at,
        None => {
            device.painters.push(Painter::new(
                device.device.clone(),
                device.memory,
                family,
                chain.pixels,
            )?);
            log!("ready to draw on window {window:#x}");
            device.painters.len() - 1
        }
    };
    let painter = &mut device.painters[at];
    if chain.slots.is_empty() {
        for &image in &chain.images {
            chain.slots.push(painter.slot(image, extent)?);
        }
    }
    let image = *chain.images.get(index).ok_or("no such image")?;

    if !repeat {
        // The app drew something, so its controls may have moved.
        crate::anchor::refresh();
    }
    window::presented(window);
    if chain.sampling {
        for slot in &mut chain.slots {
            if let Some(colors) = painter.take_samples(slot, extent) {
                crate::gui::set_samples(crate::theme::dominant(colors, 16, 0.001));
                chain.sampling = false;
            }
        }
    }

    let scale = super::x11::scale();
    let visible = window::visible();
    let mut layout = if visible {
        Layout::new(window, scale, (0, 0))
    } else {
        Layout::default()
    };
    // Every frame is kept, whatever is drawn on it now: the overlay may
    // change before the app shows another.
    if chain.readable && chain.copy.is_none() {
        chain.copy = Some(painter.frame_copy(extent)?);
    }
    layout.shifted(layout.shift.is_some() && chain.copy.is_some());
    crate::shift::set(window, layout.shift);
    let kept_deleted = crate::config::features().kept_deleted();
    let changes = Changes {
        theme: crate::recolor::current(),
        shift: layout.shift,
        tinted: if visible && kept_deleted {
            tinted(window)
        } else {
            Vec::new()
        },
    };
    let frame = visible
        .then(|| {
            window::with(window, |w| {
                w.gui.run(
                    (extent.width, extent.height),
                    scale,
                    &layout.docks,
                    &layout.marks,
                )
            })
        })
        .flatten();
    let sample = crate::gui::take_sample_request() && painter.can_sample() && chain.readable;
    if sample {
        chain.sampling = true;
    }
    super::x11::show_cursor(window);
    let mut delay = frame.as_ref().and_then(|f| f.repaint_after);
    if chain.sampling {
        // Show what was found as soon as the GPU has it.
        delay = Some(Duration::from_millis(30));
    }
    if let Some(delay) = delay {
        window::schedule_repaint(window, delay);
    }
    if frame.is_none() && changes.theme.is_none() && chain.copy.is_none() {
        return Ok(None);
    }

    let slot = &mut chain.slots[index];
    // The app got this image back, so the last frame on it is long done.
    // SAFETY: our own fence.
    unsafe {
        device
            .device
            .wait_for_fences(&[slot.fence], true, FRAME_WAIT)
    }
    .map_err(|e| e.to_string())?;
    window::with(window, |w| {
        let result = painter.record(
            slot,
            window,
            image,
            extent,
            (chain.copy.as_ref(), repeat),
            &changes,
            sample,
            frame.as_ref().map(|f| (f, w.gui.textures())),
        );
        if let Some(frame) = &frame {
            w.gui.free(&frame.free);
        }
        result
    })
    .unwrap_or_else(|| Err("the window is gone".into()))?;
    chain.copied = chain.copy.is_some();
    Ok(Some((&mut chain.slots[index], &mut chain.spare)))
}

/// The parts of the window's messages to recolour. What a menu or popup
/// covers isn't the message any more.
fn tinted(window: isize) -> Vec<(crate::dock::Rect, crate::dock::Tone)> {
    let covers = crate::anchor::open_menus(window);
    let mut tinted = crate::anchor::tinted(window);
    tinted.retain(|(r, _)| !crate::anchor::covered(&covers, r));
    tinted
}

#[cfg(test)]
mod tests {
    // Vulkan's chains are easier to read built up in order.
    #![allow(clippy::field_reassign_with_default)]

    use super::*;

    #[test]
    fn changed_regions_are_taken_out_of_a_present() {
        let mut last = vk::PresentIdKHR::default();
        let mut regions = vk::PresentRegionsKHR::default();
        regions.p_next = (&raw const last).cast();
        // First in the chain: only our copy of the info changes.
        let mut info = vk::PresentInfoKHR::default();
        info.p_next = (&raw const regions).cast();
        // SAFETY: a valid chain.
        assert!(unsafe { drop_regions(&mut info) }.is_none());
        assert_eq!(info.p_next, (&raw const last).cast());
        // After another: that one changes, until it's put back.
        regions.p_next = std::ptr::null();
        last.p_next = (&raw const regions).cast();
        info.p_next = (&raw const last).cast();
        // SAFETY: a valid chain.
        let (link, was) = unsafe { drop_regions(&mut info) }.unwrap();
        assert_eq!(info.p_next, (&raw const last).cast());
        assert_eq!(link, (&raw mut last).cast());
        assert_eq!(was, (&raw const regions).cast());
        // SAFETY: `link` is `last`, still alive.
        assert!(unsafe { (*link).p_next }.is_null());
    }

    #[test]
    fn handles_are_only_replaced_by_name() {
        assert!(ours(c"vkQueuePresentKHR").is_some());
        assert!(ours(c"vkQueueSubmit").is_some());
        assert!(ours(c"vkCmdDraw").is_none());
    }
}
