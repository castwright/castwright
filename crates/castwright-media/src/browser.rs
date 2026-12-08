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

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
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
}

impl BrowserHost {
    /// A host that runs `program` (normally `castwright-browser`) on first use.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: vec![],
            env: vec![],
            child: Mutex::new(None),
        }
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
        if let Some((child, _)) = guard.as_mut()
            && matches!(child.try_wait(), Ok(None))
        {
            return Ok(());
        }
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .envs(self.env.iter().cloned())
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

impl Unit for BrowserUnit {
    fn start(&mut self) -> Result<(), String> {
        // A plugin that's down fails the start: the supervisor shows the fallback and retries.
        let url = self.resolve()?;
        self.host.ensure()?;
        let _ = std::fs::remove_file(&self.shm);
        self.host.send(&serde_json::json!({
            "op": "open", "id": self.id, "url": url,
            "width": self.width, "height": self.height, "fps": self.fps,
            "shm": self.shm,
        }))?;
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
        let _ = std::fs::remove_file(&self.shm);
    }

    fn health(&mut self) -> UnitHealth {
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
        let seq = r.seq();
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
