// SPDX-License-Identifier: AGPL-3.0-or-later
//! R16 spike (castwright/castwright#112): can wgpu on the G11's Vega 8 (radv) take VA-decoded
//! frames with no copy, composite a BENCH-like scene in one pass, and hand NV12 to the VA
//! encoders as DMA-BUF with no readback?
//!
//! Sources: the Mevo stand-in (HEVC over UDP from `mevo-replay.sh`) through `vah265dec`, a
//! the real PIXY (MJPEG through `vajpegdec`), and N BGRA overlays repainted on the CPU each
//! frame (like CEF's CPU paint). Outputs: 720p → `vah264enc`, 1080p → `vah265enc`, to files.
//!
//! `--import dmabuf|upload`: zero-copy import, or map the decoded frame and upload it (the
//! Phase 1 way). `--export dmabuf|none`: zero-copy NV12 to the encoders, or composite only.
//! `--uncapped`: render as fast as possible (headroom) instead of at 30 fps.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_allocators as gst_alloc;
use gstreamer_allocators::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use wgpu::hal::api::Vulkan;

macro_rules! trace {
    ($($t:tt)*) => {
        if std::env::var_os("R16_TRACE").is_some() {
            eprintln!($($t)*);
        }
    };
}

const W: u32 = 1920;
const H: u32 = 1080;
const FPS: u32 = 30;
const DRM_MOD_LINEAR: u64 = 0;

#[derive(Clone, Copy, PartialEq)]
enum Import {
    Dmabuf,
    Upload,
}

struct Opts {
    import: Import,
    export: bool,
    uncapped: bool,
    seconds: u64,
    overlays: usize,
    png: Option<String>,
}

fn opts() -> Result<Opts> {
    let mut o = Opts {
        import: Import::Dmabuf,
        export: true,
        uncapped: false,
        seconds: 30,
        overlays: 11,
        png: None,
    };
    let mut a = std::env::args().skip(1);
    while let Some(k) = a.next() {
        let mut v = || a.next().ok_or_else(|| anyhow!("{k} needs a value"));
        match k.as_str() {
            "--import" => {
                o.import = match v()?.as_str() {
                    "dmabuf" => Import::Dmabuf,
                    "upload" => Import::Upload,
                    x => bail!("--import {x}?"),
                }
            }
            "--export" => o.export = v()? == "dmabuf",
            "--uncapped" => o.uncapped = true,
            "--seconds" => o.seconds = v()?.parse()?,
            "--overlays" => o.overlays = v()?.parse()?,
            "--png" => o.png = Some(v()?),
            x => bail!("unknown option {x}"),
        }
    }
    Ok(o)
}

// ---------------------------------------------------------------------------------------------
// GPU

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    vk_instance: ash::Instance,
    vk_phys: vk::PhysicalDevice,
    vk_device: ash::Device,
}

fn gpu() -> Result<Gpu> {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(desc);
    let adapter = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN))
        .into_iter()
        .find(|a| a.get_info().name.contains("RADV"))
        .context("no RADV adapter")?;
    eprintln!("adapter: {}", adapter.get_info().name);
    let features = wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;
    anyhow::ensure!(
        adapter.features().contains(features),
        "adapter lacks VULKAN_EXTERNAL_MEMORY_DMA_BUF"
    );
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("r16"),
        required_features: features,
        ..Default::default()
    }))?;
    let (vk_instance, vk_phys) = unsafe {
        let a = adapter.as_hal::<Vulkan>().context("adapter not vulkan")?;
        (
            a.shared_instance().raw_instance().clone(),
            a.raw_physical_device(),
        )
    };
    let vk_device = unsafe {
        let d = device.as_hal::<Vulkan>().context("device not vulkan")?;
        d.raw_device().clone()
    };
    Ok(Gpu {
        device,
        queue,
        vk_instance,
        vk_phys,
        vk_device,
    })
}

/// Import one plane of a linear DMA-BUF as a texture. `fd` is duplicated; Vulkan owns the dup.
unsafe fn import_plane(
    gpu: &Gpu,
    fd: BorrowedFd,
    (w, h): (u32, u32),
    format: wgpu::TextureFormat,
    stride: u64,
    offset: u64,
    render: bool,
) -> Result<wgpu::Texture> {
    let owned = fd.try_clone_to_owned()?;
    let size = wgpu::Extent3d {
        width: w,
        height: h,
        depth_or_array_layers: 1,
    };
    let hal_desc = wgpu::hal::TextureDescriptor {
        label: None,
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: if render {
            wgpu::TextureUses::COLOR_TARGET
        } else {
            wgpu::TextureUses::RESOURCE
        },
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: vec![],
    };
    let hal_tex = unsafe {
        let d = gpu.device.as_hal::<Vulkan>().context("not vulkan")?;
        d.texture_from_dmabuf_fd(owned, &hal_desc, DRM_MOD_LINEAR, stride, offset)
            .map_err(|e| anyhow!("texture_from_dmabuf_fd: {e:?}"))?
    };
    let desc = wgpu::TextureDescriptor {
        label: None,
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: if render {
            wgpu::TextureUsages::RENDER_ATTACHMENT
        } else {
            wgpu::TextureUsages::TEXTURE_BINDING
        },
        view_formats: &[],
    };
    Ok(unsafe {
        gpu.device.create_texture_from_hal::<Vulkan>(
            hal_tex,
            &desc,
            wgpu::TextureUses::UNINITIALIZED,
        )
    })
}

/// GPU memory exported as a DMA-BUF fd, for the encoders.
struct Exported {
    fd: OwnedFd,
    size: u64,
    _buffer: vk::Buffer,
    _memory: vk::DeviceMemory,
}

unsafe fn export_alloc(gpu: &Gpu, size: u64) -> Result<Exported> {
    let d = &gpu.vk_device;
    let mut ext_buf = vk::ExternalMemoryBufferCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let buffer = unsafe {
        d.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(size)
                .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                .push_next(&mut ext_buf),
            None,
        )?
    };
    let req = unsafe { d.get_buffer_memory_requirements(buffer) };
    let props = unsafe {
        gpu.vk_instance
            .get_physical_device_memory_properties(gpu.vk_phys)
    };
    let ty = (0..props.memory_type_count)
        .find(|&i| {
            req.memory_type_bits & (1 << i) != 0
                && props.memory_types[i as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        })
        .context("no device-local memory type")?;
    let mut export = vk::ExportMemoryAllocateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let memory = unsafe {
        d.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(ty)
                .push_next(&mut export),
            None,
        )?
    };
    unsafe { d.bind_buffer_memory(buffer, memory, 0)? };
    let fdf = ash::khr::external_memory_fd::Device::new(&gpu.vk_instance, d);
    let raw = unsafe {
        fdf.get_memory_fd(
            &vk::MemoryGetFdInfoKHR::default()
                .memory(memory)
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
        )?
    };
    Ok(Exported {
        fd: unsafe { OwnedFd::from_raw_fd(raw) },
        size: req.size,
        _buffer: buffer,
        _memory: memory,
    })
}

// ---------------------------------------------------------------------------------------------
// Sources

type Latest = Arc<Mutex<Option<gst::Sample>>>;

fn source(desc: &str) -> Result<(gst::Pipeline, Latest)> {
    let p = gst::parse::launch(desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    let sink = p
        .by_name("sink")
        .context("no sink")?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow!("sink isn't an appsink"))?;
    // The VA decoders export DMA-BUF only to a peer that takes VideoMeta (planes and strides).
    sink.static_pad("sink").context("sink pad")?.add_probe(
        gst::PadProbeType::QUERY_DOWNSTREAM,
        |_, info| {
            if let Some(q) = info.query_mut()
                && let gst::QueryViewMut::Allocation(a) = q.view_mut()
            {
                a.add_allocation_meta::<gst_video::VideoMeta>(None);
            }
            gst::PadProbeReturn::Ok
        },
    );
    let latest: Latest = Arc::default();
    let l = latest.clone();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                *l.lock().unwrap() = Some(sample);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    p.set_state(gst::State::Playing)?;
    Ok((p, latest))
}

fn sink_caps(import: Import) -> &'static str {
    match import {
        Import::Dmabuf => "video/x-raw(memory:DMABuf),format=DMA_DRM",
        Import::Upload => "video/x-raw,format=NV12",
    }
}

/// A decoded NV12 frame as two plane textures.
struct Nv12 {
    y: wgpu::Texture,
    uv: wgpu::Texture,
}

/// Waits for the producer's writes to a DMA-BUF (its implicit fence) before we sample it.
fn wait_written(fd: BorrowedFd) {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut p, 1, 100) };
}

fn inode(fd: BorrowedFd) -> u64 {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::fstat(fd.as_raw_fd(), &mut st) };
    st.st_ino
}

/// Imports (once per decoder buffer) the frame in `sample` with no copy.
fn import_sample(gpu: &Gpu, cache: &mut HashMap<u64, Nv12>, sample: &gst::Sample) -> Result<u64> {
    let buf = sample.buffer().context("no buffer")?;
    let caps = sample.caps().context("no caps")?;
    let info = gst_video::VideoInfoDmaDrm::from_caps(caps)?;
    anyhow::ensure!(
        info.modifier() == DRM_MOD_LINEAR,
        "modifier {:#x}",
        info.modifier()
    );
    let (w, h) = (info.width(), info.height());
    let meta = buf
        .meta::<gst_video::VideoMeta>()
        .context("no video meta")?;
    let mem = buf.peek_memory(0);
    let dmabuf = mem
        .downcast_memory_ref::<gst_alloc::DmaBufMemory>()
        .context("not dmabuf memory")?;
    let fd = unsafe { BorrowedFd::borrow_raw(dmabuf.fd()) };
    wait_written(fd);
    trace!("  import: written");
    let key = inode(fd);
    if !cache.contains_key(&key) {
        trace!(
            "  import: new buffer {key} {w}x{h} offsets {:?} strides {:?}",
            meta.offset(),
            meta.stride()
        );
        let (off, st) = (meta.offset(), meta.stride());
        let y = unsafe {
            import_plane(
                gpu,
                fd,
                (w, h),
                wgpu::TextureFormat::R8Unorm,
                st[0] as u64,
                off[0] as u64,
                false,
            )?
        };
        let uv = unsafe {
            import_plane(
                gpu,
                fd,
                (w / 2, h / 2),
                wgpu::TextureFormat::Rg8Unorm,
                st[1] as u64,
                off[1] as u64,
                false,
            )?
        };
        if cache.len() > 64 {
            cache.clear();
        }
        cache.insert(key, Nv12 { y, uv });
        trace!("  import: done");
    }
    Ok(key)
}

/// Maps the frame and uploads both planes (the Phase 1 way).
fn upload_sample(gpu: &Gpu, dst: &Nv12, sample: &gst::Sample) -> Result<()> {
    let buf = sample.buffer().context("no buffer")?;
    let info = gst_video::VideoInfo::from_caps(sample.caps().context("no caps")?)?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buf, &info)
        .map_err(|_| anyhow!("map failed"))?;
    for (plane, tex) in [(0u32, &dst.y), (1, &dst.uv)] {
        let size = tex.size();
        gpu.queue.write_texture(
            tex.as_image_copy(),
            frame.plane_data(plane)?,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(frame.plane_stride()[plane as usize] as u32),
                rows_per_image: None,
            },
            size,
        );
    }
    Ok(())
}

fn plain_nv12(gpu: &Gpu, w: u32, h: u32) -> Nv12 {
    let t = |w, h, format| {
        gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    };
    Nv12 {
        y: t(w, h, wgpu::TextureFormat::R8Unorm),
        uv: t(w / 2, h / 2, wgpu::TextureFormat::Rg8Unorm),
    }
}

// ---------------------------------------------------------------------------------------------
// libgstva: VA allocates the output frames, so the encoders recognise them as their own.
//
// The encoders import a foreign DMA-BUF fine, but `gst_va_encode_picture_free` returns early
// when the input's allocator isn't a VA one, leaking the input and its reconstruct surface:
// with Vulkan-allocated frames the recon pool runs dry after four frames (GStreamer 1.28.2).

mod va {
    use gstreamer as gst;
    use gstreamer_video as gst_video;
    use std::ffi::c_char;

    pub const USAGE_HINT_ENCODER: u32 = 0x2;

    #[link(name = "gstva-1.0")]
    unsafe extern "C" {
        pub fn gst_va_display_drm_new_from_path(path: *const c_char) -> *mut gst::ffi::GstObject;
        pub fn gst_va_dmabuf_allocator_new(
            display: *mut gst::ffi::GstObject,
        ) -> *mut gst::ffi::GstAllocator;
        pub fn gst_va_dmabuf_allocator_set_format(
            a: *mut gst::ffi::GstAllocator,
            info: *mut gst_video::ffi::GstVideoInfoDmaDrm,
            usage_hint: u32,
        ) -> gst::glib::ffi::gboolean;
        pub fn gst_va_dmabuf_allocator_setup_buffer(
            a: *mut gst::ffi::GstAllocator,
            buf: *mut gst::ffi::GstBuffer,
        ) -> gst::glib::ffi::gboolean;
        pub fn gst_context_set_va_display(
            ctx: *mut gst::ffi::GstContext,
            d: *mut gst::ffi::GstObject,
        );
    }
}

/// One VA display shared by both encoders and our allocators.
struct VaDisplay(*mut gst::ffi::GstObject);
unsafe impl Send for VaDisplay {}
unsafe impl Sync for VaDisplay {}

fn va_display() -> Result<VaDisplay> {
    let d = unsafe { va::gst_va_display_drm_new_from_path(c"/dev/dri/renderD128".as_ptr()) };
    anyhow::ensure!(!d.is_null(), "no VA display");
    Ok(VaDisplay(d))
}

/// A VA-allocated NV12 frame: the gst buffer's memory plus its layout.
struct VaFrame {
    mem: gst::Memory,
    offsets: [usize; 2],
    strides: [i32; 2],
}

fn va_frames(d: &VaDisplay, w: u32, h: u32, n: usize) -> Result<Vec<VaFrame>> {
    use gst::glib::translate::{FromGlibPtrFull, ToGlibPtr};
    let alloc = unsafe { va::gst_va_dmabuf_allocator_new(d.0) };
    anyhow::ensure!(!alloc.is_null(), "no VA dmabuf allocator");
    let alloc: gst::Allocator = unsafe { gst::Allocator::from_glib_full(alloc) };
    let vinfo = gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, w, h).build()?;
    let mut raw: gst_video::ffi::GstVideoInfoDmaDrm = unsafe { std::mem::zeroed() };
    unsafe {
        gst_video::ffi::gst_video_info_dma_drm_init(&mut raw);
        raw.vinfo = *vinfo.to_glib_none().0;
    }
    raw.drm_fourcc = u32::from_le_bytes(*b"NV12");
    raw.drm_modifier = DRM_MOD_LINEAR;
    let ok = unsafe {
        va::gst_va_dmabuf_allocator_set_format(
            alloc.to_glib_none().0,
            &mut raw,
            va::USAGE_HINT_ENCODER,
        )
    };
    anyhow::ensure!(ok != 0, "VA allocator rejected linear NV12 {w}x{h}");
    anyhow::ensure!(
        raw.drm_modifier == DRM_MOD_LINEAR,
        "VA gave modifier {:#x}",
        raw.drm_modifier
    );
    let offsets = [raw.vinfo.offset[0], raw.vinfo.offset[1]];
    let strides = [raw.vinfo.stride[0], raw.vinfo.stride[1]];
    println!(
        "va frame {w}x{h}: offsets {offsets:?} strides {strides:?} size {}",
        raw.vinfo.size
    );
    let mut out = Vec::new();
    for _ in 0..n {
        let mut buf = gst::Buffer::new();
        let ok = unsafe {
            va::gst_va_dmabuf_allocator_setup_buffer(
                alloc.to_glib_none().0,
                buf.get_mut().unwrap().as_mut_ptr(),
            )
        };
        anyhow::ensure!(ok != 0, "VA setup_buffer failed");
        anyhow::ensure!(
            buf.n_memory() == 1,
            "VA frame has {} memories",
            buf.n_memory()
        );
        out.push(VaFrame {
            mem: buf.peek_memory(0).to_owned(),
            offsets,
            strides,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Outputs

/// One encode: a ring of exported NV12 frames, each as Y and UV render targets, and the
/// GStreamer memory that hands the same fd to the encoder.
struct Output {
    w: u32,
    h: u32,
    /// Each slot: render targets for Y and UV, the memory handed to the encoder, its layout,
    /// and (Vulkan-allocated path only) the exported Vulkan memory to keep alive.
    slots: Vec<Slot>,
    appsrc: gst_app::AppSrc,
    pipeline: gst::Pipeline,
    encoded: Arc<AtomicU64>,
    next: usize,
}

struct Slot {
    y: wgpu::TextureView,
    uv: wgpu::TextureView,
    mem: gst::Memory,
    offsets: [usize; 2],
    strides: [i32; 2],
    _vk: Option<Exported>,
}

fn targets(
    gpu: &Gpu,
    fd: BorrowedFd,
    w: u32,
    h: u32,
    offsets: [usize; 2],
    strides: [i32; 2],
) -> Result<(wgpu::TextureView, wgpu::TextureView)> {
    let y = unsafe {
        import_plane(
            gpu,
            fd,
            (w, h),
            wgpu::TextureFormat::R8Unorm,
            strides[0] as u64,
            offsets[0] as u64,
            true,
        )?
    };
    let uv = unsafe {
        import_plane(
            gpu,
            fd,
            (w / 2, h / 2),
            wgpu::TextureFormat::Rg8Unorm,
            strides[1] as u64,
            offsets[1] as u64,
            true,
        )?
    };
    Ok((
        y.create_view(&Default::default()),
        uv.create_view(&Default::default()),
    ))
}

fn output(
    gpu: &Gpu,
    va_disp: Option<&VaDisplay>,
    w: u32,
    h: u32,
    enc: &str,
    parse: &str,
    file: &str,
) -> Result<Output> {
    let mut slots = Vec::new();
    if let Some(d) = va_disp {
        for f in va_frames(d, w, h, 8)? {
            let dm = f
                .mem
                .downcast_memory_ref::<gst_alloc::DmaBufMemory>()
                .context("VA memory is not dmabuf")?;
            let fd = unsafe { BorrowedFd::borrow_raw(dm.fd()) };
            let (y, uv) = targets(gpu, fd, w, h, f.offsets, f.strides)?;
            slots.push(Slot {
                y,
                uv,
                mem: f.mem,
                offsets: f.offsets,
                strides: f.strides,
                _vk: None,
            });
        }
    } else {
        let stride = w.div_ceil(256) * 256;
        let bytes = stride as u64 * h as u64 * 3 / 2;
        let alloc = gst_alloc::DmaBufAllocator::new();
        for _ in 0..8 {
            let e = unsafe { export_alloc(gpu, bytes)? };
            let offsets = [0, stride as usize * h as usize];
            let strides = [stride as i32; 2];
            let (y, uv) = targets(gpu, e.fd.as_fd(), w, h, offsets, strides)?;
            let mem = unsafe { alloc.alloc_dmabuf(e.fd.try_clone()?, e.size as usize)? };
            slots.push(Slot {
                y,
                uv,
                mem,
                offsets,
                strides,
                _vk: Some(e),
            });
        }
    }
    // R16_ENC_PRE: elements between appsrc and the encoder, for experiments.
    let pre = std::env::var("R16_ENC_PRE").unwrap_or_default();
    let live = std::env::var("R16_LIVE").map(|v| v != "0").unwrap_or(true);
    let desc = format!(
        "appsrc name=src is-live={live} format=time max-buffers=2 block=true \
         caps=\"video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12,width={w},height={h},framerate={FPS}/1\" \
         ! {pre} {enc} name=enc ! {parse} ! queue ! matroskamux ! filesink location={file}"
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    if let Some(d) = va_disp {
        let mut ctx = gst::Context::new("gst.va.display.handle", true);
        unsafe { va::gst_context_set_va_display(ctx.get_mut().unwrap().as_mut_ptr(), d.0) };
        pipeline.set_context(&ctx);
    }
    let appsrc = pipeline
        .by_name("src")
        .context("src")?
        .downcast::<gst_app::AppSrc>()
        .map_err(|_| anyhow!("src"))?;
    let encoded = Arc::new(AtomicU64::new(0));
    let e2 = encoded.clone();
    if std::env::var("R16_NOPROBE").is_err() {
        pipeline
            .by_name("enc")
            .context("enc")?
            .static_pad("src")
            .context("enc src")?
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                e2.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
    }
    pipeline.set_state(gst::State::Playing)?;
    Ok(Output {
        w,
        h,
        slots,
        appsrc,
        pipeline,
        encoded,
        next: 0,
    })
}

fn refcount(m: &gst::Memory) -> i32 {
    unsafe { (*m.as_ptr()).mini_object.refcount }
}

impl Output {
    /// The next free slot: one the encoder no longer holds.
    fn take_slot(&mut self) -> usize {
        let t0 = Instant::now();
        loop {
            for k in 0..self.slots.len() {
                let i = (self.next + k) % self.slots.len();
                if refcount(&self.slots[i].mem) == 1 {
                    self.next = (i + 1) % self.slots.len();
                    return i;
                }
            }
            if t0.elapsed() > Duration::from_secs(2) {
                panic!("encoder holds every slot");
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    fn push(&self, slot: usize, n: u64) -> Result<()> {
        let mut buf = gst::Buffer::new();
        {
            let b = buf.get_mut().unwrap();
            let sl = &self.slots[slot];
            b.append_memory(sl.mem.clone());
            let dur = gst::ClockTime::SECOND / FPS as u64;
            b.set_pts(dur * n);
            b.set_duration(dur);
            gst_video::VideoMeta::add_full(
                b,
                gst_video::VideoFrameFlags::empty(),
                gst_video::VideoFormat::Nv12,
                self.w,
                self.h,
                &sl.offsets,
                &sl.strides,
            )?;
        }
        self.appsrc.push_buffer(buf)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Composite

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct LayerU {
    rect: [f32; 4],
    crop: [f32; 4],
    canvas: [f32; 2],
    alpha: f32,
    mask: f32,
}

fn rgba_tex(gpu: &Gpu, w: u32, h: u32, format: wgpu::TextureFormat, data: &[u8]) -> wgpu::Texture {
    let t = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    if !data.is_empty() {
        gpu.queue.write_texture(
            t.as_image_copy(),
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: None,
            },
            t.size(),
        );
    }
    t
}

/// A rounded-rectangle alpha mask, like the PIXY's.
fn rounded_mask(w: u32, h: u32, r: f32) -> Vec<u8> {
    let mut v = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let dx = (r - x as f32).max(x as f32 - (w as f32 - 1.0 - r)).max(0.0);
            let dy = (r - y as f32).max(y as f32 - (h as f32 - 1.0 - r)).max(0.0);
            let a = (r + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0);
            let i = ((y * w + x) * 4) as usize;
            v[i..i + 4].copy_from_slice(&[255, 255, 255, (a * 255.0) as u8]);
        }
    }
    v
}

fn vram_and_busy() -> (u64, u64) {
    let card = std::fs::read_dir("/sys/class/drm").ok().and_then(|d| {
        d.flatten()
            .map(|e| e.path())
            .find(|p| p.join("device/gpu_busy_percent").exists())
    });
    let Some(c) = card else { return (0, 0) };
    let r = |f: &str| {
        std::fs::read_to_string(c.join("device").join(f))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    };
    (r("mem_info_vram_used"), r("gpu_busy_percent"))
}

fn cpu_ticks() -> u64 {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let f: Vec<&str> = s
        .rsplit(')')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .collect();
    f.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
        + f.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
}

fn main() -> Result<()> {
    let o = opts()?;
    gst::init()?;
    let vram0 = vram_and_busy().0;
    let gpu = gpu()?;

    // Sources.
    let caps = sink_caps(o.import);
    let (_mevo_p, mevo) = source(&format!(
        "udpsrc uri=udp://127.0.0.1:4202 buffer-size=4194304 ! queue max-size-buffers=0 max-size-bytes=0 \
         max-size-time=1000000000 leaky=downstream ! tsdemux name=demux demux. ! queue max-size-time=500000000 \
         ! h265parse ! vah265dec ! {caps} ! appsink name=sink max-buffers=1 drop=true sync=false"
    ))?;
    let (_pixy_p, pixy) = source(&format!(
        "v4l2src device=/dev/v4l/by-id/usb-EMEET_EMEET_PIXY_A260422000502799-video-index0 do-timestamp=true \
         ! image/jpeg,width=1280,height=720,framerate=30/1 ! jpegparse ! vajpegdec ! {caps} \
         ! appsink name=sink max-buffers=1 drop=true sync=false"
    ))?;

    // R16_SELFTEST: run a pipeline to EOS inside this process (after the sources are up), report, exit.
    if let Ok(desc) = std::env::var("R16_SELFTEST") {
        let p = gst::parse::launch(&desc)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("pipeline"))?;
        p.set_state(gst::State::Playing)?;
        let bus = p.bus().context("bus")?;
        let msg = bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        println!("SELFTEST {:?}", msg.map(|m| format!("{:?}", m.view())));
        p.set_state(gst::State::Null)?;
        return Ok(());
    }

    // Overlays: two full-canvas (alerts, Kappagen) and the rest small panels.
    let mut overlays = Vec::new();
    for i in 0..o.overlays {
        let (x, y, w, h) = if i < 2 {
            (0, 0, W, H)
        } else {
            let k = (i - 2) as u32;
            (20 + (k % 3) * 620, 20 + (k / 3) * 220, 480, 200)
        };
        let data = vec![0u8; (w * h * 4) as usize];
        overlays.push((
            (x, y, w, h),
            rgba_tex(&gpu, w, h, wgpu::TextureFormat::Bgra8Unorm, &[]),
            data,
        ));
    }

    // Pipelines.
    let shader = gpu
        .device
        .create_shader_module(wgpu::include_wgsl!("shaders.wgsl"));
    let tex_entry = |b| wgpu::BindGroupLayoutEntry {
        binding: b,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let layer_bgl = gpu
        .device
        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                tex_entry(2),
                tex_entry(3),
                tex_entry(4),
            ],
        });
    let out_bgl = gpu
        .device
        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                tex_entry(1),
            ],
        });
    let pipe = |bgl: &wgpu::BindGroupLayout, vs: &str, fs: &str, format, blend| {
        let layout = gpu
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[Some(bgl)],
                immediate_size: 0,
            });
        gpu.device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: None,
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
    let p_nv12 = pipe(
        &layer_bgl,
        "vs_layer",
        "fs_nv12",
        wgpu::TextureFormat::Rgba8Unorm,
        blend,
    );
    let p_rgba = pipe(
        &layer_bgl,
        "vs_layer",
        "fs_rgba",
        wgpu::TextureFormat::Rgba8Unorm,
        blend,
    );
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

    let sampler = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    let canvas = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("canvas"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let canvas_view = canvas.create_view(&Default::default());
    let out_bg = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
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

    let white = rgba_tex(&gpu, 1, 1, wgpu::TextureFormat::Rgba8Unorm, &[255; 4]);
    let white_v = white.create_view(&Default::default());
    let mask = rgba_tex(
        &gpu,
        480,
        270,
        wgpu::TextureFormat::Rgba8Unorm,
        &rounded_mask(480, 270, 54.0),
    );
    let mask_v = mask.create_view(&Default::default());
    let uniform = |u: LayerU| {
        let b = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: std::mem::size_of::<LayerU>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        gpu.queue.write_buffer(&b, 0, bytemuck::bytes_of(&u));
        b
    };
    let lu = |x: u32, y: u32, w: u32, h: u32, mask: bool| LayerU {
        rect: [x as f32, y as f32, w as f32, h as f32],
        crop: [0.0, 0.0, 1.0, 1.0],
        canvas: [W as f32, H as f32],
        alpha: 1.0,
        mask: if mask { 1.0 } else { 0.0 },
    };
    let u_mevo = uniform(lu(0, 0, W, H, false));
    let u_pixy = uniform(lu(1380, 640, 480, 270, true));
    let u_over: Vec<wgpu::Buffer> = overlays
        .iter()
        .map(|((x, y, w, h), _, _)| uniform(lu(*x, *y, *w, *h, false)))
        .collect();
    let bind =
        |u: &wgpu::Buffer, a: &wgpu::TextureView, b: &wgpu::TextureView, m: &wgpu::TextureView| {
            gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &layer_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: u.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(a),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(b),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(m),
                    },
                ],
            })
        };
    let over_bgs: Vec<wgpu::BindGroup> = overlays
        .iter()
        .zip(&u_over)
        .map(|((_, t, _), u)| bind(u, &t.create_view(&Default::default()), &white_v, &white_v))
        .collect();

    // Upload-mode destinations for the two video sources.
    let mevo_up = plain_nv12(&gpu, W, H);
    let pixy_up = plain_nv12(&gpu, 1280, 720);
    let mut cache: HashMap<u64, Nv12> = HashMap::new();
    let mut bg_cache: HashMap<(u8, u64), wgpu::BindGroup> = HashMap::new();

    // R16_OUT_ALLOC=vulkan: the Vulkan-allocated path that leaks in the VA encoders (kept for the record).
    let va_disp = match std::env::var("R16_OUT_ALLOC").as_deref() {
        Ok("vulkan") => None,
        _ => Some(va_display()?),
    };
    let mut outs = if o.export {
        vec![
            output(
                &gpu,
                va_disp.as_ref(),
                1280,
                720,
                "vah264enc bitrate=6000",
                "h264parse",
                "/tmp/r16-720p.mkv",
            )?,
            output(
                &gpu,
                va_disp.as_ref(),
                1920,
                1080,
                "vah265enc bitrate=12000",
                "h265parse",
                "/tmp/r16-1080p.mkv",
            )?,
        ]
    } else {
        Vec::new()
    };
    let out_views: Vec<Vec<(wgpu::TextureView, wgpu::TextureView)>> = outs
        .iter()
        .map(|o| {
            o.slots
                .iter()
                .map(|s| (s.y.clone(), s.uv.clone()))
                .collect()
        })
        .collect();

    // Wait for both video sources.
    let t0 = Instant::now();
    while mevo.lock().unwrap().is_none() || pixy.lock().unwrap().is_none() {
        anyhow::ensure!(
            t0.elapsed() < Duration::from_secs(15),
            "no frames (is mevo-replay running?)"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!(
        "import={} export={} uncapped={} overlays={}",
        if o.import == Import::Dmabuf {
            "dmabuf"
        } else {
            "upload"
        },
        o.export,
        o.uncapped,
        o.overlays
    );

    let frame_time = Duration::from_secs_f64(1.0 / FPS as f64);
    let start = Instant::now();
    let mut next = start;
    let (mut n, mut sec_n, mut sec_t, mut busy_sum, mut busy_k) =
        (0u64, 0u64, Instant::now(), 0u64, 0u64);
    let cpu0 = cpu_ticks();
    let mut busy_next = Instant::now();
    let mut gpu_wait = Duration::ZERO;
    let mut fps_log = Vec::new();
    while start.elapsed() < Duration::from_secs(o.seconds) {
        let ms = mevo.lock().unwrap().clone().unwrap();
        trace!("frame {n}: samples");
        let ps = pixy.lock().unwrap().clone().unwrap();
        // Video layers.
        let mut nv12_bgs: Vec<wgpu::BindGroup> = Vec::new();
        for (id, s, u, up, mask) in [
            (0u8, &ms, &u_mevo, &mevo_up, &white_v),
            (1u8, &ps, &u_pixy, &pixy_up, &mask_v),
        ] {
            match o.import {
                Import::Dmabuf => {
                    let key = import_sample(&gpu, &mut cache, s)?;
                    let f = &cache[&key];
                    let bg = bg_cache.entry((id, key)).or_insert_with(|| {
                        bind(
                            u,
                            &f.y.create_view(&Default::default()),
                            &f.uv.create_view(&Default::default()),
                            mask,
                        )
                    });
                    nv12_bgs.push(bg.clone());
                    if bg_cache.len() > 256 {
                        bg_cache.clear();
                    }
                }
                Import::Upload => {
                    upload_sample(&gpu, up, s)?;
                    nv12_bgs.push(bind(
                        u,
                        &up.y.create_view(&Default::default()),
                        &up.uv.create_view(&Default::default()),
                        mask,
                    ));
                }
            }
        }
        // Overlays: repaint on the CPU and upload, like CEF's CPU paint.
        trace!("frame {n}: video layers");
        for ((_, t, data), k) in overlays.iter_mut().zip(0u8..) {
            let v = (n as u8).wrapping_add(k * 20);
            for px in data.chunks_exact_mut(4 * 64) {
                px[0] = v;
                px[3] = 0x60;
            }
            gpu.queue.write_texture(
                t.as_image_copy(),
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(t.width() * 4),
                    rows_per_image: None,
                },
                t.size(),
            );
        }

        let mut enc = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("composite"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &canvas_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&p_nv12);
            for bg in &nv12_bgs {
                pass.set_bind_group(0, bg, &[]);
                pass.draw(0..6, 0..1);
            }
            pass.set_pipeline(&p_rgba);
            for bg in &over_bgs {
                pass.set_bind_group(0, bg, &[]);
                pass.draw(0..6, 0..1);
            }
        }
        let mut used = Vec::new();
        for (oi, out) in outs.iter_mut().enumerate() {
            trace!("  slot");
            let slot = out.take_slot();
            used.push(slot);
            for (view, p) in [
                (&out_views[oi][slot].0, &p_y),
                (&out_views[oi][slot].1, &p_uv),
            ] {
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("nv12"),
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
                pass.set_pipeline(p);
                pass.set_bind_group(0, &out_bg, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        let idx = gpu.queue.submit([enc.finish()]);
        trace!("frame {n}: submitted");
        let tw = Instant::now();
        gpu.device.poll(wgpu::PollType::Wait {
            submission_index: Some(idx),
            timeout: None,
        })?;
        gpu_wait += tw.elapsed();
        trace!("frame {n}: gpu done");
        for (out, slot) in outs.iter().zip(used) {
            out.push(slot, n)?;
        }
        drop((ms, ps));
        trace!("frame {n}: pushed");

        if n == 30
            && let Some(path) = &o.png
        {
            save_png(&gpu, &canvas, path)?;
        }
        n += 1;
        sec_n += 1;
        if Instant::now() >= busy_next {
            busy_sum += vram_and_busy().1;
            busy_k += 1;
            busy_next += Duration::from_millis(100);
        }
        if sec_t.elapsed() >= Duration::from_secs(1) {
            let fps = sec_n as f64 / sec_t.elapsed().as_secs_f64();
            fps_log.push(fps);
            eprintln!(
                "fps {fps:5.1}  gpu_busy {:3}%  vram +{} MiB  encoded {:?}",
                busy_sum / busy_k.max(1),
                (vram_and_busy().0.saturating_sub(vram0)) >> 20,
                outs.iter()
                    .map(|o| o.encoded.load(Ordering::Relaxed))
                    .collect::<Vec<_>>()
            );
            sec_n = 0;
            sec_t = Instant::now();
        }
        if !o.uncapped {
            next += frame_time;
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            } else {
                next = Instant::now();
            }
        }
    }
    let secs = start.elapsed().as_secs_f64();
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let cpu = (cpu_ticks() - cpu0) as f64 / hz / secs * 100.0;
    fps_log.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let fps_log: Vec<f64> = fps_log.into_iter().skip(1).collect(); // first second warms up
    println!(
        "RESULT import={} export={} uncapped={} overlays={} frames={n} avg_fps={:.1} worst_fps={:.1} gpu_busy_avg={}% cpu={:.0}% gpu_wait_ms={:.2} vram_delta_mib={} encoded={:?}",
        if o.import == Import::Dmabuf {
            "dmabuf"
        } else {
            "upload"
        },
        o.export,
        o.uncapped,
        o.overlays,
        n as f64 / secs,
        fps_log.first().copied().unwrap_or(0.0),
        busy_sum / busy_k.max(1),
        cpu,
        gpu_wait.as_secs_f64() * 1000.0 / n as f64,
        (vram_and_busy().0.saturating_sub(vram0)) >> 20,
        outs.iter()
            .map(|o| o.encoded.load(Ordering::Relaxed))
            .collect::<Vec<_>>()
    );
    for out in &outs {
        out.appsrc.end_of_stream()?;
    }
    for out in &outs {
        let bus = out.pipeline.bus().unwrap();
        bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(5),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        out.pipeline.set_state(gst::State::Null)?;
    }
    Ok(())
}

/// Reads the canvas back once and writes it as a PPM, for eyeballing.
fn save_png(gpu: &Gpu, canvas: &wgpu::Texture, path: &str) -> Result<()> {
    let bpr = W * 4;
    let buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (bpr * H) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = gpu.device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        canvas.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bpr),
                rows_per_image: None,
            },
        },
        canvas.size(),
    );
    gpu.queue.submit([enc.finish()]);
    buf.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    gpu.device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: None,
    })?;
    let data = buf
        .slice(..)
        .get_mapped_range()
        .map_err(|e| anyhow!("map: {e:?}"))?;
    let mut ppm = format!("P6\n{W} {H}\n255\n").into_bytes();
    for px in data.chunks_exact(4) {
        ppm.extend_from_slice(&px[..3]);
    }
    std::fs::write(path, ppm)?;
    Ok(())
}
