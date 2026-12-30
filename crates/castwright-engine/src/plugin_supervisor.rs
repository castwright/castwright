// SPDX-License-Identifier: AGPL-3.0-or-later
//! The plugin supervisor (#235, `docs/plugin-api.md` §1 and §5): runs managed plugins and
//! tracks attached ones, and moves each through its states in the plugin registry.
//!
//! - **Managed** (the manifest has `[run]`): a [`PluginUnit`] on a [`Supervisor`] of its
//!   own, so plugins get the same backoff as sources and never share a lock, a status entry
//!   or a fallback slate with program output. Each start makes a fresh token (memory only)
//!   and writes it to a 0600 file in the runtime dir, then runs `[run].command` in the
//!   plugin's folder, in a process group of its own, with `CASTWRIGHT_API`,
//!   `CASTWRIGHT_PLUGIN_ID`, `CASTWRIGHT_PLUGIN_TOKEN_FILE` and `CASTWRIGHT_PLUGIN_API`, and
//!   none of the engine's other `CASTWRIGHT_*` variables. stdout and stderr go to
//!   `<state>/castwright/plugins/<id>.log`, rotated, with tokens redacted. It has
//!   [`Config::hello_timeout`] to say `plugin.hello`. Exiting, its socket closing, a
//!   refused or missing hello, or [`Config::health_misses`] failed health checks in a row
//!   is a crash: backoff 1 s doubling to 8 s, and 5 crashes in 5 minutes is `failed` until
//!   [`PluginSupervisor::restart`]. Stopping sends `plugin.shutdown`, waits the grace
//!   period, then SIGTERM, then SIGKILL, to the whole group; then the token is revoked and
//!   its file deleted. On Linux a plugin also gets SIGKILL if the engine dies.
//! - **Attached** (no `[run]`): nothing to start. It's `running` while its socket is
//!   connected and `enabled` ("disconnected") when it isn't. It's never restarted.
//!
//! Which plugins run follows the registry: one that's enabled and granted runs; one a rescan
//! moves to `found` (disabled), `needs-approval` or `invalid` is stopped; one whose manifest
//! or grant changed is restarted.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_api::plugin_links::{PluginLinks, ShutdownReason};
use castwright_api::{Api, SharedPlugins};
use castwright_core::plugins::{API_MAJORS, Manifest, Mode, Run, State};

use crate::supervisor::{Backoff, Supervisor, Unit, UnitHealth, UnitState};

/// How the supervisor runs plugins. [`Config::new`] has the spec's numbers; tests shrink
/// them.
#[derive(Debug, Clone)]
pub struct Config {
    /// The engine's base URL, for `CASTWRIGHT_API`.
    pub api_url: String,
    /// Where token files go (made 0700).
    pub runtime_dir: PathBuf,
    /// Where plugin logs go.
    pub log_dir: PathBuf,
    pub hello_timeout: Duration,
    pub health_every: Duration,
    pub health_timeout: Duration,
    /// Failed health checks in a row that count as a crash.
    pub health_misses: u32,
    /// `plugin.shutdown`'s `grace_ms`: how long a plugin has to exit on its own.
    pub grace: Duration,
    /// How long after SIGTERM before SIGKILL.
    pub term_wait: Duration,
    pub backoff: Backoff,
    /// How often the supervisor looks.
    pub tick: Duration,
    /// A log is rotated past this many bytes…
    pub log_max: u64,
    /// …keeping this many old ones (`<id>.log.1` …).
    pub log_keep: u32,
}

impl Config {
    pub fn new(api_url: impl Into<String>) -> Self {
        Self {
            api_url: api_url.into(),
            runtime_dir: default_runtime_dir(),
            log_dir: default_log_dir(),
            hello_timeout: Duration::from_secs(10),
            health_every: Duration::from_secs(10),
            health_timeout: Duration::from_secs(2),
            health_misses: 3,
            grace: Duration::from_secs(2),
            term_wait: Duration::from_secs(2),
            backoff: Backoff {
                give_up: Some((5, Duration::from_secs(300))),
                ..Backoff::default()
            },
            tick: Duration::from_millis(250),
            log_max: 1024 * 1024,
            log_keep: 3,
        }
    }
}

/// `$XDG_RUNTIME_DIR/castwright/plugins`, else a per-user folder in the temp dir.
pub fn default_runtime_dir() -> PathBuf {
    if let Some(d) = dirs::runtime_dir() {
        return d.join("castwright").join("plugins");
    }
    #[cfg(unix)]
    let name = format!("castwright-plugins-{}", rustix::process::getuid().as_raw());
    #[cfg(not(unix))]
    let name = "castwright-plugins".to_string();
    std::env::temp_dir().join(name)
}

/// `plugins/` beside the API token, in the state dir.
pub fn default_log_dir() -> PathBuf {
    crate::api_token::default_path()
        .and_then(|p| p.parent().map(|d| d.join("plugins")))
        .unwrap_or_else(|| std::env::temp_dir().join("castwright-plugin-logs"))
}

/// The engine's base URL from the address it listens on: loopback when it listens on all.
pub fn api_url(bind: std::net::SocketAddr) -> String {
    let ip = match bind.ip() {
        std::net::IpAddr::V4(v) if v.is_unspecified() => "127.0.0.1".to_string(),
        std::net::IpAddr::V6(v) if v.is_unspecified() => "[::1]".to_string(),
        std::net::IpAddr::V4(v) => v.to_string(),
        std::net::IpAddr::V6(v) => format!("[{v}]"),
    };
    format!("http://{ip}:{}", bind.port())
}

// ---------------------------------------------------------------------------------------
// Logs

/// A plugin's stdout and stderr, one file, rotated by size. Tokens never get written.
struct PluginLog {
    path: PathBuf,
    file: Option<std::fs::File>,
    size: u64,
    max: u64,
    keep: u32,
    /// The current start's token, to redact even without its `cwt_` prefix.
    secret: Option<String>,
}

/// Every `cwt_` followed by 64 hex digits, and `secret` wherever it is, blanked.
fn redact(line: &str, secret: Option<&str>) -> String {
    let mut out = match secret {
        Some(s) if !s.is_empty() => line.replace(s, "[token]"),
        _ => line.to_string(),
    };
    let mut from = 0;
    while let Some(at) = out[from..].find("cwt_").map(|i| i + from) {
        let hex = out[at + 4..]
            .bytes()
            .take_while(u8::is_ascii_hexdigit)
            .count();
        if hex >= 32 {
            out.replace_range(at..at + 4 + hex, "[token]");
            from = at + "[token]".len();
        } else {
            from = at + 4;
        }
    }
    out
}

impl PluginLog {
    fn open(dir: &Path, id: &str, max: u64, keep: u32) -> Self {
        let path = dir.join(format!("{id}.log"));
        let mut log = Self {
            path,
            file: None,
            size: 0,
            max,
            keep,
            secret: None,
        };
        log.reopen();
        log
    }

    fn reopen(&mut self) {
        if let Some(d) = self.path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        match opts.open(&self.path) {
            Ok(f) => {
                self.size = f.metadata().map(|m| m.len()).unwrap_or(0);
                self.file = Some(f);
            }
            Err(e) => {
                tracing::warn!(log = %self.path.display(), "can't open a plugin log: {e}");
                self.file = None;
            }
        }
    }

    fn rotate(&mut self) {
        self.file = None;
        let old = |n: u32| PathBuf::from(format!("{}.{n}", self.path.display()));
        for n in (1..self.keep).rev() {
            let _ = std::fs::rename(old(n), old(n + 1));
        }
        if self.keep > 0 {
            let _ = std::fs::rename(&self.path, old(1));
        } else {
            let _ = std::fs::remove_file(&self.path);
        }
        self.reopen();
    }

    fn line(&mut self, stream: &str, text: &str) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let line = format!(
            "{} {stream} {}\n",
            castwright_core::stream_events::rfc3339(secs),
            redact(text, self.secret.as_deref())
        );
        if self.size > 0 && self.size + line.len() as u64 > self.max {
            self.rotate();
        }
        if let Some(f) = self.file.as_mut()
            && f.write_all(line.as_bytes()).is_ok()
        {
            self.size += line.len() as u64;
        }
    }
}

/// Copies one of a child's pipes into its log, a line at a time, until it closes.
fn pipe_to_log(
    stream: &'static str,
    pipe: impl std::io::Read + Send + 'static,
    log: Arc<Mutex<PluginLog>>,
    id: &str,
) {
    let spawned = std::thread::Builder::new()
        .name(format!("plugin {id} {stream}"))
        .spawn(move || {
            let mut r = std::io::BufReader::new(pipe);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match r.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        buf.truncate(8192);
                        let text = String::from_utf8_lossy(&buf);
                        let text = text.trim_end_matches(['\n', '\r']);
                        log.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .line(stream, text);
                    }
                }
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("can't read a plugin's {stream}: {e}");
    }
}

// ---------------------------------------------------------------------------------------
// Health checks

/// `GET <base_url><path>` every so often on a thread of its own; counts misses in a row.
struct HealthCheck {
    stop: Arc<AtomicBool>,
    misses: Arc<AtomicU32>,
}

impl HealthCheck {
    fn start(id: &str, base_url: &str, path: &str, every: Duration, timeout: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let misses = Arc::new(AtomicU32::new(0));
        let (s, m) = (stop.clone(), misses.clone());
        let host = base_url
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_string();
        let path = path.to_string();
        let spawned = std::thread::Builder::new()
            .name(format!("plugin {id} health"))
            .spawn(move || {
                loop {
                    let until = Instant::now() + every;
                    while Instant::now() < until {
                        if s.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(every.min(Duration::from_millis(50)));
                    }
                    if healthy(&host, &path, timeout) {
                        m.store(0, Ordering::Relaxed);
                    } else {
                        m.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        if let Err(e) = spawned {
            tracing::warn!(plugin = id, "can't start its health check: {e}");
        }
        Self { stop, misses }
    }

    fn misses(&self) -> u32 {
        self.misses.load(Ordering::Relaxed)
    }
}

impl Drop for HealthCheck {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A plain HTTP/1.1 GET to a loopback `host[:port]`; a 2xx is healthy.
fn healthy(host: &str, path: &str, timeout: Duration) -> bool {
    use std::io::Read;
    use std::net::ToSocketAddrs;
    let addr = if host
        .rsplit_once(':')
        .is_some_and(|(h, p)| !h.ends_with(':') && p.bytes().all(|b| b.is_ascii_digit()))
    {
        host.to_string()
    } else {
        format!("{host}:80")
    };
    let Some(sock) = addr.to_socket_addrs().ok().and_then(|mut a| a.next()) else {
        return false;
    };
    let Ok(mut s) = std::net::TcpStream::connect_timeout(&sock, timeout) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    if s.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut head = [0u8; 12];
    let mut got = 0;
    while got < head.len() {
        match s.read(&mut head[got..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
    }
    // "HTTP/1.x 2"
    got >= 10 && head.starts_with(b"HTTP/1.") && head[9] == b'2'
}

// ---------------------------------------------------------------------------------------
// Processes

/// Writes the token to `<dir>/<id>.token`, mode 0600, in a 0700 folder.
fn write_token(dir: &Path, id: &str, secret: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = dir.join(format!("{id}.token"));
    let _ = std::fs::remove_file(&path);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(&path)?;
    f.write_all(secret.as_bytes())?;
    f.sync_all()?;
    Ok(path)
}

/// What `[run].command` runs (spec §2): an absolute path as given; a relative path with a
/// separator, relative to the plugin's folder; a bare name, the file of that name in the
/// folder if there is one (`<name>.exe` too on Windows), otherwise the name, for `PATH`.
/// `Command::new` alone would only search `PATH`, whatever the working dir (#332).
fn program(dir: &Path, command: &str) -> PathBuf {
    let p = Path::new(command);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if p.components().count() > 1 {
        return dir.join(p);
    }
    let mut here = vec![dir.join(p)];
    if cfg!(windows) && p.extension().is_none() {
        here.push(dir.join(format!("{command}.exe")));
    }
    here.into_iter()
        .find(|f| f.is_file())
        .unwrap_or_else(|| p.to_path_buf())
}

/// Spawns `cmd`. On Linux the child gets SIGKILL when its parent *thread* dies, so every
/// plugin is spawned from one thread that lives as long as the engine.
#[cfg(target_os = "linux")]
fn spawn_child(mut cmd: Command) -> std::io::Result<Child> {
    use std::os::unix::process::CommandExt;
    use std::sync::OnceLock;
    use std::sync::mpsc;
    type Req = (Command, mpsc::Sender<std::io::Result<Child>>);
    static SPAWNER: OnceLock<Mutex<mpsc::Sender<Req>>> = OnceLock::new();
    // SAFETY: only prctl, which is async-signal-safe, between fork and exec. PDEATHSIG fires
    // when the spawning *thread* ends, which is why the spawner below lives for good.
    #[allow(unsafe_code)]
    unsafe {
        cmd.pre_exec(|| {
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL))?;
            Ok(())
        });
    }
    let tx = SPAWNER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Req>();
        let _ = std::thread::Builder::new()
            .name("plugin spawner".into())
            .spawn(move || {
                while let Ok((mut cmd, reply)) = rx.recv() {
                    let _ = reply.send(cmd.spawn());
                }
            });
        Mutex::new(tx)
    });
    let (reply, answer) = mpsc::channel();
    tx.lock()
        .unwrap_or_else(|e| e.into_inner())
        .send((cmd, reply))
        .map_err(|_| std::io::Error::other("the plugin spawner is gone"))?;
    answer
        .recv()
        .map_err(|_| std::io::Error::other("the plugin spawner is gone"))?
}

#[cfg(not(target_os = "linux"))]
fn spawn_child(mut cmd: Command) -> std::io::Result<Child> {
    cmd.spawn()
}

/// Signals the child's whole process group (it leads one of its own).
#[cfg(unix)]
fn signal_group(pid: u32, sig: rustix::process::Signal) {
    if let Some(pid) = rustix::process::Pid::from_raw(pid as i32) {
        let _ = rustix::process::kill_process_group(pid, sig);
    }
}

fn describe(status: std::process::ExitStatus) -> String {
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return format!("killed by signal {sig}");
    }
    match status.code() {
        Some(c) => format!("exited with status {c}"),
        None => "exited".into(),
    }
}

/// Waits up to `d` for the child to exit.
fn wait_for(child: &mut Child, d: Duration) -> bool {
    let until = Instant::now() + d;
    loop {
        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---------------------------------------------------------------------------------------
// The managed unit

/// What the supervisor and a unit share about stopping it.
#[derive(Clone)]
struct StopNote(Arc<Mutex<(ShutdownReason, Option<Instant>)>>);

impl StopNote {
    fn new() -> Self {
        Self(Arc::new(Mutex::new((ShutdownReason::Restart, None))))
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, (ShutdownReason, Option<Instant>)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn set(&self, reason: ShutdownReason) {
        self.lock().0 = reason;
    }
}

struct Running {
    child: Child,
    pid: u32,
    token_file: PathBuf,
    started: Instant,
    hellos_before: u64,
    conn: Option<u64>,
    health: Option<HealthCheck>,
}

/// One managed plugin, for the [`Supervisor`].
struct PluginUnit {
    id: String,
    dir: PathBuf,
    run: Run,
    granted: Vec<String>,
    api: Api,
    links: PluginLinks,
    cfg: Arc<Config>,
    log: Arc<Mutex<PluginLog>>,
    note: StopNote,
    running: Option<Running>,
}

impl PluginUnit {
    fn log(&self, text: &str) {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .line("engine", text);
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(program(&self.dir, &self.run.command));
        cmd.args(&self.run.args).current_dir(&self.dir);
        // Plugins are other people's code: none of the engine's own settings or secrets.
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("CASTWRIGHT_") {
                cmd.env_remove(k);
            }
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        cmd
    }

    fn cleanup(&mut self, token_file: Option<&Path>) {
        self.api.revoke_plugin_token(&self.id);
        if let Some(f) = token_file {
            let _ = std::fs::remove_file(f);
        }
        self.log.lock().unwrap_or_else(|e| e.into_inner()).secret = None;
    }
}

impl Unit for PluginUnit {
    fn start(&mut self) -> Result<(), String> {
        if self.running.is_some() {
            self.stop();
        }
        let secret = self
            .api
            .plugin_token(&self.id, &self.granted)
            .map_err(|e| format!("couldn't make its token: {e}"))?;
        self.log.lock().unwrap_or_else(|e| e.into_inner()).secret = Some(secret.clone());
        let token_file = match write_token(&self.cfg.runtime_dir, &self.id, &secret) {
            Ok(f) => f,
            Err(e) => {
                self.cleanup(None);
                return Err(format!("couldn't write its token file: {}", e.kind()));
            }
        };
        let mut cmd = self.command();
        cmd.env("CASTWRIGHT_API", &self.cfg.api_url)
            .env("CASTWRIGHT_PLUGIN_ID", &self.id)
            .env("CASTWRIGHT_PLUGIN_TOKEN_FILE", &token_file)
            .env("CASTWRIGHT_PLUGIN_API", API_MAJORS.join(","));
        let hellos_before = self.links.hellos(&self.id);
        let mut child = match spawn_child(cmd) {
            Ok(c) => c,
            Err(e) => {
                self.cleanup(Some(&token_file));
                let why = format!("couldn't start `{}`: {}", self.run.command, e.kind());
                self.log(&why);
                return Err(why);
            }
        };
        let pid = child.id();
        if let Some(out) = child.stdout.take() {
            pipe_to_log("stdout", out, self.log.clone(), &self.id);
        }
        if let Some(err) = child.stderr.take() {
            pipe_to_log("stderr", err, self.log.clone(), &self.id);
        }
        self.log(&format!("started (pid {pid})"));
        tracing::info!(plugin = %self.id, pid, "plugin started");
        *self.note.lock() = (ShutdownReason::Restart, None);
        self.running = Some(Running {
            child,
            pid,
            token_file,
            started: Instant::now(),
            hellos_before,
            conn: None,
            health: None,
        });
        Ok(())
    }

    fn stop(&mut self) {
        let Some(mut r) = self.running.take() else {
            return;
        };
        let (reason, sent) = *self.note.lock();
        let exited = matches!(r.child.try_wait(), Ok(Some(_)));
        if !exited {
            // `plugin.shutdown` first (the supervisor may have sent it already), then the
            // grace period, then SIGTERM, then SIGKILL.
            let sent = sent.or_else(|| {
                self.links
                    .shutdown(&self.id, reason, self.cfg.grace)
                    .then(Instant::now)
            });
            let graceful = sent.is_some_and(|at| {
                wait_for(&mut r.child, self.cfg.grace.saturating_sub(at.elapsed()))
            });
            if !graceful {
                #[cfg(unix)]
                {
                    signal_group(r.pid, rustix::process::Signal::TERM);
                    if !wait_for(&mut r.child, self.cfg.term_wait) {
                        self.log("still running after SIGTERM; sending SIGKILL");
                        signal_group(r.pid, rustix::process::Signal::KILL);
                    }
                }
                #[cfg(not(unix))]
                let _ = r.child.kill();
            }
        }
        // Whatever it left behind in its group goes too.
        #[cfg(unix)]
        signal_group(r.pid, rustix::process::Signal::KILL);
        let status = r
            .child
            .wait()
            .map(describe)
            .unwrap_or_else(|e| e.to_string());
        self.links.close(&self.id);
        self.cleanup(Some(&r.token_file));
        self.log(&format!("stopped ({status})"));
        tracing::info!(plugin = %self.id, %status, reason = reason.as_str(), "plugin stopped");
        *self.note.lock() = (ShutdownReason::Restart, None);
    }

    fn health(&mut self) -> UnitHealth {
        let Some(r) = self.running.as_mut() else {
            return UnitHealth::Failed("not running".into());
        };
        match r.child.try_wait() {
            Ok(Some(status)) => return UnitHealth::Failed(describe(status)),
            Err(e) => return UnitHealth::Failed(format!("can't tell whether it's running: {e}")),
            Ok(None) => {}
        }
        match self.links.connected(&self.id) {
            Some(c) => {
                if r.conn != Some(c.conn) {
                    r.conn = Some(c.conn);
                    r.health = match (&c.base_url, &self.run.health) {
                        (Some(base), Some(path)) => Some(HealthCheck::start(
                            &self.id,
                            base,
                            path,
                            self.cfg.health_every,
                            self.cfg.health_timeout,
                        )),
                        _ => None,
                    };
                }
                let misses = r.health.as_ref().map_or(0, HealthCheck::misses);
                if misses >= self.cfg.health_misses {
                    return UnitHealth::Failed(format!("missed {misses} health checks in a row"));
                }
                UnitHealth::Live { fps: None }
            }
            None if r.conn.is_some() || self.links.hellos(&self.id) > r.hellos_before => {
                UnitHealth::Failed("its connection closed".into())
            }
            None if r.started.elapsed() >= self.cfg.hello_timeout => UnitHealth::Failed(format!(
                "no plugin.hello within {} s",
                self.cfg.hello_timeout.as_secs_f32()
            )),
            None => UnitHealth::Starting,
        }
    }

    fn labels(&self) -> Vec<(&'static str, String)> {
        let misses = self
            .running
            .as_ref()
            .and_then(|r| r.health.as_ref())
            .map_or(0, HealthCheck::misses);
        if misses > 0 {
            vec![(
                "health",
                format!(
                    "missed {misses} health check{}",
                    if misses == 1 { "" } else { "s" }
                ),
            )]
        } else {
            Vec::new()
        }
    }
}

// ---------------------------------------------------------------------------------------
// The supervisor

/// What a running plugin was started with; a change restarts it.
type Print = (Manifest, Vec<String>);

struct Managed {
    print: Print,
    note: StopNote,
}

struct Attached {
    print: Print,
    conn: Option<u64>,
}

pub struct PluginSupervisor {
    cfg: Arc<Config>,
    sup: Supervisor,
    registry: SharedPlugins,
    api: Api,
    links: PluginLinks,
    managed: BTreeMap<String, Managed>,
    attached: BTreeMap<String, Attached>,
    logs: BTreeMap<String, Arc<Mutex<PluginLog>>>,
    /// The state each plugin was last moved to here.
    shown: BTreeMap<String, State>,
    stopped: bool,
}

/// One plugin as the registry has it, read under its lock.
struct Seen {
    id: String,
    dir: PathBuf,
    manifest: Option<Manifest>,
    state: State,
    granted: Vec<String>,
}

impl PluginSupervisor {
    pub fn new(cfg: Config, registry: SharedPlugins, api: Api) -> Self {
        let links = api.plugin_links();
        Self {
            sup: Supervisor::new(cfg.backoff.clone()),
            cfg: Arc::new(cfg),
            registry,
            api,
            links,
            managed: BTreeMap::new(),
            attached: BTreeMap::new(),
            logs: BTreeMap::new(),
            shown: BTreeMap::new(),
            stopped: false,
        }
    }

    fn seen(&self) -> Vec<Seen> {
        let r = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        r.plugins()
            .iter()
            .map(|p| Seen {
                id: p.id.clone(),
                dir: p.dir.clone(),
                manifest: p.manifest.clone(),
                state: p.state,
                granted: p.granted.clone(),
            })
            .collect()
    }

    fn log_for(&mut self, id: &str) -> Arc<Mutex<PluginLog>> {
        let cfg = &self.cfg;
        self.logs
            .entry(id.to_string())
            .or_insert_with(|| {
                Arc::new(Mutex::new(PluginLog::open(
                    &cfg.log_dir,
                    id,
                    cfg.log_max,
                    cfg.log_keep,
                )))
            })
            .clone()
    }

    fn add_managed(&mut self, p: &Seen, m: &Manifest, run: &Run, now: Instant) {
        let note = StopNote::new();
        let unit = PluginUnit {
            id: p.id.clone(),
            dir: p.dir.clone(),
            run: run.clone(),
            granted: p.granted.clone(),
            api: self.api.clone(),
            links: self.links.clone(),
            cfg: self.cfg.clone(),
            log: self.log_for(&p.id),
            note: note.clone(),
            running: None,
        };
        self.managed.insert(
            p.id.clone(),
            Managed {
                print: (m.clone(), p.granted.clone()),
                note,
            },
        );
        self.shown.remove(&p.id);
        self.sup.add(p.id.clone(), Box::new(unit), now);
    }

    fn remove_managed(&mut self, id: &str, reason: ShutdownReason) {
        if let Some(m) = self.managed.remove(id) {
            m.note.set(reason);
            self.sup.remove(id);
        }
        self.shown.remove(id);
    }

    fn remove_attached(&mut self, id: &str, reason: ShutdownReason) {
        if self.attached.remove(id).is_some() {
            self.links.shutdown(id, reason, self.cfg.grace);
            self.links.close(id);
        }
        self.shown.remove(id);
    }

    /// Starts what should run, stops what shouldn't, and restarts what changed.
    fn reconcile(&mut self, seen: &[Seen], now: Instant) {
        let wanted = |p: &Seen| {
            p.manifest.is_some()
                && !matches!(
                    p.state,
                    State::Found | State::Invalid | State::NeedsApproval
                )
        };
        let gone: Vec<(String, ShutdownReason)> = self
            .managed
            .keys()
            .chain(self.attached.keys())
            .filter(|id| !seen.iter().any(|p| &p.id == *id && wanted(p)))
            .map(|id| (id.clone(), ShutdownReason::Disabled))
            .collect();
        for (id, reason) in gone {
            self.remove_managed(&id, reason);
            self.remove_attached(&id, reason);
        }
        for p in seen.iter().filter(|p| wanted(p)) {
            let Some(m) = &p.manifest else { continue };
            let print = (m.clone(), p.granted.clone());
            let changed = self
                .managed
                .get(&p.id)
                .map(|x| &x.print)
                .or(self.attached.get(&p.id).map(|x| &x.print))
                .is_some_and(|old| *old != print);
            if changed {
                self.remove_managed(&p.id, ShutdownReason::Update);
                self.remove_attached(&p.id, ShutdownReason::Update);
            }
            match (m.mode(), &m.run) {
                (Mode::Managed, Some(run)) => {
                    if !self.managed.contains_key(&p.id) {
                        self.add_managed(p, m, run, now);
                    }
                }
                _ => {
                    self.attached
                        .entry(p.id.clone())
                        .or_insert(Attached { print, conn: None });
                }
            }
        }
    }

    /// The states each plugin should move through now, in order.
    fn states(&mut self, now: Instant) -> Vec<(String, State, Option<String>)> {
        let mut out = Vec::new();
        let snap = self.sup.snapshot(now);
        for id in self.managed.keys() {
            let Some(status) = snap.get(id) else { continue };
            let shown = self.shown.get(id).copied();
            match &status.state {
                UnitState::Starting => out.push((id.clone(), State::Starting, None)),
                UnitState::Live { .. } => match status.labels.get("health") {
                    Some(why) => out.push((id.clone(), State::Degraded, Some(why.clone()))),
                    None => out.push((id.clone(), State::Running, None)),
                },
                UnitState::Stalled => out.push((id.clone(), State::Degraded, None)),
                UnitState::Offline { reason, .. } => {
                    if !matches!(shown, Some(State::Crashed | State::Backoff)) {
                        out.push((id.clone(), State::Crashed, Some(reason.clone())));
                    }
                    out.push((id.clone(), State::Backoff, Some(reason.clone())));
                }
                UnitState::Failed { reason } => {
                    let (n, within) = self.cfg.backoff.give_up.unwrap_or_default();
                    out.push((
                        id.clone(),
                        State::Failed,
                        Some(format!(
                            "down {n} times in {} s; last: {reason}",
                            within.as_secs()
                        )),
                    ));
                }
                UnitState::Stopped => out.push((id.clone(), State::Stopped, None)),
            }
        }
        for (id, a) in self.attached.iter_mut() {
            let shown = self.shown.get(id).copied();
            match self.links.connected(id) {
                Some(c) => {
                    a.conn = Some(c.conn);
                    out.push((id.clone(), State::Running, None));
                }
                None if a.conn.take().is_some()
                    || matches!(shown, Some(State::Running | State::Degraded)) =>
                {
                    out.push((id.clone(), State::Enabled, Some("disconnected".into())));
                }
                None => {}
            }
        }
        out
    }

    fn apply(&mut self, moves: Vec<(String, State, Option<String>)>) {
        if moves.is_empty() {
            return;
        }
        let changes: Vec<_> = {
            let mut r = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            moves
                .into_iter()
                .filter_map(|(id, state, reason)| {
                    // A rescan can land between this tick's look at the registry and now. If
                    // it moved the plugin to a state only discovery sets (found, invalid,
                    // needs approval), that stands: writing `running` over `needs-approval`
                    // would make the next tick see an enabled plugin with a new manifest and
                    // restart it as an update instead of stopping it. The next tick stops it.
                    if r.get(&id).is_some_and(|p| {
                        matches!(
                            p.state,
                            State::Found | State::Invalid | State::NeedsApproval
                        )
                    }) {
                        return None;
                    }
                    self.shown.insert(id.clone(), state);
                    r.set_state(&id, state, reason)
                })
                .collect()
        };
        for c in &changes {
            match c.state {
                State::Crashed | State::Failed => {
                    tracing::warn!(plugin = %c.id, state = c.state.as_str(), reason = c.reason.as_deref().unwrap_or(""), "plugin")
                }
                _ => {
                    tracing::info!(plugin = %c.id, state = c.state.as_str(), reason = c.reason.as_deref().unwrap_or(""), "plugin")
                }
            }
            self.api.plugin_state(c);
        }
    }

    /// One look: follow the registry, poll the plugins, publish their states.
    pub fn tick(&mut self, now: Instant) {
        if self.stopped {
            return;
        }
        let seen = self.seen();
        self.reconcile(&seen, now);
        self.sup.tick(now);
        let moves = self.states(now);
        self.apply(moves);
    }

    /// Starts a managed plugin again now: the way out of `failed`. `false` when it isn't a
    /// managed plugin that's running here, or it's mid start or stop.
    pub fn restart(&mut self, id: &str) -> bool {
        let Some(m) = self.managed.get(id) else {
            return false;
        };
        m.note.set(ShutdownReason::Restart);
        self.shown.remove(id);
        let ok = self.sup.restart(id, Instant::now());
        let moves = self.states(Instant::now());
        self.apply(moves);
        ok
    }

    /// Stops every plugin, for the engine's exit: `plugin.shutdown` to all of them at once,
    /// so their grace periods overlap, then each is stopped in turn.
    pub fn stop_all(&mut self) {
        self.stopped = true;
        let at = Instant::now();
        for (id, m) in &self.managed {
            let sent = self
                .links
                .shutdown(id, ShutdownReason::EngineExit, self.cfg.grace)
                .then_some(at);
            *m.note.lock() = (ShutdownReason::EngineExit, sent);
        }
        for id in self.attached.keys() {
            self.links
                .shutdown(id, ShutdownReason::EngineExit, self.cfg.grace);
            self.links.close(id);
        }
        self.sup.stop_all();
        let moves = self
            .managed
            .keys()
            .map(|id| (id.clone(), State::Stopped, None))
            .collect();
        self.apply(moves);
    }
}

/// Starts the plugin supervisor on a thread of its own, looking every [`Config::tick`].
/// Stop it with [`PluginSupervisor::stop_all`].
pub fn spawn(cfg: Config, registry: SharedPlugins, api: Api) -> Arc<Mutex<PluginSupervisor>> {
    let every = cfg.tick;
    let sup = Arc::new(Mutex::new(PluginSupervisor::new(cfg, registry, api)));
    let looker = sup.clone();
    let spawned = std::thread::Builder::new()
        .name("plugins".into())
        .spawn(move || {
            loop {
                {
                    let mut s = looker.lock().unwrap_or_else(|e| e.into_inner());
                    if s.stopped {
                        return;
                    }
                    s.tick(Instant::now());
                }
                std::thread::sleep(every);
            }
        });
    if let Err(e) = spawned {
        tracing::error!("couldn't start the plugin supervisor: {e}");
    }
    sup
}

/// The supervisor as the API sees it ([`castwright_api::plugins::PluginControl`]):
/// `plugins.restart` and `plugins.log`.
pub struct Control {
    sup: Arc<Mutex<PluginSupervisor>>,
    log_dir: PathBuf,
}

impl Control {
    pub fn new(sup: Arc<Mutex<PluginSupervisor>>, log_dir: PathBuf) -> Self {
        Self { sup, log_dir }
    }
}

/// The last `n` lines of `<dir>/<id>.log`, reaching into the rotated `<id>.log.1` when the
/// current one is short. Redacted again on the way out.
pub fn read_log(dir: &Path, id: &str, n: usize) -> std::io::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for name in [format!("{id}.log"), format!("{id}.log.1")] {
        if out.len() >= n {
            break;
        }
        let text = match std::fs::read(dir.join(&name)) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let mut older: Vec<String> = text.lines().map(|l| redact(l, None)).collect();
        let keep = n - out.len();
        if older.len() > keep {
            older.drain(..older.len() - keep);
        }
        older.append(&mut out);
        out = older;
    }
    Ok(out)
}

impl castwright_api::plugins::PluginControl for Control {
    fn restart(&self, id: &str) -> Result<(), String> {
        let ok = self
            .sup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .restart(id);
        if ok {
            Ok(())
        } else {
            Err(format!(
                "`{id}` isn't started here yet, or it's mid start or stop; try again"
            ))
        }
    }

    fn log(&self, id: &str, lines: usize) -> Result<Vec<String>, String> {
        read_log(&self.log_dir, id, lines).map_err(|e| format!("can't read `{id}`'s log: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use castwright_core::plugins::Registry;

    /// A tick that read the registry before a rescan mustn't publish over what the rescan
    /// decided: a plugin now waiting for approval stays waiting, not `running` (#556).
    #[test]
    fn a_tick_never_writes_over_needs_approval() {
        let dir = std::env::temp_dir().join(format!("cw-plugin-approval-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("echo")).unwrap();
        std::fs::write(
            dir.join("echo").join(castwright_core::plugins::MANIFEST),
            "id = 'echo'\nname = 'Echo'\nversion = '0.1.0'\napi = '1'\n\
             permissions = ['state:read', 'chat:publish']\n\n[run]\ncommand = 'echo'\n",
        )
        .unwrap();
        let extra: toml::Table =
            toml::from_str("[plugins.echo]\nenabled = true\ngranted = ['state:read']\n").unwrap();
        let (registry, problems) = Registry::from_config(Some(dir.clone()), &extra);
        assert!(problems.is_empty(), "{problems:?}");
        let registry: SharedPlugins = Arc::new(Mutex::new(registry));
        let state = || registry.lock().unwrap().get("echo").unwrap().state;
        assert_eq!(state(), State::NeedsApproval);
        let api = Api::new(Arc::new(|| serde_json::json!({})), Default::default());
        let mut sup =
            PluginSupervisor::new(Config::new("http://127.0.0.1:1"), registry.clone(), api);
        sup.apply(vec![("echo".into(), State::Running, None)]);
        assert_eq!(state(), State::NeedsApproval);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bare_command_is_looked_up_in_the_plugin_folder_first() {
        let dir = std::env::temp_dir().join(format!("cw-plugin-program-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("duplexchat"), "").unwrap();
        assert_eq!(program(&dir, "duplexchat"), dir.join("duplexchat"));
        assert_eq!(
            program(&dir, "not-here"),
            PathBuf::from("not-here"),
            "left for PATH"
        );
        std::fs::create_dir_all(dir.join("sh")).unwrap();
        assert_eq!(
            program(&dir, "sh"),
            PathBuf::from("sh"),
            "a folder isn't a program"
        );
        assert_eq!(program(&dir, "bin/x"), dir.join("bin/x"));
        let abs = std::env::temp_dir().join("elsewhere");
        assert_eq!(program(&dir, abs.to_str().unwrap()), abs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logs_read_back_from_the_tail() {
        let dir = std::env::temp_dir().join(format!("cw-plugin-readlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_log(&dir, "echo", 5).unwrap().is_empty());
        let t = format!("cwt_{}", "ab".repeat(32));
        std::fs::write(dir.join("echo.log.1"), "a\nb\nc\n").unwrap();
        std::fs::write(dir.join("echo.log"), format!("d\ntoken {t}\n")).unwrap();
        assert_eq!(read_log(&dir, "echo", 1).unwrap(), ["token [token]"]);
        assert_eq!(
            read_log(&dir, "echo", 4).unwrap(),
            ["b", "c", "d", "token [token]"]
        );
        assert_eq!(read_log(&dir, "echo", 100).unwrap().len(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tokens_never_reach_the_log() {
        let t = format!("cwt_{}", "ab12".repeat(16));
        assert_eq!(redact(&format!("token={t} ok"), None), "token=[token] ok");
        assert_eq!(
            redact("cwt_ is fine, cwt_12 too", None),
            "cwt_ is fine, cwt_12 too"
        );
        assert_eq!(redact("got sekrit!", Some("sekrit")), "got [token]!");
    }

    #[test]
    fn logs_rotate_and_keep_a_few() {
        let dir = std::env::temp_dir().join(format!("cw-plugin-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut log = PluginLog::open(&dir, "echo", 200, 2);
        for i in 0..20 {
            log.line("stdout", &format!("line {i} with some padding to fill it"));
        }
        assert!(dir.join("echo.log").exists());
        assert!(dir.join("echo.log.1").exists());
        assert!(dir.join("echo.log.2").exists());
        assert!(!dir.join("echo.log.3").exists());
        assert!(std::fs::metadata(dir.join("echo.log")).unwrap().len() <= 200);
        let last = std::fs::read_to_string(dir.join("echo.log")).unwrap();
        assert!(last.contains("line 19"), "{last}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_api_url_is_loopback_for_an_open_bind() {
        assert_eq!(
            api_url("0.0.0.0:4466".parse().unwrap()),
            "http://127.0.0.1:4466"
        );
        assert_eq!(
            api_url("127.0.0.1:9".parse().unwrap()),
            "http://127.0.0.1:9"
        );
        assert_eq!(api_url("[::]:4466".parse().unwrap()), "http://[::1]:4466");
    }

    #[test]
    fn token_files_are_private() {
        let dir = std::env::temp_dir().join(format!("cw-plugin-run-{}", std::process::id()));
        let f = write_token(&dir, "echo", "cwt_x").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "cwt_x");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        // A fresh one each start.
        let g = write_token(&dir, "echo", "cwt_y").unwrap();
        assert_eq!(std::fs::read_to_string(&g).unwrap(), "cwt_y");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
