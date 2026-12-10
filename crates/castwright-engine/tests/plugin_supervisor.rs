// SPDX-License-Identifier: AGPL-3.0-or-later
//! The plugin supervisor (#235) end to end: the engine's API on loopback, a plugin registry
//! in a temp folder, and a test plugin that says hello, stays silent, crashes, ignores
//! `plugin.shutdown`, or fails its health check.
//!
//! The test plugin is this test binary itself: the manifest's `[run]` runs it again with
//! `--exact test_plugin_child`, and [`test_plugin_child`] sees `CASTWRIGHT_PLUGIN_ID` and
//! plays the part its folder's `mode` file names. Every token is made up or minted here.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_api::{Api, Controls, SharedPlugins};
use castwright_core::plugins::{MANIFEST, Registry, State};
use castwright_engine::plugin_supervisor::{self, Config, PluginSupervisor};
use castwright_engine::supervisor::Backoff;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const API_TOKEN: &str = "test-api-token";
const WAIT: Duration = Duration::from_secs(20);
const GRACE: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------------------------
// The test plugin

/// The plugin's side. Does nothing in a normal test run.
#[test]
fn test_plugin_child() {
    let Ok(id) = std::env::var("CASTWRIGHT_PLUGIN_ID") else {
        return;
    };
    let here = std::env::current_dir().unwrap();
    let mode = std::fs::read_to_string(here.join("mode")).unwrap_or_default();
    let mode = mode.trim();
    let api = std::env::var("CASTWRIGHT_API").unwrap_or_default();
    let token_file = std::env::var("CASTWRIGHT_PLUGIN_TOKEN_FILE").unwrap_or_default();
    let leaked: Vec<String> = std::env::vars()
        .map(|(k, _)| k)
        .filter(|k| {
            k.starts_with("CASTWRIGHT_")
                && ![
                    "CASTWRIGHT_API",
                    "CASTWRIGHT_PLUGIN_ID",
                    "CASTWRIGHT_PLUGIN_TOKEN_FILE",
                    "CASTWRIGHT_PLUGIN_API",
                ]
                .contains(&k.as_str())
        })
        .collect();
    let env = json!({
        "api": api,
        "id": id,
        "token_file": token_file,
        "plugin_api": std::env::var("CASTWRIGHT_PLUGIN_API").unwrap_or_default(),
        "leaked": leaked,
        "pid": std::process::id(),
    });
    std::fs::write(here.join("env.json"), env.to_string()).unwrap();
    if mode == "crash" {
        eprintln!("crashing on purpose");
        std::process::exit(3);
    }
    if mode == "silent" {
        std::thread::sleep(Duration::from_secs(60));
        return;
    }
    let token = std::fs::read_to_string(&token_file).unwrap();
    println!("my token is {token}, which the log must not show");
    let base_url = (mode == "health").then_some("http://127.0.0.1:1");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async move {
            let ws_url = format!("{}/ws", api.replace("http://", "ws://"));
            let mut ws = connect(&ws_url, token.trim()).await;
            let mut hello = json!({"id": 1, "method": "plugin.hello",
                "params": {"id": id, "version": "0.1.0", "api": "1"}});
            if let Some(b) = base_url {
                hello["params"]["base_url"] = b.into();
            }
            ws.send(Message::text(hello.to_string())).await.unwrap();
            while let Some(Ok(m)) = ws.next().await {
                let Message::Text(t) = m else { continue };
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["event"] == "plugin.shutdown" {
                    std::fs::write(here.join("shutdown"), v["data"].to_string()).unwrap();
                    if mode != "stubborn" {
                        std::process::exit(0);
                    }
                }
            }
            // The engine hung up: a real plugin would exit or reconnect. This one waits to be
            // killed, so the tests see the signals.
            std::thread::sleep(Duration::from_secs(60));
        });
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(url: &str, token: &str) -> Ws {
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    tokio_tungstenite::connect_async(req).await.unwrap().0
}

// ---------------------------------------------------------------------------------------
// The engine's side

struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("cw-plugins-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Engine {
    _tmp: TempDir,
    root: PathBuf,
    api: Api,
    addr: std::net::SocketAddr,
    registry: SharedPlugins,
    sup: Arc<Mutex<PluginSupervisor>>,
}

/// A managed manifest that runs this test binary as the plugin.
fn managed(health: bool) -> String {
    let exe = std::env::current_exe().unwrap();
    format!(
        "id = 'echo'\nname = 'Echo'\nversion = '0.1.0'\napi = '1'\n\
         permissions = ['state:read', 'data:write:own']\n\n\
         [run]\ncommand = {:?}\nargs = ['--exact', 'test_plugin_child', '--nocapture', '--test-threads=1']\n{}",
        exe.to_string_lossy(),
        if health { "health = '/healthz'\n" } else { "" }
    )
}

/// A bare command name, which has to be found in the plugin's own folder (#332).
const BARE: &str = if cfg!(windows) {
    "cw-test-plugin.exe"
} else {
    "cw-test-plugin"
};

/// [`managed`], with the command given as a bare name.
fn managed_bare() -> String {
    let exe = std::env::current_exe().unwrap();
    managed(false).replace(
        &format!("{:?}", exe.to_string_lossy()),
        &format!("'{BARE}'"),
    )
}

const ATTACHED: &str = "id = 'echo'\nname = 'Echo'\nversion = '0.1.0'\napi = '1'\n\
                        permissions = ['state:read']\n";

async fn engine(name: &str, manifest: &str, mode: &str, extra: &str) -> Engine {
    let tmp = TempDir::new(name);
    let root = tmp.0.clone();
    let plugins = root.join("plugins");
    std::fs::create_dir_all(plugins.join("echo")).unwrap();
    std::fs::write(plugins.join("echo").join(MANIFEST), manifest).unwrap();
    std::fs::write(plugins.join("echo").join("mode"), mode).unwrap();
    if manifest.contains(&format!("command = '{BARE}'")) {
        // The plugin's own copy of this test binary, beside its manifest (#332).
        let exe = std::env::current_exe().unwrap();
        let to = plugins.join("echo").join(BARE);
        if std::fs::hard_link(&exe, &to).is_err() {
            std::fs::copy(&exe, &to).unwrap();
        }
    }
    let extra: toml::Table = toml::from_str(&format!(
        "[plugins.echo]\nenabled = true\ngranted = ['state:read', 'data:write:own']\n{extra}"
    ))
    .unwrap();
    let (registry, problems) = Registry::from_config(Some(plugins), &extra);
    assert!(problems.is_empty(), "{problems:?}");
    let registry: SharedPlugins = Arc::new(Mutex::new(registry));
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            token: Some(API_TOKEN.into()),
            plugins: Some(registry.clone()),
            ..Controls::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = Config {
        runtime_dir: root.join("run"),
        log_dir: root.join("logs"),
        hello_timeout: Duration::from_secs(3),
        health_every: Duration::from_millis(100),
        health_timeout: Duration::from_millis(200),
        grace: GRACE,
        term_wait: Duration::from_millis(500),
        backoff: Backoff {
            initial: Duration::from_millis(50),
            max: Duration::from_millis(100),
            give_up: Some((5, Duration::from_secs(300))),
            ..Backoff::default()
        },
        tick: Duration::from_millis(25),
        ..Config::new(plugin_supervisor::api_url(addr))
    };
    let sup = plugin_supervisor::spawn(cfg, registry.clone(), api.clone());
    Engine {
        _tmp: tmp,
        root,
        api,
        addr,
        registry,
        sup,
    }
}

impl Engine {
    fn plugin_dir(&self) -> PathBuf {
        self.root.join("plugins").join("echo")
    }

    fn state(&self) -> (State, Option<String>) {
        let r = self.registry.lock().unwrap();
        let p = r.get("echo").unwrap();
        (p.state, p.reason.clone())
    }

    async fn until(
        &self,
        what: &str,
        f: impl Fn(State, Option<&str>) -> bool,
    ) -> (State, Option<String>) {
        let end = Instant::now() + WAIT;
        loop {
            let (s, r) = self.state();
            if f(s, r.as_deref()) {
                return (s, r);
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; at {s:?} {r:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// What the child wrote about its environment. It may still be writing, so wait for a
    /// whole file.
    fn env(&self) -> Value {
        let path = self.plugin_dir().join("env.json");
        let until = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            match serde_json::from_str(&text) {
                Ok(v) => return v,
                Err(e) if std::time::Instant::now() > until => panic!("env.json: {e}: {text:?}"),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    async fn stop_all(&self) -> Duration {
        let sup = self.sup.clone();
        tokio::task::spawn_blocking(move || {
            let t = Instant::now();
            sup.lock().unwrap().stop_all();
            t.elapsed()
        })
        .await
        .unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("logs").join("echo.log")).unwrap_or_default()
    }

    async fn status_with(&self, token: &str) -> u16 {
        let (addr, token) = (self.addr, token.to_string());
        tokio::task::spawn_blocking(move || {
            match ureq::get(&format!("http://{addr}/status"))
                .header("Authorization", &format!("Bearer {token}"))
                .call()
            {
                Ok(r) => r.status().as_u16(),
                Err(ureq::Error::StatusCode(c)) => c,
                Err(e) => panic!("{e}"),
            }
        })
        .await
        .unwrap()
    }

    async fn make_token(&self, id: &str, scopes: &[&str]) -> String {
        let addr = self.addr;
        let body = json!({"id": id, "scopes": scopes});
        tokio::task::spawn_blocking(move || {
            let mut r = ureq::post(&format!("http://{addr}/tokens"))
                .header("Authorization", &format!("Bearer {API_TOKEN}"))
                .send_json(body)
                .unwrap();
            let v: Value = r.body_mut().read_json().unwrap();
            v["token"].as_str().unwrap().to_string()
        })
        .await
        .unwrap()
    }
}

#[cfg(unix)]
fn alive(pid: u64) -> bool {
    // A zombie still answers signal 0, so ask for its state too where we can.
    let Some(p) = rustix::process::Pid::from_raw(pid as i32) else {
        return false;
    };
    if rustix::process::test_kill_process(p).is_err() {
        return false;
    }
    !std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim_start()
                .starts_with('Z')
        })
        .unwrap_or(false)
}

async fn gone(pid: u64) {
    #[cfg(unix)]
    {
        let end = Instant::now() + Duration::from_secs(5);
        while alive(pid) {
            assert!(Instant::now() < end, "pid {pid} is still running");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// The `plugin.shutdown` data the plugin saved. Waits for the file: `gone` can't wait for the
/// process on Windows, so the plugin may still be writing it.
async fn shutdown_sent(dir: &Path) -> Value {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(s) = std::fs::read_to_string(dir.join("shutdown"))
            && let Ok(v) = serde_json::from_str(&s)
        {
            return v;
        }
        assert!(
            Instant::now() < end,
            "the plugin never saved plugin.shutdown"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn exists(p: &Path) -> bool {
    std::fs::metadata(p).is_ok()
}

// ---------------------------------------------------------------------------------------
// Managed

#[tokio::test(flavor = "multi_thread")]
async fn a_managed_plugin_starts_says_hello_and_stops_cleanly() {
    let e = engine("clean", &managed(false), "hello", "").await;
    e.until("running", |s, _| s == State::Running).await;

    let env = e.env();
    assert_eq!(env["api"], format!("http://{}", e.addr));
    assert_eq!(env["id"], "echo");
    assert_eq!(env["plugin_api"], "1");
    assert_eq!(
        env["leaked"],
        json!([]),
        "none of the engine's own settings"
    );
    let token_file = PathBuf::from(env["token_file"].as_str().unwrap());
    assert!(token_file.starts_with(e.root.join("run")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&token_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let token = std::fs::read_to_string(&token_file).unwrap();
    assert!(token.starts_with("cwt_"));
    assert_eq!(
        e.status_with(&token).await,
        200,
        "the token works while it runs"
    );
    let log = e.log();
    assert!(log.contains("started (pid"), "{log}");
    assert!(
        !log.contains(&token),
        "the log never shows the token: {log}"
    );

    let took = e.stop_all().await;
    assert!(took < GRACE * 2, "it left when asked: {took:?}");
    let bye = shutdown_sent(&e.plugin_dir()).await;
    assert_eq!(
        bye,
        json!({"reason": "engine-exit", "grace_ms": GRACE.as_millis() as u64})
    );
    assert!(!exists(&token_file), "the token file is deleted");
    assert_eq!(e.status_with(&token).await, 401, "and the token revoked");
    assert_eq!(e.state().0, State::Stopped);
    gone(env["pid"].as_u64().unwrap()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_command_runs_the_program_in_the_plugin_folder() {
    let manifest = managed_bare();
    assert!(
        manifest.contains(&format!("command = '{BARE}'")),
        "{manifest}"
    );
    let e = engine("bare", &manifest, "hello", "").await;
    e.until("running", |s, _| s == State::Running).await;
    e.stop_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_hello_in_time_is_a_crash() {
    let e = engine("silent", &managed(false), "silent", "").await;
    e.until("starting", |s, _| s == State::Starting).await;
    let pid = {
        let end = Instant::now() + WAIT;
        while !exists(&e.plugin_dir().join("env.json")) {
            assert!(Instant::now() < end);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        e.env()["pid"].as_u64().unwrap()
    };
    let (_, why) = e
        .until("backoff", |s, _| s == State::Backoff || s == State::Crashed)
        .await;
    assert!(why.unwrap().contains("no plugin.hello within 3 s"));
    gone(pid).await;
    e.stop_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_loop_lands_in_failed_and_stays_there_until_restarted() {
    let e = engine("crashloop", &managed(false), "crash", "").await;
    let (_, why) = e.until("failed", |s, _| s == State::Failed).await;
    let why = why.unwrap();
    assert!(
        why.contains("down 5 times") && why.contains("exited with status 3"),
        "{why}"
    );
    // The last run's stderr is copied into the log on its own thread: wait for it.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let log = loop {
        let log = e.log();
        if log.matches("started (pid").count() == 5 && log.contains("stderr crashing on purpose")
            || std::time::Instant::now() > deadline
        {
            break log;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(log.matches("started (pid").count(), 5, "{log}");
    assert!(log.contains("stderr crashing on purpose"), "{log}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(e.state().0, State::Failed, "it stays down");

    // Fixed, then restarted by hand.
    std::fs::write(e.plugin_dir().join("mode"), "hello").unwrap();
    let sup = e.sup.clone();
    assert!(
        tokio::task::spawn_blocking(move || sup.lock().unwrap().restart("echo"))
            .await
            .unwrap()
    );
    e.until("running", |s, _| s == State::Running).await;
    e.stop_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_that_ignores_shutdown_gets_sigterm_after_the_grace_period() {
    let e = engine("stubborn", &managed(false), "stubborn", "").await;
    e.until("running", |s, _| s == State::Running).await;
    let pid = e.env()["pid"].as_u64().unwrap();
    let took = e.stop_all().await;
    assert!(
        exists(&e.plugin_dir().join("shutdown")),
        "plugin.shutdown came before the signal"
    );
    assert!(took >= GRACE, "it got its grace period: {took:?}");
    gone(pid).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn missed_health_checks_degrade_then_crash_it() {
    let e = engine("health", &managed(true), "health", "").await;
    e.until("degraded", |s, _| s == State::Degraded).await;
    // Wait for the crash the missed checks cause, by its reason: on a slow runner (#350) the
    // state can be seen in backoff with another reason first (or none yet).
    let (_, why) = e
        .until("a crash for missed health checks", |s, why| {
            (s == State::Backoff || s == State::Crashed)
                && why.is_some_and(|w| w.contains("missed 3 health checks"))
        })
        .await;
    assert!(why.unwrap().contains("missed 3 health checks"));
    e.stop_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn disabling_it_in_a_rescan_stops_it() {
    let e = engine("disable", &managed(false), "hello", "").await;
    e.until("running", |s, _| s == State::Running).await;
    let pid = e.env()["pid"].as_u64().unwrap();
    // A new version asking for more: needs approval, so it stops.
    let m = managed(false).replace("'data:write:own']", "'data:write:own', 'chat:publish']");
    std::fs::write(e.plugin_dir().join(MANIFEST), m).unwrap();
    e.registry.lock().unwrap().rescan();
    e.until("needs-approval", |s, _| s == State::NeedsApproval)
        .await;
    gone(pid).await;
    let bye = shutdown_sent(&e.plugin_dir()).await;
    assert_eq!(bye["reason"], "disabled");
    e.stop_all().await;
}

// ---------------------------------------------------------------------------------------
// Attached, and the handshake

async fn call(ws: &mut Ws, frame: Value) -> Value {
    ws.send(Message::text(frame.to_string())).await.unwrap();
    loop {
        match tokio::time::timeout(WAIT, ws.next()).await.unwrap() {
            Some(Ok(Message::Text(t))) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v.get("event").is_none() {
                    return v;
                }
            }
            Some(Ok(_)) => continue,
            other => panic!("socket ended: {other:?}"),
        }
    }
}

async fn closed(ws: &mut Ws) -> bool {
    loop {
        match tokio::time::timeout(WAIT, ws.next()).await {
            Ok(Some(Ok(Message::Close(_))) | None | Some(Err(_))) => return true,
            Ok(Some(Ok(_))) => continue,
            Err(_) => return false,
        }
    }
}

fn hello(version: &str, api: &str) -> Value {
    json!({"id": 1, "method": "plugin.hello",
        "params": {"id": "echo", "version": version, "api": api}})
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attached_plugin_connects_says_hello_and_disconnects() {
    let e = engine("attached", ATTACHED, "", "token = 'echo'\n").await;
    assert_eq!(e.state().0, State::Enabled);
    let token = e.make_token("echo", &["state:read"]).await;
    let ws_url = format!("ws://{}/ws", e.addr);

    // Nothing before hello, and no desk snapshot.
    let mut ws = connect(&ws_url, &token).await;
    let r = call(&mut ws, json!({"id": 7, "method": "status.get"})).await;
    assert_eq!(r["id"], 7);
    assert_eq!(r["error"]["code"], 403, "{r}");

    // Refusals hang up.
    let r = call(&mut ws, hello("9.9.9", "1")).await;
    assert_eq!(r["error"]["code"], 409);
    assert!(closed(&mut ws).await);
    let mut ws = connect(&ws_url, &token).await;
    let r = call(&mut ws, hello("0.1.0", "2")).await;
    assert_eq!(r["error"]["code"], 409);
    assert_eq!(r["error"]["data"]["api_versions"], json!(["1"]));
    assert!(closed(&mut ws).await);
    let mut ws = connect(&ws_url, &token).await;
    let mut bad = hello("0.1.0", "1");
    bad["params"]["id"] = "other".into();
    assert_eq!(call(&mut ws, bad).await["error"]["code"], 403);
    let mut ws = connect(&ws_url, &token).await;
    let mut bad = hello("0.1.0", "1");
    bad["params"]["provides"] = json!({"actions": ["nope"]});
    assert_eq!(call(&mut ws, bad).await["error"]["code"], 409);
    let mut ws = connect(&ws_url, &token).await;
    let mut bad = hello("0.1.0", "1");
    bad["params"]["base_url"] = "http://10.0.0.2:3131".into();
    assert_eq!(call(&mut ws, bad).await["error"]["code"], 400);
    // The API token isn't a plugin's.
    let mut ws = connect(&ws_url, API_TOKEN).await;
    assert_eq!(
        call(&mut ws, hello("0.1.0", "1")).await["error"]["code"],
        403
    );

    let mut ws = connect(&ws_url, &token).await;
    let r = call(&mut ws, hello("0.1.0", "1")).await;
    assert_eq!(r["result"]["api"], "1");
    assert_eq!(r["result"]["api_versions"], json!(["1"]));
    assert_eq!(r["result"]["granted"], json!(["state:read"]));
    assert!(r["result"]["engine"]["version"].is_string());
    assert_eq!(r["result"]["providing"], json!([]));
    e.until("running", |s, _| s == State::Running).await;
    let r = call(&mut ws, json!({"id": 2, "method": "status.get"})).await;
    assert!(r.get("result").is_some(), "{r}");

    // One hello per plugin; a second connection can still read.
    let mut other = connect(&ws_url, &token).await;
    let r = call(&mut other, json!({"id": 3, "method": "status.get"})).await;
    assert!(r.get("result").is_some(), "{r}");
    assert_eq!(
        call(&mut other, hello("0.1.0", "1")).await["error"]["code"],
        409
    );

    drop(ws);
    let (_, why) = e.until("disconnected", |s, _| s == State::Enabled).await;
    assert_eq!(why.as_deref(), Some("disconnected"));

    // Back again.
    let mut ws = connect(&ws_url, &token).await;
    assert!(
        call(&mut ws, hello("0.1.0", "1"))
            .await
            .get("result")
            .is_some()
    );
    e.until("running", |s, _| s == State::Running).await;

    // The engine stopping says so, then hangs up.
    e.stop_all().await;
    let mut saw = false;
    while let Ok(Some(Ok(m))) = tokio::time::timeout(WAIT, ws.next()).await {
        if let Message::Text(t) = &m {
            let v: Value = serde_json::from_str(t).unwrap();
            if v["event"] == "plugin.shutdown" {
                assert_eq!(v["data"]["reason"], "engine-exit");
                saw = true;
            }
        }
        if matches!(m, Message::Close(_)) {
            break;
        }
    }
    assert!(saw);
    let _ = &e.api;
}
