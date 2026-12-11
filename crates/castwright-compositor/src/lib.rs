// SPDX-License-Identifier: AGPL-3.0-or-later
//! The wgpu program compositor (Phase 2 §2.5): every layer of the program in one render pass.
//!
//! Each layer is a textured quad. Its place, size, crop, rotation, alpha, mask and colour
//! adjustment come from a per-layer uniform written every frame, so any of them can change on
//! any frame without rebuilding anything. Layers are drawn in the order given, onto an RGBA
//! canvas cleared to opaque black, with straight (not premultiplied) alpha, the way the GL
//! compositor blends them.
//!
//! The canvas then goes to the encoders as NV12 (BT.709, limited range) at any number of output
//! sizes, one small pass per plane. Sources come in as BGRA/RGBA (browser pages, images,
//! windows) or NV12 (cameras), uploaded with [`Compositor::upload`]. This crate knows nothing of
//! GStreamer or scenes: `castwright-media` decides what to draw where.

use std::fmt;
use std::sync::{Arc, Mutex};

use thiserror::Error;

#[cfg(target_os = "linux")]
pub mod dmabuf;
pub mod import;

pub use import::{GpuImport, ImportKind, SharedFrame};

#[derive(Debug, Error)]
pub enum Error {
    #[error("no GPU adapter: {0}")]
    NoAdapter(String),
    #[error("GPU device: {0}")]
    Device(String),
    #[error("GPU readback: {0}")]
    Readback(String),
    #[error("{0}")]
    Invalid(String),
}

/// The adapter [`Gpu::new`] would render on, without opening a device: its name, and whether
/// it's a software renderer (lavapipe, llvmpipe).
pub fn probe() -> Result<(String, bool), Error> {
    let info = adapter()?.get_info();
    Ok((info.name, info.device_type == wgpu::DeviceType::Cpu))
}

/// The system's preferred high-performance adapter (Vulkan on Linux, Metal on macOS).
fn adapter() -> Result<wgpu::Adapter, Error> {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::PRIMARY;
    let instance = wgpu::Instance::new(desc);
    pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        force_fallback_adapter: false,
        compatible_surface: None,
        ..Default::default()
    }))
    .map_err(|e| Error::NoAdapter(e.to_string()))
}

/// The GPU everything renders on.
pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    name: String,
    dmabuf: bool,
}

impl Gpu {
    /// The system's preferred high-performance adapter (Vulkan on Linux, Metal on macOS).
    pub fn new() -> Result<Self, Error> {
        let adapter = adapter()?;
        let name = adapter.get_info().name;
        // DMA-BUF import where the adapter has it (Vulkan on Linux): decoded camera frames
        // then go in with no copy.
        let dmabuf_feature = wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;
        let dmabuf = adapter.features().contains(dmabuf_feature);
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("castwright-compositor"),
            required_features: if dmabuf {
                dmabuf_feature
            } else {
                wgpu::Features::empty()
            },
            ..Default::default()
        }))
        .map_err(|e| Error::Device(e.to_string()))?;
        Ok(Self {
            device,
            queue,
            name,
            dmabuf,
        })
    }

    /// Whether frames can be imported as DMA-BUFs ([`Compositor::import_nv12_dmabuf`]).
    pub fn can_import_dmabuf(&self) -> bool {
        self.dmabuf
    }

    /// The adapter's name, for logs.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Debug for Gpu {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gpu").field("name", &self.name).finish()
    }
}

/// How an NV12 source's YCbCr maps to RGB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum YuvMatrix {
    /// HD video: H.264/H.265 cameras.
    #[default]
    Bt709Limited,
    Bt709Full,
    Bt601Limited,
    /// JPEG: MJPEG webcams decode to this.
    Bt601Full,
}

impl YuvMatrix {
    /// (luma offset, luma scale, chroma scale) and (Cr→R, Cb→G, Cr→G, Cb→B).
    fn coefficients(self) -> ([f32; 3], [f32; 4]) {
        let (kr, kb, limited) = match self {
            Self::Bt709Limited => (0.2126, 0.0722, true),
            Self::Bt709Full => (0.2126, 0.0722, false),
            Self::Bt601Limited => (0.299, 0.114, true),
            Self::Bt601Full => (0.299, 0.114, false),
        };
        let kg = 1.0 - kr - kb;
        let scale = if limited {
            [16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0]
        } else {
            [0.0, 1.0, 1.0]
        };
        (
            scale,
            [
                2.0 * (1.0 - kr),
                2.0 * kb * (1.0 - kb) / kg,
                2.0 * kr * (1.0 - kr) / kg,
                2.0 * (1.0 - kb),
            ],
        )
    }
}

/// A source frame in system memory. Strides are in bytes.
#[derive(Debug, Clone, Copy)]
pub enum Pixels<'a> {
    Bgra {
        data: &'a [u8],
        stride: u32,
    },
    Rgba {
        data: &'a [u8],
        stride: u32,
    },
    Nv12 {
        y: &'a [u8],
        y_stride: u32,
        uv: &'a [u8],
        uv_stride: u32,
        matrix: YuvMatrix,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bgra,
    Rgba,
    Nv12(YuvMatrix),
}

/// A source's frame on the GPU. Re-uploading a frame of the same size and kind reuses it.
#[derive(Debug)]
pub struct SourceTexture {
    kind: Kind,
    width: u32,
    height: u32,
    a: wgpu::Texture,
    a_view: wgpu::TextureView,
    b_view: Option<wgpu::TextureView>,
    b: Option<wgpu::Texture>,
}

impl SourceTexture {
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
}

/// A layer's colour adjustment. [`Color::NEUTRAL`] leaves it unchanged.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub multiply: [f32; 3],
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
}

impl Color {
    pub const NEUTRAL: Self = Self {
        multiply: [1.0; 3],
        brightness: 0.0,
        contrast: 1.0,
        saturation: 1.0,
    };
}

impl Default for Color {
    fn default() -> Self {
        Self::NEUTRAL
    }
}

/// Keys one colour out of a layer (a green screen), measured on BT.709 chroma.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChromaKey {
    /// The screen's colour, 0–1 RGB.
    pub color: [f32; 3],
    /// Chroma distance that keys out fully.
    pub similarity: f32,
    /// How far beyond that the edge fades back in.
    pub smoothness: f32,
    /// How far beyond `similarity` the screen's spill is desaturated.
    pub spill: f32,
}

impl ChromaKey {
    /// The key colour's Cb and Cr, as the shader computes them.
    fn chroma(&self) -> [f32; 2] {
        let [r, g, b] = self.color;
        [
            -0.100644 * r - 0.338572 * g + 0.439216 * b,
            0.439216 * r - 0.398942 * g - 0.040274 * b,
        ]
    }
}

/// A 3D colour lookup table on the GPU, from [`Compositor::lut`].
#[derive(Debug)]
pub struct Lut {
    size: u32,
    view: wgpu::TextureView,
}

impl Lut {
    /// Entries along each axis.
    pub fn size(&self) -> u32 {
        self.size
    }
}

/// A rectangle on the canvas, in canvas pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// One layer to draw.
#[derive(Debug, Clone, Copy)]
pub struct Draw<'a> {
    pub source: &'a SourceTexture,
    /// Where the layer lands, after any rotation.
    pub rect: Rect,
    /// Source pixels trimmed off each edge before anything else: left, top, right, bottom.
    pub crop: [u32; 4],
    /// Clockwise degrees: 0, 90, 180 or 270.
    pub rotation: u16,
    pub alpha: f32,
    pub color: Color,
    /// An image whose alpha shapes the layer, stretched over [`Self::rect`].
    pub mask: Option<&'a SourceTexture>,
    /// Filters, applied in this order: sharpen, chroma key, LUT, then [`Self::color`].
    pub sharpen: f32,
    pub key: Option<ChromaKey>,
    /// A LUT and how much of it to blend in (1 = all).
    pub lut: Option<(&'a Lut, f32)>,
}

impl<'a> Draw<'a> {
    /// `source` stretched over `rect`, uncropped, unrotated, opaque.
    pub fn new(source: &'a SourceTexture, rect: Rect) -> Self {
        Self {
            source,
            rect,
            crop: [0; 4],
            rotation: 0,
            alpha: 1.0,
            color: Color::NEUTRAL,
            mask: None,
            sharpen: 0.0,
            key: None,
            lut: None,
        }
    }
}

/// Bytes of one layer's uniform (see `Layer` in the shader).
const UNIFORM_SIZE: u64 = 144;

const CANVAS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// An NV12 readback in flight, from [`Compositor::start_read_nv12`].
pub struct Readback {
    buf: wgpu::Buffer,
    /// Each plane's row bytes, padded row bytes and rows.
    planes: [(u32, u32, u32); 2],
    state: Arc<Mutex<Option<Result<(), String>>>>,
}

/// NV12 planes the canvas is converted into for one output size.
#[derive(Debug)]
pub struct Nv12Target {
    width: u32,
    height: u32,
    y: wgpu::Texture,
    uv: wgpu::Texture,
    y_view: wgpu::TextureView,
    uv_view: wgpu::TextureView,
}

impl Nv12Target {
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
}

/// A BGRA copy of the canvas at one size, and the buffer it's read back through. One read in
/// flight at a time: [`Compositor::start_read_bgra`] skips while one is.
pub struct BgraTarget {
    width: u32,
    height: u32,
    tex: wgpu::Texture,
    view: wgpu::TextureView,
    buf: wgpu::Buffer,
    /// Bytes per row in `buf` (the GPU's copy alignment).
    padded: u32,
    in_flight: bool,
    state: Arc<Mutex<Option<Result<(), String>>>>,
}

impl BgraTarget {
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    /// Whether a read is started and not yet collected.
    pub fn in_flight(&self) -> bool {
        self.in_flight
    }
}

pub struct Compositor {
    device: wgpu::Device,
    queue: wgpu::Queue,
    width: u32,
    height: u32,
    canvas: wgpu::Texture,
    canvas_view: wgpu::TextureView,
    sampler: wgpu::Sampler,
    layer_bgl: wgpu::BindGroupLayout,
    p_rgba: wgpu::RenderPipeline,
    p_nv12: wgpu::RenderPipeline,
    out_bind: wgpu::BindGroup,
    p_y: wgpu::RenderPipeline,
    p_uv: wgpu::RenderPipeline,
    p_bgra: wgpu::RenderPipeline,
    uniforms: wgpu::Buffer,
    uniform_stride: u64,
    /// 1×1 opaque white: the mask of an unmasked layer, and the UV plane of an RGBA one.
    white: SourceTexture,
    /// A 1×1×1 stand-in for layers without a LUT.
    no_lut: Lut,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    can_import: bool,
}

impl fmt::Debug for Compositor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Compositor")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

fn texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    })
}

/// Upload a `width`×`height` frame into `slot`, reusing its texture when the size and
/// kind haven't changed.
fn upload(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    slot: &mut Option<SourceTexture>,
    width: u32,
    height: u32,
    pixels: Pixels<'_>,
) -> Result<(), Error> {
    if width == 0 || height == 0 {
        return Err(Error::Invalid(format!("frame {width}×{height}")));
    }
    let kind = match pixels {
        Pixels::Bgra { .. } => Kind::Bgra,
        Pixels::Rgba { .. } => Kind::Rgba,
        Pixels::Nv12 { matrix, .. } => Kind::Nv12(matrix),
    };
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    // Check the data covers the frame before handing it to the GPU.
    let need = |stride: u32, row: u32, rows: u32, len: usize, what: &str| {
        let n = u64::from(stride) * u64::from(rows - 1) + u64::from(row);
        if stride < row || (len as u64) < n {
            Err(Error::Invalid(format!(
                "{what}: {len} bytes at stride {stride} for {rows} rows of {row}"
            )))
        } else {
            Ok(())
        }
    };
    match pixels {
        Pixels::Bgra { data, stride } | Pixels::Rgba { data, stride } => {
            need(stride, width * 4, height, data.len(), "RGBA frame")?
        }
        Pixels::Nv12 {
            y,
            y_stride,
            uv,
            uv_stride,
            ..
        } => {
            need(y_stride, width, height, y.len(), "Y plane")?;
            need(uv_stride, cw * 2, ch, uv.len(), "UV plane")?;
        }
    }
    let reuse = slot
        .as_ref()
        .is_some_and(|t| (t.kind, t.width, t.height) == (kind, width, height));
    if !reuse {
        let usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
        let (a, b) = match kind {
            Kind::Bgra => (
                texture(
                    device,
                    width,
                    height,
                    wgpu::TextureFormat::Bgra8Unorm,
                    usage,
                ),
                None,
            ),
            Kind::Rgba => (
                texture(
                    device,
                    width,
                    height,
                    wgpu::TextureFormat::Rgba8Unorm,
                    usage,
                ),
                None,
            ),
            Kind::Nv12(_) => (
                texture(device, width, height, wgpu::TextureFormat::R8Unorm, usage),
                Some(texture(
                    device,
                    cw,
                    ch,
                    wgpu::TextureFormat::Rg8Unorm,
                    usage,
                )),
            ),
        };
        *slot = Some(SourceTexture {
            kind,
            width,
            height,
            a_view: a.create_view(&Default::default()),
            b_view: b.as_ref().map(|b| b.create_view(&Default::default())),
            a,
            b,
        });
    }
    let t = slot.as_ref().expect("just filled");
    let write = |tex: &wgpu::Texture, data: &[u8], stride: u32| {
        queue.write_texture(
            tex.as_image_copy(),
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
            tex.size(),
        );
    };
    match pixels {
        Pixels::Bgra { data, stride } | Pixels::Rgba { data, stride } => write(&t.a, data, stride),
        Pixels::Nv12 {
            y,
            y_stride,
            uv,
            uv_stride,
            ..
        } => {
            write(&t.a, y, y_stride);
            write(t.b.as_ref().expect("NV12 has a UV plane"), uv, uv_stride);
        }
    }
    Ok(())
}
fn make_lut(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    size: u32,
    rgba: &[u8],
) -> Result<Lut, Error> {
    if !(1..=256).contains(&size) || rgba.len() != (size as usize).pow(3) * 4 {
        return Err(Error::Invalid(format!(
            "a {size}³ LUT needs {} bytes, not {}",
            (size as usize).pow(3) * 4,
            rgba.len()
        )));
    }
    let extent = wgpu::Extent3d {
        width: size,
        height: size,
        depth_or_array_layers: size,
    };
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("cw-lut"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D3,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        tex.as_image_copy(),
        rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(size * 4),
            rows_per_image: Some(size),
        },
        extent,
    );
    Ok(Lut {
        size,
        view: tex.create_view(&Default::default()),
    })
}

fn tex_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn sampler_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}

impl Compositor {
    /// A compositor with a `width`×`height` canvas.
    pub fn new(gpu: &Gpu, width: u32, height: u32) -> Result<Self, Error> {
        if width == 0 || height == 0 {
            return Err(Error::Invalid(format!("canvas {width}×{height}")));
        }
        let device = gpu.device.clone();
        let canvas = texture(
            &device,
            width,
            height,
            CANVAS_FORMAT,
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
        );
        let canvas_view = canvas.create_view(&Default::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("cw-linear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let shader = device.create_shader_module(wgpu::include_wgsl!("shaders.wgsl"));
        let layer_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cw-layer"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(UNIFORM_SIZE),
                    },
                    count: None,
                },
                sampler_entry(1),
                tex_entry(2),
                tex_entry(3),
                tex_entry(4),
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D3,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let out_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cw-out"),
            entries: &[sampler_entry(0), tex_entry(1)],
        });
        let pipe = |bgl: &wgpu::BindGroupLayout,
                    vs: &str,
                    fs: &str,
                    format: wgpu::TextureFormat,
                    blend: Option<wgpu::BlendState>| {
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[Some(bgl)],
                immediate_size: 0,
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(fs),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some(vs),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(fs),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let blend = Some(wgpu::BlendState::ALPHA_BLENDING);
        let p_rgba = pipe(&layer_bgl, "vs_layer", "fs_rgba", CANVAS_FORMAT, blend);
        let p_nv12 = pipe(&layer_bgl, "vs_layer", "fs_nv12", CANVAS_FORMAT, blend);
        let p_y = pipe(
            &out_bgl,
            "vs_full",
            "fs_y",
            wgpu::TextureFormat::R8Unorm,
            None,
        );
        let p_uv = pipe(
            &out_bgl,
            "vs_full",
            "fs_uv",
            wgpu::TextureFormat::Rg8Unorm,
            None,
        );
        let p_bgra = pipe(
            &out_bgl,
            "vs_full",
            "fs_copy",
            wgpu::TextureFormat::Bgra8Unorm,
            None,
        );
        let out_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cw-out"),
            layout: &out_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&canvas_view),
                },
            ],
        });
        let uniform_stride = UNIFORM_SIZE.max(u64::from(
            device.limits().min_uniform_buffer_offset_alignment,
        ));
        let uniforms = Self::uniform_buffer(&device, uniform_stride, 32);
        let mut white = None;
        upload(
            &device,
            &gpu.queue,
            &mut white,
            1,
            1,
            Pixels::Rgba {
                data: &[255; 4],
                stride: 4,
            },
        )?;
        let white = white.expect("uploaded");
        let no_lut = make_lut(&device, &gpu.queue, 1, &[255; 4])?;
        Ok(Self {
            device,
            queue: gpu.queue.clone(),
            width,
            height,
            canvas,
            canvas_view,
            sampler,
            layer_bgl,
            p_rgba,
            p_nv12,
            out_bind,
            p_y,
            p_uv,
            p_bgra,
            uniforms,
            uniform_stride,
            white,
            no_lut,
            can_import: gpu.dmabuf,
        })
    }

    fn uniform_buffer(device: &wgpu::Device, stride: u64, layers: u64) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cw-layers"),
            size: stride * layers,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }

    /// A `size`³ LUT from RGBA texels, red fastest, then green, then blue.
    pub fn lut(&self, size: u32, rgba: &[u8]) -> Result<Lut, Error> {
        make_lut(&self.device, &self.queue, size, rgba)
    }

    /// Upload a `width`×`height` frame into `slot`, reusing its texture when the size and
    /// kind haven't changed.
    pub fn upload(
        &self,
        slot: &mut Option<SourceTexture>,
        width: u32,
        height: u32,
        pixels: Pixels<'_>,
    ) -> Result<(), Error> {
        upload(&self.device, &self.queue, slot, width, height, pixels)
    }

    fn layer_uniform(&self, d: &Draw<'_>) -> [u8; UNIFORM_SIZE as usize] {
        let (sw, sh) = (d.source.width as f32, d.source.height as f32);
        let [cl, ct, cr, cb] = d.crop.map(|c| c as f32);
        let crop = [
            (cl / sw).min(1.0),
            (ct / sh).min(1.0),
            (1.0 - cr / sw).max(0.0),
            (1.0 - cb / sh).max(0.0),
        ];
        let (yuv0, yuv1) = match d.source.kind {
            Kind::Nv12(m) => {
                let (s, k) = m.coefficients();
                ([s[0], s[1], s[2], 0.0], k)
            }
            _ => ([0.0; 4], [0.0; 4]),
        };
        let c = d.color;
        let key = d.key.map_or([0.0; 4], |k| {
            let [cb, cr] = k.chroma();
            [cb, cr, k.similarity, k.smoothness.max(1e-4)]
        });
        let fx = [
            d.key.map_or(1.0, |k| k.spill.max(1e-4)),
            d.sharpen.max(0.0),
            d.lut.map_or(0.0, |(_, a)| a.clamp(0.0, 1.0)),
            if d.key.is_some() { 1.0 } else { 0.0 },
        ];
        let floats: [f32; 26] = [
            d.rect.x,
            d.rect.y,
            d.rect.width,
            d.rect.height,
            crop[0],
            crop[1],
            crop[2],
            crop[3],
            c.multiply[0],
            c.multiply[1],
            c.multiply[2],
            c.brightness,
            c.contrast,
            c.saturation,
            d.alpha.clamp(0.0, 1.0),
            0.0,
            yuv0[0],
            yuv0[1],
            yuv0[2],
            yuv0[3],
            yuv1[0],
            yuv1[1],
            yuv1[2],
            yuv1[3],
            self.width as f32,
            self.height as f32,
        ];
        let mut out = [0u8; UNIFORM_SIZE as usize];
        for (i, f) in floats.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&f.to_le_bytes());
        }
        let rotation = u32::from(d.rotation % 360);
        out[104..108].copy_from_slice(&rotation.to_le_bytes());
        for (i, f) in key.iter().chain(&fx).enumerate() {
            out[112 + i * 4..116 + i * 4].copy_from_slice(&f.to_le_bytes());
        }
        out
    }

    /// Draw `layers`, bottom first, onto a black canvas.
    pub fn render(&mut self, layers: &[Draw<'_>]) -> Result<(), Error> {
        for d in layers {
            if d.rotation % 90 != 0 {
                return Err(Error::Invalid(format!("rotation {}°", d.rotation)));
            }
        }
        let layers: Vec<&Draw<'_>> = layers
            .iter()
            .filter(|d| d.alpha > 0.0 && d.rect.width > 0.0 && d.rect.height > 0.0)
            .collect();
        let needed = self.uniform_stride * layers.len().max(1) as u64;
        if needed > self.uniforms.size() {
            self.uniforms = Self::uniform_buffer(
                &self.device,
                self.uniform_stride,
                (layers.len() as u64).next_power_of_two(),
            );
        }
        let mut data = vec![0u8; needed as usize];
        for (i, d) in layers.iter().enumerate() {
            let at = i * self.uniform_stride as usize;
            data[at..at + UNIFORM_SIZE as usize].copy_from_slice(&self.layer_uniform(d));
        }
        self.queue.write_buffer(&self.uniforms, 0, &data);
        let binds: Vec<wgpu::BindGroup> = layers
            .iter()
            .map(|d| {
                let b = d.source.b_view.as_ref().unwrap_or(&self.white.a_view);
                let mask = d.mask.map_or(&self.white.a_view, |m| &m.a_view);
                let lut = d.lut.map_or(&self.no_lut.view, |(l, _)| &l.view);
                self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &self.layer_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: &self.uniforms,
                                offset: 0,
                                size: wgpu::BufferSize::new(UNIFORM_SIZE),
                            }),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::TextureView(&d.source.a_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: wgpu::BindingResource::TextureView(b),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: wgpu::BindingResource::TextureView(mask),
                        },
                        wgpu::BindGroupEntry {
                            binding: 5,
                            resource: wgpu::BindingResource::TextureView(lut),
                        },
                    ],
                })
            })
            .collect();
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("cw-composite"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.canvas_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            for (i, (d, bind)) in layers.iter().zip(&binds).enumerate() {
                pass.set_pipeline(match d.source.kind {
                    Kind::Nv12(_) => &self.p_nv12,
                    _ => &self.p_rgba,
                });
                pass.set_bind_group(0, bind, &[(i as u64 * self.uniform_stride) as u32]);
                pass.draw(0..6, 0..1);
            }
        }
        self.queue.submit([enc.finish()]);
        Ok(())
    }

    /// NV12 planes for a `width`×`height` output (even sides).
    pub fn nv12_target(&self, width: u32, height: u32) -> Result<Nv12Target, Error> {
        if width == 0 || height == 0 || width % 2 == 1 || height % 2 == 1 {
            return Err(Error::Invalid(format!("NV12 output {width}×{height}")));
        }
        let usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC;
        let y = texture(
            &self.device,
            width,
            height,
            wgpu::TextureFormat::R8Unorm,
            usage,
        );
        let uv = texture(
            &self.device,
            width / 2,
            height / 2,
            wgpu::TextureFormat::Rg8Unorm,
            usage,
        );
        Ok(Nv12Target {
            width,
            height,
            y_view: y.create_view(&Default::default()),
            uv_view: uv.create_view(&Default::default()),
            y,
            uv,
        })
    }

    /// Call `done` once the GPU has finished everything submitted so far (a render and its
    /// conversions). It runs from [`Self::poll`] (or a blocking readback) on this thread.
    pub fn on_done(&self, done: impl FnOnce() + Send + 'static) {
        self.queue.on_submitted_work_done(done);
    }

    /// Run the callbacks of GPU work that has finished, without waiting for any.
    pub fn poll(&self) {
        let _ = self.device.poll(wgpu::PollType::Poll);
    }

    /// Convert the canvas into `targets`, scaling to each one's size.
    pub fn convert(&self, targets: &[&Nv12Target]) {
        let mut enc = self.device.create_command_encoder(&Default::default());
        for t in targets {
            for (view, pipeline) in [(&t.y_view, &self.p_y), (&t.uv_view, &self.p_uv)] {
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("cw-nv12"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &self.out_bind, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        self.queue.submit([enc.finish()]);
    }

    /// Read an NV12 target back: the Y plane then the UV plane, rows `width` bytes apart.
    pub fn read_nv12(&self, target: &Nv12Target, out: &mut Vec<u8>) -> Result<(), Error> {
        out.clear();
        self.read_texture(&target.y, 1, out)?;
        self.read_texture(&target.uv, 2, out)
    }

    /// Start reading an NV12 target back without waiting for it: the copy is queued behind
    /// the work already submitted, and [`Compositor::poll`] moves it along. Collect it with
    /// [`Compositor::finish_read`].
    pub fn start_read_nv12(&self, target: &Nv12Target) -> Readback {
        let plane = |tex: &wgpu::Texture, bpp: u32| {
            let row = tex.width() * bpp;
            (
                row,
                row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
                tex.height(),
            )
        };
        let planes = [plane(&target.y, 1), plane(&target.uv, 2)];
        let y_size = u64::from(planes[0].1) * u64::from(planes[0].2);
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cw-readback-async"),
            size: y_size + u64::from(planes[1].1) * u64::from(planes[1].2),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self.device.create_command_encoder(&Default::default());
        for (tex, (_, padded, _), offset) in
            [(&target.y, planes[0], 0), (&target.uv, planes[1], y_size)]
        {
            enc.copy_texture_to_buffer(
                tex.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buf,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: Some(padded),
                        rows_per_image: None,
                    },
                },
                tex.size(),
            );
        }
        self.queue.submit([enc.finish()]);
        let state = Arc::new(Mutex::new(None));
        let set = state.clone();
        buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            *set.lock().unwrap() = Some(r.map_err(|e| e.to_string()));
        });
        Readback { buf, planes, state }
    }

    /// The frame `read` started, packed like [`Compositor::read_nv12`]: `Ok(false)` while the
    /// GPU hasn't got to it yet.
    pub fn finish_read(&self, read: &Readback, out: &mut Vec<u8>) -> Result<bool, Error> {
        match read.state.lock().unwrap().take() {
            None => return Ok(false),
            Some(Err(e)) => return Err(Error::Readback(e)),
            Some(Ok(())) => {}
        }
        out.clear();
        {
            let data = read
                .buf
                .slice(..)
                .get_mapped_range()
                .map_err(|e| Error::Readback(format!("{e:?}")))?;
            let mut rest: &[u8] = &data;
            for (row, padded, h) in read.planes {
                let (plane, tail) = rest.split_at((padded * h) as usize);
                for r in plane.chunks_exact(padded as usize) {
                    out.extend_from_slice(&r[..row as usize]);
                }
                rest = tail;
            }
        }
        read.buf.unmap();
        Ok(true)
    }

    /// A `width`×`height` BGRA target, for [`Compositor::start_read_bgra`].
    pub fn bgra_target(&self, width: u32, height: u32) -> Result<BgraTarget, Error> {
        if width == 0 || height == 0 {
            return Err(Error::Invalid(format!("BGRA output {width}×{height}")));
        }
        let tex = texture(
            &self.device,
            width,
            height,
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let padded = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cw-readback-bgra"),
            size: u64::from(padded) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Ok(BgraTarget {
            width,
            height,
            view: tex.create_view(&Default::default()),
            tex,
            buf,
            padded,
            in_flight: false,
            state: Arc::default(),
        })
    }

    /// Scale the canvas into `t` on the GPU and start reading it back, without waiting:
    /// [`Compositor::poll`] moves it along and [`Compositor::finish_read_bgra`] collects it.
    /// Returns false, doing nothing, while the previous read is still in flight: a frame
    /// skipped, never queued.
    pub fn start_read_bgra(&self, t: &mut BgraTarget) -> bool {
        if t.in_flight {
            return false;
        }
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("cw-bgra"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &t.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.p_bgra);
            pass.set_bind_group(0, &self.out_bind, &[]);
            pass.draw(0..3, 0..1);
        }
        enc.copy_texture_to_buffer(
            t.tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &t.buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(t.padded),
                    rows_per_image: None,
                },
            },
            t.tex.size(),
        );
        self.queue.submit([enc.finish()]);
        let set = t.state.clone();
        t.buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            *set.lock().unwrap() = Some(r.map_err(|e| e.to_string()));
        });
        t.in_flight = true;
        true
    }

    /// If the read [`Compositor::start_read_bgra`] started is done, hand `f` the frame (rows
    /// `stride` bytes apart, each at least `width × 4`) and return `Ok(true)`; `Ok(false)`
    /// while the GPU hasn't got to it.
    pub fn finish_read_bgra(
        &self,
        t: &mut BgraTarget,
        f: impl FnOnce(&[u8], usize),
    ) -> Result<bool, Error> {
        if !t.in_flight {
            return Ok(false);
        }
        match t.state.lock().unwrap().take() {
            None => return Ok(false),
            Some(Err(e)) => {
                t.in_flight = false;
                return Err(Error::Readback(e));
            }
            Some(Ok(())) => {}
        }
        t.in_flight = false;
        {
            let data = t
                .buf
                .slice(..)
                .get_mapped_range()
                .map_err(|e| Error::Readback(format!("{e:?}")))?;
            f(&data, t.padded as usize);
        }
        t.buf.unmap();
        Ok(true)
    }

    /// Read the canvas back as tightly packed RGBA.
    pub fn read_canvas(&self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        self.read_texture(&self.canvas, 4, &mut out)?;
        Ok(out)
    }

    /// Append `tex`'s texels to `out`, tightly packed (`bpp` bytes each).
    fn read_texture(&self, tex: &wgpu::Texture, bpp: u32, out: &mut Vec<u8>) -> Result<(), Error> {
        read_texture(&self.device, &self.queue, tex, bpp, out)
    }

    /// A handle on this compositor's GPU for another thread (see [`FrameCopier`]).
    pub fn frame_copier(&self) -> FrameCopier {
        FrameCopier {
            device: self.device.clone(),
            queue: self.queue.clone(),
            can_import: self.can_import,
        }
    }
}

/// Wait up to `timeout` for everything submitted so far to finish on the GPU, without a
/// blocking `poll(Wait)`: a thread waiting on the device fence holds wgpu-core's resource
/// lock for the whole wait, and with several browser views copying at once on a busy GPU
/// that held up the compositor's own submits. Polling (as the compositor does for its VA
/// frames) never holds it for long. Whether the work finished in time.
fn wait_done(device: &wgpu::Device, queue: &wgpu::Queue, timeout: std::time::Duration) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    let done = Arc::new(AtomicBool::new(false));
    {
        let done = done.clone();
        queue.on_submitted_work_done(move || done.store(true, Ordering::Release));
    }
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let _ = device.poll(wgpu::PollType::Poll);
        if done.load(Ordering::Acquire) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_micros(500));
    }
}

/// Append `tex`'s texels to `out`, tightly packed (`bpp` bytes each), waiting for the GPU.
fn read_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    tex: &wgpu::Texture,
    bpp: u32,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let region = [0, 0, tex.width(), tex.height()];
    read_texture_region(device, queue, tex, region, bpp, out)
}

/// [`read_texture`] for the part of `tex` at `[x, y, width, height]`.
fn read_texture_region(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    tex: &wgpu::Texture,
    [x, y, w, h]: [u32; 4],
    bpp: u32,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let row = w * bpp;
    let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("cw-readback"),
        size: u64::from(padded) * u64::from(h),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            origin: wgpu::Origin3d { x, y, z: 0 },
            ..tex.as_image_copy()
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: None,
            },
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([enc.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    buf.slice(..)
        .map_async(wgpu::MapMode::Read, move |r| drop(tx.send(r)));
    // Polled, not waited on (see `wait_done`): stills read browser frames back on the API's
    // thread while the compositor renders.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mapped = loop {
        let _ = device.poll(wgpu::PollType::Poll);
        if let Ok(r) = rx.try_recv() {
            break r;
        }
        if std::time::Instant::now() >= deadline {
            return Err(Error::Readback("the GPU didn't finish within 5 s".into()));
        }
        std::thread::sleep(std::time::Duration::from_micros(500));
    };
    mapped.map_err(|e| Error::Readback(e.to_string()))?;
    {
        let data = buf
            .slice(..)
            .get_mapped_range()
            .map_err(|e| Error::Readback(format!("{e:?}")))?;
        out.reserve((row * h) as usize);
        for r in data.chunks_exact(padded as usize) {
            out.extend_from_slice(&r[..row as usize]);
        }
    }
    buf.unmap();
    Ok(())
}

/// A frame in GPU memory that isn't the compositor's (a browser view's DMA-BUF), to copy
/// from with [`FrameCopier::copy_bgra`]. Single-plane BGRA.
#[derive(Debug)]
pub struct CopySource {
    tex: wgpu::Texture,
    /// The part that's the frame, from the top left: a producer's buffer can be bigger than
    /// its picture (CEF rounds small views' buffers up, 400 px wide into 512).
    width: u32,
    height: u32,
}

impl CopySource {
    /// The frame's width, which the copy takes.
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
}

/// A handle on the compositor's GPU that another thread can use: it copies frames that arrive
/// in someone else's GPU memory into source textures of the compositor's own, and reads those
/// back for stills (castwright/castwright#431). The copy lets the producer have its buffer
/// back as soon as the copy is done; the texture it lands in is drawn like any upload.
///
/// Writes go through the compositor's one queue, so a render submitted before a copy sees the
/// old frame and one submitted after sees the new: no tearing, with one texture per source.
#[derive(Clone)]
pub struct FrameCopier {
    device: wgpu::Device,
    queue: wgpu::Queue,
    can_import: bool,
}

impl fmt::Debug for FrameCopier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameCopier").finish_non_exhaustive()
    }
}

impl Gpu {
    /// A [`FrameCopier`] on this GPU.
    pub fn frame_copier(&self) -> FrameCopier {
        FrameCopier {
            device: self.device.clone(),
            queue: self.queue.clone(),
            can_import: self.dmabuf,
        }
    }
}

impl FrameCopier {
    /// Whether DMA-BUFs can be imported to copy from (Vulkan on Linux).
    pub fn can_import_dmabuf(&self) -> bool {
        self.can_import
    }

    /// A copy source holding `bgra` (`width × 4` bytes a row): for tests, and anything else
    /// that has a frame in memory.
    pub fn source_from_bgra(
        &self,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> Result<CopySource, Error> {
        if width == 0 || height == 0 || bgra.len() < (width * height * 4) as usize {
            return Err(Error::Invalid(format!(
                "{} bytes for a {width}×{height} BGRA frame",
                bgra.len()
            )));
        }
        let tex = texture(
            &self.device,
            width,
            height,
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
        );
        self.queue.write_texture(
            tex.as_image_copy(),
            bgra,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: None,
            },
            tex.size(),
        );
        Ok(CopySource { tex, width, height })
    }

    /// Copy `src` into `dst`, making (or remaking, at a new size) the engine's own BGRA
    /// texture there, and wait up to `timeout` for the GPU to finish: after `Ok` the producer
    /// may reuse its buffer. A texture already in `dst` is written in place; the compositor
    /// may be drawing from it on another thread.
    pub fn copy_bgra(
        &self,
        src: &CopySource,
        dst: &mut Option<Arc<SourceTexture>>,
        timeout: std::time::Duration,
    ) -> Result<(), Error> {
        let (w, h) = (src.width(), src.height());
        let fits = dst
            .as_ref()
            .is_some_and(|t| (t.kind, t.width, t.height) == (Kind::Bgra, w, h));
        if !fits {
            let a = texture(
                &self.device,
                w,
                h,
                wgpu::TextureFormat::Bgra8Unorm,
                wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC,
            );
            *dst = Some(Arc::new(SourceTexture {
                kind: Kind::Bgra,
                width: w,
                height: h,
                a_view: a.create_view(&Default::default()),
                a,
                b_view: None,
                b: None,
            }));
        }
        let t = dst.as_ref().expect("just filled");
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_texture(
            src.tex.as_image_copy(),
            t.a.as_image_copy(),
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([enc.finish()]);
        if !wait_done(&self.device, &self.queue, timeout) {
            return Err(Error::Device(format!(
                "the frame copy didn't finish within {} ms",
                timeout.as_millis()
            )));
        }
        Ok(())
    }

    /// Read a texture [`FrameCopier::copy_bgra`] made back as tightly packed BGRA.
    pub fn read_bgra(&self, t: &SourceTexture) -> Result<Vec<u8>, Error> {
        self.read_bgra_region(t, 0, 0, t.width, t.height)
    }

    /// Read a `width`×`height` part of a texture [`FrameCopier::copy_bgra`] made, from
    /// (`x`, `y`), as tightly packed BGRA: a cheap look at a frame without reading it all.
    pub fn read_bgra_region(
        &self,
        t: &SourceTexture,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, Error> {
        if t.kind != Kind::Bgra || !t.a.usage().contains(wgpu::TextureUsages::COPY_SRC) {
            return Err(Error::Invalid(
                "only frames the copier made can be read back".into(),
            ));
        }
        if width == 0 || height == 0 || x + width > t.width || y + height > t.height {
            return Err(Error::Invalid(format!(
                "a {width}×{height} region at ({x}, {y}) of a {}×{} frame",
                t.width, t.height
            )));
        }
        let mut out = Vec::new();
        read_texture_region(
            &self.device,
            &self.queue,
            &t.a,
            [x, y, width, height],
            4,
            &mut out,
        )?;
        Ok(out)
    }
}
