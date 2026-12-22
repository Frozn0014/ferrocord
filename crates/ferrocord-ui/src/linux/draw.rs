//! Draws on one of the app's frames with Vulkan: first the frame itself
//! again where it's changed (a theme, red text, the moved member list), then
//! egui's triangles.
//!
//! Everything goes into a command buffer of ours, which `vulkan` submits on
//! the app's queue just before the frame is presented. A [`Painter`] holds
//! what's the same for every frame of a device and format; a [`Slot`], one
//! per swapchain image, holds what one frame in flight uses. A slot's fence
//! says when the GPU is done with it, and with everything submitted before.

use std::collections::HashMap;
use std::sync::Arc;

use ash::vk;
use egui::epaint::{Primitive, TextureId, Vertex};

use crate::dock::{MAX_HOLES, MESSAGE_BACKGROUND, MESSAGE_TEXT, Rect, Shift, Tone};
use crate::gui::{Frame, Texture};
use crate::theme::{EPSILON, LINE_SIZE, MAX_LINES, Rgb, TUBE};

pub type Result<T> = std::result::Result<T, String>;

fn text(e: vk::Result) -> String {
    e.to_string()
}

const LAYERS: vk::ImageSubresourceLayers = vk::ImageSubresourceLayers {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    mip_level: 0,
    base_array_layer: 0,
    layer_count: 1,
};

/// At most this many rectangles of text are recoloured at once.
const MAX_RECTS: usize = 64;
/// Textures in use at once, and frames in flight, at most.
const MAX_SETS: u32 = 512;

const THEME_BYTES: usize = (1 + MAX_LINES * LINE_SIZE) * 16;
const APP_BYTES: usize = (2 + MAX_HOLES + 2 * MAX_RECTS) * 16;

/// The shaders with their constants filled in.
fn source() -> String {
    let vec3 = |c: [u8; 3]| {
        let [r, g, b] = c.map(|v| v as f32 / 255.0);
        format!("vec3<f32>({r:.4}, {g:.4}, {b:.4})")
    };
    format!(
        "const LINES = {}u;\nconst LINE_SIZE = {LINE_SIZE}u;\nconst HOLES = {MAX_HOLES};\n\
         const RECTS = {MAX_RECTS};\nconst EPSILON: f32 = {EPSILON:e};\nconst TUBE: f32 = {TUBE:e};\n\
         const TEXT = {};\nconst BACKGROUND = {};\n{}",
        MAX_LINES * LINE_SIZE,
        vec3(MESSAGE_TEXT),
        vec3(MESSAGE_BACKGROUND),
        include_str!("shaders.wgsl")
    )
}

/// The shaders as SPIR-V, one module with every entry point.
fn compile() -> Result<Vec<u32>> {
    use naga::back::spv;
    use naga::valid::{Capabilities, ValidationFlags, Validator};
    let source = source();
    let module = naga::front::wgsl::parse_str(&source).map_err(|e| e.emit_to_string(&source))?;
    let info = Validator::new(ValidationFlags::all(), Capabilities::IMMEDIATES)
        .validate(&module)
        .map_err(|e| e.emit_to_string(&source))?;
    let options = spv::Options {
        // Vulkan's own coordinates: y grows downwards.
        flags: spv::WriterFlags::empty(),
        ..Default::default()
    };
    spv::write_vec(&module, &info, &options, None).map_err(|e| e.to_string())
}

/// What the app's frame needs changed.
#[derive(Default)]
pub struct Changes {
    pub theme: Option<(u64, Arc<Vec<[f32; 4]>>)>,
    pub shift: Option<Shift>,
    pub tinted: Vec<(Rect, Tone)>,
}

impl Changes {
    fn any(&self) -> bool {
        self.theme.is_some() || self.shift.is_some() || !self.tinted.is_empty()
    }
}

/// How a frame's pixels are to be read.
#[derive(Clone, Copy)]
pub struct Pixels {
    pub format: vk::Format,
    pub premultiplied: bool,
}

/// Whether the overlay can draw on frames of this format, and whether the
/// format converts to and from linear.
pub fn supported(format: vk::Format) -> Option<bool> {
    match format {
        vk::Format::B8G8R8A8_UNORM
        | vk::Format::R8G8B8A8_UNORM
        | vk::Format::A2B10G10R10_UNORM_PACK32
        | vk::Format::A2R10G10B10_UNORM_PACK32 => Some(false),
        vk::Format::B8G8R8A8_SRGB | vk::Format::R8G8B8A8_SRGB => Some(true),
        _ => None,
    }
}

pub struct Buffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: usize,
    mapped: *mut u8,
}

pub struct Image {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
}

struct GpuTexture {
    generation: u64,
    image: Image,
    set: vk::DescriptorSet,
}

/// Things a frame used that go once it's done.
enum Garbage {
    Buffer(Buffer),
    Image(Image),
    Set(vk::DescriptorSet),
}

/// What one frame in flight uses.
pub struct Slot {
    pub commands: vk::CommandBuffer,
    pub fence: vk::Fence,
    /// Signalled once we've drawn, for the present to wait on.
    pub drawn: vk::Semaphore,
    /// Signalled when the image is free, for a frame the overlay presents
    /// itself.
    pub acquired: vk::Semaphore,
    framebuffer: vk::Framebuffer,
    view: vk::ImageView,
    vertices: Option<Buffer>,
    indices: Option<Buffer>,
    constants: Buffer,
    /// The frame and constants, for the app pass.
    set: vk::DescriptorSet,
    garbage: Vec<Garbage>,
    /// The frame's pixels, asked for by the theme panel.
    readback: Option<Buffer>,
}

/// What's the same for every frame of one device and format.
pub struct Painter {
    device: ash::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
    pixels: Pixels,
    linear: bool,
    commands: vk::CommandPool,
    sets: vk::DescriptorPool,
    pass: vk::RenderPass,
    ui_sets: vk::DescriptorSetLayout,
    ui_layout: vk::PipelineLayout,
    ui: vk::Pipeline,
    app_sets: vk::DescriptorSetLayout,
    app_layout: vk::PipelineLayout,
    app: vk::Pipeline,
    smooth: vk::Sampler,
    sharp: vk::Sampler,
    /// By window and egui's id.
    textures: HashMap<(isize, TextureId), GpuTexture>,
}

// SAFETY: the mapped pointers are to memory of ours, used under `vulkan`'s
// lock.
unsafe impl Send for Buffer {}

impl Painter {
    pub fn pixels(&self) -> Pixels {
        self.pixels
    }

    pub fn new(
        device: ash::Device,
        memory: vk::PhysicalDeviceMemoryProperties,
        family: u32,
        pixels: Pixels,
    ) -> Result<Painter> {
        let linear = supported(pixels.format).ok_or("unsupported frame format")?;
        let code = compile()?;
        // SAFETY: plain Vulkan calls making objects on a live device; every
        // structure outlives the call it's passed to. If one fails, those
        // made before it are left to go with the device.
        unsafe {
            let shader = device
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)
                .map_err(text)?;
            let commands = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(family)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .map_err(text)?;
            let sizes = [
                (vk::DescriptorType::SAMPLED_IMAGE, MAX_SETS),
                (vk::DescriptorType::SAMPLER, MAX_SETS),
                (vk::DescriptorType::UNIFORM_BUFFER, MAX_SETS),
            ]
            .map(|(ty, descriptor_count)| vk::DescriptorPoolSize {
                ty,
                descriptor_count,
            });
            let sets = device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(MAX_SETS)
                        .pool_sizes(&sizes)
                        .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET),
                    None,
                )
                .map_err(text)?;
            let pass = render_pass(&device, pixels.format)?;
            let sampler = |filter| {
                device
                    .create_sampler(
                        &vk::SamplerCreateInfo::default()
                            .mag_filter(filter)
                            .min_filter(filter)
                            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                        None,
                    )
                    .map_err(text)
            };
            let smooth = sampler(vk::Filter::LINEAR)?;
            let sharp = sampler(vk::Filter::NEAREST)?;
            let layout = |types: &[vk::DescriptorType]| {
                let bindings: Vec<_> = types
                    .iter()
                    .enumerate()
                    .map(|(i, &ty)| {
                        vk::DescriptorSetLayoutBinding::default()
                            .binding(i as u32)
                            .descriptor_type(ty)
                            .descriptor_count(1)
                            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
                    })
                    .collect();
                device
                    .create_descriptor_set_layout(
                        &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                        None,
                    )
                    .map_err(text)
            };
            let ui_sets = layout(&[
                vk::DescriptorType::SAMPLED_IMAGE,
                vk::DescriptorType::SAMPLER,
            ])?;
            let app_sets = layout(&[
                vk::DescriptorType::SAMPLED_IMAGE,
                vk::DescriptorType::UNIFORM_BUFFER,
                vk::DescriptorType::UNIFORM_BUFFER,
            ])?;
            let ui_layout = device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&[ui_sets])
                        .push_constant_ranges(&[vk::PushConstantRange {
                            stage_flags: PUSH_STAGES,
                            offset: 0,
                            size: PUSH_BYTES as u32,
                        }]),
                    None,
                )
                .map_err(text)?;
            let app_layout = device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().set_layouts(&[app_sets]),
                    None,
                )
                .map_err(text)?;
            let ui = pipeline(&device, shader, pass, ui_layout, true)?;
            let app = pipeline(&device, shader, pass, app_layout, false)?;
            device.destroy_shader_module(shader, None);
            Ok(Painter {
                device,
                memory,
                pixels,
                linear,
                commands,
                sets,
                pass,
                ui_sets,
                ui_layout,
                ui,
                app_sets,
                app_layout,
                app,
                smooth,
                sharp,
                textures: HashMap::new(),
            })
        }
    }

    /// Destroys everything. The device must be done with it all.
    pub fn destroy(mut self) {
        let device = self.device.clone();
        for (_, t) in self.textures.drain() {
            destroy_image(&device, t.image);
        }
        // SAFETY: ours, and unused now, as the caller says.
        unsafe {
            device.destroy_pipeline(self.ui, None);
            device.destroy_pipeline(self.app, None);
            device.destroy_pipeline_layout(self.ui_layout, None);
            device.destroy_pipeline_layout(self.app_layout, None);
            device.destroy_descriptor_set_layout(self.ui_sets, None);
            device.destroy_descriptor_set_layout(self.app_sets, None);
            device.destroy_sampler(self.smooth, None);
            device.destroy_sampler(self.sharp, None);
            device.destroy_render_pass(self.pass, None);
            device.destroy_descriptor_pool(self.sets, None);
            device.destroy_command_pool(self.commands, None);
        }
    }

    fn allocate_set(&self, layout: vk::DescriptorSetLayout) -> Result<vk::DescriptorSet> {
        // SAFETY: a plain call on our own pool.
        unsafe {
            self.device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.sets)
                    .set_layouts(&[layout]),
            )
        }
        .map(|s| s[0])
        .map_err(text)
    }

    /// What a frame in flight on this swapchain image needs.
    pub fn slot(&self, image: vk::Image, extent: vk::Extent2D) -> Result<Slot> {
        let constants =
            self.buffer(THEME_ROOM + APP_BYTES, vk::BufferUsageFlags::UNIFORM_BUFFER)?;
        let set = self.allocate_set(self.app_sets)?;
        // SAFETY: as in `new`.
        unsafe {
            let view = view(&self.device, image, self.pixels.format)?;
            let framebuffer = self
                .device
                .create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(self.pass)
                        .attachments(&[view])
                        .width(extent.width)
                        .height(extent.height)
                        .layers(1),
                    None,
                )
                .map_err(text)?;
            let commands = self
                .device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(self.commands)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                )
                .map_err(text)?[0];
            let fence = self
                .device
                .create_fence(
                    &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                    None,
                )
                .map_err(text)?;
            let drawn = self.semaphore()?;
            let acquired = self.semaphore()?;
            Ok(Slot {
                commands,
                fence,
                drawn,
                acquired,
                framebuffer,
                view,
                vertices: None,
                indices: None,
                constants,
                set,
                garbage: Vec::new(),
                readback: None,
            })
        }
    }

    pub fn semaphore(&self) -> Result<vk::Semaphore> {
        // SAFETY: a live device.
        unsafe {
            self.device
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
        }
        .map_err(text)
    }

    /// Destroys a slot whose fence is signalled. Its semaphores may still be
    /// waited on by the last present, so they're handed back to go later.
    pub fn destroy_slot(&self, mut slot: Slot) -> [vk::Semaphore; 2] {
        self.collect(&mut slot);
        for buffer in [
            slot.vertices,
            slot.indices,
            slot.readback,
            Some(slot.constants),
        ]
        .into_iter()
        .flatten()
        {
            destroy_buffer(&self.device, buffer);
        }
        // SAFETY: ours, and the GPU is done with them.
        unsafe {
            let _ = self.device.free_descriptor_sets(self.sets, &[slot.set]);
            self.device.destroy_framebuffer(slot.framebuffer, None);
            self.device.destroy_image_view(slot.view, None);
            self.device
                .free_command_buffers(self.commands, &[slot.commands]);
            self.device.destroy_fence(slot.fence, None);
        }
        [slot.drawn, slot.acquired]
    }

    fn collect(&self, slot: &mut Slot) {
        for garbage in slot.garbage.drain(..) {
            match garbage {
                Garbage::Buffer(b) => destroy_buffer(&self.device, b),
                Garbage::Image(i) => destroy_image(&self.device, i),
                // SAFETY: from our pool, and the GPU is done with it.
                Garbage::Set(s) => unsafe {
                    let _ = self.device.free_descriptor_sets(self.sets, &[s]);
                },
            }
        }
    }

    /// An image to copy frames into.
    pub fn frame_copy(&self, extent: vk::Extent2D) -> Result<Image> {
        self.image(
            extent,
            self.pixels.format,
            vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST,
        )
    }

    pub fn destroy_image(&self, image: Image) {
        destroy_image(&self.device, image);
    }

    /// The colours of the frame this slot last read back, every other pixel
    /// each way, once its fence is signalled.
    pub fn take_samples(&self, slot: &mut Slot, extent: vk::Extent2D) -> Option<Vec<Rgb>> {
        // SAFETY: a plain query.
        if slot.readback.is_none()
            || !unsafe { self.device.get_fence_status(slot.fence) }.unwrap_or(false)
        {
            return None;
        }
        let buffer = slot.readback.take()?;
        let (width, height) = (extent.width as usize, extent.height as usize);
        // SAFETY: the buffer was made this size, and the GPU is done
        // writing to it.
        let bytes = unsafe { std::slice::from_raw_parts(buffer.mapped, width * height * 4) };
        let bgr = matches!(
            self.pixels.format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB
        );
        let mut colors = Vec::with_capacity(width * height / 4);
        for row in bytes.chunks_exact(width * 4).step_by(2) {
            for p in row.as_chunks::<4>().0.iter().step_by(2) {
                if self.pixels.premultiplied && p[3] != 255 {
                    continue;
                }
                colors.push(if bgr {
                    [p[2], p[1], p[0]]
                } else {
                    [p[0], p[1], p[2]]
                });
            }
        }
        destroy_buffer(&self.device, buffer);
        Some(colors)
    }

    /// Whether frames of this format can be read back for the theme panel.
    pub fn can_sample(&self) -> bool {
        !matches!(
            self.pixels.format,
            vk::Format::A2B10G10R10_UNORM_PACK32 | vk::Format::A2R10G10B10_UNORM_PACK32
        )
    }

    /// Records the drawing on one frame into `slot`'s command buffer. The
    /// slot's fence must be signalled. `copy` is `None` if the app's frames
    /// can't be read, and then it isn't changed.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        slot: &mut Slot,
        window: isize,
        image: vk::Image,
        extent: vk::Extent2D,
        (copy, repeat): (Option<&Image>, bool),
        changes: &Changes,
        sample: bool,
        ui: Option<(&Frame, &HashMap<TextureId, Texture>)>,
    ) -> Result<()> {
        self.collect(slot);
        let device = self.device.clone();
        let commands = slot.commands;
        // SAFETY: the command buffer is ours and not in use, as the slot's
        // fence is signalled. Everything recorded is ours or the frame about
        // to be presented, which the app has finished with.
        unsafe {
            device
                .begin_command_buffer(
                    commands,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(text)?;
            if let Some((_, textures)) = ui {
                self.upload(slot, window, textures)?;
            }
            let change = copy.filter(|_| changes.any());
            if repeat && let Some(copy) = copy {
                self.put_back(commands, image, extent, copy);
                if sample {
                    self.copy_frame(slot, image, extent, None, true)?;
                }
            } else if copy.is_some() || sample {
                self.copy_frame(slot, image, extent, copy, sample)?;
            }
            device.cmd_begin_render_pass(
                commands,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(self.pass)
                    .framebuffer(slot.framebuffer)
                    .render_area(extent.into()),
                vk::SubpassContents::INLINE,
            );
            device.cmd_set_viewport(
                commands,
                0,
                &[vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: extent.width as f32,
                    height: extent.height as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            if let Some(copy) = change {
                self.draw_app(slot, extent, copy, changes);
            }
            let drawn = match ui {
                Some((frame, _)) => self.draw_ui(slot, window, extent, frame),
                None => Ok(()),
            };
            device.cmd_end_render_pass(commands);
            device.end_command_buffer(commands).map_err(text)?;
            drawn
        }
    }

    /// Puts the app's last frame, copied aside, on an image that holds none.
    unsafe fn put_back(
        &self,
        commands: vk::CommandBuffer,
        image: vk::Image,
        extent: vk::Extent2D,
        copy: &Image,
    ) {
        use vk::{AccessFlags as Access, ImageLayout as Layout};
        let from = (Layout::TRANSFER_SRC_OPTIMAL, Access::TRANSFER_READ);
        let to = (Layout::TRANSFER_DST_OPTIMAL, Access::TRANSFER_WRITE);
        let read = (Layout::SHADER_READ_ONLY_OPTIMAL, Access::SHADER_READ);
        // SAFETY: as in `record`. Whatever the image held isn't needed.
        unsafe {
            self.barrier(commands, copy.image, read, from);
            self.barrier(commands, image, (Layout::UNDEFINED, Access::empty()), to);
            self.device.cmd_copy_image(
                commands,
                copy.image,
                from.0,
                image,
                to.0,
                &[vk::ImageCopy {
                    src_subresource: LAYERS,
                    dst_subresource: LAYERS,
                    extent: extent.into(),
                    ..Default::default()
                }],
            );
            self.barrier(commands, copy.image, from, read);
            // As the render pass expects it.
            self.barrier(
                commands,
                image,
                to,
                (Layout::PRESENT_SRC_KHR, Access::MEMORY_READ),
            );
        }
    }

    /// Copies the app's frame aside, to draw from (`to`) and to read back.
    unsafe fn copy_frame(
        &self,
        slot: &mut Slot,
        image: vk::Image,
        extent: vk::Extent2D,
        to: Option<&Image>,
        sample: bool,
    ) -> Result<()> {
        let commands = slot.commands;
        let whole = LAYERS;
        // SAFETY: as in `record`.
        unsafe {
            self.barrier(
                commands,
                image,
                (
                    vk::ImageLayout::PRESENT_SRC_KHR,
                    vk::AccessFlags::MEMORY_WRITE,
                ),
                (
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    vk::AccessFlags::TRANSFER_READ,
                ),
            );
            if let Some(to) = to {
                self.barrier(
                    commands,
                    to.image,
                    (vk::ImageLayout::UNDEFINED, vk::AccessFlags::SHADER_READ),
                    (
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::AccessFlags::TRANSFER_WRITE,
                    ),
                );
                self.device.cmd_copy_image(
                    commands,
                    image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    to.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[vk::ImageCopy {
                        src_subresource: whole,
                        dst_subresource: whole,
                        extent: extent.into(),
                        ..Default::default()
                    }],
                );
                self.barrier(
                    commands,
                    to.image,
                    (
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::AccessFlags::TRANSFER_WRITE,
                    ),
                    (
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::AccessFlags::SHADER_READ,
                    ),
                );
            }
            if sample {
                let buffer = self.buffer(
                    extent.width as usize * extent.height as usize * 4,
                    vk::BufferUsageFlags::TRANSFER_DST,
                )?;
                self.device.cmd_copy_image_to_buffer(
                    commands,
                    image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    buffer.buffer,
                    &[vk::BufferImageCopy {
                        image_subresource: whole,
                        image_extent: extent.into(),
                        ..Default::default()
                    }],
                );
                self.device.cmd_pipeline_barrier(
                    commands,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::HOST,
                    vk::DependencyFlags::empty(),
                    &[vk::MemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::HOST_READ)],
                    &[],
                    &[],
                );
                if let Some(old) = slot.readback.replace(buffer) {
                    destroy_buffer(&self.device, old);
                }
            }
            // As the render pass expects it.
            self.barrier(
                commands,
                image,
                (
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    vk::AccessFlags::TRANSFER_READ,
                ),
                (
                    vk::ImageLayout::PRESENT_SRC_KHR,
                    vk::AccessFlags::MEMORY_READ,
                ),
            );
        }
        Ok(())
    }

    unsafe fn barrier(
        &self,
        commands: vk::CommandBuffer,
        image: vk::Image,
        from: (vk::ImageLayout, vk::AccessFlags),
        to: (vk::ImageLayout, vk::AccessFlags),
    ) {
        // SAFETY: as in `record`.
        unsafe {
            self.device.cmd_pipeline_barrier(
                commands,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[vk::ImageMemoryBarrier::default()
                    .old_layout(from.0)
                    .src_access_mask(from.1)
                    .new_layout(to.0)
                    .dst_access_mask(to.1)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(image)
                    .subresource_range(WHOLE)],
            );
        }
    }

    unsafe fn draw_app(&self, slot: &Slot, extent: vk::Extent2D, copy: &Image, changes: &Changes) {
        let mut flags = 0;
        if self.pixels.premultiplied {
            flags |= 1;
        }
        if self.linear {
            flags |= 2;
        }
        if let Some((_, lines)) = &changes.theme {
            flags |= 4;
            slot.constants.write(0, lines);
        }
        slot.constants
            .write(THEME_ROOM, &app_constants(changes, flags));
        let image = [vk::DescriptorImageInfo::default()
            .image_view(copy.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let part = |offset: usize, range: usize| {
            [vk::DescriptorBufferInfo {
                buffer: slot.constants.buffer,
                offset: offset as u64,
                range: range as u64,
            }]
        };
        let (theme, app) = (part(0, THEME_BYTES), part(THEME_ROOM, APP_BYTES));
        let write = |binding| {
            vk::WriteDescriptorSet::default()
                .dst_set(slot.set)
                .dst_binding(binding)
        };
        // SAFETY: as in `record`; the set isn't in use, as the slot isn't.
        unsafe {
            self.device.update_descriptor_sets(
                &[
                    write(0)
                        .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                        .image_info(&image),
                    write(1)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                        .buffer_info(&theme),
                    write(2)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                        .buffer_info(&app),
                ],
                &[],
            );
            self.device
                .cmd_bind_pipeline(slot.commands, vk::PipelineBindPoint::GRAPHICS, self.app);
            self.device.cmd_bind_descriptor_sets(
                slot.commands,
                vk::PipelineBindPoint::GRAPHICS,
                self.app_layout,
                0,
                &[slot.set],
                &[],
            );
            // Without a theme only the changed parts are drawn again.
            for area in changed_areas(changes, extent) {
                self.device.cmd_set_scissor(slot.commands, 0, &[area]);
                self.device.cmd_draw(slot.commands, 3, 1, 0, 0);
            }
        }
    }

    unsafe fn draw_ui(
        &self,
        slot: &mut Slot,
        window: isize,
        extent: vk::Extent2D,
        frame: &Frame,
    ) -> Result<()> {
        let meshes: Vec<_> = frame
            .primitives
            .iter()
            .filter_map(|p| match &p.primitive {
                Primitive::Mesh(mesh) if !mesh.indices.is_empty() => Some((p.clip_rect, mesh)),
                _ => None,
            })
            .collect();
        if meshes.is_empty() {
            return Ok(());
        }
        let vertices: Vec<Vertex> = meshes
            .iter()
            .flat_map(|(_, m)| m.vertices.iter().copied())
            .collect();
        let indices: Vec<u32> = meshes
            .iter()
            .flat_map(|(_, m)| m.indices.iter().copied())
            .collect();
        self.fill(
            &mut slot.vertices,
            &vertices,
            vk::BufferUsageFlags::VERTEX_BUFFER,
        )?;
        self.fill(
            &mut slot.indices,
            &indices,
            vk::BufferUsageFlags::INDEX_BUFFER,
        )?;
        let (Some(vertex_buffer), Some(index_buffer)) = (&slot.vertices, &slot.indices) else {
            return Ok(());
        };
        let scale = frame.pixels_per_point;
        let mut push = [0u8; PUSH_BYTES];
        push[0..4].copy_from_slice(&(extent.width as f32 / scale).to_ne_bytes());
        push[4..8].copy_from_slice(&(extent.height as f32 / scale).to_ne_bytes());
        push[8..12].copy_from_slice(&u32::from(self.linear).to_ne_bytes());
        let commands = slot.commands;
        // SAFETY: as in `record`; the buffers were just filled, and each
        // draw stays within its mesh.
        unsafe {
            self.device
                .cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, self.ui);
            self.device
                .cmd_push_constants(commands, self.ui_layout, PUSH_STAGES, 0, &push);
            self.device
                .cmd_bind_vertex_buffers(commands, 0, &[vertex_buffer.buffer], &[0]);
            self.device.cmd_bind_index_buffer(
                commands,
                index_buffer.buffer,
                0,
                vk::IndexType::UINT32,
            );
            let (mut first_vertex, mut first_index) = (0, 0);
            for (clip, mesh) in meshes {
                let count = mesh.indices.len() as u32;
                if let Some(texture) = self.textures.get(&(window, mesh.texture_id))
                    && let Some(scissor) = scissor(clip, scale, extent)
                {
                    self.device.cmd_set_scissor(commands, 0, &[scissor]);
                    self.device.cmd_bind_descriptor_sets(
                        commands,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.ui_layout,
                        0,
                        &[texture.set],
                        &[],
                    );
                    self.device
                        .cmd_draw_indexed(commands, count, 1, first_index, first_vertex, 0);
                }
                first_vertex += mesh.vertices.len() as i32;
                first_index += count;
            }
        }
        Ok(())
    }

    /// Puts `data` in the slot's buffer, made bigger if it doesn't fit.
    fn fill<T: Copy>(
        &self,
        buffer: &mut Option<Buffer>,
        data: &[T],
        usage: vk::BufferUsageFlags,
    ) -> Result<()> {
        let size = size_of_val(data);
        if buffer.as_ref().is_none_or(|b| b.size < size) {
            if let Some(old) = buffer.take() {
                destroy_buffer(&self.device, old);
            }
            *buffer = Some(self.buffer(size.next_power_of_two(), usage)?);
        }
        if let Some(buffer) = buffer {
            buffer.write(0, data);
        }
        Ok(())
    }

    /// Brings our copies of egui's textures up to date.
    unsafe fn upload(
        &mut self,
        slot: &mut Slot,
        window: isize,
        textures: &HashMap<TextureId, Texture>,
    ) -> Result<()> {
        let gone: Vec<_> = self
            .textures
            .keys()
            .filter(|(w, id)| *w == window && !textures.contains_key(id))
            .copied()
            .collect();
        for key in gone {
            self.drop_texture(slot, key);
        }
        for (&id, texture) in textures {
            let key = (window, id);
            if self
                .textures
                .get(&key)
                .is_some_and(|t| t.generation == texture.generation)
                || texture.pixels.is_empty()
            {
                continue;
            }
            // Frames in flight may use the old one, so it's replaced whole.
            self.drop_texture(slot, key);
            let extent = vk::Extent2D {
                width: texture.width as u32,
                height: texture.height as u32,
            };
            let image = self.image(
                extent,
                vk::Format::R8G8B8A8_UNORM,
                vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            )?;
            let staging = self.buffer(
                size_of_val(&texture.pixels[..]),
                vk::BufferUsageFlags::TRANSFER_SRC,
            )?;
            staging.write(0, &texture.pixels);
            let set = self.allocate_set(self.ui_sets)?;
            let view = [vk::DescriptorImageInfo::default()
                .image_view(image.view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let sampler = [
                vk::DescriptorImageInfo::default().sampler(if texture.nearest {
                    self.sharp
                } else {
                    self.smooth
                }),
            ];
            // SAFETY: as in `record`; the set and image are new.
            unsafe {
                self.device.update_descriptor_sets(
                    &[
                        vk::WriteDescriptorSet::default()
                            .dst_set(set)
                            .dst_binding(0)
                            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                            .image_info(&view),
                        vk::WriteDescriptorSet::default()
                            .dst_set(set)
                            .dst_binding(1)
                            .descriptor_type(vk::DescriptorType::SAMPLER)
                            .image_info(&sampler),
                    ],
                    &[],
                );
                self.barrier(
                    slot.commands,
                    image.image,
                    (vk::ImageLayout::UNDEFINED, vk::AccessFlags::empty()),
                    (
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::AccessFlags::TRANSFER_WRITE,
                    ),
                );
                self.device.cmd_copy_buffer_to_image(
                    slot.commands,
                    staging.buffer,
                    image.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[vk::BufferImageCopy {
                        image_subresource: vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        },
                        image_extent: extent.into(),
                        ..Default::default()
                    }],
                );
                self.barrier(
                    slot.commands,
                    image.image,
                    (
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::AccessFlags::TRANSFER_WRITE,
                    ),
                    (
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::AccessFlags::SHADER_READ,
                    ),
                );
            }
            slot.garbage.push(Garbage::Buffer(staging));
            self.textures.insert(
                key,
                GpuTexture {
                    generation: texture.generation,
                    image,
                    set,
                },
            );
        }
        Ok(())
    }

    fn drop_texture(&mut self, slot: &mut Slot, key: (isize, TextureId)) {
        if let Some(old) = self.textures.remove(&key) {
            slot.garbage.push(Garbage::Image(old.image));
            slot.garbage.push(Garbage::Set(old.set));
        }
    }

    /// The memory type for `requirements` with all of `flags`.
    fn memory_type(
        &self,
        requirements: vk::MemoryRequirements,
        flags: vk::MemoryPropertyFlags,
    ) -> Result<u32> {
        (0..self.memory.memory_type_count)
            .find(|&i| {
                requirements.memory_type_bits & (1 << i) != 0
                    && self.memory.memory_types[i as usize]
                        .property_flags
                        .contains(flags)
            })
            .ok_or_else(|| "no suitable memory".into())
    }

    fn buffer(&self, size: usize, usage: vk::BufferUsageFlags) -> Result<Buffer> {
        // SAFETY: as in `new`.
        unsafe {
            let buffer = self
                .device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(size as u64)
                        .usage(usage),
                    None,
                )
                .map_err(text)?;
            let requirements = self.device.get_buffer_memory_requirements(buffer);
            let made = self
                .memory_type(
                    requirements,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
                .and_then(|kind| {
                    self.device
                        .allocate_memory(
                            &vk::MemoryAllocateInfo::default()
                                .allocation_size(requirements.size)
                                .memory_type_index(kind),
                            None,
                        )
                        .map_err(text)
                });
            let memory = match made {
                Ok(memory) => memory,
                Err(e) => {
                    self.device.destroy_buffer(buffer, None);
                    return Err(e);
                }
            };
            let mapped = self
                .device
                .bind_buffer_memory(buffer, memory, 0)
                .and_then(|()| {
                    self.device
                        .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                });
            match mapped {
                Ok(mapped) => Ok(Buffer {
                    buffer,
                    memory,
                    size,
                    mapped: mapped.cast(),
                }),
                Err(e) => {
                    self.device.destroy_buffer(buffer, None);
                    self.device.free_memory(memory, None);
                    Err(text(e))
                }
            }
        }
    }

    fn image(
        &self,
        extent: vk::Extent2D,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> Result<Image> {
        // SAFETY: as in `new`.
        unsafe {
            let image = self
                .device
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(format)
                        .extent(extent.into())
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .usage(usage),
                    None,
                )
                .map_err(text)?;
            let requirements = self.device.get_image_memory_requirements(image);
            let made = self
                .memory_type(requirements, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .and_then(|kind| {
                    self.device
                        .allocate_memory(
                            &vk::MemoryAllocateInfo::default()
                                .allocation_size(requirements.size)
                                .memory_type_index(kind),
                            None,
                        )
                        .map_err(text)
                });
            let memory = match made {
                Ok(memory) => memory,
                Err(e) => {
                    self.device.destroy_image(image, None);
                    return Err(e);
                }
            };
            let made = self
                .device
                .bind_image_memory(image, memory, 0)
                .map_err(text)
                .and_then(|()| view(&self.device, image, format));
            match made {
                Ok(view) => Ok(Image {
                    image,
                    memory,
                    view,
                }),
                Err(e) => {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                    Err(e)
                }
            }
        }
    }
}

impl Buffer {
    fn write<T: Copy>(&self, offset: usize, data: &[T]) {
        assert!(offset + size_of_val(data) <= self.size);
        // SAFETY: mapped for `size` bytes, checked above, and the GPU isn't
        // using it: it's new, or its slot isn't in use.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr().cast::<u8>(),
                self.mapped.add(offset),
                size_of_val(data),
            )
        };
    }
}

fn destroy_buffer(device: &ash::Device, buffer: Buffer) {
    // SAFETY: ours, and the GPU is done with it.
    unsafe {
        device.destroy_buffer(buffer.buffer, None);
        device.free_memory(buffer.memory, None);
    }
}

fn destroy_image(device: &ash::Device, image: Image) {
    // SAFETY: ours, and the GPU is done with it.
    unsafe {
        device.destroy_image_view(image.view, None);
        device.destroy_image(image.image, None);
        device.free_memory(image.memory, None);
    }
}

/// Where the app pass's constants start in a slot's buffer: after the
/// theme's, on a boundary every device allows.
const THEME_ROOM: usize = THEME_BYTES.next_multiple_of(256);

const PUSH_BYTES: usize = 16;
const PUSH_STAGES: vk::ShaderStageFlags = vk::ShaderStageFlags::from_raw(
    vk::ShaderStageFlags::VERTEX.as_raw() | vk::ShaderStageFlags::FRAGMENT.as_raw(),
);

const WHOLE: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};

/// The app pass's constants, as `App` in the shader lays them out.
fn app_constants(changes: &Changes, flags: i32) -> Vec<[i32; 4]> {
    let list = |r: Rect| [r.left, r.top, r.right, r.bottom];
    let mut out = vec![[0; 4]; APP_BYTES / 16];
    let count = changes.tinted.len().min(MAX_RECTS);
    let by = changes.shift.map_or(0, |s| s.by);
    out[1] = [by, crate::shift::BACKGROUND_INSET, count as i32, flags];
    if let Some(shift) = changes.shift {
        out[0] = list(shift.area);
        for (i, hole) in shift.holes.into_iter().enumerate() {
            out[2 + i] = list(hole);
        }
    }
    let rects = 2 + MAX_HOLES;
    for (i, (r, tone)) in changes.tinted.iter().take(count).enumerate() {
        out[rects + i] = list(*r);
        let [r, g, b] = tone.color().map(|c| c.to_bits() as i32);
        out[rects + MAX_RECTS + i] = [r, g, b, 0];
    }
    out
}

/// The parts of the frame the app pass has to draw.
fn changed_areas(changes: &Changes, extent: vk::Extent2D) -> Vec<vk::Rect2D> {
    if changes.theme.is_some() {
        return vec![extent.into()];
    }
    let window = Rect::new(0, 0, extent.width as i32, extent.height as i32);
    changes
        .shift
        .iter()
        .map(|s| s.area)
        .chain(changes.tinted.iter().take(MAX_RECTS).map(|(r, _)| *r))
        .filter_map(|r| r.intersect(&window))
        .map(|r| vk::Rect2D {
            offset: vk::Offset2D {
                x: r.left,
                y: r.top,
            },
            extent: vk::Extent2D {
                width: r.width() as u32,
                height: r.height() as u32,
            },
        })
        .collect()
}

/// egui's clip rectangle in pixels, inside the frame. `None` if it's empty.
fn scissor(clip: egui::Rect, scale: f32, extent: vk::Extent2D) -> Option<vk::Rect2D> {
    let x = |v: f32| (v * scale).round().clamp(0.0, extent.width as f32) as i32;
    let y = |v: f32| (v * scale).round().clamp(0.0, extent.height as f32) as i32;
    let (left, right) = (x(clip.min.x), x(clip.max.x));
    let (top, bottom) = (y(clip.min.y), y(clip.max.y));
    (left < right && top < bottom).then(|| vk::Rect2D {
        offset: vk::Offset2D { x: left, y: top },
        extent: vk::Extent2D {
            width: (right - left) as u32,
            height: (bottom - top) as u32,
        },
    })
}

fn view(device: &ash::Device, image: vk::Image, format: vk::Format) -> Result<vk::ImageView> {
    // SAFETY: a plain call on a live image of this format.
    unsafe {
        device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(WHOLE),
            None,
        )
    }
    .map_err(text)
}

/// Draws over a frame that's ready to present, and leaves it so.
unsafe fn render_pass(device: &ash::Device, format: vk::Format) -> Result<vk::RenderPass> {
    let attachments = [vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::LOAD)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::PRESENT_SRC_KHR)
        .final_layout(vk::ImageLayout::PRESENT_SRC_KHR)];
    let color = [vk::AttachmentReference {
        attachment: 0,
        layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    }];
    let subpasses = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color)];
    let dependencies = [vk::SubpassDependency {
        src_subpass: vk::SUBPASS_EXTERNAL,
        dst_subpass: 0,
        src_stage_mask: vk::PipelineStageFlags::ALL_COMMANDS,
        dst_stage_mask: vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
        src_access_mask: vk::AccessFlags::MEMORY_WRITE,
        dst_access_mask: vk::AccessFlags::COLOR_ATTACHMENT_READ
            | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
        dependency_flags: vk::DependencyFlags::empty(),
    }];
    // SAFETY: a plain call; the arrays above outlive it.
    unsafe {
        device.create_render_pass(
            &vk::RenderPassCreateInfo::default()
                .attachments(&attachments)
                .subpasses(&subpasses)
                .dependencies(&dependencies),
            None,
        )
    }
    .map_err(text)
}

/// egui's pipeline (`ui`), or the one drawing the app's frame changed.
unsafe fn pipeline(
    device: &ash::Device,
    shader: vk::ShaderModule,
    pass: vk::RenderPass,
    layout: vk::PipelineLayout,
    ui: bool,
) -> Result<vk::Pipeline> {
    let (vs, fs) = if ui {
        (c"ui_vs", c"ui_fs")
    } else {
        (c"app_vs", c"app_fs")
    };
    let stages = [
        (vk::ShaderStageFlags::VERTEX, vs),
        (vk::ShaderStageFlags::FRAGMENT, fs),
    ]
    .map(|(stage, name)| {
        vk::PipelineShaderStageCreateInfo::default()
            .stage(stage)
            .module(shader)
            .name(name)
    });
    // `Vertex` is `#[repr(C)]`: pos, uv (two f32 each), then RGBA8.
    let bindings = [vk::VertexInputBindingDescription {
        binding: 0,
        stride: size_of::<Vertex>() as u32,
        input_rate: vk::VertexInputRate::VERTEX,
    }];
    let attributes = [
        (vk::Format::R32G32_SFLOAT, 0),
        (vk::Format::R32G32_SFLOAT, 8),
        (vk::Format::R8G8B8A8_UNORM, 16),
    ];
    let attributes: Vec<_> = attributes
        .iter()
        .enumerate()
        .map(
            |(i, &(format, offset))| vk::VertexInputAttributeDescription {
                location: i as u32,
                binding: 0,
                format,
                offset,
            },
        )
        .collect();
    let mut input = vk::PipelineVertexInputStateCreateInfo::default();
    if ui {
        input = input
            .vertex_binding_descriptions(&bindings)
            .vertex_attribute_descriptions(&attributes);
    }
    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let raster = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
    let samples = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let mut blend = vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA);
    if ui {
        // egui's colours are premultiplied.
        blend = blend
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::ONE)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD);
    }
    let blends = [blend];
    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blends);
    let dynamic = vk::PipelineDynamicStateCreateInfo::default()
        .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&input)
        .input_assembly_state(&assembly)
        .viewport_state(&viewport)
        .rasterization_state(&raster)
        .multisample_state(&samples)
        .color_blend_state(&blend)
        .dynamic_state(&dynamic)
        .layout(layout)
        .render_pass(pass);
    // SAFETY: a plain call; everything `info` points at outlives it.
    unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
        .map(|p| p[0])
        .map_err(|(_, e)| text(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs no device, so the shaders are checked here rather than first
    /// failing inside the app.
    #[test]
    fn shaders_compile() {
        assert_eq!(compile().unwrap()[0], 0x0723_0203);
    }

    #[test]
    fn constants_fit_every_device() {
        // The least `maxUniformBufferRange` a device may have.
        const { assert!(THEME_BYTES <= 16384 && APP_BYTES <= 16384) };
    }

    #[test]
    fn app_constants_are_laid_out_as_the_shader_reads_them() {
        let shift = Shift {
            area: Rect::new(10, 20, 30, 40),
            by: 34,
            holes: [Rect::default(); MAX_HOLES],
        };
        let changes = Changes {
            theme: None,
            shift: Some(shift),
            tinted: vec![(Rect::new(1, 2, 3, 4), Tone::Deleted)],
        };
        let c = app_constants(&changes, 5);
        assert_eq!(c.len() * 16, APP_BYTES);
        assert_eq!(c[0], [10, 20, 40, 60]);
        assert_eq!(c[1], [34, crate::shift::BACKGROUND_INSET, 1, 5]);
        assert_eq!(c[2 + MAX_HOLES], [1, 2, 4, 6]);
        assert_eq!(
            f32::from_bits(c[2 + MAX_HOLES + MAX_RECTS][0] as u32),
            0xf2 as f32 / 255.0
        );
    }

    #[test]
    fn only_changed_parts_are_drawn_again_without_a_theme() {
        let extent = vk::Extent2D {
            width: 100,
            height: 50,
        };
        let mut changes = Changes {
            tinted: vec![
                (Rect::new(-10, 0, 20, 10), Tone::Keyword),
                (Rect::new(200, 0, 20, 10), Tone::Keyword),
            ],
            ..Changes::default()
        };
        let areas = changed_areas(&changes, extent);
        assert_eq!(areas.len(), 1);
        assert_eq!((areas[0].offset.x, areas[0].extent.width), (0, 10));
        changes.theme = Some((1, Arc::new(Vec::new())));
        assert!(changed_areas(&changes, extent) == [extent.into()]);
    }
}
