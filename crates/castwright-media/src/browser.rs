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
//! A source with `paint = "gpu"` (Linux, castwright/castwright#431) opens in a second helper
//! instead, one that paints on the GPU (Chromium's GPU flags are process-wide, so it can't be
//! the same process). That helper starts only when the first such source does. It hands each
//! frame over as a DMA-BUF on a per-view Unix socket ([`castwright_core::browser_gpu`]), and a
//! [`GpuFrameSink`] copies it on the engine's GPU. The frame file stays: the helper keeps
//! beating it. When the GPU helper gives up on the GPU (or dies before its first GPU frame),
//! its views move to the CPU helper on their own — reporting Starting, never Failed, so they
//! show no fallback slate and the compositor keeps their last frame up until the CPU helper
//! paints. The CPU helper's own views never notice.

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
    /// The GPU helper, until it gives up on the GPU.
    gpu: AtomicBool,
    /// The GPU helper gave up on the GPU: its views belong on the CPU helper now.
    gave_up: AtomicBool,
    /// Whether the running helper has had a GPU frame copied yet.
    gpu_delivered: Arc<AtomicBool>,
}

/// Why browser sources can't paint on the GPU here, if they can't: not Linux, the kill switch
/// (`CASTWRIGHT_BROWSER_GPU=0`), or no X display (GPU paint goes through X11).
pub fn gpu_unavailable() -> Option<&'static str> {
    gpu_unavailable_in(
        cfg!(target_os = "linux"),
        std::env::var(gpu_wire::ENV).ok().as_deref(),
        std::env::var("DISPLAY").ok().as_deref(),
    )
}

/// [`gpu_unavailable`], from what it reads.
pub fn gpu_unavailable_in(
    linux: bool,
    switch: Option<&str>,
    display: Option<&str>,
) -> Option<&'static str> {
    if !linux {
        return Some("GPU paint is Linux-only");
    }
    if switch == Some("0") {
        return Some("CASTWRIGHT_BROWSER_GPU=0 turns it off");
    }
    if display.is_none_or(|d| d.trim().is_empty()) {
        return Some("DISPLAY isn't set, and GPU paint goes through X11");
    }
    None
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
            gave_up: AtomicBool::new(false),
            gpu_delivered: Arc::default(),
        }
    }

    /// Make this the GPU helper (castwright/castwright#431): it paints on the GPU until it
    /// gives up on it. Unix only; elsewhere this does nothing.
    pub fn with_gpu(self, on: bool) -> Self {
        self.gpu.store(on && cfg!(unix), Ordering::Relaxed);
        self
    }

    /// Whether views here open on the GPU: the GPU helper, not given up.
    pub fn gpu(&self) -> bool {
        self.gpu.load(Ordering::Relaxed)
    }

    /// Whether the helper is running.
    pub fn started(&self) -> bool {
        self.child.lock().unwrap().is_some()
    }

    /// Whether this GPU helper has given up on the GPU: it exited asking for the CPU, or died
    /// before the engine got a single GPU frame from it. Noticed (and logged) once; from then
    /// on its views belong on the CPU helper.
    pub fn gave_up(&self) -> bool {
        if self.gave_up.load(Ordering::Relaxed) {
            return true;
        }
        if !self.gpu() {
            return false;
        }
        let mut guard = self.child.lock().unwrap();
        let Some((child, _)) = guard.as_mut() else {
            return false;
        };
        let Ok(Some(status)) = child.try_wait() else {
            return false;
        };
        let delivered = self.gpu_delivered.load(Ordering::Relaxed);
        let Some(why) = gpu_fallback_reason(status.code(), delivered) else {
            return false;
        };
        if !self.gave_up.swap(true, Ordering::Relaxed) {
            self.gpu.store(false, Ordering::Relaxed);
            eprintln!(
                "castwright-media: GPU-painted browser sources move to the CPU helper: {why} ({status})"
            );
        }
        true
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
        // A GPU helper that gave up starts again on the CPU, should anything still ask it to.
        self.gave_up();
        let mut guard = self.child.lock().unwrap();
        if let Some((child, _)) = guard.as_mut()
            && matches!(child.try_wait(), Ok(None))
        {
            return Ok(());
        }
        let gpu = self.gpu();
        if gpu {
            eprintln!("castwright-media: starting the GPU browser helper");
        }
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
        Ok(())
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

    /// Reload a page, as a browser's reload does: its scripts start again from the top. A
    /// no-op while the helper isn't running, or for a page this helper doesn't have.
    pub fn reload(&self, id: &str) -> Result<(), String> {
        if !self.alive() {
            return Ok(());
        }
        self.send(&serde_json::json!({ "op": "reload", "id": id }))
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
    /// The CPU helper, for a view on the GPU helper to move to if that gives up.
    cpu_host: Option<Arc<BrowserHost>>,
    /// On the GPU helper, showing the calibration pattern since then, before the page itself:
    /// the open command to send once it passes.
    calibrating: Option<(Instant, serde_json::Value)>,
    /// Why this view moves to the CPU helper at the next look, if it does (a calibration that
    /// never finished).
    to_cpu: Option<String>,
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
            cpu_host: None,
            calibrating: None,
            to_cpu: None,
        }
    }

    /// Paint on `gpu_host` (the GPU helper), with `sink` taking the frames, instead of the
    /// host the view was made with — which it moves back to if the GPU helper gives up.
    #[cfg(unix)]
    pub fn on_gpu(mut self, gpu_host: Arc<BrowserHost>, sink: Arc<dyn GpuFrameSink>) -> Self {
        self.cpu_host = Some(std::mem::replace(&mut self.host, gpu_host));
        self.gpu_sink = Some(sink);
        self
    }

    /// Whether the view paints on the GPU helper (it asked, and that hasn't given up).
    pub fn on_gpu_helper(&self) -> bool {
        self.cpu_host.is_some()
    }

    /// If the GPU helper gave up, or this view's own GPU frames came out wrong, move to the CPU
    /// helper. Whether the view moved.
    fn leave_gpu_if_given_up(&mut self) -> bool {
        if self.cpu_host.is_none() {
            return false;
        }
        #[cfg(unix)]
        let failed = self.gpu_sink.as_ref().and_then(|s| match s.calibration() {
            Calibration::Failed(why) => Some(why),
            _ => None,
        });
        #[cfg(not(unix))]
        let failed: Option<String> = None;
        let own = self.to_cpu.take().or(failed);
        if own.is_none() && !self.host.gave_up() {
            return false;
        }
        if let Some(why) = &own {
            // Only this view: close it on the GPU helper, which carries on for the others.
            eprintln!(
                "castwright-media: browser source {}: moving to the CPU helper: {why}",
                self.id
            );
            if self.host.alive() {
                let _ = self
                    .host
                    .send(&serde_json::json!({ "op": "close", "id": self.id }));
            }
        }
        self.close_gpu_link();
        self.calibrating = None;
        self.host = self.cpu_host.take().expect("checked");
        eprintln!(
            "castwright-media: browser source {}: reopening on the CPU helper",
            self.id
        );
        true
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

/// The calibration pattern a GPU-painted view shows first (castwright/castwright#431): 16-px
/// cells, each a colour worked out from its place. The engine reads the copied frame back and
/// checks every cell, so a buffer whose layout was read wrong — tiled memory read as rows,
/// which scrambled the bench's Starting Soon into streaks — is caught before the source's own
/// page is ever shown. A view that fails moves to the CPU helper.
pub mod calibration {
    /// A cell's side, in pixels.
    pub const CELL: usize = 16;
    /// How far a channel may be off and still match (rendering can round).
    const TOLERANCE: u8 = 6;

    /// The cell at column `cx`, row `cy`: red, green, blue. Neighbours always differ in every
    /// channel, and the pattern repeats only far apart.
    pub fn color(cx: usize, cy: usize) -> [u8; 3] {
        [
            ((cx * 37 + 11) % 256) as u8,
            ((cy * 53 + 7) % 256) as u8,
            (((cx + cy) * 29 + 3) % 256) as u8,
        ]
    }

    /// The page: a canvas filling the view, cells drawn by a script that uses the same formula
    /// as [`color`]. No background, so it reads as blank until it has drawn.
    pub fn url() -> String {
        let html = "<!doctype html><body style=\"margin:0;overflow:hidden\"><canvas id=c \
                    style=\"display:block\"></canvas><script>var c=document.getElementById('c');\
                    c.width=innerWidth;c.height=innerHeight;var g=c.getContext('2d');\
                    for(var y=0;y*16<c.height;y++)for(var x=0;x*16<c.width;x++){g.fillStyle='rgb('+\
                    ((x*37+11)%256)+','+((y*53+7)%256)+','+(((x+y)*29+3)%256)+')';\
                    g.fillRect(x*16,y*16,16,16)}</script>";
        let mut url = String::from("data:text/html,");
        for b in html.bytes() {
            if b.is_ascii_alphanumeric() {
                url.push(b as char);
            } else {
                url.push_str(&format!("%{b:02X}"));
            }
        }
        url
    }

    /// What a frame of the pattern says.
    #[derive(Debug, Clone, PartialEq)]
    pub enum Verdict {
        /// Not drawn yet (mostly transparent): wait for the next frame.
        Blank,
        /// Every cell, or near enough, is where and what it should be.
        Matches,
        /// The picture's wrong: what share of cells matched, and the first that didn't.
        Wrong { matched: f32, example: String },
    }

    /// Check a `width`×`height` BGRA frame (rows `width × 4` bytes) against the pattern, at
    /// each whole cell's centre.
    pub fn check(bgra: &[u8], width: usize, height: usize) -> Verdict {
        let (cols, rows) = (width / CELL, height / CELL);
        if cols == 0 || rows == 0 || bgra.len() < width * height * 4 {
            return Verdict::Blank;
        }
        let (mut matched, mut clear, mut example) = (0usize, 0usize, None);
        for cy in 0..rows {
            for cx in 0..cols {
                let (x, y) = (cx * CELL + CELL / 2, cy * CELL + CELL / 2);
                let at = (y * width + x) * 4;
                let [b, g, r, a] = [bgra[at], bgra[at + 1], bgra[at + 2], bgra[at + 3]];
                let [er, eg, eb] = color(cx, cy);
                if a < 250 {
                    clear += 1;
                } else if r.abs_diff(er) <= TOLERANCE
                    && g.abs_diff(eg) <= TOLERANCE
                    && b.abs_diff(eb) <= TOLERANCE
                {
                    matched += 1;
                } else if example.is_none() {
                    example = Some(format!(
                        "cell ({cx}, {cy}) is rgb({r}, {g}, {b}), not rgb({er}, {eg}, {eb})"
                    ));
                }
            }
        }
        let cells = cols * rows;
        if clear * 10 > cells {
            return Verdict::Blank;
        }
        if matched * 100 >= cells * 95 {
            Verdict::Matches
        } else {
            Verdict::Wrong {
                matched: matched as f32 / cells as f32,
                example: example.unwrap_or_default(),
            }
        }
    }

    /// The pattern as the view would paint it, BGRA, for tests.
    pub fn render(width: usize, height: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                let [r, g, b] = color(x / CELL, y / CELL);
                out.extend_from_slice(&[b, g, r, 255]);
            }
        }
        out
    }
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
    /// The view is about to show the [`calibration`] pattern: check its frames against it,
    /// and show none of them.
    fn calibrate(&self) {}
    /// How the calibration went. A sink that doesn't check passes everything.
    fn calibration(&self) -> Calibration {
        Calibration::Passed
    }
    /// The helper connected (again): a reopened view's frames follow.
    fn connected(&self) {}
}

/// Where a GPU-painted view's calibration has got to.
#[derive(Debug, Clone, PartialEq)]
pub enum Calibration {
    /// Waiting for a frame of the pattern.
    Waiting,
    /// The pattern came through right: the view's own page can follow.
    Passed,
    /// It didn't: the view belongs on the CPU helper.
    Failed(String),
}

/// How long a GPU view's calibration may take before it gives up and paints on the CPU.
pub const CALIBRATION_TIMEOUT: Duration = Duration::from_secs(10);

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
            let mut rx = match GpuReceiver::new(sock, POLL) {
                Ok(rx) => rx,
                Err(e) => {
                    eprintln!("castwright-media: GPU frame socket: {e}");
                    continue;
                }
            };
            sink.connected();
            while !stop.load(Ordering::Relaxed) {
                // A reopened view connects afresh while the old one may not have let go yet
                // (CEF closes a browser in its own time): the newest connection wins.
                if let Ok((sock, _)) = listener.accept() {
                    match GpuReceiver::new(sock, POLL) {
                        Ok(newer) => {
                            rx = newer;
                            sink.connected();
                        }
                        Err(e) => eprintln!("castwright-media: GPU frame socket: {e}"),
                    }
                }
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
        self.leave_gpu_if_given_up();
        self.host.ensure()?;
        let _ = std::fs::remove_file(&self.shm);
        let mut open = serde_json::json!({
            "op": "open", "id": self.id, "url": url,
            "width": self.width, "height": self.height, "fps": self.fps,
            "shm": self.shm,
        });
        self.calibrating = None;
        if let Some(gpu) = self.open_gpu_link()? {
            open["gpu"] = serde_json::json!(gpu);
            // The calibration pattern first, at the view's size; the page once it checks out.
            #[cfg(unix)]
            if let Some(sink) = &self.gpu_sink {
                sink.calibrate();
                let mut pattern = open.clone();
                pattern["url"] = serde_json::json!(calibration::url());
                self.calibrating = Some((Instant::now(), open));
                open = pattern;
            }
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
        // Liveness first, then whether the GPU helper gave up: the other way round, a helper
        // exiting in between would read as a crash.
        let alive = self.host.alive();
        if self.leave_gpu_if_given_up() {
            // Reopen on the CPU helper. Starting, not failed: no fallback slate, no restart
            // backoff, and the compositor keeps this view's last frame up until the CPU helper
            // paints it.
            return match self.start() {
                Ok(()) => UnitHealth::Starting,
                Err(e) => UnitHealth::Failed(e),
            };
        }
        if !alive {
            return UnitHealth::Failed("browser helper exited".into());
        }
        #[cfg(unix)]
        if let Some((since, _)) = &self.calibrating {
            let state = self
                .gpu_sink
                .as_ref()
                .map_or(Calibration::Passed, |s| s.calibration());
            match state {
                Calibration::Passed => {
                    // Now the page itself, in the same view on the same socket.
                    let (_, open) = self.calibrating.take().expect("checked");
                    if let Err(e) = self.host.send(&open) {
                        return UnitHealth::Failed(e);
                    }
                    self.started = Some(Instant::now());
                    self.reader = None;
                    return UnitHealth::Starting;
                }
                Calibration::Waiting if since.elapsed() < CALIBRATION_TIMEOUT => {
                    return UnitHealth::Starting;
                }
                Calibration::Waiting => {
                    self.to_cpu = Some(format!(
                        "no frame of the calibration pattern in {} s",
                        CALIBRATION_TIMEOUT.as_secs()
                    ));
                }
                // Moves below, at the next look.
                Calibration::Failed(_) => {}
            }
            if self.leave_gpu_if_given_up() {
                return match self.start() {
                    Ok(()) => UnitHealth::Starting,
                    Err(e) => UnitHealth::Failed(e),
                };
            }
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
        // The page didn't load (castwright/castwright#829). The helper shows nothing rather than
        // Chromium's error page; failing here has the supervisor open it again with a backoff.
        if let Some(why) = r.error() {
            return UnitHealth::Failed(format!("the page didn't load: {why}"));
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
    fn a_host_paints_on_the_cpu_unless_made_the_gpu_helper() {
        let host = BrowserHost::new("castwright-browser");
        assert!(!host.gpu());
        assert!(!host.gave_up());
        let host = host.with_gpu(true);
        assert_eq!(host.gpu(), cfg!(unix));
        assert!(!host.gave_up(), "not started, so nothing to give up yet");
        assert!(!host.started());
    }

    #[test]
    fn gpu_paint_needs_linux_an_x_display_and_no_kill_switch() {
        assert_eq!(gpu_unavailable_in(true, None, Some(":0")), None);
        assert_eq!(gpu_unavailable_in(true, Some("1"), Some(":0")), None);
        assert!(gpu_unavailable_in(true, Some("0"), Some(":0")).is_some());
        assert!(gpu_unavailable_in(true, None, None).is_some());
        assert!(gpu_unavailable_in(true, None, Some(" ")).is_some());
        assert!(gpu_unavailable_in(false, None, Some(":0")).is_some());
    }

    /// `pic` stored the way AMD's swizzled layouts roughly store it: `b`×`b` blocks one after
    /// another, each in Z (Morton) order (x and y address bits interleaved, as in the 256-byte
    /// micro blocks and 64 KiB blocks of the standard swizzles), then read back as plain rows —
    /// what the bench's GPU path did. Sides must be multiples of `b`, a power of two.
    fn swizzled_read_as_rows(pic: &[u8], w: usize, h: usize, b: usize) -> Vec<u8> {
        let bits = b.trailing_zeros();
        let mut out = Vec::with_capacity(pic.len());
        for by in (0..h).step_by(b) {
            for bx in (0..w).step_by(b) {
                for m in 0..b * b {
                    let (mut x, mut y) = (0, 0);
                    for k in 0..bits {
                        x |= ((m >> (2 * k)) & 1) << k;
                        y |= ((m >> (2 * k + 1)) & 1) << k;
                    }
                    let at = ((by + y) * w + bx + x) * 4;
                    out.extend_from_slice(&pic[at..at + 4]);
                }
            }
        }
        out
    }

    /// `pic` stored as `t`×`t` tiles, each tile's rows together, then read back as rows.
    fn tiled_read_as_rows(pic: &[u8], w: usize, h: usize, t: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(pic.len());
        for ty in (0..h).step_by(t) {
            for tx in (0..w).step_by(t) {
                for y in ty..ty + t {
                    let at = (y * w + tx) * 4;
                    out.extend_from_slice(&pic[at..at + t * 4]);
                }
            }
        }
        out
    }

    #[test]
    fn the_pattern_read_right_matches_at_every_size_the_bench_uses() {
        for (w, h) in [(1920, 1080), (800, 600), (450, 700), (400, 200), (600, 90)] {
            let pic = calibration::render(w, h);
            assert_eq!(
                calibration::check(&pic, w, h),
                calibration::Verdict::Matches,
                "{w}×{h}"
            );
        }
    }

    #[test]
    fn the_pattern_survives_rounding() {
        let (w, h) = (400, 200);
        let mut pic = calibration::render(w, h);
        for (i, v) in pic.iter_mut().enumerate() {
            if i % 4 != 3 {
                *v = v.saturating_add((i % 5) as u8); // off by up to 4
            }
        }
        assert_eq!(
            calibration::check(&pic, w, h),
            calibration::Verdict::Matches
        );
    }

    #[test]
    fn a_swizzled_buffer_read_as_rows_never_matches() {
        let (w, h) = (1920, 1024);
        let pic = calibration::render(w, h);
        for b in [8, 16, 32, 64, 128] {
            let wrong = swizzled_read_as_rows(&pic, w, h, b);
            let v = calibration::check(&wrong, w, h);
            assert!(
                matches!(v, calibration::Verdict::Wrong { matched, .. } if matched < 0.5),
                "{b}×{b} blocks: {v:?}"
            );
        }
        for t in [8, 16, 64] {
            let wrong = tiled_read_as_rows(&pic, w, h, t);
            assert!(
                matches!(
                    calibration::check(&wrong, w, h),
                    calibration::Verdict::Wrong { .. }
                ),
                "{t}×{t} tiles"
            );
        }
        // A small view too: CEF's 400×200 buffer is 512 wide; read at the wrong pitch.
        let (w, h) = (512, 256);
        let pic = calibration::render(w, h);
        let wrong = swizzled_read_as_rows(&pic, w, h, 8);
        assert!(matches!(
            calibration::check(&wrong, w, h),
            calibration::Verdict::Wrong { .. }
        ));
    }

    #[test]
    fn an_undrawn_pattern_is_waited_for_not_judged() {
        let (w, h) = (400, 200);
        assert_eq!(
            calibration::check(&vec![0; w * h * 4], w, h),
            calibration::Verdict::Blank
        );
        // Half drawn.
        let mut pic = calibration::render(w, h);
        pic[w * h * 2..].fill(0);
        assert_eq!(calibration::check(&pic, w, h), calibration::Verdict::Blank);
        assert_eq!(calibration::check(&[], 8, 8), calibration::Verdict::Blank);
    }

    #[test]
    fn the_pattern_page_is_a_data_url_with_the_same_formula() {
        let url = calibration::url();
        assert!(url.starts_with("data:text/html,"));
        assert!(
            !url[15..].contains(['<', '>', ' ', '"', '#', '\'']),
            "all escaped"
        );
        // The script's numbers are [`calibration::color`]'s.
        let decoded: String = {
            let b = &url.as_bytes()[15..];
            let mut out = Vec::new();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'%' {
                    out.push(
                        u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap(), 16)
                            .unwrap(),
                    );
                    i += 3;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            String::from_utf8(out).unwrap()
        };
        for part in ["x*37+11", "y*53+7", "(x+y)*29+3", "y*16", "x*16"] {
            assert!(decoded.contains(part), "{part}");
        }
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
