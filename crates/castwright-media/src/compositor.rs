// SPDX-License-Identifier: AGPL-3.0-or-later
//! The program compositor: one pipeline that lays every source of the program scene onto the
//! canvas. OpenGL `glvideomixer` (headless EGL) where available, the software `compositor`
//! elsewhere; the wgpu compositor replaces both in Phase 2. Not `vacompositor`: on radeonsi it
//! ignores per-pixel alpha, so overlays and logos came out on black boxes.
//!
//! Sources stay in their own pipelines (Phase 0 R4: shared pipelines share fate). A pusher
//! thread copies each source's latest frame into the compositor's `appsrc` for it once per
//! canvas frame — so a 15 fps loopback feed or a static logo repeats its last frame instead of
//! stalling the canvas, and a dead source just stops updating its layer. A black background
//! source drives the canvas clock, so the program keeps rolling with every source gone.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use castwright_core::frame_shm::FrameReader;
use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::MediaCaps;
use crate::frames::{FrameRegistry, FrameSource, Mailbox};
use crate::pipeline::PipelineUnit;

/// One source placed on the canvas. Zero width/height means the source's own size.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub source: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub alpha: f64,
    /// The source has an alpha channel (browser pages, images, colours, windows): upload as
    /// BGRA. Cameras stay NV12.
    pub transparent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

pub struct CompositorUnit {
    canvas: Canvas,
    layers: Vec<Placement>,
    frames: Arc<FrameRegistry>,
    caps: MediaCaps,
    preview: Option<PathBuf>,
    program: Mailbox,
    inner: Option<PipelineUnit>,
    pusher: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
}

impl CompositorUnit {
    pub fn new(
        canvas: Canvas,
        layers: Vec<Placement>,
        frames: Arc<FrameRegistry>,
        caps: MediaCaps,
    ) -> Self {
        Self {
            canvas,
            layers,
            frames,
            caps,
            preview: None,
            program: Mailbox::default(),
            inner: None,
            pusher: None,
        }
    }

    /// Write a PNG of the program to `path` once a second (a cheap preview for testing).
    pub fn preview_png(mut self, path: impl Into<PathBuf>) -> Self {
        self.preview = Some(path.into());
        self
    }

    /// The program's latest frame — what the encoders take.
    pub fn program(&self) -> Mailbox {
        self.program.clone()
    }

    pub fn description(&self) -> String {
        let Canvas { width, height, fps } = self.canvas;
        let raw = format!("width={width},height={height},framerate={fps}/1");
        let mut d = String::new();
        if self.caps.gl {
            // OpenGL blending on the GPU (headless EGL). Unlike radeonsi's VA compositing it
            // honours per-pixel alpha, which overlays and logos need.
            d += "glvideomixer name=comp background=black sink_0::zorder=0 ";
        } else {
            d += "compositor name=comp background=black sink_0::zorder=0 ";
        }
        for (i, l) in self.layers.iter().enumerate() {
            let pad = i + 1;
            d += &format!(
                "sink_{pad}::xpos={} sink_{pad}::ypos={} sink_{pad}::alpha={} sink_{pad}::zorder={pad} ",
                l.x, l.y, l.alpha
            );
            if l.width > 0 && l.height > 0 {
                d += &format!(
                    "sink_{pad}::width={} sink_{pad}::height={} ",
                    l.width, l.height
                );
            }
        }
        let (out, upload) = if self.caps.gl {
            (
                format!(
                    "video/x-raw(memory:GLMemory),{raw} ! glcolorconvert ! gldownload ! video/x-raw,format=NV12"
                ),
                "glupload ! glcolorconvert",
            )
        } else {
            (
                format!("video/x-raw,{raw} ! videoconvert ! video/x-raw,format=NV12"),
                "videoconvert",
            )
        };
        d += &format!(
            "! {out} ! identity name=cw-tap silent=true ! tee name=program \
             program. ! queue max-size-buffers=2 leaky=downstream ! appsink name=cw-out max-buffers=1 drop=true sync=false "
        );
        if let Some(png) = &self.preview {
            d += &format!(
                "program. ! queue max-size-buffers=1 leaky=downstream ! videorate drop-only=true ! video/x-raw,framerate=1/1 \
                 ! videoconvert ! video/x-raw,format=RGBA ! pngenc ! multifilesink location=\"{}\" ",
                png.display()
            );
        }
        // The background: black, live, at canvas rate. It drives the canvas clock, so the
        // program keeps rolling with every source gone.
        d += &format!(
            "videotestsrc is-live=true pattern=black ! video/x-raw,{raw} ! {upload} ! comp.sink_0 "
        );
        for (i, l) in self.layers.iter().enumerate() {
            let _ = l; // every layer arrives in system memory (NV12 or BGRA) and uploads the same way
            d += &format!(
                "appsrc name=layer{i} is-live=true format=time do-timestamp=true max-buffers=2 leaky-type=downstream block=false \
                 ! queue max-size-buffers=2 leaky=downstream ! {upload} ! comp.sink_{} ",
                i + 1
            );
        }
        d
    }
}

/// Per-layer state the pusher keeps between canvas frames.
#[derive(Default)]
struct LayerFeed {
    caps: Option<gst::Caps>,
    shm: Option<FrameReader>,
    shm_seq: u64,
    shm_buffer: Option<gst::Buffer>,
}

fn push(src: &gst_app::AppSrc, feed: &mut LayerFeed, buffer: &gst::Buffer, caps: &gst::Caps) {
    if feed.caps.as_ref() != Some(caps) {
        src.set_caps(Some(caps));
        feed.caps = Some(caps.clone());
    }
    let mut b = buffer.copy(); // shallow: shares memory, own timestamps
    {
        let b = b.make_mut();
        b.set_pts(gst::ClockTime::NONE);
        b.set_dts(gst::ClockTime::NONE);
        b.set_duration(gst::ClockTime::NONE);
    }
    let _ = src.push_buffer(b);
}

fn run_pusher(
    stop: Arc<AtomicBool>,
    srcs: Vec<(gst_app::AppSrc, Placement)>,
    frames: Arc<FrameRegistry>,
    fps: u32,
) {
    let tick = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    let mut feeds: BTreeMap<usize, LayerFeed> = BTreeMap::new();
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        for (i, (src, layer)) in srcs.iter().enumerate() {
            let feed = feeds.entry(i).or_default();
            match frames.get(&layer.source) {
                Some(FrameSource::Mailbox(mb)) => {
                    let sample = mb.lock().unwrap().clone();
                    if let Some(s) = sample
                        && let (Some(buf), Some(caps)) = (s.buffer_owned(), s.caps_owned())
                    {
                        push(src, feed, &buf, &caps);
                    }
                }
                Some(FrameSource::Shm(path)) => {
                    if feed.shm.is_none() {
                        feed.shm = FrameReader::open(&path).ok();
                        feed.shm_seq = 0;
                    }
                    if let Some(r) = &feed.shm {
                        let seq = r.seq();
                        if seq != feed.shm_seq && seq > 0 {
                            let mut pixels = Vec::new();
                            if r.read(&mut pixels).is_some() {
                                feed.shm_buffer = Some(gst::Buffer::from_mut_slice(pixels));
                                feed.shm_seq = seq;
                            }
                        }
                        if r.heartbeat_age_ms() > 2000 {
                            feed.shm = None; // helper gone or restarted: reopen next time
                            feed.shm_buffer = None;
                        }
                        if let (Some(buf), Some(r)) = (feed.shm_buffer.clone(), &feed.shm) {
                            let caps = gst::Caps::builder("video/x-raw")
                                .field("format", "BGRA")
                                .field("width", r.width as i32)
                                .field("height", r.height as i32)
                                .field("framerate", gst::Fraction::new(fps as i32, 1))
                                .build();
                            push(src, feed, &buf, &caps);
                        }
                    }
                }
                None => {}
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
}

impl Unit for CompositorUnit {
    fn start(&mut self) -> Result<(), String> {
        let mut inner = PipelineUnit::new(self.description(), Duration::from_secs(2))
            .with_mailbox(self.program.clone());
        inner.start()?;
        let srcs = (0..self.layers.len())
            .map(|i| {
                inner
                    .element(&format!("layer{i}"))
                    .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
                    .map(|s| (s, self.layers[i].clone()))
                    .ok_or_else(|| format!("compositor has no appsrc for layer {i}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let stop = Arc::new(AtomicBool::new(false));
        let (frames, fps, flag) = (self.frames.clone(), self.canvas.fps, stop.clone());
        let thread = std::thread::Builder::new()
            .name("cw-compositor".into())
            .spawn(move || run_pusher(flag, srcs, frames, fps))
            .map_err(|e| format!("pusher thread: {e}"))?;
        self.pusher = Some((stop, thread));
        self.inner = Some(inner);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some((stop, thread)) = self.pusher.take() {
            stop.store(true, Ordering::Relaxed);
            let _ = thread.join();
        }
        if let Some(mut inner) = self.inner.take() {
            inner.stop();
        }
    }

    fn health(&mut self) -> UnitHealth {
        match &mut self.inner {
            Some(inner) => inner.health(),
            None => UnitHealth::Failed("not running".into()),
        }
    }
}

impl Drop for CompositorUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(gl: bool, layers: Vec<Placement>) -> CompositorUnit {
        CompositorUnit::new(
            Canvas {
                width: 1920,
                height: 1080,
                fps: 60,
            },
            layers,
            Default::default(),
            MediaCaps { va: true, gl },
        )
    }

    fn layer(
        source: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        alpha: f64,
        transparent: bool,
    ) -> Placement {
        Placement {
            source: source.into(),
            x,
            y,
            width: w,
            height: h,
            alpha,
            transparent,
        }
    }

    #[test]
    fn description_places_each_layer_above_the_background() {
        let d = unit(
            true,
            vec![
                layer("mevo", 0, 0, 1920, 1080, 1.0, false),
                layer("pixy", 1380, 640, 480, 270, 1.0, false),
                layer("logo", 40, 40, 0, 0, 0.8, true),
            ],
        )
        .description();
        assert!(
            d.starts_with("glvideomixer name=comp background=black sink_0::zorder=0 "),
            "{d}"
        );
        assert!(d.contains("sink_2::xpos=1380 sink_2::ypos=640 sink_2::alpha=1 sink_2::zorder=2 sink_2::width=480"), "{d}");
        assert!(
            d.contains("sink_3::alpha=0.8") && !d.contains("sink_3::width"),
            "natural size: {d}"
        );
        assert!(
            d.contains("video/x-raw(memory:GLMemory),width=1920,height=1080,framerate=60/1"),
            "{d}"
        );
        assert!(
            d.contains("gldownload ! video/x-raw,format=NV12 ! identity name=cw-tap"),
            "program leaves as NV12 for the encoders: {d}"
        );
        assert!(
            d.contains("videotestsrc is-live=true pattern=black") && d.contains("comp.sink_0"),
            "{d}"
        );
        for i in 0..3 {
            assert!(d.contains(&format!("appsrc name=layer{i} ")), "{d}");
        }
        assert!(
            !d.contains("vacompositor"),
            "VA compositing drops per-pixel alpha on radeonsi: {d}"
        );
    }

    #[test]
    fn software_fallback_and_preview() {
        let d = unit(false, vec![]).preview_png("/tmp/p.png").description();
        assert!(
            d.starts_with("compositor name=comp") && !d.contains("GLMemory"),
            "{d}"
        );
        assert!(
            d.contains("pngenc ! multifilesink location=\"/tmp/p.png\""),
            "{d}"
        );
    }
}
