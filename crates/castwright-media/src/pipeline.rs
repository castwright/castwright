// SPDX-License-Identifier: AGPL-3.0-or-later
//! A GStreamer pipeline as a supervised unit.
//!
//! Frames are counted at an element named `cw-tap`. Bus errors and end-of-stream make the unit
//! `Failed`; no frame for `stall_after` makes it `Stalled`. The supervisor decides what to do.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::frames::{FrameHook, Mailbox, share_va_display};

pub struct PipelineUnit {
    desc: String,
    stall_after: Duration,
    pipeline: Option<gst::Pipeline>,
    frames: Arc<AtomicU64>,
    last_frame: Arc<Mutex<Option<Instant>>>,
    started: Option<Instant>,
    window: Option<(Instant, u64)>,
    fps: Option<f32>,
    looping: bool,
    mailbox: Mailbox,
    setup: Option<Setup>,
    on_frame: Option<FrameHook>,
}

/// Configures a freshly parsed pipeline before it plays (properties gst-launch syntax can't
/// express, like shader source).
pub type Setup = Box<dyn Fn(&gst::Pipeline) -> Result<(), String> + Send>;

impl PipelineUnit {
    pub fn new(desc: impl Into<String>, stall_after: Duration) -> Self {
        Self {
            desc: desc.into(),
            stall_after,
            pipeline: None,
            frames: Arc::new(AtomicU64::new(0)),
            last_frame: Arc::new(Mutex::new(None)),
            started: None,
            window: None,
            fps: None,
            looping: false,
            mailbox: Mailbox::default(),
            setup: None,
            on_frame: None,
        }
    }

    /// Run `setup` on each freshly parsed pipeline, before it plays.
    pub fn with_setup(mut self, setup: Setup) -> Self {
        self.setup = Some(setup);
        self
    }

    /// Deliver frames into an existing mailbox (a unit that builds its pipeline late).
    pub fn with_mailbox(mut self, mailbox: Mailbox) -> Self {
        self.mailbox = mailbox;
        self
    }

    /// This unit's latest frame (from an `appsink name=cw-out`, if the pipeline has one).
    /// The same mailbox survives restarts.
    pub fn mailbox(&self) -> Mailbox {
        self.mailbox.clone()
    }

    /// Hand each frame to `hook` instead of keeping it in the mailbox (a source host, which
    /// sends frames on and must not hold an extra decoder buffer).
    pub fn on_frame(mut self, hook: Option<FrameHook>) -> Self {
        self.on_frame = hook;
        self
    }

    /// Seek back to the start at end-of-stream instead of failing (looping media files).
    pub fn looping(mut self, yes: bool) -> Self {
        self.looping = yes;
        self
    }

    /// An element of the running pipeline, by name — for failure-injection tests.
    pub fn element(&self, name: &str) -> Option<gst::Element> {
        self.pipeline.as_ref()?.by_name(name)
    }
}

impl Unit for PipelineUnit {
    fn start(&mut self) -> Result<(), String> {
        gst::init().map_err(|e| format!("GStreamer init: {e}"))?;
        let pipeline = gst::parse::launch(&self.desc)
            .map_err(|e| format!("bad pipeline: {e}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| "description isn't a pipeline".to_string())?;
        let tap = pipeline
            .by_name("cw-tap")
            .ok_or("pipeline has no `cw-tap` element")?;
        let pad = tap.static_pad("src").ok_or("`cw-tap` has no src pad")?;
        self.frames.store(0, Ordering::Relaxed);
        *self.last_frame.lock().unwrap() = None;
        let (frames, last) = (self.frames.clone(), self.last_frame.clone());
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            frames.fetch_add(1, Ordering::Relaxed);
            *last.lock().unwrap() = Some(Instant::now());
            gst::PadProbeReturn::Ok
        });
        if let Some(out) = pipeline
            .by_name("cw-out")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        {
            // A pipeline that hands over DMA-BUFs offers VideoMeta (per-plane offsets and
            // strides) to whatever feeds its appsink: VA only exports to a peer that takes it.
            // Other pipelines keep their buffers as they were.
            if self.desc.contains("(memory:DMABuf)")
                && let Some(pad) = out.static_pad("sink")
            {
                pad.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, |_, info| {
                    if let Some(q) = info.query_mut()
                        && let gst::QueryViewMut::Allocation(a) = q.view_mut()
                    {
                        a.add_allocation_meta::<gstreamer_video::VideoMeta>(None);
                    }
                    gst::PadProbeReturn::Ok
                });
            }
            let (mailbox, hook) = (self.mailbox.clone(), self.on_frame.clone());
            out.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        if let Ok(sample) = sink.pull_sample() {
                            match &hook {
                                Some(hook) => hook(sample),
                                None => *mailbox.lock().unwrap() = Some(sample),
                            }
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
        }
        if let Some(setup) = &self.setup {
            setup(&pipeline)?;
        }
        // Inter audio channels keep a bounded delay (#615).
        crate::inter_audio::watch(pipeline.upcast_ref());
        share_va_display(&pipeline);
        if let Err(e) = pipeline.set_state(gst::State::Playing) {
            // Half-started elements hold devices, sockets and threads. Dropped short of NULL,
            // they're never released: a source retried every few seconds runs the process
            // out of file descriptors.
            let _ = pipeline.set_state(gst::State::Null);
            return Err(format!("won't play: {e}"));
        }
        self.pipeline = Some(pipeline);
        self.started = Some(Instant::now());
        self.window = None;
        self.fps = None;
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(p) = self.pipeline.take() {
            let _ = p.set_state(gst::State::Null);
        }
        // A stopped source shows nothing rather than its last frame forever.
        *self.mailbox.lock().unwrap() = None;
        self.started = None;
    }

    fn health(&mut self) -> UnitHealth {
        let Some(pipeline) = &self.pipeline else {
            return UnitHealth::Failed("not running".into());
        };
        if let Some(msg) = pipeline
            .bus()
            .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]))
        {
            return match msg.view() {
                gst::MessageView::Error(e) => UnitHealth::Failed(match e.debug() {
                    Some(d) => format!("{} ({d})", e.error()),
                    None => e.error().to_string(),
                }),
                _ if self.looping => match pipeline.seek_simple(
                    gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                    gst::ClockTime::ZERO,
                ) {
                    Ok(()) => UnitHealth::Live { fps: self.fps },
                    Err(e) => UnitHealth::Failed(format!("couldn't loop: {e}")),
                },
                _ => UnitHealth::Failed("stream ended".into()),
            };
        }
        let now = Instant::now();
        let frames = self.frames.load(Ordering::Relaxed);
        let last = *self.last_frame.lock().unwrap();
        let started = self.started.unwrap_or(now);
        match last {
            None if now.duration_since(started) < self.stall_after => UnitHealth::Starting,
            None => UnitHealth::Stalled,
            Some(t) if now.duration_since(t) >= self.stall_after => UnitHealth::Stalled,
            Some(_) => {
                // Re-measure over windows of at least half a second; report the latest value.
                match self.window {
                    Some((t, n)) if now.duration_since(t) >= Duration::from_millis(500) => {
                        self.fps = Some((frames - n) as f32 / now.duration_since(t).as_secs_f32());
                        self.window = Some((now, frames));
                    }
                    Some(_) => {}
                    None => self.window = Some((now, frames)),
                }
                let fps = self.fps;
                UnitHealth::Live { fps }
            }
        }
    }
}

impl Drop for PipelineUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;

    const BARS: &str = "videotestsrc is-live=true ! video/x-raw,width=320,height=180,framerate=30/1 \
                        ! identity name=cw-tap silent=true ! fakesink name=sink sync=true";

    fn wait_live(u: &mut PipelineUnit) -> UnitHealth {
        let t0 = Instant::now();
        loop {
            let h = u.health();
            if matches!(h, UnitHealth::Live { fps: Some(_) })
                || t0.elapsed() > Duration::from_secs(5)
            {
                return h;
            }
            sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn test_pattern_goes_live_at_its_frame_rate() {
        let mut u = PipelineUnit::new(BARS, Duration::from_secs(2));
        u.start().unwrap();
        // Wait until it's live and measuring, then read one steady 2 s window:
        // fixed sleeps from start read a warm-up window on a slow runner.
        assert!(matches!(
            wait_live(&mut u),
            UnitHealth::Live { fps: Some(_) }
        ));
        sleep(Duration::from_millis(2000));
        match u.health() {
            UnitHealth::Live { fps: Some(f) } => assert!((25.0..=35.0).contains(&f), "fps {f}"),
            h => panic!("expected live, got {h:?}"),
        }
        u.stop();
    }

    #[test]
    fn a_bus_error_fails_the_unit() {
        let mut u = PipelineUnit::new(BARS, Duration::from_secs(2));
        u.start().unwrap();
        assert!(matches!(wait_live(&mut u), UnitHealth::Live { .. }));
        let sink = u.element("sink").unwrap();
        gst::element_error!(
            sink,
            gst::ResourceError::Write,
            ("injected failure"),
            ["from the test"]
        );
        sleep(Duration::from_millis(100));
        let h = u.health();
        assert!(
            matches!(&h, UnitHealth::Failed(m) if m.contains("injected failure") && m.contains("from the test")),
            "{h:?}"
        );
    }

    #[test]
    fn no_frames_means_stalled() {
        let mut u = PipelineUnit::new(BARS, Duration::from_millis(500));
        u.start().unwrap();
        assert!(matches!(wait_live(&mut u), UnitHealth::Live { .. }));
        // Hold every buffer upstream of the tap: the pipeline runs, nothing arrives.
        let src_pad = u.element("cw-tap").unwrap().static_pad("sink").unwrap();
        let probe = src_pad
            .add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop)
            .unwrap();
        sleep(Duration::from_millis(900));
        assert_eq!(u.health(), UnitHealth::Stalled);
        src_pad.remove_probe(probe);
        sleep(Duration::from_millis(300));
        assert!(
            matches!(u.health(), UnitHealth::Live { .. }),
            "recovers when frames return"
        );
    }

    #[test]
    fn a_bad_description_fails_to_start() {
        let mut u = PipelineUnit::new("nonexistentelement ! fakesink", Duration::from_secs(1));
        assert!(u.start().unwrap_err().contains("bad pipeline"));
    }

    #[test]
    fn a_pipeline_that_wont_play_is_torn_down() {
        let seen: Arc<Mutex<Option<gst::Pipeline>>> = Arc::default();
        let keep = seen.clone();
        let mut u = PipelineUnit::new(
            "filesrc location=/nonexistent/castwright-test ! identity name=cw-tap ! fakesink",
            Duration::from_secs(1),
        )
        .with_setup(Box::new(move |p| {
            *keep.lock().unwrap() = Some(p.clone());
            Ok(())
        }));
        assert!(u.start().unwrap_err().contains("won't play"));
        let p = seen.lock().unwrap().take().unwrap();
        assert_eq!(p.current_state(), gst::State::Null);
        for e in p.iterate_recurse().into_iter().flatten() {
            assert_eq!(e.current_state(), gst::State::Null, "{}", e.name());
        }
    }

    #[test]
    fn a_pipeline_without_a_tap_is_refused() {
        let mut u = PipelineUnit::new("videotestsrc ! fakesink", Duration::from_secs(1));
        assert!(u.start().unwrap_err().contains("cw-tap"));
    }
}
