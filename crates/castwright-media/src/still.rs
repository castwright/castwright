// SPDX-License-Identifier: AGPL-3.0-or-later
//! Image sources: a picture file decoded once and handed to the compositor as one frame
//! (castwright/castwright#403).
//!
//! They used to run in a source host as `imagefreeze`, which sent the same frame 30 times a
//! second across the process boundary: about 4% of a core per logo for a picture that never
//! changes. Now the file is decoded in the engine when it changes, and the compositor keeps
//! the last frame in between, the way data images already work.
//!
//! The file is checked once a second. A new modification time or size redraws it. A file
//! that's gone or unreadable makes the source fail, so its layer shows its fallback; when the
//! file comes back, the picture does too.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

use crate::frames::Mailbox;

/// How often the file is checked for a change.
const POLL: Duration = Duration::from_secs(1);
/// The largest side a still is decoded at, as for every other source.
const MAX_SIDE: u32 = 8192;

/// What identifies one version of the file: a change in either means draw it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn stamp(path: &Path) -> Result<Stamp, String> {
    let m = std::fs::metadata(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    Ok(Stamp {
        modified: m.modified().ok(),
        len: m.len(),
    })
}

/// The picture at `path` as one BGRA frame at its own size.
pub fn decode(path: &Path) -> Result<gst::Sample, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    // PNG and JPEG (nearly every logo) decode with `image`, on the CPU: JPEG through GStreamer
    // could pick vajpegdec, which hung the G11's VCN (castwright/castwright#186).
    match ext.as_deref() {
        Some("png" | "jpg" | "jpeg") => decode_image(path),
        _ => decode_gst(path),
    }
}

fn decode_image(path: &Path) -> Result<gst::Sample, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    let img = image::load_from_memory(&bytes)
        .map_err(|e| format!("{} isn't a picture this build reads: {e}", path.display()))?
        .into_rgba8();
    let (w, h) = img.dimensions();
    check_size(w, h)?;
    let mut bgra = img.into_raw();
    for p in bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    sample(bgra, w, h)
}

/// Anything else GStreamer can decode (GIF, WebP, BMP…): run it once and keep the first frame.
fn decode_gst(path: &Path) -> Result<gst::Sample, String> {
    gst::init().map_err(|e| e.to_string())?;
    let desc = format!(
        "filesrc location={} ! decodebin3 ! videoconvert ! video/x-raw,format=BGRA \
         ! appsink name=out max-buffers=1 sync=false",
        crate::quoted(&path.to_string_lossy())
    );
    let p = gst::parse::launch(&desc)
        .map_err(|e| e.to_string())?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "not a pipeline".to_string())?;
    let sink = p
        .by_name("out")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        .ok_or("no appsink")?;
    let _ = p.set_state(gst::State::Playing);
    let got = sink.try_pull_preroll(gst::ClockTime::from_seconds(5));
    let err = p.bus().and_then(|b| {
        b.pop_filtered(&[gst::MessageType::Error])
            .and_then(|m| match m.view() {
                gst::MessageView::Error(e) => Some(e.error().to_string()),
                _ => None,
            })
    });
    let _ = p.set_state(gst::State::Null);
    let s = got.ok_or_else(|| {
        format!(
            "couldn't decode {}: {}",
            path.display(),
            err.unwrap_or_else(|| "no picture in it".into())
        )
    })?;
    let caps = s.caps().ok_or("no caps")?;
    let info = gst_video::VideoInfo::from_caps(caps).map_err(|e| e.to_string())?;
    check_size(info.width(), info.height())?;
    // Copy the frame out so the decoder's buffers aren't held, rows packed.
    let frame =
        gst_video::VideoFrameRef::from_buffer_ref_readable(s.buffer().ok_or("no buffer")?, &info)
            .map_err(|e| e.to_string())?;
    let (w, h) = (info.width() as usize, info.height() as usize);
    let stride = info.stride()[0] as usize;
    let data = frame.plane_data(0).map_err(|e| e.to_string())?;
    let mut bgra = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        bgra.extend_from_slice(&data[row * stride..row * stride + w * 4]);
    }
    sample(bgra, w as u32, h as u32)
}

fn check_size(w: u32, h: u32) -> Result<(), String> {
    if w == 0 || h == 0 {
        Err("an empty picture".into())
    } else if w > MAX_SIDE || h > MAX_SIDE {
        Err(format!("{w}×{h} is bigger than {MAX_SIDE} on a side"))
    } else {
        Ok(())
    }
}

fn sample(bgra: Vec<u8>, w: u32, h: u32) -> Result<gst::Sample, String> {
    let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Bgra, w, h)
        .build()
        .map_err(|e| e.to_string())?;
    let caps = info.to_caps().map_err(|e| e.to_string())?;
    let buffer = gst::Buffer::from_mut_slice(bgra);
    Ok(gst::Sample::builder().buffer(&buffer).caps(&caps).build())
}

/// A supervised image source: decoded in the engine, redrawn only when the file changes.
pub struct StillUnit {
    id: String,
    path: PathBuf,
    mailbox: Mailbox,
    problem: Arc<Mutex<Option<String>>>,
    running: Option<(Sender<()>, JoinHandle<()>)>,
}

impl StillUnit {
    pub fn new(id: &str, path: impl Into<PathBuf>) -> Self {
        Self {
            id: id.into(),
            path: path.into(),
            mailbox: Mailbox::default(),
            problem: Default::default(),
            running: None,
        }
    }

    pub fn mailbox(&self) -> Mailbox {
        self.mailbox.clone()
    }
}

/// Draw the file, then check it every [`POLL`] and draw it again when it changes, until `stop`
/// is dropped. The last good frame stays in the mailbox through a failure, under the fallback.
fn watch(
    id: String,
    path: PathBuf,
    mailbox: Mailbox,
    problem: Arc<Mutex<Option<String>>>,
    stop: Receiver<()>,
) {
    let mut shown: Option<Stamp> = None;
    loop {
        let result = stamp(&path).and_then(|s| {
            if shown == Some(s) {
                return Ok(());
            }
            let frame = decode(&path)?;
            *mailbox.lock().unwrap() = Some(frame);
            shown = Some(s);
            Ok(())
        });
        let mut p = problem.lock().unwrap();
        match result {
            Ok(()) => *p = None,
            Err(e) => {
                if p.as_deref() != Some(e.as_str()) {
                    eprintln!("{id}: {e}");
                }
                *p = Some(e);
                // Draw it again once it's back, even if it comes back identical.
                shown = None;
            }
        }
        drop(p);
        match stop.recv_timeout(POLL) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return,
        }
    }
}

impl Unit for StillUnit {
    fn start(&mut self) -> Result<(), String> {
        self.stop();
        let (tx, rx) = channel();
        let (id, path, mailbox, problem) = (
            self.id.clone(),
            self.path.clone(),
            self.mailbox.clone(),
            self.problem.clone(),
        );
        let thread = std::thread::Builder::new()
            .name(format!("still-{}", self.id))
            .spawn(move || watch(id, path, mailbox, problem, rx))
            .map_err(|e| e.to_string())?;
        self.running = Some((tx, thread));
        Ok(())
    }

    fn stop(&mut self) {
        if let Some((tx, thread)) = self.running.take() {
            drop(tx);
            let _ = thread.join();
        }
    }

    fn health(&mut self) -> UnitHealth {
        if self.running.is_none() {
            return UnitHealth::Starting;
        }
        if let Some(p) = self.problem.lock().unwrap().clone() {
            return UnitHealth::Failed(p);
        }
        if self.mailbox.lock().unwrap().is_some() {
            UnitHealth::Live { fps: None }
        } else {
            UnitHealth::Starting
        }
    }
}

impl Drop for StillUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder under the system temp dir, removed when dropped.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let d = std::env::temp_dir().join(format!("cw-still-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn png(dir: &Path, name: &str, w: u32, h: u32, px: [u8; 4]) -> PathBuf {
        let p = dir.join(name);
        image::RgbaImage::from_pixel(w, h, image::Rgba(px))
            .save(&p)
            .unwrap();
        p
    }

    fn wait<F: FnMut() -> bool>(mut f: F) -> bool {
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < end {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn first_px(m: &Mailbox) -> Option<(u32, [u8; 4])> {
        let s = m.lock().unwrap().clone()?;
        let info = gst_video::VideoInfo::from_caps(s.caps()?).ok()?;
        let map = s.buffer()?.map_readable().ok()?;
        Some((info.width(), [map[0], map[1], map[2], map[3]]))
    }

    #[test]
    fn a_png_decodes_to_bgra_at_its_own_size() {
        gst::init().unwrap();
        let dir = TempDir::new();
        let p = png(dir.path(), "logo.png", 7, 5, [10, 20, 30, 128]);
        let s = decode(&p).unwrap();
        let info = gst_video::VideoInfo::from_caps(s.caps().unwrap()).unwrap();
        assert_eq!((info.width(), info.height()), (7, 5));
        assert_eq!(info.format(), gst_video::VideoFormat::Bgra);
        let map = s.buffer().unwrap().map_readable().unwrap();
        assert_eq!(
            &map[..4],
            &[30, 20, 10, 128],
            "RGBA swapped to BGRA, alpha kept"
        );
        assert_eq!(map.len(), 7 * 5 * 4);
    }

    #[test]
    fn a_missing_file_or_a_non_picture_is_an_error() {
        gst::init().unwrap();
        let dir = TempDir::new();
        assert!(decode(&dir.path().join("gone.png")).is_err());
        let junk = dir.path().join("junk.png");
        std::fs::write(&junk, b"not a png").unwrap();
        assert!(decode(&junk).is_err());
    }

    #[test]
    fn it_goes_live_follows_changes_and_fails_while_the_file_is_gone() {
        gst::init().unwrap();
        let dir = TempDir::new();
        let p = png(dir.path(), "logo.png", 4, 4, [255, 0, 0, 255]);
        let mut u = StillUnit::new("logo", &p);
        let m = u.mailbox();
        u.start().unwrap();
        assert!(wait(|| matches!(
            u.health(),
            UnitHealth::Live { fps: None }
        )));
        assert_eq!(first_px(&m), Some((4, [0, 0, 255, 255])));

        // Gone: failed (its fallback shows), last frame kept underneath.
        std::fs::remove_file(&p).unwrap();
        assert!(wait(|| matches!(u.health(), UnitHealth::Failed(_))));
        assert!(m.lock().unwrap().is_some());

        // Back as a different picture: live again, showing the new one.
        png(dir.path(), "logo.png", 6, 6, [0, 255, 0, 255]);
        assert!(wait(|| matches!(u.health(), UnitHealth::Live { .. })
            && first_px(&m).map(|f| f.0) == Some(6)));
        assert_eq!(first_px(&m), Some((6, [0, 255, 0, 255])));
        u.stop();
    }

    #[test]
    fn an_unchanged_file_is_not_decoded_again() {
        gst::init().unwrap();
        let dir = TempDir::new();
        let p = png(dir.path(), "logo.png", 4, 4, [1, 2, 3, 255]);
        let mut u = StillUnit::new("logo", &p);
        let m = u.mailbox();
        u.start().unwrap();
        assert!(wait(|| m.lock().unwrap().is_some()));
        let first = m.lock().unwrap().clone().unwrap();
        std::thread::sleep(POLL * 2 + Duration::from_millis(200));
        let now = m.lock().unwrap().clone().unwrap();
        assert!(
            first.buffer().unwrap().as_ptr() == now.buffer().unwrap().as_ptr(),
            "the same frame stays in the mailbox"
        );
        u.stop();
    }
}
