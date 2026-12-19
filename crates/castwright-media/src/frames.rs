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

/// Holds a source's frames `delay` before they reach its mailbox (`video_delay_ms`,
/// castwright#675), so a camera whose picture arrives ahead of its audio lines up with it.
/// Frames go in as they arrive; a thread puts each in the mailbox once it's due. Frames are
/// copied on the way in: a host's ring has room for only a few, and holding them in place
/// would stall the camera.
pub struct DelayLine {
    tx: Option<std::sync::mpsc::Sender<(std::time::Instant, gst::Sample)>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// The most frames a delay line holds: 2 s at 120 fps. Past it the oldest is shown early.
const DELAY_DEPTH: usize = 240;

impl DelayLine {
    /// Start holding frames `delay` for `mailbox`. The thread ends when the line is dropped.
    pub fn new(name: &str, mailbox: Mailbox, delay: std::time::Duration) -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<(std::time::Instant, gst::Sample)>();
        let thread = std::thread::Builder::new()
            .name(format!("cw-delay-{name}"))
            .spawn(move || {
                use std::sync::mpsc::RecvTimeoutError;
                let mut held: std::collections::VecDeque<(std::time::Instant, gst::Sample)> =
                    std::collections::VecDeque::new();
                loop {
                    let now = std::time::Instant::now();
                    let mut due = None;
                    while held.front().is_some_and(|(at, _)| *at <= now) {
                        due = held.pop_front().map(|(_, s)| s);
                    }
                    if let Some(s) = due {
                        *mailbox.lock().unwrap() = Some(s);
                    }
                    let wait = held
                        .front()
                        .map_or(std::time::Duration::from_secs(1), |(at, _)| {
                            at.saturating_duration_since(now)
                        });
                    match rx.recv_timeout(wait) {
                        Ok((arrived, s)) => {
                            if held.len() == DELAY_DEPTH
                                && let Some((_, s)) = held.pop_front()
                            {
                                *mailbox.lock().unwrap() = Some(s);
                            }
                            held.push_back((arrived + delay, s));
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    /// Hold `sample`, copied out of whatever memory it came in, from now.
    pub fn push(&self, sample: &gst::Sample) -> Result<(), String> {
        let buffer = sample.buffer().ok_or("a frame with no buffer")?;
        let copy = buffer.copy_deep().map_err(|e| e.to_string())?;
        let caps = sample.caps_owned();
        let mut b = gst::Sample::builder().buffer(&copy);
        if let Some(caps) = &caps {
            b = b.caps(caps);
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send((std::time::Instant::now(), b.build()));
        }
        Ok(())
    }
}

impl Drop for DelayLine {
    /// Frames still held are dropped, and none reaches the mailbox after this returns: a
    /// stopped source's mailbox is cleared right after its reader (and its line) goes.
    fn drop(&mut self) {
        self.tx.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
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
    fn a_delay_line_shows_each_frame_only_once_its_delay_is_up() {
        gst::init().unwrap();
        let delay = Duration::from_millis(300);
        let mailbox = Mailbox::default();
        let line = DelayLine::new("t", mailbox.clone(), delay).unwrap();
        let shown = |n| {
            mailbox
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| pts(s) >= n)
        };
        // Polled, not slept to a mark: a loaded runner oversleeps, but a frame shown before
        // it's due is always wrong.
        let wait_for = |n| {
            let end = std::time::Instant::now() + Duration::from_secs(5);
            while !shown(n) && std::time::Instant::now() < end {
                std::thread::sleep(Duration::from_millis(2));
            }
            std::time::Instant::now()
        };
        let first = std::time::Instant::now();
        line.push(&sample(1)).unwrap();
        let second = std::time::Instant::now();
        line.push(&sample(2)).unwrap();
        let at1 = wait_for(1);
        assert!(at1 - first >= delay, "frame 1 after {:?}", at1 - first);
        let at2 = wait_for(2);
        assert!(at2 - second >= delay, "frame 2 after {:?}", at2 - second);
        assert_eq!(pts(mailbox.lock().unwrap().as_ref().unwrap()), 2);
    }

    #[test]
    fn a_dropped_delay_line_shows_nothing_more() {
        gst::init().unwrap();
        let mailbox = Mailbox::default();
        let line = DelayLine::new("t", mailbox.clone(), Duration::from_millis(50)).unwrap();
        line.push(&sample(1)).unwrap();
        drop(line);
        std::thread::sleep(Duration::from_millis(120));
        assert!(mailbox.lock().unwrap().is_none());
    }

    #[test]
    fn a_delay_line_holds_a_copy_not_the_frame_it_was_given() {
        gst::init().unwrap();
        let mailbox = Mailbox::default();
        let line = DelayLine::new("t", mailbox.clone(), Duration::from_millis(10)).unwrap();
        let given = sample(7);
        line.push(&given).unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while mailbox.lock().unwrap().is_none() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
        }
        let shown = mailbox
            .lock()
            .unwrap()
            .clone()
            .expect("the frame, once due");
        assert_eq!(pts(&shown), 7);
        assert_ne!(
            shown.buffer().unwrap().as_ptr(),
            given.buffer().unwrap().as_ptr(),
            "the ring's slot must be free to go back to the camera"
        );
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
