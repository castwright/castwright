// SPDX-License-Identifier: AGPL-3.0-or-later
//! The engine's end of GPU-painted browser views (castwright/castwright#431): a [`GpuFeed`]
//! per view takes each DMA-BUF the helper hands over, copies it on the compositor's GPU into a
//! texture of the engine's own, and holds that for the compositor and for stills.
//!
//! The copy happens on the view's socket thread ([`crate::browser`]), with the compositor's
//! [`FrameCopier`], which the render thread lends out through [`CopierSlot`] while it runs.
//! The helper waits for the copy before it lets CEF reuse the buffer. Until the compositor is
//! running, frames are dropped (acked at once).
//!
//! CEF cycles a small pool of buffers per view, so each buffer is imported once and kept
//! ([`ImportCache`], keyed by the buffer's identity and layout); a resize drops the old size's
//! imports. A frame that fails to import or copy is dropped, and the view keeps its last good
//! frame. Frames are only refused — which sends the helper back to the CPU — when the GPU
//! can't take them at all (no DMA-BUF import, a format or layout it can't read) or when a view
//! has gone [`GIVE_UP_AFTER`] without a single good copy while frames kept failing.
//!
//! Before a view shows its page it shows the [`crate::browser::calibration`] pattern, and the
//! feed checks the copy of it cell by cell (never showing it). A buffer layout read wrong —
//! CEF's implicit-modifier buffers are tiled on radeonsi, and were first read as linear rows —
//! fails that check, and the view moves to the CPU helper before a wrong frame reaches the
//! program.

// DMA-BUF imports are Linux's: elsewhere every frame is refused and the copying parts sit
// unused.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::os::fd::BorrowedFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_compositor::{CopySource, FrameCopier, SourceTexture};
use castwright_core::browser_gpu::{self as wire, AckStatus, GpuFrame};

use crate::browser::GpuFrameSink;

/// Where the running compositor lends out its GPU. Empty while it isn't running.
pub type CopierSlot = Mutex<Option<Arc<FrameCopier>>>;

/// The engine's share of a frame's time: waiting for CEF's writes, importing, and copying
/// together. The helper gives up waiting at [`wire::ACK_TIMEOUT`] (100 ms) anyway.
const FRAME_BUDGET: Duration = Duration::from_millis(90);
/// The most of [`FRAME_BUDGET`] spent waiting for CEF's own writes to the buffer to land. At
/// 15 ms, three of the bench's 1080p frames were dropped in a round on its busy GFX ring;
/// whatever this leaves is the copy's.
const WRITE_FENCE_TIMEOUT: Duration = Duration::from_millis(45);
/// The copy gets at least this, however long the fence took.
const MIN_COPY_TIME: Duration = Duration::from_millis(10);
/// A view that has gone this long without a good copy, with at least [`GIVE_UP_FAILURES`]
/// failures meanwhile, has its frames refused: the GPU path isn't working for it.
pub const GIVE_UP_AFTER: Duration = Duration::from_secs(5);
const GIVE_UP_FAILURES: u32 = 20;
/// Buffers kept imported per view. CEF cycles a few; more than this means it isn't reusing
/// them, and the oldest import is let go.
const MAX_IMPORTED: usize = 6;

/// Whether a view's GPU frames should be refused: failing for a while with no good copy.
/// `ok_or_first_failure` is the last good copy, or the first failure if there never was one.
pub fn give_up(failures: u32, ok_or_first_failure: Instant, now: Instant) -> bool {
    failures >= GIVE_UP_FAILURES && now.duration_since(ok_or_first_failure) >= GIVE_UP_AFTER
}

/// One CEF buffer as imported: which buffer (`st_dev`, `st_ino` of the DMA-BUF) and its layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferKey {
    pub dev: u64,
    pub ino: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub offset: u32,
}

/// Imported buffers, most recently used last. A frame of a new size drops every import of the
/// old one; past `cap`, the least recently used goes. Dropping an import releases its Vulkan
/// image and memory, and with them the engine's hold on CEF's buffer.
pub struct ImportCache<V> {
    entries: Vec<(BufferKey, V)>,
    cap: usize,
    size: Option<(u32, u32)>,
    /// Imports made, ever: compared with frames, it says whether CEF reuses its buffers.
    pub imports: u64,
}

impl<V> ImportCache<V> {
    pub fn new(cap: usize) -> Self {
        Self {
            entries: Vec::new(),
            cap: cap.max(1),
            size: None,
            imports: 0,
        }
    }

    /// The import for `key`, made with `import` if there isn't one. A failed import isn't kept.
    pub fn get_or_import<E>(
        &mut self,
        key: BufferKey,
        import: impl FnOnce() -> Result<V, E>,
    ) -> Result<&V, E> {
        if self.size != Some((key.width, key.height)) {
            self.entries.clear();
            self.size = Some((key.width, key.height));
        }
        match self.entries.iter().position(|(k, _)| *k == key) {
            Some(i) => {
                let e = self.entries.remove(i);
                self.entries.push(e);
            }
            None => {
                let v = import()?;
                self.imports += 1;
                if self.entries.len() >= self.cap {
                    self.entries.remove(0);
                }
                self.entries.push((key, v));
            }
        }
        Ok(&self.entries.last().expect("just pushed").1)
    }

    /// Forget one buffer (its copy failed: import it afresh next time).
    pub fn remove(&mut self, key: &BufferKey) {
        self.entries.retain(|(k, _)| k != key);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.size = None;
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The latest copied frame: which GPU it's on, the texture, and a number that changes with
/// every frame.
type Latest = (Arc<FrameCopier>, Arc<SourceTexture>, u64);

/// One GPU-painted view's frames on the engine's GPU.
pub struct GpuFeed {
    /// The source's id, for logs.
    id: String,
    copier: Arc<CopierSlot>,
    latest: Mutex<Option<Latest>>,
    /// The socket thread's own state.
    work: Mutex<Work>,
}

struct Work {
    /// The GPU the imports and the texture below were made on.
    copier: Option<Arc<FrameCopier>>,
    imported: ImportCache<CopySource>,
    texture: Option<Arc<SourceTexture>>,
    frames: u64,
    /// Failures since the last good copy, and when the last good copy (or, before any, the
    /// first failure) was.
    failures: u32,
    since: Option<Instant>,
    /// Problems already logged, so each is logged once per view start.
    said: std::collections::BTreeSet<&'static str>,
    /// Whether CEF not reusing its buffers has been logged.
    churn_said: bool,
    /// Whether the view is showing the calibration pattern, and how it went.
    calib: Calib,
}

/// The calibration step ([`crate::browser::calibration`]) as the feed sees it.
#[derive(Debug, Clone, PartialEq)]
enum Calib {
    /// Not calibrating: frames are the page, and shown.
    Off,
    /// Checking each frame against the pattern; none shown.
    Waiting,
    /// The pattern checked out; frames are still the pattern's until the page's view connects.
    Passed,
    Failed(String),
}

impl Default for Work {
    fn default() -> Self {
        Self {
            copier: None,
            imported: ImportCache::new(MAX_IMPORTED),
            texture: None,
            frames: 0,
            failures: 0,
            since: None,
            said: Default::default(),
            churn_said: false,
            calib: Calib::Off,
        }
    }
}

impl GpuFeed {
    pub fn new(id: &str, copier: Arc<CopierSlot>) -> Self {
        Self {
            id: id.into(),
            copier,
            latest: Mutex::new(None),
            work: Mutex::default(),
        }
    }

    /// The latest frame, if it's on `copier`'s GPU (a frame copied on a compositor that has
    /// since restarted is on a GPU device that's gone): the texture, and a number that changes
    /// with each new frame.
    pub fn latest_on(&self, copier: &Arc<FrameCopier>) -> Option<(Arc<SourceTexture>, u64)> {
        let l = self.latest.lock().unwrap();
        let (c, t, n) = l.as_ref()?;
        Arc::ptr_eq(c, copier).then(|| (t.clone(), *n))
    }

    /// The latest frame's size.
    pub fn size(&self) -> Option<(u32, u32)> {
        let l = self.latest.lock().unwrap();
        l.as_ref().map(|(_, t, _)| (t.width(), t.height()))
    }

    /// The latest frame read back to memory as tightly packed BGRA, for stills: (width,
    /// height, pixels). `None` until a frame has been copied.
    pub fn still(&self) -> Option<(u32, u32, Vec<u8>)> {
        let (copier, tex) = {
            let l = self.latest.lock().unwrap();
            let (c, t, _) = l.as_ref()?;
            (c.clone(), t.clone())
        };
        let px = copier.read_bgra(&tex).ok()?;
        Some((tex.width(), tex.height(), px))
    }

    /// Check the frame just copied against the calibration pattern.
    fn check_calibration(&self, w: &mut Work, copier: &FrameCopier) {
        use crate::browser::calibration::{self, Verdict};
        let Some(t) = w.texture.clone() else { return };
        let px = match copier.read_bgra(&t) {
            Ok(px) => px,
            Err(e) => {
                w.calib = Calib::Failed(format!("couldn't read the calibration frame back: {e}"));
                return;
            }
        };
        let id = &self.id;
        match calibration::check(&px, t.width() as usize, t.height() as usize) {
            Verdict::Blank => {}
            Verdict::Matches => {
                eprintln!(
                    "castwright-media: browser source {id}: GPU picture checks out against the calibration pattern ({}×{})",
                    t.width(),
                    t.height()
                );
                w.calib = Calib::Passed;
            }
            Verdict::Wrong { matched, example } => {
                let why = format!(
                    "the GPU picture is WRONG: {:.0}% of the calibration pattern matched ({example}); \
                     the buffer's layout was read wrong",
                    matched * 100.0
                );
                eprintln!("castwright-media: browser source {id}: {why}; moving it to the CPU");
                w.calib = Calib::Failed(why);
            }
        }
    }

    /// Import (once per CEF buffer) and copy one frame into the view's own texture.
    #[cfg(target_os = "linux")]
    fn copy(
        &self,
        w: &mut Work,
        copier: &Arc<FrameCopier>,
        f: &GpuFrame,
        fd: BorrowedFd<'_>,
    ) -> Result<(), String> {
        use castwright_compositor::dmabuf::{self, BgraLayout, Plane};
        let started = Instant::now();
        let layout = match wire::buffer_layout(f.modifier) {
            Some(wire::BufferLayout::Linear) => BgraLayout::Linear,
            Some(wire::BufferLayout::Implicit) => BgraLayout::Implicit,
            None => return Err(format!("modifier {:#x}", f.modifier)),
        };
        // CEF has normally finished drawing by the time it calls back; this only catches a
        // buffer still being written.
        if !dmabuf::wait_written(fd, WRITE_FENCE_TIMEOUT) {
            return Err(format!(
                "CEF's write fence didn't signal within {} ms",
                WRITE_FENCE_TIMEOUT.as_millis()
            ));
        }
        let (dev, ino) = dmabuf::identity(fd).map_err(|e| e.to_string())?;
        let key = BufferKey {
            dev,
            ino,
            width: f.width,
            height: f.height,
            stride: f.stride,
            offset: f.offset,
        };
        // The plane's own stride and offset, never width × 4: CEF pads small views' rows.
        let plane = Plane {
            offset: u64::from(f.offset),
            stride: u64::from(f.stride),
        };
        let allocated = implicit_size(f);
        let src = w
            .imported
            .get_or_import(key, || {
                copier.import_bgra_dmabuf(fd, f.width, f.height, allocated, plane, layout)
            })
            .map_err(|e| e.to_string())?;
        let mut texture = w.texture.take();
        let left = FRAME_BUDGET
            .saturating_sub(started.elapsed())
            .max(MIN_COPY_TIME);
        let r = copier.copy_bgra(src, &mut texture, left);
        w.texture = texture;
        if r.is_err() {
            w.imported.remove(&key);
        }
        r.map_err(|e| e.to_string())
    }

    #[cfg(not(target_os = "linux"))]
    fn copy(
        &self,
        _: &mut Work,
        _: &Arc<FrameCopier>,
        _: &GpuFrame,
        _: BorrowedFd<'_>,
    ) -> Result<(), String> {
        Err("GPU frames are Linux-only".into())
    }
}

impl GpuFrameSink for GpuFeed {
    fn frame(&self, f: &GpuFrame, fd: BorrowedFd<'_>) -> AckStatus {
        let Some(copier) = self.copier.lock().unwrap().clone() else {
            return AckStatus::Dropped; // no compositor yet
        };
        let mut w = self.work.lock().unwrap();
        let id = &self.id;
        let refuse = |w: &mut Work, why: &'static str| {
            if w.said.insert(why) {
                eprintln!("castwright-media: browser source {id}: GPU frames refused: {why}");
            }
            AckStatus::Refused
        };
        if !cfg!(target_os = "linux") || !copier.can_import_dmabuf() {
            return refuse(&mut w, "this GPU can't import DMA-BUFs");
        }
        if f.fourcc != wire::DRM_FORMAT_ARGB8888 {
            return refuse(&mut w, "a pixel format other than BGRA");
        }
        if wire::buffer_layout(f.modifier).is_none() {
            return refuse(
                &mut w,
                "an explicitly tiled or compressed buffer (only linear and implicit import)",
            );
        }
        if matches!(w.calib, Calib::Failed(_)) {
            return AckStatus::Dropped; // on its way to the CPU helper
        }
        if !w.copier.as_ref().is_some_and(|c| Arc::ptr_eq(c, &copier)) {
            // A new compositor, on a new device: start over on it.
            w.imported.clear();
            w.texture = None;
            w.copier = Some(copier.clone());
        }
        // Before the first import, so a driver that takes the engine down with it (#852) still
        // leaves the buffer's shape in the log.
        if w.frames == 0 && w.said.insert("first frame") {
            eprintln!(
                "castwright-media: browser source {id}: first GPU frame {}×{} in a {}×{} buffer, \
                 stride {}, offset {}, modifier {:#x}",
                f.width, f.height, f.coded_width, f.coded_height, f.stride, f.offset, f.modifier
            );
        }
        let now = Instant::now();
        match self.copy(&mut w, &copier, f, fd) {
            Ok(()) => {
                if w.failures > 0 {
                    eprintln!(
                        "castwright-media: browser source {id}: GPU frames copying again after {} failed",
                        w.failures
                    );
                }
                w.failures = 0;
                w.since = Some(now);
                w.frames += 1;
                if w.frames == 1 {
                    eprintln!(
                        "castwright-media: browser source {id} on the GPU: {}×{} BGRA, stride {}, modifier {:#x}",
                        f.width, f.height, f.stride, f.modifier
                    );
                }
                // A buffer imported for most frames: CEF isn't cycling a pool, so every frame
                // pays for an import. Worth knowing when reading VRAM and CPU numbers.
                if !w.churn_said && w.frames >= 300 && w.imported.imports * 2 > w.frames {
                    w.churn_said = true;
                    eprintln!(
                        "castwright-media: browser source {id}: {} imports for {} GPU frames; CEF isn't reusing its buffers",
                        w.imported.imports, w.frames
                    );
                }
                // The pattern is checked, never shown; nor is anything before the page's own
                // view connects.
                match w.calib {
                    Calib::Off => {}
                    Calib::Waiting => {
                        self.check_calibration(&mut w, &copier);
                        return AckStatus::Copied;
                    }
                    Calib::Passed | Calib::Failed(_) => return AckStatus::Copied,
                }
                let t = w.texture.clone().expect("a copy makes the texture");
                *self.latest.lock().unwrap() = Some((copier, t, w.frames));
                AckStatus::Copied
            }
            Err(e) => {
                w.failures += 1;
                let since = *w.since.get_or_insert(now);
                // The first failure in a run, then every 50th: with the reason each time.
                if w.failures == 1 || w.failures.is_multiple_of(50) {
                    eprintln!(
                        "castwright-media: browser source {id}: GPU frame dropped ({} in a row): {e} \
                         [frame {}×{} in a {}×{} buffer, stride {}, offset {}, modifier {:#x}]",
                        w.failures,
                        f.width,
                        f.height,
                        f.coded_width,
                        f.coded_height,
                        f.stride,
                        f.offset,
                        f.modifier
                    );
                }
                if give_up(w.failures, since, now) {
                    eprintln!("castwright-media: browser source {id}: last GPU frame error: {e}");
                    refuse(&mut w, "GPU frames keep failing to import or copy")
                } else {
                    AckStatus::Dropped
                }
            }
        }
    }

    fn reset(&self) {
        let mut w = self.work.lock().unwrap();
        w.imported.clear();
        w.failures = 0;
        w.since = None;
        w.frames = 0;
        w.said.clear();
        w.churn_said = false;
        w.calib = Calib::Off;
        *self.latest.lock().unwrap() = None;
    }

    fn calibrate(&self) {
        self.work.lock().unwrap().calib = Calib::Waiting;
    }

    fn calibration(&self) -> crate::browser::Calibration {
        use crate::browser::Calibration;
        match &self.work.lock().unwrap().calib {
            Calib::Off | Calib::Passed => Calibration::Passed,
            Calib::Waiting => Calibration::Waiting,
            Calib::Failed(why) => Calibration::Failed(why.clone()),
        }
    }

    fn connected(&self) {
        // After a passed calibration, the next connection is the page's own view.
        let mut w = self.work.lock().unwrap();
        if w.calib == Calib::Passed {
            w.calib = Calib::Off;
        }
    }
}

/// The size to make an implicit-layout image at: the size CEF allocated the buffer at, its
/// coded size, or the frame's own if it didn't say. radv reads the buffer's size from the
/// metadata attached to it and, on GFX10 and newer, wants the image to match exactly. A
/// mismatch fails inside `vkAllocateMemory`, and Mesa 26.0 frees the buffer twice on that path,
/// so a wrong size crashes the engine instead of dropping a frame (#852). Never the stride:
/// CEF pads a small view's rows (400 px at 1664 bytes) without making the buffer any wider.
fn implicit_size(f: &GpuFrame) -> (u32, u32) {
    let or = |coded: u32, frame: u32| if coded > 0 { coded } else { frame };
    (
        or(f.coded_width, f.width).max(f.width),
        or(f.coded_height, f.height).max(f.height),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;

    fn gpu() -> Option<castwright_compositor::Gpu> {
        match castwright_compositor::Gpu::new() {
            Ok(g) => Some(g),
            Err(e) if std::env::var_os("CW_REQUIRE_GPU").is_some() => panic!("{e}"),
            Err(e) => {
                eprintln!("skipping: {e}");
                None
            }
        }
    }

    fn bgra_frame() -> GpuFrame {
        GpuFrame {
            frame: 1,
            width: 4,
            height: 2,
            stride: 16,
            size: 32,
            modifier: wire::MOD_INVALID,
            fourcc: wire::DRM_FORMAT_ARGB8888,
            ..Default::default()
        }
    }

    #[test]
    fn implicit_images_take_the_coded_size_never_the_stride() {
        // The 400×140 card from #852: rows padded to 1664 bytes, buffer still 400 wide.
        let card = GpuFrame {
            width: 400,
            height: 140,
            stride: 1664,
            coded_width: 400,
            coded_height: 140,
            ..bgra_frame()
        };
        assert_eq!(implicit_size(&card), (400, 140));
        // CEF rounded the buffer up and said so.
        let rounded = GpuFrame {
            coded_width: 512,
            coded_height: 144,
            ..card
        };
        assert_eq!(implicit_size(&rounded), (512, 144));
        // CEF didn't say: the frame's own size, still not the stride.
        let unsaid = GpuFrame {
            coded_width: 0,
            coded_height: 0,
            ..card
        };
        assert_eq!(implicit_size(&unsaid), (400, 140));
    }

    #[test]
    fn a_gpu_that_cant_import_refuses_frames() {
        let Some(gpu) = gpu() else { return };
        let copier = gpu.frame_copier();
        if copier.can_import_dmabuf() {
            return; // Vulkan with DMA-BUF import: the bench's case, tested there
        }
        let slot: Arc<CopierSlot> = Arc::new(Mutex::new(Some(Arc::new(copier))));
        let feed = GpuFeed::new("test", slot);
        let f = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(feed.frame(&bgra_frame(), f.as_fd()), AckStatus::Refused);
    }

    #[test]
    fn a_frame_from_a_gone_compositor_isnt_drawn_but_still_reads_back() {
        let Some(gpu) = gpu() else { return };
        let copier = Arc::new(gpu.frame_copier());
        let px: Vec<u8> = (0..32).collect();
        let src = copier.source_from_bgra(4, 2, &px).unwrap();
        let mut tex = None;
        copier
            .copy_bgra(&src, &mut tex, Duration::from_secs(5))
            .unwrap();
        let feed = GpuFeed::new("test", Arc::default());
        *feed.latest.lock().unwrap() = Some((copier.clone(), tex.unwrap(), 1));
        assert!(feed.latest_on(&copier).is_some());
        // Another compositor (a restart, a new device) doesn't draw this one's texture.
        let other = Arc::new(gpu.frame_copier());
        assert!(feed.latest_on(&other).is_none());
        assert_eq!(feed.size(), Some((4, 2)));
        assert_eq!(feed.still(), Some((4, 2, px)));
        feed.reset();
        assert!(feed.still().is_none());
    }

    fn key(ino: u64, width: u32) -> BufferKey {
        BufferKey {
            dev: 1,
            ino,
            width,
            height: 100,
            stride: width * 4,
            offset: 0,
        }
    }

    #[test]
    fn a_buffer_that_comes_round_again_is_imported_once() {
        let mut c = ImportCache::new(4);
        let mut made = 0;
        for _ in 0..3 {
            for ino in [10, 11, 12] {
                let v = c
                    .get_or_import(key(ino, 400), || {
                        made += 1;
                        Ok::<_, ()>(ino)
                    })
                    .unwrap();
                assert_eq!(*v, ino);
            }
        }
        assert_eq!(made, 3);
        assert_eq!(c.imports, 3);
        assert_eq!(c.len(), 3);
    }

    #[test]
    fn a_resize_drops_the_old_sizes_imports() {
        let mut c = ImportCache::new(4);
        c.get_or_import(key(10, 400), || Ok::<_, ()>(1)).unwrap();
        c.get_or_import(key(11, 400), || Ok::<_, ()>(2)).unwrap();
        c.get_or_import(key(20, 800), || Ok::<_, ()>(3)).unwrap();
        assert_eq!(c.len(), 1);
        // Back at the old size, its buffers are imported afresh.
        let mut made = false;
        c.get_or_import(key(10, 400), || {
            made = true;
            Ok::<_, ()>(4)
        })
        .unwrap();
        assert!(made);
    }

    #[test]
    fn past_the_cap_the_least_recently_used_import_goes() {
        let mut c = ImportCache::new(2);
        c.get_or_import(key(1, 400), || Ok::<_, ()>(1)).unwrap();
        c.get_or_import(key(2, 400), || Ok::<_, ()>(2)).unwrap();
        c.get_or_import(key(1, 400), || Ok::<_, ()>(0)).unwrap(); // 1 is used again
        c.get_or_import(key(3, 400), || Ok::<_, ()>(3)).unwrap(); // 2 goes
        let mut made = Vec::new();
        for ino in [1, 3, 2] {
            c.get_or_import(key(ino, 400), || {
                made.push(ino);
                Ok::<_, ()>(ino)
            })
            .unwrap();
        }
        assert_eq!(made, vec![2]);
    }

    #[test]
    fn a_failed_import_isnt_kept_and_a_failed_copy_is_forgotten() {
        let mut c: ImportCache<u64> = ImportCache::new(4);
        assert!(c.get_or_import(key(1, 400), || Err("Unexpected")).is_err());
        assert!(c.is_empty());
        c.get_or_import(key(1, 400), || Ok::<_, ()>(1)).unwrap();
        c.remove(&key(1, 400));
        assert!(c.is_empty());
    }

    #[test]
    fn a_stray_failure_is_dropped_only_a_long_run_of_them_refused() {
        let t0 = Instant::now();
        // One import failing among good frames (the bench's 400×200 view): never refused.
        assert!(!give_up(1, t0, t0));
        assert!(!give_up(3, t0, t0 + Duration::from_millis(200)));
        // Many failures in a short burst (a busy GPU for a moment): still dropped.
        assert!(!give_up(100, t0, t0 + Duration::from_secs(1)));
        // A few failures spread over a long time: dropped.
        assert!(!give_up(5, t0, t0 + Duration::from_secs(60)));
        // Failing for seconds on end, no good copy: refused.
        assert!(give_up(GIVE_UP_FAILURES, t0, t0 + GIVE_UP_AFTER));
    }

    #[test]
    fn the_pattern_is_checked_never_shown_and_a_wrong_one_moves_the_source() {
        use crate::browser::{Calibration, GpuFrameSink, calibration};
        let Some(gpu) = gpu() else { return };
        let copier = Arc::new(gpu.frame_copier());
        let (w, h) = (256u32, 128u32);
        let feed = GpuFeed::new("test", Arc::default());
        let copied = |pic: &[u8]| {
            let src = copier.source_from_bgra(w, h, pic).unwrap();
            let mut tex = None;
            copier
                .copy_bgra(&src, &mut tex, Duration::from_secs(5))
                .unwrap();
            Work {
                texture: tex,
                frames: 1,
                calib: Calib::Waiting,
                ..Default::default()
            }
        };
        // Not drawn yet: keep waiting.
        let mut blank = copied(&vec![0; (w * h * 4) as usize]);
        feed.check_calibration(&mut blank, &copier);
        assert_eq!(blank.calib, Calib::Waiting);
        // Drawn right: passed.
        let pattern = calibration::render(w as usize, h as usize);
        let mut right = copied(&pattern);
        feed.check_calibration(&mut right, &copier);
        assert_eq!(right.calib, Calib::Passed);
        // Read as rows from a tiled buffer: failed, and the source asks for the CPU.
        let mut wrong = pattern.clone();
        for (i, chunk) in wrong.chunks_mut(64 * 4).enumerate() {
            chunk.rotate_left((i % 7) * 4 * 8); // rows out of place, as a misread layout puts them
        }
        let mut bad = copied(&wrong);
        feed.check_calibration(&mut bad, &copier);
        assert!(matches!(bad.calib, Calib::Failed(_)), "{:?}", bad.calib);
        // What the unit sees, through the sink.
        feed.calibrate();
        assert_eq!(feed.calibration(), Calibration::Waiting);
        *feed.work.lock().unwrap() = Work {
            calib: Calib::Passed,
            ..Default::default()
        };
        assert_eq!(feed.calibration(), Calibration::Passed);
        feed.connected();
        assert_eq!(
            feed.work.lock().unwrap().calib,
            Calib::Off,
            "the page's view is shown"
        );
        // Nothing was ever published as the source's frame.
        assert!(feed.still().is_none());
    }

    #[test]
    fn frames_before_the_compositor_runs_are_dropped_not_refused() {
        let feed = GpuFeed::new("test", Arc::default());
        let f = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(
            feed.frame(&GpuFrame::default(), f.as_fd()),
            AckStatus::Dropped
        );
        assert!(feed.still().is_none());
        assert!(feed.size().is_none());
    }
}
