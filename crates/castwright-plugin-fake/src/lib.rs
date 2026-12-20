// SPDX-License-Identifier: MIT OR Apache-2.0
//! `castwright-plugin-fake`: a fake Castwright engine that speaks the plugin side of the
//! plugin API v1 (`docs/plugin-api.md`) and runs a scripted conformance suite against a
//! plugin. No GPU, GStreamer or real engine. It checks every frame against the v1 JSON
//! Schemas, which are built in.
//!
//! The suite, in order:
//!
//! 1. **manifest**: `castwright-plugin.toml` fits `manifest.schema.json`, its folder is named
//!    for its id, and each action's params schema compiles.
//! 2. **start**: a managed plugin is started the way the engine starts it (spec §1): in its
//!    folder, with `CASTWRIGHT_API`, `CASTWRIGHT_PLUGIN_ID`, `CASTWRIGHT_PLUGIN_TOKEN_FILE`
//!    and `CASTWRIGHT_PLUGIN_API`. An attached one is waited for.
//! 3. **hello**: within 10 s, `plugin.hello` first, with the token in the header, matching
//!    the manifest (spec §4).
//! 4. **health**: the manifest's health path answers 2xx on the hello's `base_url`.
//! 5. **observe**: everything it publishes (`chat.publish`, `stream-events.publish`,
//!    `stream-events.remove`, `data.set`) is checked for scope, schema and slot.
//! 6. **forward-compat**: an event it can't know and a `plugin.providers` with an extra
//!    field don't upset it (spec §13).
//! 7. **actions**: each action it offers is called once and must answer within 5 s. The first
//!    one is called again the way an event rule calls it (#683), with a `trigger` field a
//!    plugin may not know about, and has to answer that too.
//! 8. **expect**: the publications the caller asked for (`--expect`) happened.
//! 9. **shutdown**: `plugin.shutdown`, and a managed plugin exits within `grace_ms`.
//!
//! Throughout: it never prints its token, and its socket stays open until shutdown.

pub mod engine;
pub mod manifest;
mod process;
pub mod report;
pub mod schema;
pub mod scopes;

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::engine::{Phase, Shared};
use crate::process::Plugin;
use crate::report::Report;
use crate::schema::Validator;

/// How long the engine gives a plugin to say hello (spec §4).
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an action call waits (spec §7).
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(5);
/// `plugin.shutdown`'s grace period, then SIGTERM, then 2 s more (spec §5).
pub const GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct Options {
    /// The plugin's folder, holding `castwright-plugin.toml`.
    pub plugin_dir: PathBuf,
    /// Start this instead of the manifest's `[run]` (a debug build, say).
    pub command: Option<Vec<String>>,
    /// Don't start anything: wait for the plugin to connect.
    pub attach: bool,
    /// Attach: where to write the token for the plugin to read.
    pub token_file: Option<PathBuf>,
    pub bind: SocketAddr,
    /// The grant. Default: the manifest's permissions.
    pub grant: Option<Vec<String>>,
    /// The provider slots it holds. Default: every chat and events slot the grant allows.
    pub providing: Option<Vec<String>>,
    /// Params for an action call, by action id. Default: the first of the params schema's
    /// `examples`, or `{}`.
    pub action_params: HashMap<String, Value>,
    /// Methods that must have been called at least N times by the end.
    pub expect: Vec<(String, u32)>,
    /// How long to watch what it publishes after hello, before calling actions.
    pub observe: Duration,
    pub hello_timeout: Duration,
    pub quiet: bool,
}

impl Options {
    pub fn new(plugin_dir: impl Into<PathBuf>) -> Options {
        Options {
            plugin_dir: plugin_dir.into(),
            command: None,
            attach: false,
            token_file: None,
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            grant: None,
            providing: None,
            action_params: HashMap::new(),
            expect: Vec::new(),
            observe: Duration::from_secs(2),
            hello_timeout: HELLO_TIMEOUT,
            quiet: false,
        }
    }
}

/// A fake engine, listening, with the suite not yet run.
pub struct Fake {
    shared: Arc<Shared>,
    addr: SocketAddr,
    opts: Options,
    server: tokio::task::JoinHandle<()>,
}

impl Fake {
    /// Checks the manifest and starts listening. A manifest the suite can't run against
    /// comes back as a failed report.
    pub async fn start(opts: Options) -> Result<Fake, Report> {
        let mut report = Report::new(opts.quiet);
        let step = "manifest";
        let m = match manifest::load(&opts.plugin_dir) {
            Ok(m) => m,
            Err(e) => {
                report.fail(step, e);
                return Err(report);
            }
        };
        let action_schemas: Vec<(String, PathBuf)> = m
            .actions
            .iter()
            .filter_map(|a| Some((a.id.clone(), a.params.clone()?)))
            .collect();
        let validator = match Validator::new(&action_schemas) {
            Ok(v) => v,
            Err(e) => {
                report.fail(step, e);
                return Err(report);
            }
        };
        if let Err(e) = validator.check("manifest.schema.json", &m.json) {
            report.fail(
                step,
                format!("{} doesn't fit manifest.schema.json: {e}", manifest::FILE),
            );
            return Err(report);
        }
        let folder = std::fs::canonicalize(&opts.plugin_dir)
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
        match folder {
            Some(f) if f == m.id => {}
            Some(f) => report.fail(
                step,
                format!(
                    "the folder is `{f}`; it must be named for the id, `{}` (spec §2)",
                    m.id
                ),
            ),
            None => report.warn(step, "couldn't read the folder's name"),
        }
        report.pass(
            step,
            format!(
                "`{}` {} asks for [{}]",
                m.id,
                m.version,
                m.permissions.join(", ")
            ),
        );

        let grant: BTreeSet<String> = match &opts.grant {
            Some(g) => {
                for s in g.iter().filter(|s| !m.permissions.contains(s)) {
                    report.warn(
                        "grant",
                        format!(
                            "`{s}` isn't in the manifest's permissions; the engine never grants it"
                        ),
                    );
                }
                g.iter()
                    .filter(|s| m.permissions.contains(s))
                    .cloned()
                    .collect()
            }
            None => m.permissions.iter().cloned().collect(),
        };
        let providing = opts.providing.clone().unwrap_or_else(|| {
            scopes::default_providing(&grant.iter().cloned().collect::<Vec<_>>())
        });

        let listener = match TcpListener::bind(opts.bind).await {
            Ok(l) => l,
            Err(e) => {
                report.fail("start", format!("can't listen on {}: {e}", opts.bind));
                return Err(report);
            }
        };
        let addr = listener
            .local_addr()
            .expect("a bound listener has an address");
        let shared = Shared::new(report, validator, m, token(), grant, providing);
        let app = engine::router(shared.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Fake {
            shared,
            addr,
            opts,
            server,
        })
    }

    /// `CASTWRIGHT_API`: the base URL the plugin connects to.
    pub fn api_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The plugin token. An attached plugin sends it as `Authorization: Bearer`.
    pub fn token(&self) -> &str {
        &self.shared.token
    }

    /// Runs the suite to the end and returns what it found.
    pub async fn run(self) -> Report {
        let s = self.shared.clone();
        let mut plugin = None;
        let started = self.start_plugin(&mut plugin);
        if started {
            self.suite(&mut plugin).await;
        }
        if let Some(p) = plugin.as_mut() {
            p.stop().await;
            if p.token_leaked() {
                s.fail(
                    "token",
                    "printed its token to stdout or stderr (spec §1: a token never goes in a log)",
                );
            } else {
                s.pass("token", "never printed");
            }
        }
        s.close_main();
        self.server.abort();
        s.report.lock().map(|r| r.clone()).expect("the report lock")
    }

    fn start_plugin(&self, plugin: &mut Option<Plugin>) -> bool {
        let s = &self.shared;
        if self.opts.attach {
            if let Some(path) = &self.opts.token_file
                && let Err(e) = process::write_token(path, &s.token)
            {
                s.fail("start", format!("can't write the token file: {e}"));
                return false;
            }
            s.pass(
                "start",
                format!(
                    "attach mode: waiting for the plugin on {}/ws{}",
                    self.api_url(),
                    self.opts
                        .token_file
                        .as_ref()
                        .map(|p| format!(", token in {}", p.display()))
                        .unwrap_or_default()
                ),
            );
            return true;
        }
        let m = &s.manifest;
        let (program, args) = match (&self.opts.command, &m.run) {
            // A path after `--` is the caller's, relative to where they ran the fake; the
            // plugin runs in its own folder, so make it absolute first.
            (Some(cmd), _) if !cmd.is_empty() => (caller_path(&cmd[0]), cmd[1..].to_vec()),
            (_, Some(run)) => (m.resolve_command(&run.command), run.args.clone()),
            _ => {
                s.fail(
                    "start",
                    "the manifest has no [run] (attach-only); pass --attach, or a command after --",
                );
                return false;
            }
        };
        match Plugin::spawn(
            &program,
            &args,
            m,
            &self.api_url(),
            &s.token,
            self.opts.quiet,
        ) {
            Ok(p) => {
                s.pass(
                    "start",
                    format!("started {} (pid {})", program.display(), p.pid()),
                );
                *plugin = Some(p);
                true
            }
            Err(e) => {
                s.fail("start", format!("can't start {}: {e}", program.display()));
                false
            }
        }
    }

    async fn suite(&self, plugin: &mut Option<Plugin>) {
        let s = &self.shared;
        let mut phase = s.phase.subscribe();

        // hello
        let hello = tokio::time::timeout(self.opts.hello_timeout, async {
            loop {
                if *phase.borrow_and_update() != Phase::Waiting {
                    return true;
                }
                tokio::select! {
                    r = phase.changed() => if r.is_err() { return false },
                    status = exited(plugin) => {
                        s.fail("hello", format!("exited before plugin.hello ({status})"));
                        return false;
                    }
                }
            }
        })
        .await;
        match hello {
            Err(_) => {
                s.fail(
                    "hello",
                    format!(
                        "no plugin.hello within {} s (spec §4)",
                        self.opts.hello_timeout.as_secs()
                    ),
                );
                return;
            }
            Ok(false) => return,
            Ok(true) if *phase.borrow() != Phase::Running => return,
            Ok(true) => {}
        }
        let hello = s.hello.lock().unwrap().clone().unwrap_or_default();

        // health
        if let Some(path) = s.manifest.run.as_ref().and_then(|r| r.health.clone())
            && let Some(base) = &hello.base_url
        {
            match process::http_get(base, &path, Duration::from_secs(2)).await {
                Ok(code) if (200..300).contains(&code) => {
                    s.pass("health", format!("GET {path} answered {code}"));
                }
                Ok(code) => s.fail("health", format!("GET {path} answered {code}; want 2xx")),
                Err(e) => s.fail("health", format!("GET {path}: {e}")),
            }
        }
        for (kind, offered) in [("source", &hello.sources), ("dock", &hello.docks)] {
            for id in offered.iter() {
                s.pass("provides", format!("offers {kind} `{id}`"));
            }
        }

        // observe
        tokio::time::sleep(self.opts.observe).await;

        // forward-compat
        let providing = s.providing.lock().unwrap().clone();
        let sent = s.send_event("fake.unknown-event", json!({ "from": "a later v1" }))
            && s.send_event(
                "plugin.providers",
                json!({ "providing": providing, "x-later-field": true }),
            );
        tokio::time::sleep(Duration::from_millis(300)).await;
        if sent && *phase.borrow() == Phase::Running {
            s.pass(
                "forward-compat",
                "ignored an unknown event and an unknown field",
            );
        } else {
            s.fail(
                "forward-compat",
                "closed its socket after an unknown event or field; ignore what you don't know (spec §13)",
            );
            return;
        }

        // actions
        for (n, action) in hello.actions.iter().enumerate() {
            self.call_action(n, action, None).await;
        }
        if let Some(first) = hello.actions.first() {
            let trigger = json!({ "rule": "fake-rule", "kind": "sub", "platform": "twitch",
                                  "event_id": 1, "test": true });
            self.call_action(hello.actions.len(), first, Some(trigger))
                .await;
        }
        for a in &s.manifest.actions {
            if !hello.actions.contains(&a.id) {
                s.warn(
                    "actions",
                    format!("`{}` is in the manifest but not offered this run", a.id),
                );
            }
        }

        // still there?
        if *phase.borrow() != Phase::Running {
            s.fail("connection", "its socket closed before plugin.shutdown");
        } else if let Some(status) = plugin.as_mut().and_then(Plugin::try_exited) {
            s.fail(
                "connection",
                format!("exited before plugin.shutdown ({status})"),
            );
        } else {
            s.pass("connection", "stayed connected through the suite");
        }

        // expect
        let counts = s.counts.lock().unwrap().clone();
        for (what, n) in &self.opts.expect {
            let got = counts.get(what).copied().unwrap_or(0);
            if got >= *n {
                s.pass("expect", format!("`{what}` called {got} time(s)"));
            } else {
                s.fail(
                    "expect",
                    format!("`{what}` called {got} time(s); expected at least {n}"),
                );
            }
        }

        // shutdown
        let grace_ms = GRACE.as_millis() as u64;
        s.send_event(
            "plugin.shutdown",
            json!({ "reason": "engine-exit", "grace_ms": grace_ms }),
        );
        match plugin.as_mut() {
            Some(p) => match p.wait_exit(GRACE).await {
                Some(status) if status.success => {
                    s.pass(
                        "shutdown",
                        format!("exited within {grace_ms} ms ({status})"),
                    );
                }
                Some(status) => s.warn(
                    "shutdown",
                    format!("exited within {grace_ms} ms, but not cleanly ({status})"),
                ),
                None => {
                    s.fail(
                        "shutdown",
                        format!(
                            "still running {grace_ms} ms after plugin.shutdown; sending SIGTERM"
                        ),
                    );
                    p.terminate();
                    if p.wait_exit(GRACE).await.is_none() {
                        s.fail("shutdown", "still running 2 s after SIGTERM; killed");
                    }
                }
            },
            None => {
                // An attached plugin: the engine closes its socket after the grace period.
                let closed = tokio::time::timeout(GRACE, async {
                    while *phase.borrow_and_update() == Phase::Running {
                        if phase.changed().await.is_err() {
                            break;
                        }
                    }
                })
                .await;
                if closed.is_ok() {
                    s.pass("shutdown", "closed its socket after plugin.shutdown");
                } else {
                    s.pass(
                        "shutdown",
                        "got plugin.shutdown; the fake closed the socket",
                    );
                }
            }
        }
    }

    /// Calls `action` once. `trigger`: called as an event rule would call it (#683).
    async fn call_action(&self, n: usize, action: &str, trigger: Option<Value>) {
        let s = &self.shared;
        let step = "actions";
        let schema = format!("action:{action}");
        let params = match self.opts.action_params.get(action) {
            Some(p) => p.clone(),
            None => s
                .manifest
                .action(action)
                .and_then(|a| a.params.as_ref())
                .and_then(|p| std::fs::read_to_string(p).ok())
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v["examples"].get(0).cloned())
                .unwrap_or_else(|| json!({})),
        };
        if s.validator.has(&schema)
            && let Err(e) = s.validator.check(&schema, &params)
        {
            s.warn(
                step,
                format!(
                    "skipped `{action}`: its params don't fit its own schema ({e}); give an `examples` entry or --action {action}=JSON"
                ),
            );
            return;
        }
        let call_id = format!("c-{n}");
        let (tx, rx) = oneshot::channel();
        s.pending.lock().unwrap().insert(call_id.clone(), tx);
        let timeout_ms = ACTION_TIMEOUT.as_millis() as u64;
        let mut data = json!({ "call_id": call_id, "action": action, "params": params, "timeout_ms": timeout_ms });
        let how = match trigger {
            Some(t) => {
                data["trigger"] = t;
                " (fired by an event rule)"
            }
            None => "",
        };
        s.send_event("plugin.action", data);
        match tokio::time::timeout(ACTION_TIMEOUT, rx).await {
            Ok(Ok(answer)) => {
                if let Some(e) = answer.get("error") {
                    s.pass(
                        step,
                        format!(
                            "`{action}`{how} answered an error {} ({})",
                            e["code"],
                            e["message"].as_str().unwrap_or_default()
                        ),
                    );
                } else {
                    s.pass(
                        step,
                        format!(
                            "`{action}`{how} answered {:.200}",
                            answer["result"].to_string()
                        ),
                    );
                }
            }
            _ => {
                s.pending.lock().unwrap().remove(&call_id);
                s.fail(
                    step,
                    format!("`{action}`{how} got no plugin.action.result within {timeout_ms} ms"),
                );
            }
        }
    }
}

/// Resolves when the plugin exits; never, when there's no process to watch.
async fn exited(plugin: &mut Option<Plugin>) -> process::Status {
    match plugin.as_mut() {
        Some(p) => p.exited().await,
        None => std::future::pending().await,
    }
}

/// A command given after `--`: a path is made absolute against the current directory, and a
/// bare name is left for the OS to find on `PATH`.
fn caller_path(cmd: &str) -> PathBuf {
    let p = PathBuf::from(cmd);
    if p.is_absolute() || !(cmd.contains('/') || cmd.contains('\\')) {
        return p;
    }
    std::path::absolute(&p).unwrap_or(p)
}

/// A fresh token: 32 random bytes, hex.
fn token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
