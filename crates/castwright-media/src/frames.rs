// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where each source's latest frame lives, so the compositor (a separate pipeline) can pick it
//! up without sharing fate with the source: a GStreamer mailbox for pipeline sources, the
//! shared-memory file for browser sources. And the VA display shared by every pipeline, so
//! VA frames cross pipelines without a copy.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use gstreamer as gst;
use gstreamer::prelude::*;

/// A source pipeline's latest frame. Holds one sample; the source overwrites it.
pub type Mailbox = Arc<Mutex<Option<gst::Sample>>>;

/// Called with each new frame instead of putting it in the mailbox: a source host sends its
/// frames to the engine this way.
pub type FrameHook = Arc<dyn Fn(gst::Sample) + Send + Sync>;

/// Where to read one source's frames.
#[derive(Clone)]
pub enum FrameSource {
    Mailbox(Mailbox),
    /// A browser view's shared-memory frame file.
    Shm(PathBuf),
    /// A browser view painted on the GPU (castwright/castwright#431): frames copied on the
    /// compositor's GPU, or through the frame file when the helper paints on the CPU.
    #[cfg(unix)]
    BrowserGpu {
        shm: PathBuf,
        feed: Arc<crate::browser_gpu::GpuFeed>,
    },
}

/// Source id → where its frames are. Filled as source units are built.
#[derive(Default)]
pub struct FrameRegistry {
    sources: Mutex<BTreeMap<String, FrameSource>>,
    /// The running compositor's GPU, lent to GPU-painted browser views.
    #[cfg(unix)]
    copier: Arc<crate::browser_gpu::CopierSlot>,
}

impl FrameRegistry {
    pub fn insert(&self, id: &str, src: FrameSource) {
        self.sources.lock().unwrap().insert(id.into(), src);
    }
    pub fn get(&self, id: &str) -> Option<FrameSource> {
        self.sources.lock().unwrap().get(id).cloned()
    }

    /// Where the running compositor lends out its GPU, for GPU-painted browser views.
    #[cfg(unix)]
    pub fn copier(&self) -> Arc<crate::browser_gpu::CopierSlot> {
        self.copier.clone()
    }
}

const VA_DISPLAY: &str = "gst.va.display.handle";

fn shared_va() -> &'static Mutex<Option<gst::Context>> {
    static CTX: OnceLock<Mutex<Option<gst::Context>>> = OnceLock::new();
    CTX.get_or_init(Default::default)
}

/// Make `pipeline` use (and publish) the process-wide VA display. VA buffers only mean
/// something on the display that made them; sharing one lets a source pipeline's frames go
/// straight into the compositor pipeline.
pub fn share_va_display(pipeline: &gst::Pipeline) {
    if let Some(ctx) = shared_va().lock().unwrap().clone() {
        pipeline.set_context(&ctx);
    }
    let Some(bus) = pipeline.bus() else { return };
    bus.set_sync_handler(|_, msg| {
        match msg.view() {
            gst::MessageView::NeedContext(nc) if nc.context_type() == VA_DISPLAY => {
                if let Some(ctx) = shared_va().lock().unwrap().clone()
                    && let Some(el) = msg.src().and_then(|s| s.downcast_ref::<gst::Element>())
                {
                    el.set_context(&ctx);
                }
            }
            gst::MessageView::HaveContext(hc) if hc.context().context_type() == VA_DISPLAY => {
                let mut shared = shared_va().lock().unwrap();
                if shared.is_none() {
                    *shared = Some(hc.context());
                }
            }
            _ => {}
        }
        gst::BusSyncReply::Pass
    });
}

/// The VA display context every pipeline shares, if one has been made yet.
pub fn shared_va_context() -> Option<gst::Context> {
    shared_va().lock().unwrap().clone()
}

/// Make `ctx` the shared VA display context unless one already exists. Returns the one in
/// effect.
pub fn share_va_context(ctx: gst::Context) -> gst::Context {
    shared_va().lock().unwrap().get_or_insert(ctx).clone()
}

/// The program at one size, for encoders: the compositor publishes each frame, encoders wait
/// for the next. Frames can be DMA-BUFs (VA-allocated, encoded with no copy) or system memory.
#[derive(Default)]
pub struct ProgramFeed {
    /// The last few frames, numbered: frames finished together all reach the encoders.
    recent: Mutex<(u64, std::collections::VecDeque<gst::Sample>)>,
    cv: std::sync::Condvar,
}

/// Frames a feed keeps for a reader that's a little behind.
const FEED_DEPTH: usize = 2;

impl ProgramFeed {
    pub fn publish(&self, sample: gst::Sample) {
        let mut l = self.recent.lock().unwrap();
        l.0 += 1;
        if l.1.len() == FEED_DEPTH {
            l.1.pop_front();
        }
        l.1.push_back(sample);
        self.cv.notify_all();
    }

    /// The oldest frame still kept after number `seen`, waiting up to `timeout` for one.
    pub fn next_after(
        &self,
        seen: u64,
        timeout: std::time::Duration,
    ) -> Option<(u64, gst::Sample)> {
        let l = self.recent.lock().unwrap();
        let (l, _) = self
            .cv
            .wait_timeout_while(l, timeout, |l| l.0 <= seen)
            .unwrap();
        let (last, kept) = (l.0, l.1.len() as u64);
        if last <= seen {
            return None;
        }
        let first = last + 1 - kept;
        let n = (seen + 1).max(first);
        Some((n, l.1[(n - first) as usize].clone()))
    }
}

/// One [`ProgramFeed`] per output size. One per engine.
#[derive(Default)]
pub struct ProgramFeeds(Mutex<BTreeMap<(u32, u32), Arc<ProgramFeed>>>);

impl ProgramFeeds {
    pub fn get(&self, width: u32, height: u32) -> Arc<ProgramFeed> {
        self.0
            .lock()
            .unwrap()
            .entry((width, height))
            .or_default()
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sample(n: u64) -> gst::Sample {
        let mut buf = gst::Buffer::new();
        buf.get_mut()
            .unwrap()
            .set_pts(gst::ClockTime::from_nseconds(n));
        gst::Sample::builder().buffer(&buf).build()
    }

    fn pts(s: &gst::Sample) -> u64 {
        s.buffer().unwrap().pts().unwrap().nseconds()
    }

    #[test]
    fn frames_finished_together_all_reach_a_reader() {
        gst::init().unwrap();
        let feed = ProgramFeed::default();
        let wait = Duration::from_millis(10);
        assert!(feed.next_after(0, wait).is_none());
        feed.publish(sample(10));
        feed.publish(sample(20));
        let (n, s) = feed.next_after(0, wait).unwrap();
        assert_eq!((n, pts(&s)), (1, 10));
        let (n, s) = feed.next_after(n, wait).unwrap();
        assert_eq!((n, pts(&s)), (2, 20));
        assert!(feed.next_after(n, wait).is_none());
    }

    #[test]
    fn a_reader_far_behind_skips_to_the_oldest_frame_kept() {
        gst::init().unwrap();
        let feed = ProgramFeed::default();
        for i in 1..=10 {
            feed.publish(sample(i));
        }
        let (n, s) = feed.next_after(0, Duration::ZERO).unwrap();
        assert_eq!((n, pts(&s)), (9, 9));
    }
}
