// SPDX-License-Identifier: AGPL-3.0-or-later
//! Browser sources, rendered by the `castwright-browser` helper process (CEF) — never inside
//! the engine (Phase 0 R8: OBS's in-process CEF still crashes OBS).
//!
//! One helper serves every browser source, so its base memory is paid once (Phase 0 R1). Each
//! source is a view: the engine sends `open`/`close` over the helper's stdin and reads frames
//! from the view's shared-memory file ([`castwright_core::frame_shm`]). If the helper dies,
//! every browser source fails, the supervisor restarts them, and the first restart respawns it.
//!
//! A source's URL may be `plugin://<id>/<path>` (#239): it's resolved against the plugin's
//! `base_url` on every start. While the plugin is down the source fails like any other (the
//! fallback slate, then a retry), and when the plugin comes back on another `base_url` the
//! source fails once so the restart opens the new address.
//!
//! With `CASTWRIGHT_BROWSER_GPU=1` (Linux, castwright/castwright#431) the helper paints on the
//! GPU and hands each frame over as a DMA-BUF on a per-view Unix socket instead
//! ([`castwright_core::browser_gpu`]); a [`GpuFrameSink`] copies it on the engine's GPU. The
//! frame file stays: the helper keeps beating it, and it's where frames go if the helper falls
//! back to the CPU. When a GPU-mode helper gives up on the GPU (or dies before its first GPU
//! frame), the host runs it on the CPU from then on, and the views' restarts reopen them
//! there.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::frame_shm::FrameReader;
use castwright_core::plugin_url::{self, BaseUrls};
use castwright_core::unit::{Unit, UnitHealth};

/// The shared helper process.
pub struct BrowserHost {
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    child: Mutex<Option<(Child, ChildStdin)>>,
    /// GPU paint: asked for, and not given up on.
    gpu: AtomicBool,
    /// Whether the running helper has had a GPU frame copied yet.
    gpu_delivered: Arc<AtomicBool>,
    /// Counts helper starts; and which start was the one back on the CPU after a GPU
    /// fallback (0: none yet), so views opened on the GPU helper know to reopen.
    generation: std::sync::atomic::AtomicU64,
    fallback_generation: std::sync::atomic::AtomicU64,
}

/// Whether `CASTWRIGHT_BROWSER_GPU=1` asks for GPU paint, on an OS that has it (Linux).
pub fn gpu_asked() -> bool {
    cfg!(target_os = "linux") && std::env::var(gpu_wire::ENV).as_deref() == Ok("1")
}

#[cfg(unix)]
use castwright_core::browser_gpu as gpu_wire;
#[cfg(not(unix))]
mod gpu_wire {
    pub const ENV: &str = "CASTWRIGHT_BROWSER_GPU";
    pub const FALLBACK_EXIT: u8 = 75;
}

/// Why a GPU-mode helper that exited with `code` should run on the CPU from now on, if it
/// should: it said so, or it died before the engine ever got a GPU frame from it.
pub fn gpu_fallback_reason(code: Option<i32>, delivered: bool) -> Option<&'static str> {
    match code {
        Some(c) if c == i32::from(gpu_wire::FALLBACK_EXIT) => {
            Some("the helper gave up on GPU paint (its log says why)")
        }
        Some(0) => None,
        _ if !delivered => Some("the helper exited before it delivered a GPU frame"),
        _ => None,
    }
}

impl BrowserHost {
    /// A host that runs `program` (normally `castwright-browser`) on first use.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: vec![],
            env: vec![],
            child: Mutex::new(None),
            gpu: AtomicBool::new(false),
            gpu_delivered: Arc::default(),
            generation: Default::default(),
            fallback_generation: Default::default(),
        }
    }

    /// Paint on the GPU (castwright/castwright#431) until the helper gives up on it. Linux
    /// only; elsewhere this does nothing.
    pub fn with_gpu(self, on: bool) -> Self {
        self.gpu.store(on && cfg!(unix), Ordering::Relaxed);
        self
    }

    /// Whether views open on the GPU: asked for, and the helper hasn't fallen back.
    pub fn gpu(&self) -> bool {
        self.gpu.load(Ordering::Relaxed)
    }

    /// Extra arguments and environment for the helper (tests use these to run a fake).
    pub fn with_args(
        mut self,
        args: impl IntoIterator<Item = String>,
        env: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        self.args = args.into_iter().collect();
        self.env = env.into_iter().collect();
        self
    }

    /// The helper next to the running engine, or `$CASTWRIGHT_BROWSER_HELPER`.
    pub fn default_program() -> PathBuf {
        std::env::var_os("CASTWRIGHT_BROWSER_HELPER")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join("castwright-browser")))
                    .unwrap_or_else(|| "castwright-browser".into())
            })
    }

    /// Start the helper unless it's already running.
    fn ensure(&self) -> Result<(), String> {
        let mut guard = self.child.lock().unwrap();
        let mut fell_back = false;
        if let Some((child, _)) = guard.as_mut() {
            match child.try_wait() {
                Ok(None) => return Ok(()),
                Ok(Some(status)) if self.gpu() => {
                    let delivered = self.gpu_delivered.load(Ordering::Relaxed);
                    if let Some(why) = gpu_fallback_reason(status.code(), delivered) {
                        self.gpu.store(false, Ordering::Relaxed);
                        fell_back = true;
                        eprintln!(
                            "castwright-media: browser sources fall back to CPU paint: {why} \
                             ({status}); restarting the helper on the CPU"
                        );
                    }
                }
                _ => {}
            }
        }
        let gpu = self.gpu();
        self.gpu_delivered.store(false, Ordering::Relaxed);
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args)
            .envs(self.env.iter().cloned())
            // Always said, never inherited: the engine decides the helper's mode.
            .env(gpu_wire::ENV, if gpu { "1" } else { "0" });
        if gpu {
            // The helper paints through X11 (Xwayland on the bench), so it needs the desktop
            // session's display. Inherited anyway; named here because GPU mode depends on it.
            for k in ["DISPLAY", "XAUTHORITY"] {
                if let Some(v) = std::env::var_os(k) {
                    cmd.env(k, v);
                }
            }
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| {
                format!(
                    "can't start the browser helper {}: {e}",
                    self.program.display()
                )
            })?;
        let stdin = child.stdin.take().ok_or("browser helper has no stdin")?;
        *guard = Some((child, stdin));
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        if fell_back {
            self.fallback_generation
                .store(generation, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Which helper start this is (0: none yet).
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Whether a view opened on helper start `opened_on` should reopen itself on the CPU: the
    /// GPU-mode helper exited asking for the CPU (or died before a single GPU frame), or it
    /// already has and the CPU helper is running. Views reopen themselves rather than fail, so
    /// a fallback costs no fallback slates and no restart backoff: each view keeps its last
    /// frame on screen until the CPU helper paints it.
    fn falls_back(&self, opened_on: u64) -> bool {
        let fallback = self.fallback_generation.load(Ordering::Relaxed);
        if fallback != 0 && fallback == self.generation() && opened_on < fallback {
            return true;
        }
        if !self.gpu() {
            return false;
        }
        let mut guard = self.child.lock().unwrap();
        let Some((child, _)) = guard.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                gpu_fallback_reason(status.code(), self.gpu_delivered.load(Ordering::Relaxed))
                    .is_some()
            }
            _ => false,
        }
    }

    fn send(&self, cmd: &serde_json::Value) -> Result<(), String> {
        let mut guard = self.child.lock().unwrap();
        let (_, stdin) = guard.as_mut().ok_or("browser helper isn't running")?;
        writeln!(stdin, "{cmd}")
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("browser helper: {e}"))
    }

    /// Mark a page on or off program. An inactive page keeps running but repaints once a
    /// second. A no-op while the helper isn't running: pages open active.
    pub fn set_active(&self, id: &str, active: bool) -> Result<(), String> {
        if !self.alive() {
            return Ok(());
        }
        self.send(&serde_json::json!({ "op": "active", "id": id, "active": active }))
    }

    /// Whether the helper process is still running.
    pub fn alive(&self) -> bool {
        let mut guard = self.child.lock().unwrap();
        guard
            .as_mut()
            .is_some_and(|(c, _)| matches!(c.try_wait(), Ok(None)))
    }

    /// The helper's process id, if running — for failure-injection tests.
    pub fn pid(&self) -> Option<u32> {
        self.child.lock().unwrap().as_ref().map(|(c, _)| c.id())
    }
}

impl Drop for BrowserHost {
    fn drop(&mut self) {
        // Closing stdin tells the helper to shut down; kill it if it doesn't.
        if let Some((mut child, stdin)) = self.child.lock().unwrap().take() {
            drop(stdin);
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(3) {
                if !matches!(child.try_wait(), Ok(None)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// One browser source.
pub struct BrowserUnit {
    id: String,
    url: String,
    width: u32,
    height: u32,
    fps: u32,
    host: Arc<BrowserHost>,
    /// Where `plugin://` URLs point; `None` fails them.
    plugin_urls: Option<Arc<dyn BaseUrls>>,
    /// What the helper was told to open on the last start: `url`, resolved.
    opened: Option<String>,
    shm: PathBuf,
    reader: Option<FrameReader>,
    started: Option<Instant>,
    window: Option<(Instant, u64)>,
    measured: Option<f32>,
    /// Copies GPU frames, when the host paints on the GPU.
    #[cfg(unix)]
    gpu_sink: Option<Arc<dyn GpuFrameSink>>,
    /// The view's GPU frame socket while it's open on the GPU.
    #[cfg(unix)]
    gpu_link: Option<gpu_link::GpuLink>,
    /// The helper start this view was opened on.
    host_generation: u64,
}

/// How long a view may go without a heartbeat before it's stalled.
const HEARTBEAT_STALE: Duration = Duration::from_secs(2);
/// How long the helper gets to create a view's frame file.
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);

impl BrowserUnit {
    pub fn new(
        id: &str,
        url: &str,
        width: u32,
        height: u32,
        fps: u32,
        host: Arc<BrowserHost>,
    ) -> Self {
        Self {
            id: id.into(),
            url: url.into(),
            width,
            height,
            fps,
            host,
            plugin_urls: None,
            opened: None,
            shm: frame_path(id),
            reader: None,
            started: None,
            window: None,
            measured: None,
            #[cfg(unix)]
            gpu_sink: None,
            #[cfg(unix)]
            gpu_link: None,
            host_generation: 0,
        }
    }

    /// Take GPU-painted frames with `sink` while the host paints on the GPU.
    #[cfg(unix)]
    pub fn with_gpu(mut self, sink: Arc<dyn GpuFrameSink>) -> Self {
        self.gpu_sink = Some(sink);
        self
    }

    /// Frames received over the GPU socket since the last start.
    fn gpu_frames(&self) -> u64 {
        #[cfg(unix)]
        if let Some(l) = &self.gpu_link {
            return l.frames.load(Ordering::Relaxed);
        }
        0
    }

    /// Open the view's GPU frame socket, if it paints on the GPU: the path for `open`.
    #[cfg(unix)]
    fn open_gpu_link(&mut self) -> Result<Option<PathBuf>, String> {
        self.gpu_link = None;
        let Some(sink) = self.gpu_sink.clone() else {
            return Ok(None);
        };
        // Frames from before this start are stale, wherever the next ones come from.
        sink.reset();
        if !self.host.gpu() {
            return Ok(None);
        }
        let path = socket_path();
        let link = gpu_link::GpuLink::start(&path, sink, self.host.gpu_delivered.clone())
            .map_err(|e| format!("GPU frame socket {}: {e}", path.display()))?;
        self.gpu_link = Some(link);
        Ok(Some(path))
    }

    #[cfg(not(unix))]
    fn open_gpu_link(&mut self) -> Result<Option<PathBuf>, String> {
        Ok(None)
    }

    fn close_gpu_link(&mut self) {
        #[cfg(unix)]
        {
            self.gpu_link = None;
        }
    }

    /// Resolves `plugin://` URLs against these plugins' `base_url`s.
    pub fn with_plugin_urls(mut self, urls: Option<Arc<dyn BaseUrls>>) -> Self {
        self.plugin_urls = urls;
        self
    }

    /// What the helper was told to open last: the URL with any `plugin://` resolved.
    pub fn opened_url(&self) -> Option<&str> {
        self.opened.as_deref()
    }

    fn resolve(&self) -> Result<String, String> {
        plugin_url::resolve(&self.url, self.plugin_urls.as_deref())
    }

    /// The view's frame file — the compositor reads frames from here.
    pub fn frame_path(&self) -> &Path {
        &self.shm
    }
}

/// `/dev/shm/castwright-<engine pid>-<source id>` on Linux; the temp dir elsewhere.
fn frame_path(id: &str) -> PathBuf {
    let dir = if Path::new("/dev/shm").is_dir() {
        PathBuf::from("/dev/shm")
    } else {
        std::env::temp_dir()
    };
    let safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    dir.join(format!("castwright-{}-{safe}", std::process::id()))
}

/// A fresh path for a view's GPU frame socket: short, as socket paths must be, and never
/// reused within the engine.
#[cfg(unix)]
fn socket_path() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let dir = if Path::new("/dev/shm").is_dir() {
        PathBuf::from("/dev/shm")
    } else {
        std::env::temp_dir()
    };
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("cw-{}-gpu{n}.sock", std::process::id()))
}

/// Takes the frames a view paints on the GPU, on the view's own thread: copies each one out of
/// the helper's buffer before returning, so the helper can let CEF have it back.
#[cfg(unix)]
pub trait GpuFrameSink: Send + Sync {
    /// Copy `frame` out of `fd` and say how it went. Called once per frame.
    fn frame(
        &self,
        frame: &castwright_core::browser_gpu::GpuFrame,
        fd: std::os::fd::BorrowedFd<'_>,
    ) -> castwright_core::browser_gpu::AckStatus;
    /// The view (re)started: frames from before are stale.
    fn reset(&self) {}
}

#[cfg(unix)]
mod gpu_link {
    use std::io;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use castwright_core::browser_gpu::{AckStatus, GpuReceiver, Received};

    use super::GpuFrameSink;

    /// How often the view's thread looks up from waiting to see whether it should stop.
    const POLL: Duration = Duration::from_millis(50);

    /// A view's GPU frame socket and the thread serving it.
    pub(super) struct GpuLink {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
        path: PathBuf,
        /// Frames received (copied or not): the view is painting.
        pub frames: Arc<AtomicU64>,
    }

    impl GpuLink {
        pub fn start(
            path: &Path,
            sink: Arc<dyn GpuFrameSink>,
            delivered: Arc<AtomicBool>,
        ) -> io::Result<Self> {
            let _ = std::fs::remove_file(path);
            let listener = UnixListener::bind(path)?;
            listener.set_nonblocking(true)?;
            let stop = Arc::new(AtomicBool::new(false));
            let frames = Arc::new(AtomicU64::new(0));
            let thread = {
                let (stop, frames) = (stop.clone(), frames.clone());
                std::thread::Builder::new()
                    .name("cw-browser-gpu".into())
                    .spawn(move || serve(&listener, &*sink, &stop, &frames, &delivered))?
            };
            Ok(Self {
                stop,
                thread: Some(thread),
                path: path.into(),
                frames,
            })
        }
    }

    impl Drop for GpuLink {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Accept the helper's connection (again, if it reconnects) and copy every frame it
    /// sends, acking each, until told to stop.
    fn serve(
        listener: &UnixListener,
        sink: &dyn GpuFrameSink,
        stop: &AtomicBool,
        frames: &AtomicU64,
        delivered: &AtomicBool,
    ) {
        while !stop.load(Ordering::Relaxed) {
            let sock = match listener.accept() {
                Ok((sock, _)) => sock,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(POLL);
                    continue;
                }
                Err(e) => {
                    eprintln!("castwright-media: GPU frame socket: {e}");
                    std::thread::sleep(POLL);
                    continue;
                }
            };
            let rx = match GpuReceiver::new(sock, POLL) {
                Ok(rx) => rx,
                Err(e) => {
                    eprintln!("castwright-media: GPU frame socket: {e}");
                    continue;
                }
            };
            while !stop.load(Ordering::Relaxed) {
                match rx.recv() {
                    Ok(Received::Frame(f, fd)) => {
                        // A copy that panics (a wgpu validation error, say) refuses GPU
                        // frames rather than leave the helper waiting out every ack.
                        let status = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            sink.frame(&f, fd.as_fd())
                        }))
                        .unwrap_or_else(|_| {
                            eprintln!("castwright-media: copying a browser GPU frame panicked");
                            AckStatus::Refused
                        });
                        drop(fd);
                        frames.fetch_add(1, Ordering::Relaxed);
                        if status == AckStatus::Copied {
                            delivered.store(true, Ordering::Relaxed);
                        }
                        if rx.ack(f.frame, status).is_err() {
                            break; // the helper's gone; it may connect again
                        }
                    }
                    Ok(Received::Idle) => {}
                    Ok(Received::Closed) => break,
                    Err(e) => {
                        eprintln!("castwright-media: GPU frame socket: {e}");
                        break;
                    }
                }
            }
        }
    }
}

impl Unit for BrowserUnit {
    fn start(&mut self) -> Result<(), String> {
        // A plugin that's down fails the start: the supervisor shows the fallback and retries.
        let url = self.resolve()?;
        self.host.ensure()?;
        self.host_generation = self.host.generation();
        let _ = std::fs::remove_file(&self.shm);
        let mut open = serde_json::json!({
            "op": "open", "id": self.id, "url": url,
            "width": self.width, "height": self.height, "fps": self.fps,
            "shm": self.shm,
        });
        if let Some(gpu) = self.open_gpu_link()? {
            open["gpu"] = serde_json::json!(gpu);
        }
        self.host.send(&open)?;
        self.opened = Some(url);
        self.started = Some(Instant::now());
        self.reader = None;
        self.window = None;
        self.measured = None;
        Ok(())
    }

    fn stop(&mut self) {
        if self.host.alive() {
            let _ = self
                .host
                .send(&serde_json::json!({ "op": "close", "id": self.id }));
        }
        self.reader = None;
        self.started = None;
        self.opened = None;
        self.close_gpu_link();
        let _ = std::fs::remove_file(&self.shm);
    }

    fn health(&mut self) -> UnitHealth {
        if self.host.falls_back(self.host_generation) {
            // The helper gave up on the GPU: reopen on the CPU helper (the first view to get
            // here starts it). Starting, not failed: the compositor keeps this view's last
            // frame up until the CPU helper paints.
            return match self.start() {
                Ok(()) => UnitHealth::Starting,
                Err(e) => UnitHealth::Failed(e),
            };
        }
        if !self.host.alive() {
            return UnitHealth::Failed("browser helper exited".into());
        }
        if plugin_url::is_plugin_url(&self.url) {
            // The plugin went away, or came back somewhere else: fail, and the restart
            // resolves again.
            match self.resolve() {
                Err(e) => return UnitHealth::Failed(e),
                Ok(now) if Some(&now) != self.opened.as_ref() => {
                    return UnitHealth::Failed(format!("the plugin moved to {now}; reloading"));
                }
                Ok(_) => {}
            }
        }
        let started = self.started.unwrap_or_else(Instant::now);
        if self.reader.is_none() {
            match FrameReader::open(&self.shm) {
                Ok(r) => self.reader = Some(r),
                Err(_) if started.elapsed() < OPEN_TIMEOUT => return UnitHealth::Starting,
                Err(e) => {
                    return UnitHealth::Failed(format!("the helper never opened this view: {e}"));
                }
            }
        }
        let r = self.reader.as_ref().unwrap();
        if r.heartbeat_age_ms() > HEARTBEAT_STALE.as_millis() as u64 {
            return UnitHealth::Stalled;
        }
        // Frames come through shared memory, or over the GPU socket: count both.
        let seq = r.seq() + self.gpu_frames();
        if seq == 0 {
            return if started.elapsed() < OPEN_TIMEOUT {
                UnitHealth::Starting
            } else {
                UnitHealth::Stalled
            };
        }
        // Paint rate. A static page paints once and then only beats: that's live at 0 fps.
        let now = Instant::now();
        match self.window {
            Some((t, n)) if now.duration_since(t) >= Duration::from_millis(500) => {
                self.measured = Some((seq - n) as f32 / now.duration_since(t).as_secs_f32());
                self.window = Some((now, seq));
            }
            Some(_) => {}
            None => self.window = Some((now, seq)),
        }
        UnitHealth::Live { fps: self.measured }
    }
}

impl Drop for BrowserUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gpu_helper_falls_back_when_it_says_so_or_dies_before_its_first_frame() {
        let fallback = i32::from(gpu_wire::FALLBACK_EXIT);
        assert!(gpu_fallback_reason(Some(fallback), false).is_some());
        assert!(gpu_fallback_reason(Some(fallback), true).is_some());
        // Crashed or killed before any GPU frame got through: the GPU path is suspect.
        assert!(gpu_fallback_reason(Some(1), false).is_some());
        assert!(gpu_fallback_reason(None, false).is_some());
        // Crashed after GPU frames were flowing: an ordinary restart, still on the GPU.
        assert!(gpu_fallback_reason(Some(1), true).is_none());
        assert!(gpu_fallback_reason(None, true).is_none());
        // A clean exit (stdin closed) isn't a GPU problem.
        assert!(gpu_fallback_reason(Some(0), false).is_none());
    }

    #[test]
    fn gpu_paint_is_off_unless_asked_for() {
        let host = BrowserHost::new("castwright-browser");
        assert!(!host.gpu());
        let host = host.with_gpu(true);
        assert_eq!(host.gpu(), cfg!(unix));
    }

    #[cfg(unix)]
    #[test]
    fn socket_paths_are_fresh_and_short() {
        let (a, b) = (socket_path(), socket_path());
        assert_ne!(a, b);
        // sun_path is 104 bytes on macOS, 108 on Linux.
        assert!(a.as_os_str().len() < 104, "{}", a.display());
    }
}
