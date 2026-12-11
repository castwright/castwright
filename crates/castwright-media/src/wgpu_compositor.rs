// SPDX-License-Identifier: AGPL-3.0-or-later
//! The program compositor on wgpu (`compositor = "wgpu"`): every layer of the program in one
//! render pass ([`castwright_compositor`]), in place of one GStreamer mixer pad per layer.
//!
//! A render thread runs at the canvas rate. Each tick it takes the scene state from
//! [`ProgramControl`], uploads the sources whose frames changed (once per source, however many
//! layers show it), draws the layers that are visible, converts the canvas to NV12 at the
//! canvas size and at each encoder size, and pushes those frames into a small output pipeline
//! publishes those frames to the encoders through [`ProgramFeeds`]. Nothing about a layer is
//! baked into a pipeline, so any of it can change on any frame.
//!
//! With VA the NV12 frames are rendered into VA-allocated memory and encoded where they lie;
//! without it they're read back to system memory. A small output pipeline keeps stills and the
//! preview from a canvas-size frame a few times a second.

// Without VA (every OS but Linux) output rings are readback only and nothing is imported, so
// the VA-only parts sit unused there.
#![cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, unused_mut, irrefutable_let_patterns)
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use castwright_compositor::{
    ChromaKey, Color, Compositor, Draw, FrameCopier, Gpu, Lut, Nv12Target, Pixels, Rect,
    SourceTexture, YuvMatrix,
};
use castwright_core::frame_shm::FrameReader;
use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;

use crate::compositor::{
    Canvas, ColorAdjust, FallbackFade, FallbackShow, LayerFallback, Placement, ProgramControl,
    SceneLayers,
};
use crate::frames::{FrameRegistry, FrameSource, Mailbox, ProgramFeed, ProgramFeeds};
use crate::pipeline::PipelineUnit;

pub struct WgpuCompositorUnit {
    canvas: Canvas,
    control: Arc<ProgramControl>,
    frames: Arc<FrameRegistry>,
    preview: Option<PathBuf>,
    program: Mailbox,
    encode_sizes: Vec<(u32, u32)>,
    /// Where encoders take the program from: one feed per encode size.
    feeds: Arc<ProgramFeeds>,
    out: Option<PipelineUnit>,
    render: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
    /// Why the render thread stopped, if it did.
    failed: Arc<Mutex<Option<String>>>,
    /// Frames rendered, and the frame rate measured from them.
    rendered: Arc<AtomicU64>,
    window: Option<(Instant, u64)>,
    measured: Option<f32>,
    /// Time spent rendering, summed, and how far the loop has fallen behind the canvas's
    /// frame grid, summed (each frame period of it is a frame never rendered). Nanoseconds.
    render_ns: Arc<AtomicU64>,
    behind_ns: Arc<AtomicU64>,
    /// (rendered, render_ns) at the start of the render-time window, and its last average.
    render_window: Option<(u64, u64)>,
    render_ms: Option<f32>,
    /// Local clients' program in shared memory (castwright/castwright#201).
    shm: Option<Arc<castwright_core::program_shm::ProgramShm>>,
    /// Whether the program may go out in VA output frames (DMA-BUFs). Off unless the encoders
    /// can take them: see [`crate::compositor_va`].
    va_output: bool,
}

/// The adapter the compositor would render on: its name, and whether it's a software
/// renderer. An error means there's no adapter, so no wgpu compositor.
pub fn probe() -> Result<(String, bool), String> {
    castwright_compositor::probe().map_err(|e| e.to_string())
}

impl WgpuCompositorUnit {
    /// A compositor holding every scene, with `start` on program, publishing the program to
    /// encoders through `feeds`.
    pub fn with_scenes(
        canvas: Canvas,
        scenes: &[SceneLayers],
        start: &str,
        frames: Arc<FrameRegistry>,
        feeds: Arc<ProgramFeeds>,
    ) -> Result<Self, String> {
        let plan = crate::compositor::PadPlan::new(scenes);
        let start = plan
            .scene_index(start)
            .ok_or_else(|| format!("no scene `{start}`"))?;
        if canvas.width % 2 == 1 || canvas.height % 2 == 1 {
            return Err(format!(
                "the canvas must have even sides for NV12, not {}×{}",
                canvas.width, canvas.height
            ));
        }
        Ok(Self {
            canvas,
            control: Arc::new(ProgramControl::new(plan, start)),
            frames,
            preview: None,
            program: Mailbox::default(),
            encode_sizes: Vec::new(),
            out: None,
            render: None,
            failed: Arc::default(),
            feeds,
            rendered: Arc::default(),
            window: None,
            measured: None,
            render_ns: Arc::default(),
            behind_ns: Arc::default(),
            render_window: None,
            render_ms: None,
            shm: None,
            va_output: false,
        })
    }

    /// Scene switching, shared with the API. The same handle survives restarts.
    pub fn control(&self) -> Arc<ProgramControl> {
        self.control.clone()
    }

    /// Write a PNG of the program to `path` once a second.
    pub fn preview_png(mut self, path: impl Into<PathBuf>) -> Self {
        self.preview = Some(path.into());
        self
    }

    /// Also put out the program at each of these sizes, scaled on the GPU.
    pub fn encode_sizes(mut self, sizes: impl IntoIterator<Item = (u32, u32)>) -> Self {
        let (w, h) = (self.canvas.width, self.canvas.height);
        for s in sizes {
            if s != (w, h) && s.0 > 0 && s.1 > 0 && !self.encode_sizes.contains(&s) {
                self.encode_sizes.push(s);
            }
        }
        self
    }

    /// Write the program into shared memory for local clients that lease it, scaled on the
    /// GPU to the size they asked for.
    pub fn program_shm(mut self, shm: Arc<castwright_core::program_shm::ProgramShm>) -> Self {
        self.shm = Some(shm);
        self
    }

    /// Render the program into VA output frames the encoders read in place, when the GPU can
    /// import them. Only for VA encoders: anything else gets the program read back to system
    /// memory (castwright/castwright#294). Off by default; pass [`crate::compositor_va`].
    pub fn va_output(mut self, on: bool) -> Self {
        self.va_output = on;
        self
    }

    /// The program's latest frame, for screenshots, a few times a second.
    pub fn program(&self) -> Mailbox {
        self.program.clone()
    }

    /// The stills pipeline: one canvas-size `appsrc` into the mailbox and the preview. The
    /// encoders read the feeds, not this.
    pub fn description(&self) -> String {
        let Canvas { width, height, fps } = self.canvas;
        let mut d = format!(
            "appsrc name=out0 is-live=true format=time do-timestamp=true max-buffers=2 max-bytes=0 \
             leaky-type=downstream block=false \
             caps=video/x-raw,format=NV12,width={width},height={height},framerate={fps}/1,colorimetry=bt709 \
             ! identity name=cw-tap silent=true ! tee name=program \
             program. ! queue max-size-buffers=2 leaky=downstream ! appsink name=cw-out max-buffers=1 drop=true sync=false "
        );
        if let Some(png) = &self.preview {
            d += &preview_branch(png);
        }
        d
    }
}

fn preview_branch(png: &std::path::Path) -> String {
    format!(
        "program. ! queue max-size-buffers=1 leaky=downstream ! videorate drop-only=true ! video/x-raw,framerate=1/1 \
         ! videoconvert ! video/x-raw,format=RGBA ! pngenc ! multifilesink location=\"{}\" ",
        png.display()
    )
}

/// Where a layer lands for a `width`×`height` source frame, after its crop and rotation.
pub(crate) fn layer_rect(p: &Placement, width: u32, height: u32) -> Option<Rect> {
    let rect = |x: i32, y: i32, w: i32, h: i32| Rect {
        x: x as f32,
        y: y as f32,
        width: w as f32,
        height: h as f32,
    };
    if let Some((x, y, w, h)) = p.fitted(width, height) {
        return Some(rect(x, y, w, h));
    }
    if p.width > 0 && p.height > 0 {
        return Some(rect(p.x, p.y, p.width, p.height));
    }
    // The source's own size, after the crop, turned with the layer.
    let [cl, ct, cr, cb] = p.crop;
    let (w, h) = (
        width.saturating_sub(cl + cr) as i32,
        height.saturating_sub(ct + cb) as i32,
    );
    let (w, h) = if p.rotation % 180 == 90 {
        (h, w)
    } else {
        (w, h)
    };
    (w > 0 && h > 0).then(|| rect(p.x, p.y, w, h))
}

/// Where a layer's fallback lands. A boxed layer's box takes it (fitted to a `contain` layer
/// keeping its aspect ratio). Without a box, it takes the place of the source's last frame,
/// or failing that sits at its own size. A colour (`own` of `None`) has no size of its own.
pub(crate) fn fallback_rect(
    p: &Placement,
    primary: Option<Rect>,
    own: Option<(u32, u32)>,
) -> Option<Rect> {
    // A slate isn't the camera's picture: none of the camera's crop or rotation.
    let plain = Placement {
        crop: [0; 4],
        rotation: 0,
        ..p.clone()
    };
    if p.width > 0 && p.height > 0 {
        return match own {
            Some((w, h)) => layer_rect(&plain, w, h),
            None => Some(Rect {
                x: p.x as f32,
                y: p.y as f32,
                width: p.width as f32,
                height: p.height as f32,
            }),
        };
    }
    primary.or_else(|| own.and_then(|(w, h)| layer_rect(&plain, w, h)))
}

/// The first thing in a fallback's chain that can be shown now: a slate that decoded, a
/// colour, or a source that isn't offline itself.
pub(crate) fn pick_fallback<'a>(
    f: &'a LayerFallback,
    offline: &std::collections::BTreeSet<String>,
    slate_ok: impl Fn(&std::path::Path) -> bool,
) -> Option<&'a FallbackShow> {
    f.chain.iter().find(|s| match s {
        FallbackShow::Image(path) => slate_ok(path),
        FallbackShow::Color(_) => true,
        FallbackShow::Source(id) => !offline.contains(id),
    })
}

/// A layer's fallback picture on the GPU, and how far it has faded in.
#[derive(Clone, Copy)]
pub(crate) struct Shown<'a> {
    pub texture: &'a SourceTexture,
    pub level: f64,
    /// A colour: it fills the layer and has no size of its own.
    pub solid: bool,
}

/// What one layer draws: its source, then its fallback over it at the fallback's level. A
/// fully faded-in fallback hides the source (its last frame, frozen) altogether.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layer_draws<'a>(
    p: &Placement,
    alpha: f32,
    primary: Option<&'a SourceTexture>,
    fallback: Option<Shown<'a>>,
    mask: Option<&'a SourceTexture>,
    lut: Option<(&'a Lut, f32)>,
) -> Vec<Draw<'a>> {
    let mut out = Vec::with_capacity(2);
    let primary_rect = primary.and_then(|t| layer_rect(p, t.width(), t.height()));
    let level = fallback.map_or(0.0, |f| f.level.clamp(0.0, 1.0));
    if let (Some(tex), Some(rect)) = (primary, primary_rect)
        && level < 1.0
    {
        out.push(Draw {
            source: tex,
            rect,
            crop: p.crop,
            rotation: p.rotation,
            alpha,
            color: color(p.color),
            mask,
            sharpen: p.effects.sharpen,
            key: p.effects.key.map(|k| ChromaKey {
                color: k.color,
                similarity: k.similarity,
                smoothness: k.smoothness,
                spill: k.spill,
            }),
            lut,
        });
    }
    if let Some(f) = fallback
        && level > 0.0
    {
        let own = (!f.solid).then(|| (f.texture.width(), f.texture.height()));
        if let Some(rect) = fallback_rect(p, primary_rect, own) {
            out.push(Draw {
                alpha: alpha * level as f32,
                mask,
                ..Draw::new(f.texture, rect)
            });
        }
    }
    out
}

fn color(c: Option<ColorAdjust>) -> Color {
    c.map_or(Color::NEUTRAL, |c| Color {
        multiply: c.multiply,
        brightness: c.brightness,
        contrast: c.contrast,
        saturation: c.saturation,
    })
}

/// The YCbCr matrix a source's caps declare.
fn matrix(info: &gst_video::VideoInfo) -> YuvMatrix {
    let c = info.colorimetry();
    let full = c.range() == gst_video::VideoColorRange::Range0_255;
    match (c.matrix(), full) {
        (gst_video::VideoColorMatrix::Bt601, true) => YuvMatrix::Bt601Full,
        (gst_video::VideoColorMatrix::Bt601, false) => YuvMatrix::Bt601Limited,
        (_, true) => YuvMatrix::Bt709Full,
        _ => YuvMatrix::Bt709Limited,
    }
}

/// One source's frame on the GPU, and how to tell a new frame from the one it holds.
#[derive(Default)]
struct Slot {
    /// The uploaded frame, for sources in system memory.
    texture: Option<SourceTexture>,
    /// Decoder buffers imported as DMA-BUFs, by (inode, width, height). Decoders recycle a
    /// small pool, so each buffer is imported once.
    imported: std::collections::HashMap<(u64, u32, u32), SourceTexture>,
    /// The imported buffer holding the current frame, if the source hands over DMA-BUFs.
    current: Option<(u64, u32, u32)>,
    /// The mailbox buffer last taken. Held until the next frame replaces it, so the decoder
    /// can't write into an imported buffer while it's being drawn (the render waits for the
    /// GPU each frame, so by the next update the GPU is done with it).
    last_buffer: Option<gst::Buffer>,
    shm: Option<FrameReader>,
    shm_seq: u64,
    /// A GPU-painted browser view's latest frame (castwright/castwright#431), the number it
    /// came with, and whether it's the current frame (rather than one from shared memory).
    gpu: Option<Arc<SourceTexture>>,
    gpu_seq: u64,
    on_gpu: bool,
}

/// Imported buffers kept per source before the cache is dropped and rebuilt (a decoder that
/// restarted has a new pool).
const MAX_IMPORTED: usize = 16;

impl Slot {
    /// The source's current frame on the GPU.
    fn texture(&self) -> Option<&SourceTexture> {
        if self.on_gpu {
            return self.gpu.as_deref();
        }
        match self.current {
            Some(key) => self.imported.get(&key),
            None => self.texture.as_ref(),
        }
    }

    /// Import a linear NV12 DMA-BUF frame (once per decoder buffer) and make it current.
    #[cfg(target_os = "linux")]
    fn import(
        &mut self,
        comp: &Compositor,
        buf: &gst::Buffer,
        caps: &gst::CapsRef,
    ) -> Result<(), String> {
        use castwright_compositor::dmabuf::{self, Plane};
        use gstreamer_allocators as gst_alloc;
        let drm = gst_video::VideoInfoDmaDrm::from_caps(caps).map_err(|e| e.to_string())?;
        let nv12 = u32::from_le_bytes(*b"NV12");
        if drm.fourcc() != nv12 || drm.modifier() != dmabuf::MOD_LINEAR {
            return Err(format!(
                "DMA-BUF frames in fourcc {:#x} modifier {:#x}; the compositor imports linear NV12",
                drm.fourcc(),
                drm.modifier()
            ));
        }
        let meta = buf
            .meta::<gst_video::VideoMeta>()
            .ok_or("DMA-BUF frame without VideoMeta")?;
        if buf.n_memory() != 1 {
            return Err(format!("DMA-BUF frame in {} memories", buf.n_memory()));
        }
        let mem = buf.peek_memory(0);
        let fd = mem
            .downcast_memory_ref::<gst_alloc::DmaBufMemory>()
            .ok_or("frame caps say DMA-BUF but its memory isn't")?
            .fd();
        // SAFETY: the buffer (held in `buf` for this call) owns the fd and keeps it open.
        #[allow(unsafe_code)]
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        let (w, h) = (meta.width(), meta.height());
        if !dmabuf::wait_written(fd, Duration::from_millis(100)) {
            return Err("the decoder's write fence didn't signal within 100 ms".into());
        }
        let key = (dmabuf::inode(fd).map_err(|e| e.to_string())?, w, h);
        if !self.imported.contains_key(&key) {
            if self.imported.len() >= MAX_IMPORTED {
                self.imported.clear();
            }
            let (off, st) = (meta.offset(), meta.stride());
            let plane = |i: usize| Plane {
                offset: off.get(i).copied().unwrap_or(0) as u64,
                stride: st.get(i).copied().unwrap_or(0).max(0) as u64,
            };
            use castwright_compositor::{GpuImport, SharedFrame};
            let frame = SharedFrame::DmaBuf {
                fd,
                planes: [plane(0), plane(1)],
            };
            let tex = comp
                .import_nv12(frame, w, h, matrix(&drm))
                .map_err(|e| e.to_string())?;
            self.imported.insert(key, tex);
        }
        self.current = Some(key);
        Ok(())
    }

    /// Upload the source's latest frame if it changed. Errors are logged once per kind by the
    /// caller; a source with a bad frame just keeps its last good one.
    fn update(
        &mut self,
        comp: &Compositor,
        src: FrameSource,
        copier: &Arc<FrameCopier>,
    ) -> Result<(), String> {
        #[cfg(not(unix))]
        let _ = copier;
        match src {
            FrameSource::Mailbox(mb) => {
                let Some(sample) = mb.lock().unwrap().clone() else {
                    return Ok(());
                };
                let (Some(buf), Some(caps)) = (sample.buffer_owned(), sample.caps_owned()) else {
                    return Ok(());
                };
                if self
                    .last_buffer
                    .as_ref()
                    .is_some_and(|b| b.as_ptr() == buf.as_ptr())
                {
                    return Ok(());
                }
                #[cfg(target_os = "linux")]
                if caps
                    .features(0)
                    .is_some_and(|f| f.contains("memory:DMABuf"))
                {
                    self.import(comp, &buf, &caps)?;
                    self.last_buffer = Some(buf);
                    return Ok(());
                }
                upload_system(comp, &mut self.texture, &buf, &caps)?;
                self.current = None;
                self.last_buffer = Some(buf);
            }
            FrameSource::Shm(path) => {
                self.update_shm(comp, &path)?;
            }
            // Whichever frame is newer: one copied on the GPU, or one through the frame file
            // (the helper fell back to the CPU, or CEF painted on it).
            #[cfg(unix)]
            FrameSource::BrowserGpu { shm, feed } => {
                if let Some((tex, seq)) = feed.latest_on(copier)
                    && seq != self.gpu_seq
                {
                    self.gpu = Some(tex);
                    self.gpu_seq = seq;
                    self.on_gpu = true;
                }
                if self.update_shm(comp, &shm)? {
                    self.on_gpu = false;
                }
            }
        }
        Ok(())
    }

    /// Upload a frame file's latest frame if it changed; whether it did.
    fn update_shm(&mut self, comp: &Compositor, path: &std::path::Path) -> Result<bool, String> {
        if self.shm.is_none() {
            self.shm = FrameReader::open(path).ok();
            self.shm_seq = 0;
        }
        let Some(r) = &self.shm else { return Ok(false) };
        let seq = r.seq();
        let mut uploaded = false;
        if seq != self.shm_seq && seq > 0 {
            // Uploaded straight from the shared mapping: no copy into the engine first
            // (8 MB a frame for a 1080p page, #403's follow-up). A frame the helper
            // lapped mid-upload is uploaded again next time.
            let (width, height) = (r.width, r.height);
            let texture = &mut self.texture;
            match r.with_latest(|data| {
                comp.upload(
                    texture,
                    width,
                    height,
                    Pixels::Bgra {
                        data,
                        stride: width * 4,
                    },
                )
            }) {
                Some((seq, done)) => {
                    done.map_err(|e| e.to_string())?;
                    self.shm_seq = seq;
                    uploaded = true;
                }
                None => self.shm_seq = 0,
            }
            self.current = None;
        }
        if r.heartbeat_age_ms() > 2000 {
            self.shm = None; // the helper is gone or restarting: reopen next time
        }
        Ok(uploaded)
    }
}

/// Upload a frame in system memory (NV12, BGRA or RGBA) into `texture`.
pub(crate) fn upload_system(
    comp: &Compositor,
    texture: &mut Option<SourceTexture>,
    buf: &gst::Buffer,
    caps: &gst::CapsRef,
) -> Result<(), String> {
    let info = gst_video::VideoInfo::from_caps(caps).map_err(|e| e.to_string())?;
    // VideoFrame maps the buffer the way its own layout says (VideoMeta, several
    // memories), so plane data and strides always agree.
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buf.as_ref(), &info)
        .map_err(|_| "couldn't map the frame".to_string())?;
    let plane = |i: u32| frame.plane_data(i).unwrap_or(&[]);
    let stride = |i: usize| frame.plane_stride().get(i).copied().unwrap_or(0).max(0) as u32;
    let pixels = match info.format() {
        gst_video::VideoFormat::Nv12 => Pixels::Nv12 {
            y: plane(0),
            y_stride: stride(0),
            uv: plane(1),
            uv_stride: stride(1),
            matrix: matrix(&info),
        },
        gst_video::VideoFormat::Bgra => Pixels::Bgra {
            data: plane(0),
            stride: stride(0),
        },
        gst_video::VideoFormat::Rgba => Pixels::Rgba {
            data: plane(0),
            stride: stride(0),
        },
        f => return Err(format!("frames in {f:?}, which the compositor can't take")),
    };
    comp.upload(texture, info.width(), info.height(), pixels)
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Decode a mask image to RGBA at the layer's size, once.
fn load_mask(
    path: &std::path::Path,
    width: i32,
    height: i32,
) -> Result<(u32, u32, Vec<u8>), String> {
    decode_image(path, Some((width, height)))
}

/// Decode an image to tightly packed RGBA, scaled to `size` if given.
pub(crate) fn decode_image(
    path: &std::path::Path,
    size: Option<(i32, i32)>,
) -> Result<(u32, u32, Vec<u8>), String> {
    let scale = size.map_or(String::new(), |(w, h)| format!(",width={w},height={h}"));
    let desc = format!(
        "filesrc location=\"{}\" ! decodebin3 ! videoconvert ! videoscale \
         ! video/x-raw,format=RGBA{scale} ! appsink name=sink sync=false",
        path.display()
    );
    let pipeline = gst::parse::launch(&desc)
        .map_err(|e| e.to_string())?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "not a pipeline".to_string())?;
    let sink = pipeline
        .by_name("sink")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        .ok_or("no sink")?;
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|e| e.to_string())?;
    let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(5));
    let _ = pipeline.set_state(gst::State::Null);
    let sample = sample.ok_or("the mask didn't decode")?;
    let info = sample
        .caps()
        .and_then(|c| gst_video::VideoInfo::from_caps(c).ok())
        .ok_or("mask caps")?;
    let buf = sample.buffer().ok_or("mask buffer")?;
    let map = buf.map_readable().map_err(|e| e.to_string())?;
    let (w, h) = (info.width(), info.height());
    let stride = info.stride()[0] as usize;
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for row in map.chunks(stride).take(h as usize) {
        out.extend_from_slice(&row[..(w * 4) as usize]);
    }
    Ok((w, h, out))
}

/// Copy a tightly packed NV12 frame into a buffer laid out the way GStreamer expects by
/// default for these caps (rows rounded up to 4 bytes).
fn nv12_buffer(tight: &[u8], width: u32, height: u32) -> gst::Buffer {
    let stride = (width as usize).next_multiple_of(4);
    let (w, h) = (width as usize, height as usize);
    if stride == w {
        return gst::Buffer::from_mut_slice(tight.to_vec());
    }
    let mut out = vec![0u8; stride * h * 3 / 2];
    for (dst, src) in out.chunks_mut(stride).zip(tight.chunks(w)) {
        dst[..w].copy_from_slice(src);
    }
    gst::Buffer::from_mut_slice(out)
}

struct Render {
    stop: Arc<AtomicBool>,
    failed: Arc<Mutex<Option<String>>>,
    control: Arc<ProgramControl>,
    frames: Arc<FrameRegistry>,
    canvas: Canvas,
    sizes: Vec<(u32, u32)>,
    /// The stills pipeline's canvas-size `appsrc`.
    tap: gst_app::AppSrc,
    feeds: Arc<ProgramFeeds>,
    rendered: Arc<AtomicU64>,
    render_ns: Arc<AtomicU64>,
    behind_ns: Arc<AtomicU64>,
    shm: Option<Arc<castwright_core::program_shm::ProgramShm>>,
    va_output: bool,
}

fn run_render(r: Render) {
    if let Err(e) = render_loop(&r) {
        tracing_warn(&format!("wgpu compositor stopped: {e}"));
        *r.failed.lock().unwrap() = Some(e);
    }
}

fn tracing_warn(msg: &str) {
    eprintln!("castwright-media: {msg}");
}

/// VA output frames per encode size: enough that the encoders can hold a few while the
/// compositor renders the next.
#[cfg(target_os = "linux")]
const VA_RING: usize = 12;

/// How often stills and the preview get a frame.
const TAP_INTERVAL: Duration = Duration::from_millis(200);

/// A VA-allocated output frame the compositor renders into and the encoders read in place.
#[cfg(target_os = "linux")]
struct VaSlot {
    target: Nv12Target,
    memory: gst::Memory,
    offsets: [usize; 2],
    strides: [i32; 2],
    /// Rendered into, waiting for the GPU before it's published.
    busy: bool,
}

/// How the program leaves the GPU at one size.
enum Ring {
    #[cfg(target_os = "linux")]
    Va(Vec<VaSlot>),
    /// Read back to system memory each frame.
    Readback(Box<Nv12Target>),
}

struct Output {
    width: u32,
    height: u32,
    ring: Ring,
    /// Where this size's frames go.
    feed: Arc<ProgramFeed>,
    caps: gst::Caps,
}

/// A frame rendered into VA slots, published once the GPU says it's done.
struct Pending {
    done: Arc<AtomicBool>,
    slots: Vec<(usize, usize)>,
    /// When it was rendered: its timestamp, so the encoders pace it by when it was drawn
    /// rather than when the GPU finished it.
    pts: gst::ClockTime,
    /// The source frames it was drawn from: kept until the GPU has read them, so their
    /// decoders can't reuse them yet.
    _holds: Vec<gst::Buffer>,
}

fn nv12_caps(width: u32, height: u32, fps: u32, dmabuf: bool) -> gst::Caps {
    let mut caps = gst::Caps::builder("video/x-raw")
        .field("format", if dmabuf { "DMA_DRM" } else { "NV12" })
        .field("width", width as i32)
        .field("height", height as i32)
        .field("framerate", gst::Fraction::new(fps as i32, 1))
        .field("colorimetry", "bt709")
        .build();
    if dmabuf {
        let c = caps.make_mut();
        if let Some(s) = c.structure_mut(0) {
            s.set("drm-format", "NV12");
        }
        c.set_features(0, Some(gst::CapsFeatures::new(["memory:DMABuf"])));
    }
    caps
}

/// Whether to try VA output rings: the GPU can import DMA-BUFs and the encoders take them.
/// Otherwise no VA display is even opened.
fn wants_va_rings(gpu_import: bool, va_output: bool) -> bool {
    gpu_import && va_output
}

/// The outputs: the canvas size and each encode size. With VA, VA-allocated rings; otherwise
/// read back.
fn outputs(comp: &Compositor, r: &Render, gpu_import: bool) -> Result<Vec<Output>, String> {
    let fps = r.canvas.fps;
    let sizes: Vec<(u32, u32)> = std::iter::once((r.canvas.width, r.canvas.height))
        .chain(r.sizes.iter().copied())
        .collect();
    #[cfg(target_os = "linux")]
    let display = if wants_va_rings(gpu_import, r.va_output) {
        match crate::va::shared_display() {
            Ok(d) => Some(d),
            Err(e) => {
                tracing_warn(&format!(
                    "no VA output frames ({e}); reading the program back instead"
                ));
                None
            }
        }
    } else {
        None
    };
    #[cfg(not(target_os = "linux"))]
    let _ = wants_va_rings(gpu_import, r.va_output);
    sizes
        .into_iter()
        .map(|(w, h)| {
            let feed = r.feeds.get(w, h);
            #[cfg(target_os = "linux")]
            if let Some(d) = &display {
                match va_ring(comp, d, w, h) {
                    Ok(slots) => {
                        return Ok(Output {
                            width: w,
                            height: h,
                            ring: Ring::Va(slots),
                            feed,
                            caps: nv12_caps(w, h, fps, true),
                        });
                    }
                    Err(e) => tracing_warn(&format!(
                        "no VA output frames at {w}×{h} ({e}); reading them back instead"
                    )),
                }
            }
            Ok(Output {
                width: w,
                height: h,
                ring: Ring::Readback(Box::new(comp.nv12_target(w, h).map_err(|e| e.to_string())?)),
                feed,
                caps: nv12_caps(w, h, fps, false),
            })
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn va_ring(
    comp: &Compositor,
    display: &gst::Object,
    w: u32,
    h: u32,
) -> Result<Vec<VaSlot>, String> {
    use castwright_compositor::dmabuf::Plane;
    use gstreamer_allocators as gst_alloc;
    crate::va::frames(display, w, h, VA_RING)?
        .into_iter()
        .map(|f| {
            let fd = f
                .memory
                .downcast_memory_ref::<gst_alloc::DmaBufMemory>()
                .ok_or("VA frame memory isn't a DMA-BUF")?
                .fd();
            // SAFETY: the memory (held in `f`) owns the fd and keeps it open.
            #[allow(unsafe_code)]
            let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
            let plane = |i: usize| Plane {
                offset: f.offsets[i] as u64,
                stride: f.strides[i].max(0) as u64,
            };
            use castwright_compositor::{GpuImport, SharedFrame};
            let frame = SharedFrame::DmaBuf {
                fd,
                planes: [plane(0), plane(1)],
            };
            let target = comp
                .import_nv12_target(frame, w, h)
                .map_err(|e| e.to_string())?;
            Ok(VaSlot {
                target,
                memory: f.memory,
                offsets: f.offsets,
                strides: f.strides,
                busy: false,
            })
        })
        .collect()
}

/// Whether anything besides the ring still holds a VA frame (an encoder, a queue).
#[cfg(target_os = "linux")]
fn held_elsewhere(m: &gst::Memory) -> bool {
    // SAFETY: reading the refcount of a live mini object we hold a reference to.
    #[allow(unsafe_code)]
    let refs = unsafe { (*m.as_ptr()).mini_object.refcount };
    refs > 1
}

#[cfg(target_os = "linux")]
fn publish_va(o: &Output, slot: &VaSlot, pts: gst::ClockTime) -> Result<(), String> {
    let feed = &o.feed;
    let mut buf = gst::Buffer::new();
    {
        let b = buf.get_mut().expect("fresh buffer");
        b.set_pts(pts);
        b.append_memory(slot.memory.clone());
        gst_video::VideoMeta::add_full(
            b,
            gst_video::VideoFrameFlags::empty(),
            gst_video::VideoFormat::Nv12,
            o.width,
            o.height,
            &slot.offsets,
            &slot.strides,
        )
        .map_err(|e| e.to_string())?;
    }
    feed.publish(gst::Sample::builder().buffer(&buf).caps(&o.caps).build());
    Ok(())
}

/// A mask decoded at a layer's size.
type MaskKey = (PathBuf, i32, i32);

fn mask_key(p: &Placement) -> Option<MaskKey> {
    let path = p.mask.as_ref()?;
    (p.width > 0 && p.height > 0).then(|| (path.clone(), p.width, p.height))
}

/// Decode the masks and LUTs `pads` use that aren't loaded yet. One that fails is
/// remembered as missing, so it's reported once and the layer draws without it.
fn load_extras(
    comp: &Compositor,
    pads: &[Placement],
    masks: &mut BTreeMap<MaskKey, Option<SourceTexture>>,
    luts: &mut BTreeMap<PathBuf, Option<Lut>>,
    slates: &mut BTreeMap<PathBuf, Option<SourceTexture>>,
) {
    for p in pads {
        let images = p
            .fallback
            .iter()
            .flat_map(|f| &f.chain)
            .filter_map(|s| match s {
                FallbackShow::Image(path) => Some(path),
                _ => None,
            });
        for path in images {
            if slates.contains_key(path) {
                continue;
            }
            let tex = decode_image(path, None).and_then(|(w, h, data)| {
                let mut t = None;
                let pixels = Pixels::Rgba {
                    data: &data,
                    stride: w * 4,
                };
                comp.upload(&mut t, w, h, pixels)
                    .map_err(|e| e.to_string())?;
                Ok(t)
            });
            let tex = tex.unwrap_or_else(|e| {
                tracing_warn(&format!(
                    "fallback slate {}: {e}; the next fallback, if any, stands in",
                    path.display()
                ));
                None
            });
            slates.insert(path.clone(), tex);
        }
        if let Some(key) = mask_key(p)
            && !masks.contains_key(&key)
        {
            let tex = match load_mask(&key.0, key.1, key.2) {
                Ok((w, h, data)) => {
                    let mut t = None;
                    let pixels = Pixels::Rgba {
                        data: &data,
                        stride: w * 4,
                    };
                    match comp.upload(&mut t, w, h, pixels) {
                        Ok(()) => t,
                        Err(e) => {
                            tracing_warn(&format!("mask {}: {e}", key.0.display()));
                            None
                        }
                    }
                }
                Err(e) => {
                    tracing_warn(&format!(
                        "mask {}: {e}; layer shown unmasked",
                        key.0.display()
                    ));
                    None
                }
            };
            masks.insert(key, tex);
        }
        if let Some((path, _)) = &p.effects.lut
            && !luts.contains_key(path)
        {
            let lut = match crate::lut::load(path)
                .and_then(|(n, data)| comp.lut(n, &data).map_err(|e| e.to_string()))
            {
                Ok(l) => Some(l),
                Err(e) => {
                    tracing_warn(&format!(
                        "LUT {}: {e}; layer shown without it",
                        path.display()
                    ));
                    None
                }
            };
            luts.insert(path.clone(), lut);
        }
    }
}

/// The compositor's GPU, lent to GPU-painted browser views until the render loop ends.
#[cfg(unix)]
struct LentCopier {
    slot: Arc<crate::browser_gpu::CopierSlot>,
    copier: Arc<FrameCopier>,
}

#[cfg(unix)]
impl LentCopier {
    fn lend(slot: Arc<crate::browser_gpu::CopierSlot>, copier: &Arc<FrameCopier>) -> Self {
        *slot.lock().unwrap() = Some(copier.clone());
        Self {
            slot,
            copier: copier.clone(),
        }
    }
}

#[cfg(unix)]
impl Drop for LentCopier {
    fn drop(&mut self) {
        let mut slot = self.slot.lock().unwrap();
        if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, &self.copier)) {
            *slot = None;
        }
    }
}

fn render_loop(r: &Render) -> Result<(), String> {
    let gpu = Gpu::new().map_err(|e| e.to_string())?;
    let mut comp =
        Compositor::new(&gpu, r.canvas.width, r.canvas.height).map_err(|e| e.to_string())?;
    // GPU-painted browser views copy their frames on this GPU while it runs (#431).
    let copier = Arc::new(comp.frame_copier());
    #[cfg(unix)]
    let _lent = LentCopier::lend(r.frames.copier(), &copier);
    let mut outs = outputs(
        &comp,
        r,
        gpu.can_import(castwright_compositor::ImportKind::DmaBuf),
    )?;
    // Stills and the preview read a canvas-size frame back a few times a second (a readback
    // ring hands them its own frame).
    let tap_target = if matches!(outs[0].ring, Ring::Readback(_)) {
        None
    } else {
        Some(
            comp.nv12_target(r.canvas.width, r.canvas.height)
                .map_err(|e| e.to_string())?,
        )
    };
    let mut last_tap: Option<Instant> = None;
    // The tap's readback in flight: collected when the GPU gets to it, never waited for.
    let mut tap_read: Option<castwright_compositor::Readback> = None;
    let mut pending: std::collections::VecDeque<Pending> = Default::default();
    // The program in shared memory: the file, and its GPU target while a client leases it.
    let mut shm = r
        .shm
        .clone()
        .map(castwright_core::program_shm::ShmSink::new);
    let mut shm_target: Option<castwright_compositor::BgraTarget> = None;
    // Monotonic, so frame timestamps never step backwards.
    let clock = gst::SystemClock::obtain();
    // Masks and LUTs, decoded once each and kept across scene edits.
    let mut masks: BTreeMap<MaskKey, Option<SourceTexture>> = BTreeMap::new();
    let mut luts: BTreeMap<PathBuf, Option<Lut>> = BTreeMap::new();
    // Fallback slates, decoded once each, and solid colours, made as they're needed.
    let mut slates: BTreeMap<PathBuf, Option<SourceTexture>> = BTreeMap::new();
    let mut solids: BTreeMap<[u8; 4], SourceTexture> = BTreeMap::new();
    // How far each layer's fallback has faded in, by source and fallback: kept across scene
    // edits, so an edit doesn't restart a fade.
    let mut fades: Vec<(String, LayerFallback, FallbackFade)> = Vec::new();
    let mut plan = r.control.plan();
    load_extras(&comp, &plan.pads, &mut masks, &mut luts, &mut slates);
    let mut slots: BTreeMap<String, Slot> = BTreeMap::new();
    let mut complained: std::collections::BTreeSet<String> = Default::default();
    let tick = Duration::from_secs_f64(1.0 / f64::from(r.canvas.fps.max(1)));
    let mut next = Instant::now();
    let mut nv12 = Vec::new();
    let debug = std::env::var_os("CW_DEBUG_PUSHER").is_some();
    let (mut ticks, mut worst, mut window) = (0u32, Duration::ZERO, Instant::now());
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut dropped = 0u32;
    while !r.stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        // The tick's time, not when its render finished: frames stay on the canvas's grid.
        let pts = clock.time();
        let (now_plan, state) = r.control.frame_state(started);
        if !Arc::ptr_eq(&now_plan, &plan) {
            plan = now_plan;
            load_extras(&comp, &plan.pads, &mut masks, &mut luts, &mut slates);
            // Sources no layer shows any more, even as a fallback, give their frames back.
            slots.retain(|id, _| {
                plan.pads.iter().any(|p| {
                    &p.source == id
                        || p.fallback
                            .iter()
                            .flat_map(|f| &f.chain)
                            .any(|s| matches!(s, FallbackShow::Source(f) if f == id))
                })
            });
            fades.retain(|(src, f, _)| {
                plan.pads
                    .iter()
                    .any(|p| &p.source == src && p.fallback.as_ref() == Some(f))
            });
        }
        let pads = &plan.pads;
        // Each layer's fallback: how far it's faded in, and what it shows.
        let offline = r.control.offline();
        let fallbacks: Vec<Option<(f64, &FallbackShow)>> = pads
            .iter()
            .map(|p| {
                let f = p.fallback.as_ref()?;
                let at = match fades
                    .iter()
                    .position(|(src, g, _)| src == &p.source && g == f)
                {
                    Some(at) => at,
                    None => {
                        fades.push((p.source.clone(), f.clone(), FallbackFade::default()));
                        fades.len() - 1
                    }
                };
                let down = offline.contains(&p.source);
                let level = fades[at].2.step(down, started, f.grace, f.fade);
                let show = pick_fallback(f, &offline, |path| {
                    slates.get(path).is_some_and(Option::is_some)
                })?;
                (level > 0.0).then_some((level, show))
            })
            .collect();
        for (_, show) in fallbacks.iter().flatten() {
            if let FallbackShow::Color(c) = show
                && !solids.contains_key(c)
            {
                let mut t = None;
                let px: Vec<u8> = c.iter().copied().cycle().take(2 * 2 * 4).collect();
                let pixels = Pixels::Rgba {
                    data: &px,
                    stride: 2 * 4,
                };
                comp.upload(&mut t, 2, 2, pixels)
                    .map_err(|e| e.to_string())?;
                if let Some(t) = t {
                    solids.insert(*c, t);
                }
            }
        }
        // Upload each visible source once, however many layers show it, and each fallback
        // source being shown.
        let mut updated = std::collections::BTreeSet::new();
        for (i, p) in pads.iter().enumerate() {
            if state.get(i).is_none_or(|(a, _)| *a <= 0.0) {
                continue;
            }
            let standin = match fallbacks[i] {
                Some((_, FallbackShow::Source(id))) => Some(id.as_str()),
                _ => None,
            };
            for id in std::iter::once(p.source.as_str()).chain(standin) {
                if !updated.insert(id) {
                    continue;
                }
                let slot = slots.entry(id.to_string()).or_default();
                if let Some(src) = r.frames.get(id) {
                    match slot.update(&comp, src, &copier) {
                        Ok(()) => {
                            complained.remove(id);
                        }
                        Err(e) => {
                            if complained.insert(id.to_string()) {
                                tracing_warn(&format!("source {id}: {e}"));
                            }
                        }
                    }
                }
            }
        }
        let mut order: Vec<usize> = (0..pads.len())
            .filter(|&i| state.get(i).is_some_and(|(a, _)| *a > 0.0))
            .collect();
        order.sort_by_key(|&i| state[i].1);
        let draws: Vec<Draw<'_>> = order
            .iter()
            .flat_map(|&i| {
                let p = &pads[i];
                let primary = slots.get(&p.source).and_then(Slot::texture);
                let fallback = fallbacks[i].and_then(|(level, show)| {
                    let (texture, solid) = match show {
                        FallbackShow::Image(path) => (slates.get(path)?.as_ref()?, false),
                        FallbackShow::Color(c) => (solids.get(c)?, true),
                        FallbackShow::Source(id) => (slots.get(id)?.texture()?, false),
                    };
                    Some(Shown {
                        texture,
                        level,
                        solid,
                    })
                });
                layer_draws(
                    p,
                    state[i].0 as f32,
                    primary,
                    fallback,
                    mask_key(p).and_then(|k| masks.get(&k)?.as_ref()),
                    p.effects
                        .lut
                        .as_ref()
                        .and_then(|(path, a)| Some((luts.get(path)?.as_ref()?, *a))),
                )
            })
            .collect();
        comp.render(&draws).map_err(|e| e.to_string())?;
        // Every source frame drawn from, held until the GPU is done with it.
        let holds: Vec<gst::Buffer> = order
            .iter()
            .flat_map(|&i| {
                let standin = match fallbacks[i] {
                    Some((_, FallbackShow::Source(id))) => Some(id),
                    _ => None,
                };
                std::iter::once(&pads[i].source).chain(standin)
            })
            .filter_map(|id| slots.get(id)?.last_buffer.clone())
            .collect();
        drop(draws);
        r.rendered.fetch_add(1, Ordering::Relaxed);
        r.render_ns
            .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);

        // Pick each VA output's next free frame: one the encoders have let go of.
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut picked: Vec<(usize, usize)> = Vec::new();
        #[cfg(target_os = "linux")]
        for (oi, o) in outs.iter_mut().enumerate() {
            if let Ring::Va(ring) = &mut o.ring {
                match ring
                    .iter()
                    .position(|s| !s.busy && !held_elsewhere(&s.memory))
                {
                    Some(si) => {
                        ring[si].busy = true;
                        picked.push((oi, si));
                    }
                    None => dropped += 1, // the encoders hold every frame: skip this one
                }
            }
        }
        let tap_due = tap_target.is_some()
            && tap_read.is_none()
            && last_tap.is_none_or(|t| t.elapsed() >= TAP_INTERVAL);
        let mut targets: Vec<&Nv12Target> = Vec::new();
        #[cfg(target_os = "linux")]
        for &(oi, si) in &picked {
            if let Ring::Va(ring) = &outs[oi].ring {
                targets.push(&ring[si].target);
            }
        }
        for o in &outs {
            if let Ring::Readback(t) = &o.ring {
                targets.push(t);
            }
        }
        if let (true, Some(t)) = (tap_due, &tap_target) {
            targets.push(t);
        }
        comp.convert(&targets);
        drop(targets);
        if !picked.is_empty() {
            let done = Arc::new(AtomicBool::new(false));
            let flag = done.clone();
            comp.on_done(move || flag.store(true, Ordering::Release));
            pending.push_back(Pending {
                done,
                slots: picked,
                pts,
                _holds: holds,
            });
        }
        // Frames read back: published (or pushed) now. The readback waits for the GPU.
        for (oi, o) in outs.iter().enumerate() {
            if let Ring::Readback(t) = &o.ring {
                comp.read_nv12(t, &mut nv12).map_err(|e| e.to_string())?;
                let mut buf = nv12_buffer(&nv12, t.width(), t.height());
                buf.make_mut().set_pts(pts);
                if oi == 0 && last_tap.is_none_or(|t| t.elapsed() >= TAP_INTERVAL) {
                    let _ = r.tap.push_buffer(buf.clone());
                    last_tap = Some(Instant::now());
                }
                o.feed
                    .publish(gst::Sample::builder().buffer(&buf).caps(&o.caps).build());
            }
        }
        if let (true, Some(t)) = (tap_due, &tap_target) {
            tap_read = Some(comp.start_read_nv12(t));
            last_tap = Some(Instant::now());
        }
        // Shared memory: scaled on the GPU, read back without waiting. A frame comes due while
        // the last one is still on its way back is skipped.
        if let Some(sink) = &mut shm {
            match sink.due(started) {
                Some((w, h)) => {
                    if shm_target
                        .as_ref()
                        .is_none_or(|t| (t.width(), t.height()) != (w, h) && !t.in_flight())
                    {
                        shm_target = Some(comp.bgra_target(w, h).map_err(|e| e.to_string())?);
                    }
                    if let Some(t) = &mut shm_target
                        && (t.width(), t.height()) == (w, h)
                    {
                        comp.start_read_bgra(t);
                    }
                }
                None if sink.path().is_none() => shm_target = None,
                None => {}
            }
        }
        // VA frames: published once the GPU has finished them, without waiting here.
        comp.poll();
        if let (Some(read), Some(t)) = (&tap_read, &tap_target)
            && comp
                .finish_read(read, &mut nv12)
                .map_err(|e| e.to_string())?
        {
            let _ = r.tap.push_buffer(nv12_buffer(&nv12, t.width(), t.height()));
            tap_read = None;
        }
        if let (Some(sink), Some(t)) = (&mut shm, &mut shm_target) {
            let (w, h) = (t.width(), t.height());
            comp.finish_read_bgra(t, |bgra, stride| sink.write(bgra, w, h, stride))
                .map_err(|e| e.to_string())?;
        }
        while pending
            .front()
            .is_some_and(|p| p.done.load(Ordering::Acquire))
        {
            let p = pending.pop_front().expect("checked");
            #[cfg(target_os = "linux")]
            for (oi, si) in p.slots {
                if let Ring::Va(ring) = &mut outs[oi].ring {
                    ring[si].busy = false;
                }
                if let Ring::Va(ring) = &outs[oi].ring {
                    publish_va(&outs[oi], &ring[si], p.pts)?;
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = p.slots;
        }
        if debug {
            ticks += 1;
            worst = worst.max(started.elapsed());
            if window.elapsed() >= Duration::from_secs(3) {
                let imported: Vec<&str> = slots
                    .iter()
                    .filter(|(_, s)| s.current.is_some())
                    .map(|(id, _)| id.as_str())
                    .collect();
                eprintln!(
                    "wgpu compositor: {:.1} frames/s, slowest {:?}, {} waiting for the GPU, {dropped} outputs skipped, imported as DMA-BUFs: {imported:?}",
                    f64::from(ticks) / window.elapsed().as_secs_f64(),
                    worst,
                    pending.len(),
                );
                (ticks, worst, window, dropped) = (0, Duration::ZERO, Instant::now(), 0);
            }
        }
        next += tick;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            // Running behind: don't try to catch up with a burst. The time lost is frames
            // never rendered.
            r.behind_ns
                .fetch_add((now - next).as_nanos() as u64, Ordering::Relaxed);
            next = now;
        }
    }
    Ok(())
}

impl Unit for WgpuCompositorUnit {
    fn start(&mut self) -> Result<(), String> {
        let mut out = PipelineUnit::new(self.description(), Duration::from_secs(2))
            .with_mailbox(self.program.clone());
        out.start()?;
        let tap = out
            .element("out0")
            .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
            .ok_or("the stills pipeline has no out0")?;
        let stop = Arc::new(AtomicBool::new(false));
        *self.failed.lock().unwrap() = None;
        let r = Render {
            stop: stop.clone(),
            failed: self.failed.clone(),
            control: self.control.clone(),
            frames: self.frames.clone(),
            canvas: self.canvas,
            sizes: self.encode_sizes.clone(),
            tap,
            feeds: self.feeds.clone(),
            rendered: self.rendered.clone(),
            render_ns: self.render_ns.clone(),
            behind_ns: self.behind_ns.clone(),
            shm: self.shm.clone(),
            va_output: self.va_output,
        };
        let thread = std::thread::Builder::new()
            .name("cw-wgpu".into())
            .spawn(move || run_render(r))
            .map_err(|e| format!("render thread: {e}"))?;
        self.render = Some((stop, thread));
        self.out = Some(out);
        self.window = None;
        self.measured = None;
        Ok(())
    }

    fn stop(&mut self) {
        if let Some((stop, thread)) = self.render.take() {
            stop.store(true, Ordering::Relaxed);
            let _ = thread.join();
        }
        if let Some(mut out) = self.out.take() {
            out.stop();
        }
    }

    fn health(&mut self) -> UnitHealth {
        if let Some(e) = self.failed.lock().unwrap().clone() {
            return UnitHealth::Failed(e);
        }
        let Some(out) = &mut self.out else {
            return UnitHealth::Failed("not running".into());
        };
        // The stills pipeline only fails or not: it runs at a few frames a second.
        if let UnitHealth::Failed(e) = out.health() {
            return UnitHealth::Failed(e);
        }
        // The frame rate is the render thread's own.
        let (now, n) = (Instant::now(), self.rendered.load(Ordering::Relaxed));
        match self.window {
            Some((t, m)) if now.duration_since(t) >= Duration::from_millis(500) => {
                self.measured = Some((n - m) as f32 / now.duration_since(t).as_secs_f32());
                self.window = Some((now, n));
            }
            Some(_) => {}
            None => self.window = Some((now, n)),
        }
        // Average render time per frame over the frames since the last poll.
        let ns = self.render_ns.load(Ordering::Relaxed);
        if let Some((n0, ns0)) = self.render_window
            && n > n0
        {
            self.render_ms = Some((ns - ns0) as f32 / (n - n0) as f32 / 1e6);
        }
        self.render_window = Some((n, ns));
        UnitHealth::Live { fps: self.measured }
    }

    /// `frames_rendered` and `frames_missed` (frame periods the render loop fell behind by)
    /// count from the unit's creation; `render_ms` is the average since the last poll.
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        let mut m = vec![
            (
                "frames_rendered",
                self.rendered.load(Ordering::Relaxed) as f64,
            ),
            (
                "frames_missed",
                missed_frames(self.behind_ns.load(Ordering::Relaxed), self.canvas.fps) as f64,
            ),
        ];
        if let Some(ms) = self.render_ms {
            m.push(("render_ms", (f64::from(ms) * 100.0).round() / 100.0));
        }
        m
    }
}

/// Frames never rendered because the loop fell `behind_ns` behind a `fps` grid.
fn missed_frames(behind_ns: u64, fps: u32) -> u64 {
    behind_ns * u64::from(fps.max(1)) / 1_000_000_000
}

impl Drop for WgpuCompositorUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_behind_counts_as_whole_missed_frames() {
        assert_eq!(missed_frames(0, 30), 0);
        assert_eq!(missed_frames(33_000_000, 30), 0, "under a frame period");
        assert_eq!(missed_frames(34_000_000, 30), 1);
        assert_eq!(missed_frames(1_000_000_000, 60), 60);
    }

    fn placement() -> Placement {
        Placement {
            source: "cam".into(),
            x: 10,
            y: 20,
            width: 0,
            height: 0,
            alpha: 1.0,
            transparent: false,
            crop: [0; 4],
            mask: None,
            color: None,
            effects: Default::default(),
            rotation: 0,
            contain: None,
            fallback: None,
        }
    }

    #[test]
    fn a_layer_without_a_box_is_its_source_size_after_crop_and_rotation() {
        let mut p = placement();
        p.crop = [10, 0, 10, 20];
        p.rotation = 90;
        let r = layer_rect(&p, 1280, 720).unwrap();
        assert_eq!((r.x, r.y, r.width, r.height), (10.0, 20.0, 700.0, 1260.0));
    }

    #[test]
    fn a_boxed_layer_is_stretched_and_a_contained_one_fitted() {
        let mut p = placement();
        (p.width, p.height) = (400, 400);
        let r = layer_rect(&p, 1280, 720).unwrap();
        assert_eq!((r.width, r.height), (400.0, 400.0));
        p.contain = Some((0.5, 0.5));
        let r = layer_rect(&p, 1280, 720).unwrap();
        assert_eq!((r.x, r.y, r.width, r.height), (10.0, 108.0, 400.0, 225.0));
    }

    #[test]
    fn odd_widths_are_padded_to_gstreamers_default_stride() {
        gst::init().unwrap();
        let (w, h) = (6u32, 2u32);
        let tight: Vec<u8> = (0..(w * h * 3 / 2) as u8).collect();
        let b = nv12_buffer(&tight, w, h);
        let m = b.map_readable().unwrap();
        assert_eq!(m.len(), 8 * 3);
        assert_eq!(&m[0..6], &tight[0..6]);
        assert_eq!(&m[8..14], &tight[6..12]);
        assert_eq!(&m[16..22], &tight[12..18]);
    }

    #[test]
    fn the_stills_pipeline_takes_one_canvas_size_frame() {
        gst::init().unwrap();
        let unit = WgpuCompositorUnit::with_scenes(
            Canvas {
                width: 1920,
                height: 1080,
                fps: 30,
            },
            &[SceneLayers::new("a", vec![placement()])],
            "a",
            Arc::default(),
            Arc::default(),
        )
        .unwrap()
        .encode_sizes([(1280, 720), (1920, 1080)])
        .preview_png("/tmp/p.png");
        let d = unit.description();
        assert!(d.contains("name=out0") && !d.contains("name=out1"), "{d}");
        assert!(d.contains("width=1920,height=1080"), "{d}");
        assert!(!d.contains("intervideosink"), "{d}");
        assert!(
            d.contains("pngenc ! multifilesink location=\"/tmp/p.png\""),
            "{d}"
        );
        assert!(gst::parse::launch(&d).is_ok(), "{d}");
    }

    /// Push one program frame with `caps` into a software encode's head (`videoconvert`, as
    /// in `videoconvert ! x264enc`) and say whether it got through.
    fn software_encode_takes(caps: &gst::Caps) -> Result<(), String> {
        use gst::prelude::*;
        let p = gst::parse::launch(
            "appsrc name=src format=time ! videoconvert ! video/x-raw,format=I420 ! fakesink",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let src = p
            .by_name("src")
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        src.set_caps(Some(caps));
        p.set_state(gst::State::Playing).unwrap();
        let (w, h) = (64u32, 36u32);
        let mut buf = nv12_buffer(&vec![16u8; (w * h * 3 / 2) as usize], w, h);
        buf.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
        let _ = src.push_buffer(buf);
        let _ = src.end_of_stream();
        let bus = p.bus().unwrap();
        let r = match bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(5),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) {
            Some(m) => match m.view() {
                gst::MessageView::Eos(_) => Ok(()),
                gst::MessageView::Error(e) => Err(format!("{} ({:?})", e.error(), e.debug())),
                _ => unreachable!(),
            },
            None => Err("timed out".into()),
        };
        p.set_state(gst::State::Null).unwrap();
        r
    }

    #[test]
    fn a_software_encode_gets_a_program_it_can_negotiate() {
        gst::init().unwrap();
        let sw = crate::MediaCaps {
            va: false,
            va_jpeg: false,
            va_decode: false,
            dmabuf: false,
            videotoolbox: false,
        };
        // The GPU could import DMA-BUFs, but the encoders are software: no VA rings, so the
        // program's caps are system-memory NV12 (castwright/castwright#294).
        let va_rings = wants_va_rings(true, crate::compositor_va_with(sw, None));
        assert!(!va_rings);
        let caps = nv12_caps(64, 36, 30, va_rings);
        assert!(
            caps.features(0)
                .is_none_or(|f| !f.contains("memory:DMABuf")),
            "{caps}"
        );
        software_encode_takes(&caps).unwrap();
    }

    #[test]
    fn a_software_encode_cant_take_the_va_rings_caps() {
        // What #294 hit: VA rings' DMA_DRM caps into `videoconvert ! x264enc`.
        gst::init().unwrap();
        let err = software_encode_takes(&nv12_caps(64, 36, 30, true)).unwrap_err();
        assert!(
            err.contains("not-negotiated") || err.contains("negotiat"),
            "{err}"
        );
    }

    #[test]
    fn va_rings_need_an_importing_gpu_and_va_encoders() {
        let va = crate::MediaCaps {
            va: true,
            va_jpeg: false,
            va_decode: false,
            dmabuf: false,
            videotoolbox: false,
        };
        assert!(wants_va_rings(true, crate::compositor_va_with(va, None)));
        assert!(!wants_va_rings(false, crate::compositor_va_with(va, None)));
        assert!(!wants_va_rings(
            true,
            crate::compositor_va_with(va, Some("off"))
        ));
    }

    #[test]
    fn the_unit_keeps_off_va_output_unless_told() {
        gst::init().unwrap();
        let unit = || {
            WgpuCompositorUnit::with_scenes(
                Canvas {
                    width: 64,
                    height: 36,
                    fps: 30,
                },
                &[SceneLayers::new("a", vec![placement()])],
                "a",
                Arc::default(),
                Arc::default(),
            )
            .unwrap()
        };
        assert!(!unit().va_output, "off by default");
        assert!(unit().va_output(true).va_output);
    }

    #[test]
    fn a_fallback_takes_the_box_or_the_sources_place_and_ignores_its_crop() {
        let mut p = placement();
        p.crop = [100, 0, 0, 0];
        p.rotation = 90;
        let cam = layer_rect(&p, 1280, 720);
        // No box: where the camera's last frame was; a colour likewise.
        assert_eq!(fallback_rect(&p, cam, Some((1920, 1080))), cam);
        assert_eq!(fallback_rect(&p, cam, None), cam);
        // No box and no frame yet: the slate's own size, uncropped and upright.
        let r = fallback_rect(&p, None, Some((1920, 1080))).unwrap();
        assert_eq!((r.x, r.y, r.width, r.height), (10.0, 20.0, 1920.0, 1080.0));
        assert_eq!(fallback_rect(&p, None, None), None);
        // A box: the slate fills it, or fits in it for a `contain` layer.
        (p.width, p.height) = (400, 400);
        let r = fallback_rect(&p, cam, None).unwrap();
        assert_eq!((r.x, r.y, r.width, r.height), (10.0, 20.0, 400.0, 400.0));
        p.contain = Some((0.5, 0.5));
        let r = fallback_rect(&p, cam, Some((1920, 1080))).unwrap();
        assert_eq!((r.x, r.y, r.width, r.height), (10.0, 108.0, 400.0, 225.0));
    }

    #[test]
    fn the_first_fallback_that_can_show_is_picked() {
        let f = LayerFallback {
            chain: vec![
                FallbackShow::Source("cam2".into()),
                FallbackShow::Image("/broken.png".into()),
                FallbackShow::Color([0, 0, 0, 255]),
            ],
            grace: Duration::from_secs(2),
            fade: Duration::from_millis(500),
        };
        let none = std::collections::BTreeSet::new();
        let cam2_down: std::collections::BTreeSet<String> = ["cam2".to_string()].into();
        assert_eq!(pick_fallback(&f, &none, |_| false), Some(&f.chain[0]));
        assert_eq!(pick_fallback(&f, &cam2_down, |_| true), Some(&f.chain[1]));
        assert_eq!(pick_fallback(&f, &cam2_down, |_| false), Some(&f.chain[2]));
    }

    /// The GPU, if there is one (lavapipe will do); CI sets `CW_REQUIRE_GPU` so it can't skip.
    fn gpu() -> Option<Gpu> {
        match Gpu::new() {
            Ok(g) => Some(g),
            Err(e) if std::env::var_os("CW_REQUIRE_GPU").is_some() => panic!("{e}"),
            Err(e) => {
                eprintln!("skipping: {e}");
                None
            }
        }
    }

    #[test]
    fn a_fading_fallback_draws_over_the_frozen_frame_and_hides_it_when_full() {
        let Some(gpu) = gpu() else { return };
        let (w, h) = (32u32, 16u32);
        let mut comp = Compositor::new(&gpu, w, h).unwrap();
        let solid = |px: [u8; 4]| {
            let data: Vec<u8> = px.iter().copied().cycle().take(4 * 4 * 4).collect();
            let mut t = None;
            comp.upload(
                &mut t,
                4,
                4,
                Pixels::Rgba {
                    data: &data,
                    stride: 16,
                },
            )
            .unwrap();
            t.unwrap()
        };
        let cam = solid([200, 0, 0, 255]);
        let slate = solid([0, 0, 200, 255]);
        let mut p = placement();
        (p.x, p.y, p.width, p.height) = (0, 0, 16, 16);
        let px = |canvas: &[u8], x: u32, y: u32| -> [u8; 4] {
            let i = ((y * w + x) * 4) as usize;
            canvas[i..i + 4].try_into().unwrap()
        };
        let mut at = |level: f64| {
            let fb = Shown {
                texture: &slate,
                level,
                solid: false,
            };
            let draws = layer_draws(&p, 1.0, Some(&cam), Some(fb), None, None);
            comp.render(&draws).unwrap();
            (draws.len(), comp.read_canvas().unwrap())
        };
        let (n, c) = at(0.0);
        assert_eq!(n, 1, "no fallback: the camera alone");
        assert_eq!(px(&c, 8, 8), [200, 0, 0, 255]);
        let (n, c) = at(0.5);
        assert_eq!(n, 2, "half way: the slate over the camera");
        let [r, _, b, _] = px(&c, 8, 8);
        assert!(
            (95..=105).contains(&r) && (95..=105).contains(&b),
            "{r} {b}"
        );
        let (n, c) = at(1.0);
        assert_eq!(n, 1, "all the way: the slate alone");
        assert_eq!(px(&c, 8, 8), [0, 0, 200, 255]);
        // Outside the layer stays black.
        assert_eq!(px(&c, 24, 8), [0, 0, 0, 255]);
    }
}
