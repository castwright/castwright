// SPDX-License-Identifier: AGPL-3.0-or-later
//! R1 finish (castwright/castwright#114): does CEF's `OnAcceleratedPaint` hand out DMA-BUFs on
//! the G11 (radeonsi/RADV), and what does it save over CPU `OnPaint` for the BENCH pages?
//!
//! Opens every browser source in a Castwright config (the BENCH import: 11 pages) with the
//! same CEF setup as `castwright-browser`, and lands each paint in a wgpu texture per page:
//!
//! - `--paint cpu`: software compositing, `OnPaint` BGRA → `queue.write_texture` (Phase 1).
//! - `--paint gpu`: GPU compositing with `shared_texture_enabled`; each `OnAcceleratedPaint`
//!   DMA-BUF is imported into Vulkan once (cached by inode) and copied on the GPU into the
//!   page's own texture before the callback returns (CEF reuses the buffer afterwards).
//!
//! It reports paints per second, CPU of the whole CEF process tree, VRAM and GPU busy. Page
//! URLs are never printed: they can carry tokens.
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use cef::{args::Args, *};
use wgpu::hal::api::Vulkan;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Paint {
    Cpu,
    Gpu,
}

struct Opts {
    paint: Paint,
    seconds: u64,
    config: String,
    ozone: String,
    switches: Vec<(String, Option<String>)>,
    only: Option<usize>,
    no_invalidate: bool,
}

fn opts() -> Result<Opts> {
    let mut o = Opts {
        paint: Paint::Cpu,
        seconds: 40,
        config: format!(
            "{}/castwright-import/bench.toml",
            std::env::var("HOME").unwrap_or_default()
        ),
        ozone: "headless".into(),
        switches: vec![],
        only: None,
        no_invalidate: false,
    };
    // CEF passes its own switches to subprocesses; ours are only read in the browser process.
    let mut a = std::env::args().skip(1);
    while let Some(k) = a.next() {
        if !k.starts_with("--r1-") {
            continue;
        }
        let mut v = || a.next().ok_or_else(|| anyhow!("{k} needs a value"));
        match k.as_str() {
            "--r1-paint" => {
                o.paint = match v()?.as_str() {
                    "cpu" => Paint::Cpu,
                    "gpu" => Paint::Gpu,
                    x => bail!("--r1-paint {x}?"),
                }
            }
            "--r1-seconds" => o.seconds = v()?.parse()?,
            "--r1-config" => o.config = v()?,
            "--r1-ozone" => o.ozone = v()?,
            "--r1-only" => o.only = Some(v()?.parse()?),
            "--r1-no-invalidate" => o.no_invalidate = true,
            "--r1-switch" => {
                let s = v()?;
                match s.split_once('=') {
                    Some((k, v)) => o.switches.push((k.into(), Some(v.into()))),
                    None => o.switches.push((s, None)),
                }
            }
            x => bail!("unknown option {x}"),
        }
    }
    Ok(o)
}

struct Page {
    url: String,
    width: u32,
    height: u32,
    fps: u32,
}

fn pages(path: &str) -> Result<Vec<Page>> {
    let v: toml::Value = toml::from_str(&std::fs::read_to_string(path)?)?;
    let mut out = Vec::new();
    for s in v
        .get("source")
        .and_then(|s| s.as_array())
        .context("no [[source]]")?
    {
        if s.get("kind").and_then(|k| k.as_str()) != Some("browser") {
            continue;
        }
        let n = |k: &str| s.get(k).and_then(|v| v.as_integer()).unwrap_or(0) as u32;
        out.push(Page {
            url: s
                .get("url")
                .and_then(|u| u.as_str())
                .context("browser source without url")?
                .into(),
            width: n("width"),
            height: n("height"),
            fps: n("fps").max(1),
        });
    }
    Ok(out)
}

// ---- GPU (our side: the compositor's view of the page) -------------------------------------

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    vk_instance: ash::Instance,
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
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("r1"),
        required_features: wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF,
        ..Default::default()
    }))?;
    let vk_instance = unsafe {
        let a = adapter.as_hal::<Vulkan>().context("adapter not vulkan")?;
        a.shared_instance().raw_instance().clone()
    };
    let vk_device = unsafe {
        let d = device.as_hal::<Vulkan>().context("device not vulkan")?;
        d.raw_device().clone()
    };
    Ok(Gpu {
        device,
        queue,
        vk_instance,
        vk_device,
    })
}

fn import(
    gpu: &Gpu,
    fd: BorrowedFd,
    (w, h): (u32, u32),
    format: wgpu::TextureFormat,
    stride: u64,
    offset: u64,
    modifier: u64,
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
        usage: wgpu::TextureUses::RESOURCE | wgpu::TextureUses::COPY_SRC,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: vec![],
    };
    let hal_tex = unsafe {
        let d = gpu.device.as_hal::<Vulkan>().context("not vulkan")?;
        d.texture_from_dmabuf_fd(owned, &hal_desc, modifier, stride, offset)
            .map_err(|e| anyhow!("texture_from_dmabuf_fd: {e:?}"))?
    };
    Ok(unsafe {
        gpu.device.create_texture_from_hal::<Vulkan>(
            hal_tex,
            &wgpu::TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            },
            wgpu::TextureUses::UNINITIALIZED,
        )
    })
}

/// Imports a DMA-BUF whose layout is implicit (no modifier): an OPTIMAL-tiled image bound to a
/// dedicated import of the fd, so the driver applies the BO's own tiling metadata (RADV does
/// this for dedicated dma-buf imports). Explicit modifiers can't describe these buffers.
fn import_implicit(
    gpu: &Gpu,
    fd: BorrowedFd,
    (w, h): (u32, u32),
    format: wgpu::TextureFormat,
) -> Result<wgpu::Texture> {
    use ash::vk;
    let d = &gpu.vk_device;
    let vk_format = match format {
        wgpu::TextureFormat::Rgba8Unorm => vk::Format::R8G8B8A8_UNORM,
        _ => vk::Format::B8G8R8A8_UNORM,
    };
    let mut ext = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let image = unsafe {
        d.create_image(
            &vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk_format)
                .extent(vk::Extent3D {
                    width: w,
                    height: h,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut ext),
            None,
        )?
    };
    let fdf = ash::khr::external_memory_fd::Device::new(&gpu.vk_instance, d);
    let owned = fd.try_clone_to_owned()?;
    let mut props = vk::MemoryFdPropertiesKHR::default();
    unsafe {
        fdf.get_memory_fd_properties(
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
            owned.as_raw_fd(),
            &mut props,
        )?
    };
    let req = unsafe { d.get_image_memory_requirements(image) };
    let bits = req.memory_type_bits & props.memory_type_bits;
    anyhow::ensure!(bits != 0, "no memory type for the dma-buf");
    let type_index = bits.trailing_zeros();
    let mut import = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(std::os::fd::IntoRawFd::into_raw_fd(owned));
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let size = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) } as u64;
    let memory = unsafe {
        d.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(req.size.max(size))
                .memory_type_index(type_index)
                .push_next(&mut import)
                .push_next(&mut dedicated),
            None,
        )?
    };
    unsafe { d.bind_image_memory(image, memory, 0)? };
    let size3 = wgpu::Extent3d {
        width: w,
        height: h,
        depth_or_array_layers: 1,
    };
    let hal_desc = wgpu::hal::TextureDescriptor {
        label: None,
        size: size3,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUses::RESOURCE | wgpu::TextureUses::COPY_SRC,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: vec![],
    };
    let hal_tex = unsafe {
        let dev = gpu.device.as_hal::<Vulkan>().context("not vulkan")?;
        dev.texture_from_raw(
            image,
            &hal_desc,
            None,
            wgpu::hal::vulkan::TextureMemory::Dedicated(memory),
        )
    };
    Ok(unsafe {
        gpu.device.create_texture_from_hal::<Vulkan>(
            hal_tex,
            &wgpu::TextureDescriptor {
                label: None,
                size: size3,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            },
            wgpu::TextureUses::UNINITIALIZED,
        )
    })
}

/// Mean alpha and mean of the first colour byte over the whole texture, read back.
fn readback(gpu: &Gpu, tex: &wgpu::Texture, dump: Option<&str>) -> Result<(f64, f64)> {
    let (w, h) = (tex.width(), tex.height());
    let row = (w * 4).div_ceil(256) * 256;
    let buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (row * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = gpu.device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        tex.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(h),
            },
        },
        tex.size(),
    );
    let idx = gpu.queue.submit([enc.finish()]);
    buf.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    gpu.device.poll(wgpu::PollType::Wait {
        submission_index: Some(idx),
        timeout: Some(Duration::from_secs(5)),
    })?;
    let d = buf.slice(..).get_mapped_range()?;
    if let Some(path) = dump {
        // PAM, RGBA, for a look by eye (ffmpeg converts it).
        let mut out =
            format!("P7\nWIDTH {w}\nHEIGHT {h}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n")
                .into_bytes();
        for y in 0..h {
            for x in 0..w {
                let p = (y * row + x * 4) as usize;
                out.extend_from_slice(&[d[p + 2], d[p + 1], d[p], d[p + 3]]);
            }
        }
        std::fs::write(path, out)?;
    }
    let (mut a, mut c) = (0u64, 0u64);
    for y in 0..h {
        for x in 0..w {
            let p = (y * row + x * 4) as usize;
            c += d[p] as u64;
            a += d[p + 3] as u64;
        }
    }
    let n = (w * h) as f64;
    Ok((a as f64 / n, c as f64 / n))
}

const DRM_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

// ---- GBM: the real layout behind an implicit-modifier DMA-BUF -------------------------------

mod gbm {
    use std::ffi::c_void;
    #[repr(C)]
    pub struct ImportFd {
        pub fd: i32,
        pub width: u32,
        pub height: u32,
        pub stride: u32,
        pub format: u32,
    }
    pub const IMPORT_FD: u32 = 0x5503;
    pub const ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
    #[link(name = "gbm")]
    unsafe extern "C" {
        pub fn gbm_create_device(fd: i32) -> *mut c_void;
        pub fn gbm_bo_import(
            dev: *mut c_void,
            ty: u32,
            buf: *mut c_void,
            usage: u32,
        ) -> *mut c_void;
        pub fn gbm_bo_get_modifier(bo: *mut c_void) -> u64;
        pub fn gbm_bo_get_plane_count(bo: *mut c_void) -> i32;
        pub fn gbm_bo_get_stride_for_plane(bo: *mut c_void, plane: i32) -> u32;
        pub fn gbm_bo_get_offset(bo: *mut c_void, plane: usize) -> u32;
        pub fn gbm_bo_destroy(bo: *mut c_void);
    }
}

/// What GBM reports for an imported fd: modifier and (offset, stride) per plane.
fn gbm_layout(fd: i32, w: u32, h: u32, stride: u32) -> Option<(u64, Vec<(u32, u32)>)> {
    use std::sync::OnceLock;
    static DEV: OnceLock<usize> = OnceLock::new();
    let dev = *DEV.get_or_init(|| unsafe {
        let f = libc::open(
            c"/dev/dri/renderD128".as_ptr(),
            libc::O_RDWR | libc::O_CLOEXEC,
        );
        gbm::gbm_create_device(f) as usize
    }) as *mut std::ffi::c_void;
    if dev.is_null() {
        return None;
    }
    let mut d = gbm::ImportFd {
        fd,
        width: w,
        height: h,
        stride,
        format: gbm::ARGB8888,
    };
    unsafe {
        let bo = gbm::gbm_bo_import(
            dev,
            gbm::IMPORT_FD,
            (&mut d as *mut gbm::ImportFd).cast(),
            0,
        );
        if bo.is_null() {
            return None;
        }
        let m = gbm::gbm_bo_get_modifier(bo);
        let n = gbm::gbm_bo_get_plane_count(bo);
        let planes = (0..n)
            .map(|i| {
                (
                    gbm::gbm_bo_get_offset(bo, i as usize),
                    gbm::gbm_bo_get_stride_for_plane(bo, i),
                )
            })
            .collect();
        gbm::gbm_bo_destroy(bo);
        Some((m, planes))
    }
}

// ---- Per-page sink ---------------------------------------------------------------------------

#[derive(Default)]
struct Counters {
    paints: u64,
    accel: u64,
    cpu: u64,
    wait_us: f64,
    imports: u64,
    first: Option<String>,
}

struct Sink {
    gpu: Rc<Gpu>,
    tex: wgpu::Texture,
    imports: HashMap<u64, wgpu::Texture>,
    c: Counters,
}

type SinkRef = Rc<RefCell<Sink>>;

fn inode(fd: BorrowedFd) -> u64 {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::fstat(fd.as_raw_fd(), &mut st) };
    st.st_ino
}

impl Sink {
    fn cpu_paint(&mut self, pixels: &[u8], w: u32, h: u32) {
        self.c.paints += 1;
        self.c.cpu += 1;
        if w != self.tex.width() || h != self.tex.height() {
            return;
        }
        self.gpu.queue.write_texture(
            self.tex.as_image_copy(),
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            self.tex.size(),
        );
        self.gpu.queue.submit([]);
    }

    fn accel_paint(&mut self, info: &AcceleratedPaintInfo) -> Result<()> {
        self.c.paints += 1;
        self.c.accel += 1;
        let format = match info.format {
            ColorType::RGBA_8888 => wgpu::TextureFormat::Rgba8Unorm,
            _ => wgpu::TextureFormat::Bgra8Unorm,
        };
        let p = &info.planes[0];
        let (w, h) = (
            info.extra.coded_size.width as u32,
            info.extra.coded_size.height as u32,
        );
        if self.c.first.is_none() {
            self.c.first = Some(format!(
                "planes={} modifier={:#x} format={:?} coded={}x{} stride={} offset={} size={} gbm={:?}",
                info.plane_count,
                info.modifier,
                info.format,
                w,
                h,
                p.stride,
                p.offset,
                p.size,
                gbm_layout(p.fd, w, h, p.stride).map(|(m, pl)| (format!("{m:#x}"), pl))
            ));
        }
        let fd = unsafe { BorrowedFd::borrow_raw(p.fd) };
        let mut pfd = libc::pollfd {
            fd: p.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut pfd, 1, 100) };
        let key = inode(fd);
        if !self.imports.contains_key(&key) {
            let t =
                if info.modifier == DRM_MOD_INVALID && std::env::var_os("R1_AS_LINEAR").is_none() {
                    import_implicit(&self.gpu, fd, (w, h), format)?
                } else {
                    import(
                        &self.gpu,
                        fd,
                        (w, h),
                        format,
                        p.stride as u64,
                        p.offset,
                        if info.modifier == DRM_MOD_INVALID {
                            0
                        } else {
                            info.modifier
                        },
                    )?
                };
            self.imports.insert(key, t);
            self.c.imports += 1;
        }
        let src = &self.imports[&key];
        let cw = w.min(self.tex.width());
        let ch = h.min(self.tex.height());
        let mut enc = self.gpu.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_texture(
            src.as_image_copy(),
            self.tex.as_image_copy(),
            wgpu::Extent3d {
                width: cw,
                height: ch,
                depth_or_array_layers: 1,
            },
        );
        let idx = self.gpu.queue.submit([enc.finish()]);
        // CEF hands the buffer back to Chromium when we return, so the copy must be done.
        let t = Instant::now();
        self.gpu.device.poll(wgpu::PollType::Wait {
            submission_index: Some(idx),
            timeout: Some(Duration::from_secs(1)),
        })?;
        self.c.wait_us += t.elapsed().as_secs_f64() * 1e6;
        Ok(())
    }
}

// ---- CEF glue ----------------------------------------------------------------------------------

static CONTEXT_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[derive(Clone)]
struct R1App {
    paint: Paint,
    ozone: String,
    switches: Vec<(String, Option<String>)>,
}

#[derive(Clone)]
struct R1BrowserProcess;

wrap_browser_process_handler! {
    struct BrowserProcessHandlerBuilder {
        handler: R1BrowserProcess,
    }

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            CONTEXT_READY.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

wrap_app! {
    struct AppBuilder {
        app: R1App,
    }

    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&CefStringUtf16>,
            command_line: Option<&mut CommandLine>,
        ) {
            let Some(cl) = command_line else { return };
            for s in ["no-startup-window", "noerrdialogs", "hide-crash-restore-bubble", "disable-extensions",
                "disable-background-networking", "disable-component-update", "disable-sync",
                "disable-domain-reliability", "no-pings", "disable-client-side-phishing-detection"] {
                cl.append_switch(Some(&s.into()));
            }
            cl.append_switch_with_value(Some(&"autoplay-policy".into()), Some(&"no-user-gesture-required".into()));
            cl.append_switch_with_value(Some(&"ozone-platform".into()), Some(&self.app.ozone.as_str().into()));
            if self.app.paint == Paint::Cpu {
                for s in ["disable-gpu", "disable-gpu-compositing"] {
                    cl.append_switch(Some(&s.into()));
                }
            }
            for (k, v) in &self.app.switches {
                match v {
                    Some(v) => cl.append_switch_with_value(Some(&k.as_str().into()), Some(&v.as_str().into())),
                    None => cl.append_switch(Some(&k.as_str().into())),
                }
            }
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(BrowserProcessHandlerBuilder::new(R1BrowserProcess))
        }
    }
}

#[derive(Clone)]
struct ViewPainter {
    width: u32,
    height: u32,
    sink: SinkRef,
}

wrap_render_handler! {
    struct RenderHandlerBuilder {
        painter: ViewPainter,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                rect.width = self.painter.width as _;
                rect.height = self.painter.height as _;
            }
        }

        fn screen_info(&self, _browser: Option<&mut Browser>, info: Option<&mut ScreenInfo>) -> ::std::os::raw::c_int {
            match info {
                Some(info) => {
                    info.device_scale_factor = 1.0;
                    1
                }
                None => 0,
            }
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            if type_ != PaintElementType::default() || buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            let (w, h) = (width as u32, height as u32);
            // SAFETY: CEF guarantees w × h × 4 bytes of BGRA for the duration of this call.
            let px = unsafe { std::slice::from_raw_parts(buffer, w as usize * h as usize * 4) };
            self.painter.sink.borrow_mut().cpu_paint(px, w, h);
        }

        fn on_accelerated_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            if type_ != PaintElementType::default() {
                return;
            }
            if let Some(info) = info
                && let Err(e) = self.painter.sink.borrow_mut().accel_paint(info)
            {
                eprintln!("r1: accelerated paint: {e:#}");
            }
        }
    }
}

wrap_client! {
    struct ClientBuilder {
        render_handler: RenderHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(self.render_handler.clone())
        }
    }
}

struct View {
    browser: Browser,
    sink: SinkRef,
    interval: Duration,
    last_invalidate: Instant,
    size: (u32, u32),
}

fn open_view(gpu: &Rc<Gpu>, page: &Page, paint: Paint) -> Result<View> {
    let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: page.width,
            height: page.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let sink = Rc::new(RefCell::new(Sink {
        gpu: gpu.clone(),
        tex,
        imports: HashMap::new(),
        c: Counters::default(),
    }));
    let window_info = WindowInfo {
        windowless_rendering_enabled: true as _,
        shared_texture_enabled: (paint == Paint::Gpu) as _,
        runtime_style: RuntimeStyle::ALLOY,
        ..Default::default()
    };
    let settings = BrowserSettings {
        windowless_frame_rate: page.fps.clamp(1, 60) as _,
        background_color: 0,
        ..Default::default()
    };
    let mut context =
        request_context_create_context(Some(&RequestContextSettings::default()), None);
    let browser = browser_host_create_browser_sync(
        Some(&window_info),
        Some(&mut ClientBuilder::new(RenderHandlerBuilder::new(
            ViewPainter {
                width: page.width,
                height: page.height,
                sink: sink.clone(),
            },
        ))),
        Some(&"about:blank".into()),
        Some(&settings),
        None,
        context.as_mut(),
    )
    .context("CEF refused to create the browser")?;
    if let Some(frame) = browser.main_frame() {
        frame.load_url(Some(&page.url.as_str().into()));
    }
    if let Some(host) = browser.host() {
        host.was_hidden(0);
        host.was_resized();
    }
    Ok(View {
        browser,
        sink,
        interval: Duration::from_secs_f64(1.0 / page.fps.clamp(1, 60) as f64),
        last_invalidate: Instant::now(),
        size: (page.width, page.height),
    })
}

// ---- Measurement -------------------------------------------------------------------------------

/// CPU seconds of `root` and all its descendants that are alive now.
fn tree_cpu(root: u32) -> (f64, usize) {
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let mut procs: Vec<(u32, u32, f64)> = Vec::new();
    if let Ok(d) = std::fs::read_dir("/proc") {
        for e in d.flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(s) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let rest = s.rsplit(')').next().unwrap_or("");
            let f: Vec<&str> = rest.split_whitespace().collect();
            let ppid: u32 = f.get(1).and_then(|v| v.parse().ok()).unwrap_or(0);
            let u: f64 = f.get(11).and_then(|v| v.parse().ok()).unwrap_or(0.0);
            let k: f64 = f.get(12).and_then(|v| v.parse().ok()).unwrap_or(0.0);
            procs.push((pid, ppid, (u + k) / tick));
        }
    }
    let mut set = vec![root];
    let mut changed = true;
    while changed {
        changed = false;
        for &(pid, ppid, _) in &procs {
            if set.contains(&ppid) && !set.contains(&pid) {
                set.push(pid);
                changed = true;
            }
        }
    }
    let total = procs
        .iter()
        .filter(|p| set.contains(&p.0))
        .map(|p| p.2)
        .sum();
    (total, set.len())
}

fn sysfs(name: &str) -> u64 {
    for card in ["card1", "card0"] {
        if let Ok(s) = std::fs::read_to_string(format!("/sys/class/drm/{card}/device/{name}")) {
            return s.trim().parse().unwrap_or(0);
        }
    }
    0
}

fn run(o: Opts, args: &Args, app: &mut App) -> Result<()> {
    let mut pages = pages(&o.config)?;
    if let Some(n) = o.only {
        pages.truncate(n);
    }
    println!(
        "pages={} paint={:?} ozone={} sizes={:?}",
        pages.len(),
        o.paint,
        o.ozone,
        pages
            .iter()
            .map(|p| (p.width, p.height))
            .collect::<Vec<_>>()
    );
    let vram0 = sysfs("mem_info_vram_used");
    let gpu = Rc::new(gpu()?);

    let cache = std::env::temp_dir().join(format!("r1-cef-{}", std::process::id()));
    let settings = Settings {
        windowless_rendering_enabled: true as _,
        external_message_pump: true as _,
        no_sandbox: true as _,
        root_cache_path: cache.to_string_lossy().as_ref().into(),
        log_severity: LogSeverity::WARNING,
        ..Default::default()
    };
    if initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(app),
        std::ptr::null_mut(),
    ) != 1
    {
        bail!("CEF failed to initialise");
    }
    while !CONTEXT_READY.load(std::sync::atomic::Ordering::Acquire) {
        do_message_loop_work();
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut views: Vec<View> = pages
        .iter()
        .map(|p| open_view(&gpu, p, o.paint))
        .collect::<Result<_>>()?;

    let me = std::process::id();
    let t0 = Instant::now();
    let warmup = Duration::from_secs(15);
    let mut m0: Option<(Instant, f64, Vec<u64>)> = None;
    let mut busy = Vec::new();
    let mut last_print = Instant::now();
    while t0.elapsed() < Duration::from_secs(o.seconds) {
        do_message_loop_work();
        let now = Instant::now();
        if !o.no_invalidate {
            for v in &mut views {
                if now.duration_since(v.last_invalidate) >= v.interval {
                    if let Some(host) = v.browser.host() {
                        host.invalidate(PaintElementType::default());
                    }
                    v.last_invalidate = now;
                }
            }
        }
        if m0.is_none() && t0.elapsed() > warmup {
            m0 = Some((
                Instant::now(),
                tree_cpu(me).0,
                views.iter().map(|v| v.sink.borrow().c.paints).collect(),
            ));
        }
        if m0.is_some() && now.duration_since(last_print) >= Duration::from_secs(1) {
            busy.push(sysfs("gpu_busy_percent"));
            last_print = now;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let (m_t, m_cpu, m_paints) = m0.context("run shorter than warm-up")?;
    let secs = m_t.elapsed().as_secs_f64();
    let (cpu_end, nproc) = tree_cpu(me);
    let vram = sysfs("mem_info_vram_used");
    let mut total_rate = 0.0;
    for (i, v) in views.iter().enumerate() {
        let s = v.sink.borrow();
        let rate = (s.c.paints - m_paints[i]) as f64 / secs;
        total_rate += rate;
        let dump = std::env::var("R1_DUMP")
            .ok()
            .map(|d| format!("{d}/{:?}-{i}.pam", o.paint).to_lowercase());
        let (a, c) = readback(&gpu, &s.tex, dump.as_deref()).unwrap_or((-1.0, -1.0));
        println!(
            "view {i} {}x{}: {rate:.1} paints/s accel={} cpu={} imports={} wait_us_avg={:.0} alpha_mean={a:.0} c0_mean={c:.0} {}",
            v.size.0,
            v.size.1,
            s.c.accel,
            s.c.cpu,
            s.c.imports,
            s.c.wait_us / s.c.accel.max(1) as f64,
            s.c.first.clone().unwrap_or_default()
        );
    }
    let busy_avg = busy.iter().sum::<u64>() as f64 / busy.len().max(1) as f64;
    println!(
        "RESULT paint={:?} ozone={} pages={} paints_per_s={total_rate:.1} cpu_tree={:.0}% procs={nproc} gpu_busy_avg={busy_avg:.0}% vram_delta_mib={}",
        o.paint,
        o.ozone,
        views.len(),
        (cpu_end - m_cpu) / secs * 100.0,
        (vram as i64 - vram0 as i64) / (1 << 20)
    );
    for v in views.drain(..) {
        if let Some(h) = v.browser.host() {
            h.close_browser(1);
        }
    }
    for _ in 0..100 {
        do_message_loop_work();
        std::thread::sleep(Duration::from_millis(10));
    }
    shutdown();
    let _ = std::fs::remove_dir_all(&cache);
    Ok(())
}

fn main() -> ExitCode {
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let Some(cmd) = args.as_cmd_line() else {
        return ExitCode::FAILURE;
    };
    let is_browser_process = cmd.has_switch(Some(&CefString::from("type"))) != 1;
    let o = if is_browser_process {
        match opts() {
            Ok(o) => Some(o),
            Err(e) => {
                eprintln!("r1: {e:#}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    let mut app = AppBuilder::new(R1App {
        paint: o.as_ref().map(|o| o.paint).unwrap_or(Paint::Cpu),
        ozone: o
            .as_ref()
            .map(|o| o.ozone.clone())
            .unwrap_or_else(|| "headless".into()),
        switches: o.as_ref().map(|o| o.switches.clone()).unwrap_or_default(),
    });
    let code = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if !is_browser_process {
        return ExitCode::from(code.clamp(0, 255) as u8);
    }
    match run(o.unwrap(), &args, &mut app) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("r1: {e:#}");
            ExitCode::FAILURE
        }
    }
}
