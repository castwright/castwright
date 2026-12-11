// SPDX-License-Identifier: AGPL-3.0-or-later
//! The engine's end of GPU-painted browser views (castwright/castwright#431): a [`GpuFeed`]
//! per view takes each DMA-BUF the helper hands over, copies it on the compositor's GPU into a
//! texture of the engine's own, and holds that for the compositor and for stills.
//!
//! The copy happens on the view's socket thread ([`crate::browser`]), with the compositor's
//! [`FrameCopier`], which the render thread lends out through [`CopierSlot`] while it runs.
//! The helper waits for the copy before it lets CEF reuse the buffer. Until the compositor is
//! running, frames are dropped (acked at once); when the GPU can't import them at all, or the
//! import keeps failing, they're refused and the helper falls back to the CPU.

// DMA-BUF imports are Linux's: elsewhere every frame is refused and the copying parts sit
// unused.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::HashMap;
use std::os::fd::BorrowedFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_compositor::{CopySource, FrameCopier, SourceTexture};
use castwright_core::browser_gpu::{self as wire, AckStatus, GpuFrame};

use crate::browser::GpuFrameSink;

/// Where the running compositor lends out its GPU. Empty while it isn't running.
pub type CopierSlot = Mutex<Option<Arc<FrameCopier>>>;

/// How long a copy may take on the GPU before the frame is dropped. The helper gives up
/// waiting at [`wire::ACK_TIMEOUT`] anyway.
const COPY_TIMEOUT: Duration = Duration::from_millis(90);
/// How long to wait for CEF's own writes to the buffer to land before copying it.
const WRITE_FENCE_TIMEOUT: Duration = Duration::from_millis(50);
/// Imports failing in a row before GPU frames are refused.
const MAX_FAILURES: u32 = 3;
/// Buffers kept imported per view: CEF cycles a few, and a resize makes new ones.
const MAX_IMPORTED: usize = 8;

/// The latest copied frame: which GPU it's on, the texture, and a number that changes with
/// every frame.
type Latest = (Arc<FrameCopier>, Arc<SourceTexture>, u64);

/// One GPU-painted view's frames on the engine's GPU.
pub struct GpuFeed {
    copier: Arc<CopierSlot>,
    latest: Mutex<Option<Latest>>,
    /// The socket thread's own state.
    work: Mutex<Work>,
}

#[derive(Default)]
struct Work {
    /// The GPU the imports and the texture below were made on.
    copier: Option<Arc<FrameCopier>>,
    /// Buffers imported, by (inode, width, height, stride, offset).
    imported: HashMap<(u64, u32, u32, u64, u64), CopySource>,
    texture: Option<Arc<SourceTexture>>,
    frames: u64,
    failures: u32,
    /// Problems already logged, so each is logged once per view start.
    said: std::collections::BTreeSet<&'static str>,
}

impl GpuFeed {
    pub fn new(copier: Arc<CopierSlot>) -> Self {
        Self {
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

    #[cfg(target_os = "linux")]
    fn copy(
        &self,
        w: &mut Work,
        copier: &Arc<FrameCopier>,
        f: &GpuFrame,
        fd: BorrowedFd<'_>,
    ) -> Result<(), String> {
        use castwright_compositor::dmabuf::{self, Plane};
        if !dmabuf::wait_written(fd, WRITE_FENCE_TIMEOUT) {
            return Err("CEF's write fence didn't signal in time".into());
        }
        let ino = dmabuf::inode(fd).map_err(|e| e.to_string())?;
        let key = (
            ino,
            f.width,
            f.height,
            u64::from(f.stride),
            u64::from(f.offset),
        );
        if !w.imported.contains_key(&key) {
            if w.imported.len() >= MAX_IMPORTED {
                w.imported.clear();
            }
            let plane = Plane {
                offset: u64::from(f.offset),
                stride: u64::from(f.stride),
            };
            let src = copier
                .import_bgra_dmabuf(fd, f.width, f.height, plane)
                .map_err(|e| e.to_string())?;
            w.imported.insert(key, src);
        }
        let src = &w.imported[&key];
        let mut texture = w.texture.take();
        let r = copier.copy_bgra(src, &mut texture, COPY_TIMEOUT);
        w.texture = texture;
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
        let refuse = |w: &mut Work, why: &'static str| {
            if w.said.insert(why) {
                eprintln!("castwright-media: browser GPU frames refused: {why}");
            }
            AckStatus::Refused
        };
        if !cfg!(target_os = "linux") || !copier.can_import_dmabuf() {
            return refuse(&mut w, "this GPU can't import DMA-BUFs");
        }
        if f.fourcc != wire::DRM_FORMAT_ARGB8888 {
            return refuse(&mut w, "a pixel format other than BGRA");
        }
        if wire::import_modifier(f.modifier).is_none() {
            return refuse(&mut w, "a tiled or compressed buffer (only linear imports)");
        }
        if !w.copier.as_ref().is_some_and(|c| Arc::ptr_eq(c, &copier)) {
            // A new compositor, on a new device: start over on it.
            w.imported.clear();
            w.texture = None;
            w.copier = Some(copier.clone());
        }
        match self.copy(&mut w, &copier, f, fd) {
            Ok(()) => {
                w.failures = 0;
                w.frames += 1;
                if w.frames == 1 {
                    eprintln!(
                        "castwright-media: browser view on the GPU: {}×{} BGRA, stride {}, modifier {:#x}",
                        f.width, f.height, f.stride, f.modifier
                    );
                }
                let t = w.texture.clone().expect("a copy makes the texture");
                *self.latest.lock().unwrap() = Some((copier, t, w.frames));
                AckStatus::Copied
            }
            Err(e) => {
                w.failures += 1;
                if w.failures >= MAX_FAILURES {
                    eprintln!("castwright-media: browser GPU frame: {e}");
                    refuse(&mut w, "GPU frames keep failing to import or copy")
                } else {
                    if w.failures == 1 {
                        eprintln!("castwright-media: browser GPU frame dropped: {e}");
                    }
                    AckStatus::Dropped
                }
            }
        }
    }

    fn reset(&self) {
        let mut w = self.work.lock().unwrap();
        w.imported.clear();
        w.failures = 0;
        w.frames = 0;
        w.said.clear();
        *self.latest.lock().unwrap() = None;
    }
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
    fn a_gpu_that_cant_import_refuses_frames() {
        let Some(gpu) = gpu() else { return };
        let copier = gpu.frame_copier();
        if copier.can_import_dmabuf() {
            return; // Vulkan with DMA-BUF import: the bench's case, tested there
        }
        let slot: Arc<CopierSlot> = Arc::new(Mutex::new(Some(Arc::new(copier))));
        let feed = GpuFeed::new(slot);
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
        let feed = GpuFeed::new(Arc::default());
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

    #[test]
    fn frames_before_the_compositor_runs_are_dropped_not_refused() {
        let feed = GpuFeed::new(Arc::default());
        let f = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(
            feed.frame(&GpuFrame::default(), f.as_fd()),
            AckStatus::Dropped
        );
        assert!(feed.still().is_none());
        assert!(feed.size().is_none());
    }
}
