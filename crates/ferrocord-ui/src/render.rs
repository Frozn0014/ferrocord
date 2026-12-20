//! Draws egui's meshes into the app's back buffer with D3D11.
//!
//! The app's pipeline state is never touched: drawing happens inside a
//! device context state object of our own (`SwapDeviceContextState`), which
//! starts from defaults and is swapped back out afterwards, restoring every
//! binding the app had.
//!
//! egui's vertex colours and textures are premultiplied sRGB, and the swap
//! chain is a non-sRGB, premultiplied-alpha `B8G8R8A8_UNORM`, so blending is
//! done as is, `ONE, INV_SRC_ALPHA`, with no colour conversion.

use std::collections::HashMap;
use std::ffi::c_void;

use egui::epaint::{Primitive, TextureId, Vertex};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32_FLOAT,
    DXGI_SAMPLE_DESC,
};
use windows::core::{Interface, PCSTR, Result, s};

use crate::gui::{Frame, Texture};

const SHADER: &str = r"
cbuffer Screen : register(b0) { float2 screen; float2 unused; };
struct VsIn { float2 pos : POSITION; float2 uv : TEXCOORD; float4 color : COLOR; };
struct PsIn { float4 pos : SV_POSITION; float2 uv : TEXCOORD; float4 color : COLOR; };
PsIn vs(VsIn i) {
    PsIn o;
    o.pos = float4(2.0 * i.pos.x / screen.x - 1.0, 1.0 - 2.0 * i.pos.y / screen.y, 0.0, 1.0);
    o.uv = i.uv;
    o.color = i.color;
    return o;
}
Texture2D tex : register(t0);
SamplerState smp : register(s0);
float4 ps(PsIn i) : SV_TARGET { return i.color * tex.Sample(smp, i.uv); }
";

struct GpuTexture {
    generation: u64,
    size: (usize, usize),
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    nearest: bool,
}

/// A buffer we refill each frame, grown as needed.
struct Dynamic {
    buffer: ID3D11Buffer,
    /// In elements.
    capacity: usize,
}

pub struct Renderer {
    device: ID3D11Device,
    state: ID3DDeviceContextState,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    constants: ID3D11Buffer,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    depth: ID3D11DepthStencilState,
    linear: ID3D11SamplerState,
    nearest: ID3D11SamplerState,
    vertices: Option<Dynamic>,
    indices: Option<Dynamic>,
    textures: HashMap<TextureId, GpuTexture>,
}

impl Renderer {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        // SAFETY: plain COM calls creating objects on the app's live device;
        // every descriptor outlives the call it's passed to.
        unsafe {
            let state = context_state(device)?;
            let vs_code = compile(SHADER, s!("vs"), s!("vs_4_0"))?;
            let ps_code = compile(SHADER, s!("ps"), s!("ps_4_0"))?;
            let mut vertex_shader = None;
            device.CreateVertexShader(blob(&vs_code), None, Some(&mut vertex_shader))?;
            let mut pixel_shader = None;
            device.CreatePixelShader(blob(&ps_code), None, Some(&mut pixel_shader))?;

            let element =
                |name: PCSTR, format: DXGI_FORMAT, offset: u32| D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: name,
                    SemanticIndex: 0,
                    Format: format,
                    InputSlot: 0,
                    AlignedByteOffset: offset,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                };
            // `Vertex` is `#[repr(C)]`: pos, uv (two f32 each), then RGBA8.
            let elements = [
                element(s!("POSITION"), DXGI_FORMAT_R32G32_FLOAT, 0),
                element(s!("TEXCOORD"), DXGI_FORMAT_R32G32_FLOAT, 8),
                element(s!("COLOR"), DXGI_FORMAT_R8G8B8A8_UNORM, 16),
            ];
            let mut layout = None;
            device.CreateInputLayout(&elements, blob(&vs_code), Some(&mut layout))?;

            let mut constants = None;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 16,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut constants),
            )?;

            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            device.CreateBlendState(&blend_desc, Some(&mut blend))?;

            let mut raster = None;
            device.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    ScissorEnable: true.into(),
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                Some(&mut raster),
            )?;

            let mut depth = None;
            device.CreateDepthStencilState(
                &D3D11_DEPTH_STENCIL_DESC {
                    DepthEnable: false.into(),
                    StencilEnable: false.into(),
                    ..Default::default()
                },
                Some(&mut depth),
            )?;

            let sampler = |filter: D3D11_FILTER| -> Result<ID3D11SamplerState> {
                let mut sampler = None;
                device.CreateSamplerState(
                    &D3D11_SAMPLER_DESC {
                        Filter: filter,
                        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                        ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                        MaxLOD: f32::MAX,
                        ..Default::default()
                    },
                    Some(&mut sampler),
                )?;
                Ok(sampler.expect("CreateSamplerState succeeded without a sampler"))
            };

            Ok(Renderer {
                device: device.clone(),
                state,
                vertex_shader: vertex_shader.expect("no vertex shader"),
                pixel_shader: pixel_shader.expect("no pixel shader"),
                layout: layout.expect("no input layout"),
                constants: constants.expect("no constant buffer"),
                blend: blend.expect("no blend state"),
                raster: raster.expect("no rasterizer state"),
                depth: depth.expect("no depth-stencil state"),
                linear: sampler(D3D11_FILTER_MIN_MAG_MIP_LINEAR)?,
                nearest: sampler(D3D11_FILTER_MIN_MAG_MIP_POINT)?,
                vertices: None,
                indices: None,
                textures: HashMap::new(),
            })
        }
    }

    /// Draws `frame` into `target`, a view of a `size`-pixel back buffer.
    pub fn render(
        &mut self,
        context: &ID3D11DeviceContext1,
        target: &ID3D11RenderTargetView,
        size: (u32, u32),
        frame: &Frame,
        textures: &HashMap<TextureId, Texture>,
    ) -> Result<()> {
        self.sync_textures(context, textures)?;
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
        let vertex_count = meshes.iter().map(|(_, m)| m.vertices.len()).sum();
        let index_count = meshes.iter().map(|(_, m)| m.indices.len()).sum();
        let vertices = grow(
            &self.device,
            &mut self.vertices,
            vertex_count,
            size_of::<Vertex>(),
            D3D11_BIND_VERTEX_BUFFER,
        )?;
        let indices = grow(
            &self.device,
            &mut self.indices,
            index_count,
            size_of::<u32>(),
            D3D11_BIND_INDEX_BUFFER,
        )?;

        let ppp = frame.pixels_per_point;
        // SAFETY: each mapping is written within the size the buffer was
        // created with (`grow` made it at least that big) and unmapped
        // before drawing.
        unsafe {
            write(context, &vertices, |dest: *mut Vertex| {
                let mut dest = dest;
                for (_, mesh) in &meshes {
                    std::ptr::copy_nonoverlapping(
                        mesh.vertices.as_ptr(),
                        dest,
                        mesh.vertices.len(),
                    );
                    dest = dest.add(mesh.vertices.len());
                }
            })?;
            write(context, &indices, |dest: *mut u32| {
                let mut dest = dest;
                for (_, mesh) in &meshes {
                    std::ptr::copy_nonoverlapping(mesh.indices.as_ptr(), dest, mesh.indices.len());
                    dest = dest.add(mesh.indices.len());
                }
            })?;
            let screen = [size.0 as f32 / ppp, size.1 as f32 / ppp, 0.0, 0.0];
            write(context, &self.constants, |dest: *mut [f32; 4]| {
                dest.write(screen)
            })?;
        }

        let mut previous = None;
        // SAFETY: our state object was made for this device. Swapping it in
        // gives a default pipeline; swapping the previous one back restores
        // the app's.
        unsafe {
            context.SwapDeviceContextState(&self.state, Some(&mut previous));
            self.draw(context, target, size, ppp, &vertices, &indices, &meshes);
            // Our state object would otherwise keep the back buffer's view
            // bound, and `ResizeBuffers` fails while anything holds it.
            context.OMSetRenderTargets(None, None);
            context.PSSetShaderResources(0, Some(&[None]));
            if let Some(previous) = previous {
                context.SwapDeviceContextState(&previous, None);
            }
        }
        Ok(())
    }

    /// Sets up the pipeline and draws each mesh under its clip rectangle.
    ///
    /// # Safety
    /// Our device context state must be the current one.
    #[allow(clippy::too_many_arguments)]
    unsafe fn draw(
        &self,
        context: &ID3D11DeviceContext1,
        target: &ID3D11RenderTargetView,
        size: (u32, u32),
        ppp: f32,
        vertices: &ID3D11Buffer,
        indices: &ID3D11Buffer,
        meshes: &[(egui::Rect, &egui::epaint::Mesh)],
    ) {
        // SAFETY: plain state calls with objects of this device.
        unsafe {
            context.IASetInputLayout(&self.layout);
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            let stride = size_of::<Vertex>() as u32;
            context.IASetVertexBuffers(
                0,
                1,
                Some(&Some(vertices.clone())),
                Some(&stride),
                Some(&0),
            );
            context.IASetIndexBuffer(indices, DXGI_FORMAT_R32_UINT, 0);
            context.VSSetShader(&self.vertex_shader, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetShader(&self.pixel_shader, None);
            context.OMSetBlendState(&self.blend, Some(&[0.0; 4]), u32::MAX);
            context.OMSetDepthStencilState(&self.depth, 0);
            context.RSSetState(&self.raster);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: size.0 as f32,
                Height: size.1 as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);

            let (mut first_vertex, mut first_index) = (0usize, 0usize);
            for (clip, mesh) in meshes {
                let count = mesh.indices.len();
                let base = first_vertex;
                let start = first_index;
                first_vertex += mesh.vertices.len();
                first_index += count;
                let Some(texture) = self.textures.get(&mesh.texture_id) else {
                    continue;
                };
                let scissor = RECT {
                    left: ((clip.min.x * ppp).round() as i32).clamp(0, size.0 as i32),
                    top: ((clip.min.y * ppp).round() as i32).clamp(0, size.1 as i32),
                    right: ((clip.max.x * ppp).round() as i32).clamp(0, size.0 as i32),
                    bottom: ((clip.max.y * ppp).round() as i32).clamp(0, size.1 as i32),
                };
                if scissor.left >= scissor.right || scissor.top >= scissor.bottom {
                    continue;
                }
                context.RSSetScissorRects(Some(&[scissor]));
                context.PSSetShaderResources(0, Some(&[Some(texture.view.clone())]));
                let sampler = if texture.nearest {
                    &self.nearest
                } else {
                    &self.linear
                };
                context.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
                context.DrawIndexed(count as u32, start as u32, base as i32);
            }
        }
    }

    /// Brings our GPU textures in line with egui's: uploads new and changed
    /// ones, drops the ones egui freed.
    fn sync_textures(
        &mut self,
        context: &ID3D11DeviceContext1,
        textures: &HashMap<TextureId, Texture>,
    ) -> Result<()> {
        self.textures.retain(|id, _| textures.contains_key(id));
        for (id, texture) in textures {
            let size = (texture.width, texture.height);
            match self.textures.get_mut(id) {
                Some(gpu) if gpu.generation == texture.generation => {}
                Some(gpu) if gpu.size == size => {
                    // SAFETY: the texture was made with this size and a
                    // four-byte format, and the pixels cover it.
                    unsafe {
                        context.UpdateSubresource(
                            &gpu.texture,
                            0,
                            None,
                            texture.pixels.as_ptr() as *const c_void,
                            (texture.width * 4) as u32,
                            0,
                        );
                    }
                    gpu.generation = texture.generation;
                    gpu.nearest = texture.nearest;
                }
                _ => {
                    let gpu = self.upload(texture)?;
                    self.textures.insert(*id, gpu);
                }
            }
        }
        Ok(())
    }

    fn upload(&self, texture: &Texture) -> Result<GpuTexture> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: texture.width as u32,
            Height: texture.height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: texture.pixels.as_ptr() as *const c_void,
            SysMemPitch: (texture.width * 4) as u32,
            SysMemSlicePitch: 0,
        };
        // SAFETY: the pixels cover the described texture and outlive the call.
        unsafe {
            let mut gpu = None;
            self.device
                .CreateTexture2D(&desc, Some(&data), Some(&mut gpu))?;
            let gpu = gpu.expect("CreateTexture2D succeeded without a texture");
            let mut view = None;
            self.device
                .CreateShaderResourceView(&gpu, None, Some(&mut view))?;
            Ok(GpuTexture {
                generation: texture.generation,
                size: (texture.width, texture.height),
                texture: gpu,
                view: view.expect("CreateShaderResourceView succeeded without a view"),
                nearest: texture.nearest,
            })
        }
    }
}

/// A device context state object for `device`, holding a pipeline of our own
/// that starts from defaults (see the module docs).
pub fn context_state(device: &ID3D11Device) -> Result<ID3DDeviceContextState> {
    // SAFETY: plain COM calls on the app's live device.
    unsafe {
        let device1: ID3D11Device1 = device.cast()?;
        let single = device.GetCreationFlags() & D3D11_CREATE_DEVICE_SINGLETHREADED.0;
        let flags = if single != 0 {
            D3D11_1_CREATE_DEVICE_CONTEXT_STATE_SINGLETHREADED.0 as u32
        } else {
            0
        };
        let mut state = None;
        device1.CreateDeviceContextState(
            flags,
            &[device.GetFeatureLevel()],
            D3D11_SDK_VERSION,
            &ID3D11Device1::IID,
            None,
            Some(&mut state),
        )?;
        Ok(state.expect("CreateDeviceContextState succeeded without a state"))
    }
}

/// Entry point `entry` of the HLSL in `source`, compiled for `target`.
pub fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    let mut errors = None;
    // SAFETY: the source is a valid buffer of the given length, and the out
    // pointers are valid for the call.
    let result = unsafe {
        D3DCompile(
            source.as_ptr() as *const c_void,
            source.len(),
            s!("ferrocord-ui"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = result {
        if let Some(errors) = errors {
            crate::log::log!("shader: {}", String::from_utf8_lossy(blob(&errors)));
        }
        return Err(e);
    }
    Ok(code.expect("D3DCompile succeeded without code"))
}

pub fn blob(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: a blob's pointer and size describe its buffer, which lives as
    // long as the blob.
    unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    }
}

/// The dynamic buffer in `slot`, made big enough for `count` elements of
/// `stride` bytes.
fn grow(
    device: &ID3D11Device,
    slot: &mut Option<Dynamic>,
    count: usize,
    stride: usize,
    bind: D3D11_BIND_FLAG,
) -> Result<ID3D11Buffer> {
    if let Some(dynamic) = slot.as_ref().filter(|d| d.capacity >= count) {
        return Ok(dynamic.buffer.clone());
    }
    // Room to grow, so a slightly bigger frame doesn't make a new buffer.
    let capacity = count.next_power_of_two().max(1024);
    let mut buffer = None;
    // SAFETY: a plain buffer creation with no initial data.
    unsafe {
        device.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: (capacity * stride) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: bind.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut buffer),
        )?;
    }
    let buffer = buffer.expect("CreateBuffer succeeded without a buffer");
    *slot = Some(Dynamic {
        buffer: buffer.clone(),
        capacity,
    });
    Ok(buffer)
}

/// Maps `buffer` for writing, discarding what it held, and hands `fill` its
/// memory.
///
/// # Safety
/// `fill` must stay within the buffer's size.
unsafe fn write<T>(
    context: &ID3D11DeviceContext1,
    buffer: &ID3D11Buffer,
    fill: impl FnOnce(*mut T),
) -> Result<()> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: a dynamic buffer of this device, mapped and unmapped on the
    // same context; the caller keeps `fill` in bounds.
    unsafe {
        context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
        fill(mapped.pData as *mut T);
        context.Unmap(buffer, 0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shader_compiles() {
        for (entry, target) in [(s!("vs"), s!("vs_4_0")), (s!("ps"), s!("ps_4_0"))] {
            compile(SHADER, entry, target).unwrap();
        }
    }
}
