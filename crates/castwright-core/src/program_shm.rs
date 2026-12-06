// SPDX-License-Identifier: AGPL-3.0-or-later
//! The program in shared memory, for desks on the same machine (castwright/castwright#201).
//!
//! A local client asks for the program at a size and rate (`POST /program/shm` or the
//! `program.shm` WebSocket call) and gets back a file path. The compositor scales the program
//! on the GPU, reads it back as BGRA and writes it into that file in the [`frame_shm`] format
//! (a seqlock over two frame slots, plus a heartbeat). Asking again renews the lease; when no
//! one has asked for [`LEASE`], the compositor stops writing and deletes the file.
//!
//! [`ProgramShm`] holds what's been asked for (shared by the API and the compositor);
//! [`ShmSink`] is the compositor's end: it decides when a frame is due, owns the file, and
//! deletes it when the lease lapses. A frame is due at most once per `1/fps`; when the GPU or
//! the reader is behind, frames are skipped, never queued.
//!
//! [`frame_shm`]: crate::frame_shm

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::frame_shm::FrameWriter;

/// How long a lease lasts without a renewal. Clients renew every few seconds.
pub const LEASE: Duration = Duration::from_secs(10);

/// How often the heartbeat moves when no frame is written (a paused or very slow feed).
const BEAT_EVERY: Duration = Duration::from_millis(500);

/// The size and rate a client asked for, clamped to what the canvas can give.
#[derive(Debug, Clone, PartialEq)]
pub struct Want {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    until: Instant,
}

/// What a lease request gets back: where the frames are, at what size and rate, and how long
/// until the lease lapses.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Lease {
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub lease_ms: u64,
}

/// What's been asked for. One stream at a time: a request at another size replaces it.
pub struct ProgramShm {
    dir: PathBuf,
    /// The canvas: width, height, frames a second.
    canvas: (u32, u32, u32),
    want: Mutex<Option<Want>>,
}

impl ProgramShm {
    /// Files go in `dir`, named after this process so two engines never share one.
    pub fn new(dir: impl Into<PathBuf>, width: u32, height: u32, fps: u32) -> Self {
        Self {
            dir: dir.into(),
            canvas: (width.max(2), height.max(2), fps.max(1)),
            want: Mutex::new(None),
        }
    }

    /// `/dev/shm` where there is one (Linux), else the temp dir.
    pub fn default_dir() -> PathBuf {
        let shm = Path::new("/dev/shm");
        if shm.is_dir() {
            shm.into()
        } else {
            std::env::temp_dir()
        }
    }

    /// Delete program files in `dir` left by engines that are gone (killed, or crashed):
    /// `castwright-<pid>-program-*.cwbf` where `alive(pid)` is false. Never this process's
    /// own. Returns what it removed.
    pub fn sweep_stale(dir: &Path, alive: impl Fn(u32) -> bool) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let me = std::process::id();
        let mut removed = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(stale_pid) else {
                continue;
            };
            if pid == me || alive(pid) {
                continue;
            }
            let path = entry.path();
            if std::fs::remove_file(&path).is_ok() {
                removed.push(path);
            }
        }
        removed
    }

    /// Whether `pid` is a running process, by `/proc` (Linux). Elsewhere it answers yes, so
    /// [`ProgramShm::sweep_stale`] with it removes nothing.
    pub fn pid_alive(pid: u32) -> bool {
        let proc = Path::new("/proc");
        !proc.is_dir() || proc.join(pid.to_string()).exists()
    }

    /// Ask for (or renew) the program at `width × height` and `fps`. A missing width is the
    /// canvas's (capped at 1280); a missing height follows the canvas's aspect ratio; a
    /// missing rate is the canvas's. Sizes are capped at the canvas and rounded down to even.
    pub fn lease(&self, width: Option<u32>, height: Option<u32>, fps: Option<f64>) -> Lease {
        self.lease_at(width, height, fps, Instant::now(), LEASE)
    }

    pub fn lease_at(
        &self,
        width: Option<u32>,
        height: Option<u32>,
        fps: Option<f64>,
        now: Instant,
        ttl: Duration,
    ) -> Lease {
        let (cw, ch, cfps) = self.canvas;
        let even = |v: u32, max: u32| (v.clamp(2, max)) & !1;
        let width = even(width.unwrap_or(cw.min(1280)), cw);
        let height = match height {
            Some(h) => even(h, ch),
            None => even(
                ((u64::from(width) * u64::from(ch)) / u64::from(cw)) as u32,
                ch,
            ),
        };
        let fps = fps
            .filter(|f| f.is_finite() && *f > 0.0)
            .unwrap_or(f64::from(cfps))
            .clamp(0.5, f64::from(cfps));
        let path = self.dir.join(format!(
            "castwright-{}-program-{width}x{height}.cwbf",
            std::process::id()
        ));
        *self.want.lock().unwrap() = Some(Want {
            path: path.clone(),
            width,
            height,
            fps,
            until: now + ttl,
        });
        Lease {
            path: path.to_string_lossy().into_owned(),
            width,
            height,
            fps,
            lease_ms: ttl.as_millis() as u64,
        }
    }

    /// Give the lease up now (a desk closing its preview).
    pub fn release(&self) {
        *self.want.lock().unwrap() = None;
    }

    /// What's wanted at `now`, if a lease is still running.
    pub fn current(&self, now: Instant) -> Option<Want> {
        let mut want = self.want.lock().unwrap();
        if want.as_ref().is_some_and(|w| now >= w.until) {
            *want = None;
        }
        want.clone()
    }
}

/// The PID in a program file's name, `castwright-<pid>-program-<w>x<h>.cwbf`.
fn stale_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("castwright-")?;
    let (pid, rest) = rest.split_once('-')?;
    let size = rest.strip_prefix("program-")?.strip_suffix(".cwbf")?;
    let (w, h) = size.split_once('x')?;
    if !(w.bytes().all(|b| b.is_ascii_digit()) && h.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    pid.parse().ok()
}

/// The compositor's end: one open file at a time.
pub struct ShmSink {
    shm: std::sync::Arc<ProgramShm>,
    open: Option<Open>,
}

struct Open {
    path: PathBuf,
    writer: FrameWriter,
    /// When the next frame is due.
    next: Instant,
    beat: Instant,
}

impl Open {
    fn close(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl ShmSink {
    pub fn new(shm: std::sync::Arc<ProgramShm>) -> Self {
        Self { shm, open: None }
    }

    /// Called every compositor tick. `Some((width, height))` when a frame is due at that size:
    /// the caller reads one back and passes it to [`ShmSink::write`] (now or on a later tick).
    /// Opens the file when a lease starts, and deletes it when the lease lapses.
    pub fn due(&mut self, now: Instant) -> Option<(u32, u32)> {
        let Some(want) = self.shm.current(now) else {
            if let Some(o) = self.open.take() {
                o.close();
            }
            return None;
        };
        if self.open.as_ref().is_some_and(|o| o.path != want.path) {
            self.open.take().expect("checked").close();
        }
        if self.open.is_none() {
            // A fresh file, never one a reader still has mapped: truncating that under it
            // would fault the reader.
            let _ = std::fs::remove_file(&want.path);
            match FrameWriter::create(&want.path, want.width, want.height) {
                Ok(writer) => {
                    self.open = Some(Open {
                        path: want.path.clone(),
                        writer,
                        next: now,
                        beat: now,
                    })
                }
                Err(e) => {
                    eprintln!(
                        "castwright: can't write the program to {}: {e}",
                        want.path.display()
                    );
                    // Asking again retries.
                    self.shm.release();
                    return None;
                }
            }
        }
        let o = self.open.as_mut().expect("opened");
        if now.duration_since(o.beat) >= BEAT_EVERY {
            o.writer.beat();
            o.beat = now;
        }
        let period = Duration::from_secs_f64(1.0 / want.fps);
        // A quarter of a period early still counts: compositor ticks jitter by a millisecond
        // or two, and a tick just short of the grid would otherwise wait a whole extra tick.
        if now + period / 4 < o.next {
            return None;
        }
        // Keep to the grid; after a stall, start a new one rather than bursting to catch up.
        o.next += period;
        if o.next + period / 2 <= now {
            o.next = now + period;
        }
        Some((want.width, want.height))
    }

    /// Publish a frame read back for the size [`ShmSink::due`] gave. A frame of another size
    /// (the lease changed since) is dropped.
    pub fn write(&mut self, bgra: &[u8], width: u32, height: u32, stride: usize) {
        if let Some(o) = &mut self.open {
            o.writer.write(bgra, width, height, stride);
        }
    }

    /// The file being written, if any.
    pub fn path(&self) -> Option<&Path> {
        self.open.as_ref().map(|o| o.path.as_path())
    }
}

impl Drop for ShmSink {
    fn drop(&mut self) {
        if let Some(o) = self.open.take() {
            o.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_shm::FrameReader;
    use std::sync::Arc;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cw-pshm-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Runs a 60 Hz compositor for `secs` of simulated time from `start`, its ticks up to 2 ms
    /// late as real ones are, writing a frame whenever one is due. Returns how many were
    /// written.
    fn run(sink: &mut ShmSink, start: Instant, from: f64, secs: f64) -> u32 {
        let mut n = 0;
        let mut t = from;
        let mut i = 0u32;
        while t < from + secs {
            i += 1;
            let late = f64::from((i * 7) % 5) * 0.0005;
            let now = start + Duration::from_secs_f64(t + late);
            if let Some((w, h)) = sink.due(now) {
                sink.write(&vec![n as u8; (w * h * 4) as usize], w, h, (w * 4) as usize);
                n += 1;
            }
            t += 1.0 / 60.0;
        }
        n
    }

    #[test]
    fn a_reader_gets_frames_at_the_rate_asked() {
        let shm = Arc::new(ProgramShm::new(dir("rate"), 1920, 1080, 60));
        let start = Instant::now();
        let lease = shm.lease_at(Some(64), None, Some(15.0), start, LEASE);
        assert_eq!((lease.width, lease.height, lease.fps), (64, 36, 15.0));
        let mut sink = ShmSink::new(shm.clone());
        let n = run(&mut sink, start, 0.0, 2.0);
        assert!((29..=31).contains(&n), "{n} frames in 2 s at 15 fps");
        let r = FrameReader::open(Path::new(&lease.path)).unwrap();
        assert_eq!((r.width, r.height, r.seq()), (64, 36, u64::from(n)));
        let mut out = vec![];
        assert_eq!(r.read(&mut out), Some(u64::from(n)));
        assert_eq!(out.len(), 64 * 36 * 4);
        assert!(out.iter().all(|&b| b == (n - 1) as u8), "the last frame");

        // Half the canvas rate, from jittery ticks: every other tick, not fewer.
        shm.lease_at(Some(64), None, Some(30.0), start, LEASE);
        let n = run(&mut sink, start, 2.0, 2.0);
        assert!((59..=61).contains(&n), "{n} frames in 2 s at 30 fps");

        // At the canvas rate, every tick.
        shm.lease_at(Some(64), None, Some(60.0), start, LEASE);
        let n = run(&mut sink, start, 4.0, 1.0);
        assert!((59..=61).contains(&n), "{n} frames in 1 s at 60 fps");
    }

    #[test]
    fn a_lapsed_lease_stops_writing_and_removes_the_file() {
        let shm = Arc::new(ProgramShm::new(dir("lapse"), 1280, 720, 30));
        let start = Instant::now();
        let lease = shm.lease_at(Some(32), Some(18), None, start, Duration::from_secs(1));
        let path = PathBuf::from(&lease.path);
        let mut sink = ShmSink::new(shm.clone());
        assert!(run(&mut sink, start, 0.0, 0.5) > 0);
        assert!(path.exists());
        let r = FrameReader::open(&path).unwrap();
        let seen = r.seq();

        // Renewed: still going after the first lease would have lapsed.
        shm.lease_at(
            Some(32),
            Some(18),
            None,
            start + Duration::from_millis(500),
            Duration::from_secs(1),
        );
        assert!(run(&mut sink, start, 0.5, 0.9) > 0);
        assert!(path.exists());

        // Not renewed: past 1.5 s nothing is written and the file is gone.
        assert_eq!(run(&mut sink, start, 1.5, 1.0), 0);
        assert!(!path.exists(), "the file is deleted");
        assert!(r.seq() > seen);
        let last = r.seq();
        assert_eq!(run(&mut sink, start, 2.5, 0.5), 0);
        assert_eq!(
            r.seq(),
            last,
            "a reader still mapping it sees no more frames"
        );
        assert!(sink.path().is_none());
    }

    #[test]
    fn another_size_moves_to_a_new_file_and_release_stops_at_once() {
        let shm = Arc::new(ProgramShm::new(dir("resize"), 1920, 1080, 30));
        let start = Instant::now();
        let a = shm.lease_at(Some(640), None, None, start, LEASE);
        let mut sink = ShmSink::new(shm.clone());
        run(&mut sink, start, 0.0, 0.2);
        let b = shm.lease_at(Some(320), None, None, start, LEASE);
        assert_ne!(a.path, b.path);
        run(&mut sink, start, 0.2, 0.2);
        assert!(!Path::new(&a.path).exists());
        assert!(Path::new(&b.path).exists());
        shm.release();
        run(&mut sink, start, 0.4, 0.1);
        assert!(!Path::new(&b.path).exists());
    }

    #[test]
    fn requests_are_clamped_to_the_canvas() {
        let shm = ProgramShm::new(dir("clamp"), 1920, 1080, 30);
        let l = shm.lease(Some(99_999), None, Some(500.0));
        assert_eq!((l.width, l.height, l.fps), (1920, 1080, 30.0));
        let l = shm.lease(None, None, None);
        assert_eq!((l.width, l.height, l.fps), (1280, 720, 30.0));
        let l = shm.lease(Some(641), Some(361), Some(f64::NAN));
        assert_eq!((l.width, l.height, l.fps), (640, 360, 30.0));
        assert_eq!(l.lease_ms, LEASE.as_millis() as u64);
    }

    #[test]
    fn dropping_the_sink_removes_the_file() {
        let shm = Arc::new(ProgramShm::new(dir("drop"), 640, 360, 30));
        let start = Instant::now();
        let l = shm.lease_at(Some(64), None, None, start, LEASE);
        let mut sink = ShmSink::new(shm);
        run(&mut sink, start, 0.0, 0.1);
        assert!(Path::new(&l.path).exists());
        drop(sink);
        assert!(!Path::new(&l.path).exists());
    }

    #[test]
    fn sweeping_removes_only_dead_engines_files() {
        let d = dir("sweep");
        let me = std::process::id();
        let names = [
            "castwright-111-program-800x450.cwbf".to_string(), // dead
            "castwright-222-program-1280x720.cwbf".to_string(), // alive
            format!("castwright-{me}-program-640x360.cwbf"),   // this process
            "castwright-111-preview.cwbf".to_string(),         // not a program file
            "castwright-x1-program-8x8.cwbf".to_string(),      // not a PID
            "other-111-program-8x8.cwbf".to_string(),
        ];
        for n in &names {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        let removed = ProgramShm::sweep_stale(&d, |pid| pid == 222);
        assert_eq!(removed, vec![d.join(&names[0])]);
        for n in &names[1..] {
            assert!(d.join(n).exists(), "{n} should stay");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn this_process_counts_as_alive() {
        assert!(ProgramShm::pid_alive(std::process::id()));
    }
}
