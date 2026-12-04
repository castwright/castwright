// SPDX-License-Identifier: AGPL-3.0-or-later
//! The program compositor on wgpu (`compositor = "wgpu"`): every layer of the program in one
//! render pass ([`castwright_compositor`]), in place of one GStreamer mixer pad per layer.
//!
//! A render thread runs at the canvas rate. Each tick it takes the scene state from
//! [`ProgramControl`], uploads the sources whose frames changed (once per source, however many
//! layers show it), draws the layers that are visible, converts the canvas to NV12 at the
//! canvas size and at each encoder size, and pushes those frames into a small output pipeline
//! that feeds the same channels and mailbox the GL compositor does. Nothing about a layer is
//! baked into a pipeline, so any of it can change on any frame.
//!
//! The NV12 frames are read back to system memory for now; zero-copy output to the VA
//! encoders comes next (castwright/castwright#117), and so does importing VA-decoded camera
//! frames as DMA-BUFs instead of uploading them.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use castwright_compositor::{
    Color, Compositor, Draw, Gpu, Nv12Target, Pixels, Rect, SourceTexture, YuvMatrix,
};
use castwright_core::frame_shm::FrameReader;
use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;

use crate::compositor::{Canvas, ColorAdjust, Placement, ProgramControl, SceneLayers};
use crate::frames::{FrameRegistry, FrameSource, Mailbox};
use crate::pipeline::PipelineUnit;

pub struct WgpuCompositorUnit {
    canvas: Canvas,
    control: Arc<ProgramControl>,
    frames: Arc<FrameRegistry>,
    preview: Option<PathBuf>,
    program: Mailbox,
    encode_sizes: Vec<(u32, u32)>,
    out: Option<PipelineUnit>,
    render: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
    /// Why the render thread stopped, if it did.
    failed: Arc<Mutex<Option<String>>>,
}

impl WgpuCompositorUnit {
    /// A compositor holding every scene, with `start` on program.
    pub fn with_scenes(
        canvas: Canvas,
        scenes: &[SceneLayers],
        start: &str,
        frames: Arc<FrameRegistry>,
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

    /// The program's latest frame — what the encoders take.
    pub fn program(&self) -> Mailbox {
        self.program.clone()
    }

    /// The output pipeline: one `appsrc` per size, into the program channels.
    pub fn description(&self) -> String {
        let Canvas { width, height, fps } = self.canvas;
        let src = |i: usize, w: u32, h: u32| {
            format!(
                "appsrc name=out{i} is-live=true format=time do-timestamp=true max-buffers=2 \
                 leaky-type=downstream block=false \
                 caps=video/x-raw,format=NV12,width={w},height={h},framerate={fps}/1,colorimetry=bt709 "
            )
        };
        let mut d = src(0, width, height);
        d += &format!(
            "! identity name=cw-tap silent=true ! tee name=program \
             program. ! queue max-size-buffers=2 leaky=downstream ! appsink name=cw-out max-buffers=1 drop=true sync=false \
             program. ! queue max-size-buffers=2 leaky=downstream ! intervideosink sync=false channel={} ",
            crate::output::PROGRAM_VIDEO_CHANNEL
        );
        if let Some(png) = &self.preview {
            d += &format!(
                "program. ! queue max-size-buffers=1 leaky=downstream ! videorate drop-only=true ! video/x-raw,framerate=1/1 \
                 ! videoconvert ! video/x-raw,format=RGBA ! pngenc ! multifilesink location=\"{}\" ",
                png.display()
            );
        }
        for (i, &(w, h)) in self.encode_sizes.iter().enumerate() {
            d += &src(i + 1, w, h);
            d += &format!(
                "! queue max-size-buffers=2 leaky=downstream ! intervideosink sync=false channel={} ",
                crate::output::scaled_program_channel(w, h)
            );
        }
        d
    }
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
    shm_pixels: Vec<u8>,
}

/// Imported buffers kept per source before the cache is dropped and rebuilt (a decoder that
/// restarted has a new pool).
const MAX_IMPORTED: usize = 16;

impl Slot {
    /// The source's current frame on the GPU.
    fn texture(&self) -> Option<&SourceTexture> {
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
            let tex = comp
                .import_nv12_dmabuf(fd, w, h, [plane(0), plane(1)], matrix(&drm))
                .map_err(|e| e.to_string())?;
            self.imported.insert(key, tex);
        }
        self.current = Some(key);
        Ok(())
    }

    /// Upload the source's latest frame if it changed. Errors are logged once per kind by the
    /// caller; a source with a bad frame just keeps its last good one.
    fn update(&mut self, comp: &Compositor, src: FrameSource) -> Result<(), String> {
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
                let info = gst_video::VideoInfo::from_caps(&caps).map_err(|e| e.to_string())?;
                // VideoFrame maps the buffer the way its own layout says (VideoMeta, several
                // memories), so plane data and strides always agree.
                let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buf.as_ref(), &info)
                    .map_err(|_| "couldn't map the frame".to_string())?;
                let plane = |i: u32| frame.plane_data(i).unwrap_or(&[]);
                let stride =
                    |i: usize| frame.plane_stride().get(i).copied().unwrap_or(0).max(0) as u32;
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
                comp.upload(&mut self.texture, info.width(), info.height(), pixels)
                    .map_err(|e| e.to_string())?;
                self.current = None;
                drop(frame);
                self.last_buffer = Some(buf);
            }
            FrameSource::Shm(path) => {
                if self.shm.is_none() {
                    self.shm = FrameReader::open(&path).ok();
                    self.shm_seq = 0;
                }
                let Some(r) = &self.shm else { return Ok(()) };
                let seq = r.seq();
                if seq != self.shm_seq && seq > 0 && r.read(&mut self.shm_pixels).is_some() {
                    self.shm_seq = seq;
                    comp.upload(
                        &mut self.texture,
                        r.width,
                        r.height,
                        Pixels::Bgra {
                            data: &self.shm_pixels,
                            stride: r.width * 4,
                        },
                    )
                    .map_err(|e| e.to_string())?;
                    self.current = None;
                }
                if r.heartbeat_age_ms() > 2000 {
                    self.shm = None; // the helper is gone or restarting: reopen next time
                }
            }
        }
        Ok(())
    }
}

/// Decode a mask image to RGBA at the layer's size, once.
fn load_mask(
    path: &std::path::Path,
    width: i32,
    height: i32,
) -> Result<(u32, u32, Vec<u8>), String> {
    let desc = format!(
        "filesrc location=\"{}\" ! decodebin3 ! videoconvert ! videoscale \
         ! video/x-raw,format=RGBA,width={width},height={height} ! appsink name=sink sync=false",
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
    outs: Vec<gst_app::AppSrc>,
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

fn render_loop(r: &Render) -> Result<(), String> {
    let gpu = Gpu::new().map_err(|e| e.to_string())?;
    let mut comp =
        Compositor::new(&gpu, r.canvas.width, r.canvas.height).map_err(|e| e.to_string())?;
    let targets: Vec<Nv12Target> = std::iter::once((r.canvas.width, r.canvas.height))
        .chain(r.sizes.iter().copied())
        .map(|(w, h)| comp.nv12_target(w, h).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let pads: Vec<Placement> = r.control.plan().pads.clone();
    // Masks, decoded once at the layer's size.
    let masks: Vec<Option<SourceTexture>> = pads
        .iter()
        .map(|p| {
            let path = p.mask.as_ref()?;
            if p.width <= 0 || p.height <= 0 {
                return None;
            }
            match load_mask(path, p.width, p.height) {
                Ok((w, h, data)) => {
                    let mut t = None;
                    comp.upload(
                        &mut t,
                        w,
                        h,
                        Pixels::Rgba {
                            data: &data,
                            stride: w * 4,
                        },
                    )
                    .ok()?;
                    t
                }
                Err(e) => {
                    tracing_warn(&format!(
                        "mask {}: {e}; layer shown unmasked",
                        path.display()
                    ));
                    None
                }
            }
        })
        .collect();
    let mut slots: BTreeMap<String, Slot> = BTreeMap::new();
    let mut complained: std::collections::BTreeSet<String> = Default::default();
    let tick = Duration::from_secs_f64(1.0 / f64::from(r.canvas.fps.max(1)));
    let mut next = Instant::now();
    let mut nv12 = Vec::new();
    let debug = std::env::var_os("CW_DEBUG_PUSHER").is_some();
    let (mut ticks, mut worst, mut window) = (0u32, Duration::ZERO, Instant::now());
    while !r.stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        let state = r.control.pad_state(started);
        // Upload each visible source once, however many layers show it.
        let mut updated = std::collections::BTreeSet::new();
        for (i, p) in pads.iter().enumerate() {
            if state.get(i).is_none_or(|(a, _)| *a <= 0.0) || !updated.insert(p.source.as_str()) {
                continue;
            }
            let slot = slots.entry(p.source.clone()).or_default();
            if let Some(src) = r.frames.get(&p.source) {
                match slot.update(&comp, src) {
                    Ok(()) => {
                        complained.remove(&p.source);
                    }
                    Err(e) => {
                        if complained.insert(p.source.clone()) {
                            tracing_warn(&format!("source {}: {e}", p.source));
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
            .filter_map(|&i| {
                let p = &pads[i];
                let tex = slots.get(&p.source)?.texture()?;
                let rect = layer_rect(p, tex.width(), tex.height())?;
                Some(Draw {
                    source: tex,
                    rect,
                    crop: p.crop,
                    rotation: p.rotation,
                    alpha: state[i].0 as f32,
                    color: color(p.color),
                    mask: masks[i].as_ref(),
                })
            })
            .collect();
        comp.render(&draws).map_err(|e| e.to_string())?;
        drop(draws);
        let refs: Vec<&Nv12Target> = targets.iter().collect();
        comp.convert(&refs);
        for (t, src) in targets.iter().zip(&r.outs) {
            comp.read_nv12(t, &mut nv12).map_err(|e| e.to_string())?;
            let _ = src.push_buffer(nv12_buffer(&nv12, t.width(), t.height()));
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
                    "wgpu compositor: {:.1} frames/s, slowest {:?}, imported as DMA-BUFs: {imported:?}",
                    f64::from(ticks) / window.elapsed().as_secs_f64(),
                    worst,
                );
                (ticks, worst, window) = (0, Duration::ZERO, Instant::now());
            }
        }
        next += tick;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now; // running behind: don't try to catch up with a burst
        }
    }
    Ok(())
}

impl Unit for WgpuCompositorUnit {
    fn start(&mut self) -> Result<(), String> {
        let mut out = PipelineUnit::new(self.description(), Duration::from_secs(2))
            .with_mailbox(self.program.clone());
        out.start()?;
        let outs = (0..=self.encode_sizes.len())
            .map(|i| {
                out.element(&format!("out{i}"))
                    .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
                    .ok_or_else(|| format!("output pipeline has no out{i}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let stop = Arc::new(AtomicBool::new(false));
        *self.failed.lock().unwrap() = None;
        let r = Render {
            stop: stop.clone(),
            failed: self.failed.clone(),
            control: self.control.clone(),
            frames: self.frames.clone(),
            canvas: self.canvas,
            sizes: self.encode_sizes.clone(),
            outs,
        };
        let thread = std::thread::Builder::new()
            .name("cw-wgpu".into())
            .spawn(move || run_render(r))
            .map_err(|e| format!("render thread: {e}"))?;
        self.render = Some((stop, thread));
        self.out = Some(out);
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
        match &mut self.out {
            Some(out) => out.health(),
            None => UnitHealth::Failed("not running".into()),
        }
    }
}

impl Drop for WgpuCompositorUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            rotation: 0,
            contain: None,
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
    fn the_output_pipeline_feeds_the_program_channels() {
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
        )
        .unwrap()
        .encode_sizes([(1280, 720), (1920, 1080)]);
        let d = unit.description();
        assert!(
            d.contains("name=out0") && d.contains("name=out1") && !d.contains("name=out2"),
            "{d}"
        );
        assert!(d.contains(&format!("channel={}", crate::output::PROGRAM_VIDEO_CHANNEL)));
        assert!(d.contains(&format!(
            "channel={}",
            crate::output::scaled_program_channel(1280, 720)
        )));
        assert!(gst::parse::launch(&d).is_ok(), "{d}");
    }
}
