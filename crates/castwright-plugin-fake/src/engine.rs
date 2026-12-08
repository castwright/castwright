// SPDX-License-Identifier: MIT OR Apache-2.0
//! The fake engine's API: `/ws` for the plugin, answering the plugin side of spec §4–§10 and
//! checking every frame on the way in.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use crate::manifest::Manifest;
use crate::report::Report;
use crate::schema::Validator;
use crate::scopes;

/// The API majors the fake speaks.
pub const API_VERSIONS: &[&str] = &["1"];

/// Bytes of text a chat message may carry across its parts (spec §8).
const CHAT_TEXT_LIMIT: usize = 2048;

/// Where the hello'd connection is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Waiting,
    Running,
    /// The hello was refused; the reason is in the report.
    Refused,
    /// The hello'd connection closed.
    Closed,
}

/// What the plugin said in its hello.
#[derive(Debug, Clone, Default)]
pub struct Hello {
    pub base_url: Option<String>,
    pub sources: Vec<String>,
    pub docks: Vec<String>,
    pub actions: Vec<String>,
}

pub enum Out {
    Frame(String),
    Close,
}

pub struct Shared {
    pub report: Mutex<Report>,
    pub validator: Validator,
    pub manifest: Manifest,
    pub token: String,
    pub grant: BTreeSet<String>,
    pub providing: Mutex<Vec<String>>,
    pub phase: watch::Sender<Phase>,
    pub hello: Mutex<Option<Hello>>,
    /// The hello'd connection's outbox.
    pub main: Mutex<Option<mpsc::UnboundedSender<Out>>>,
    /// Calls per method, for `--expect`.
    pub counts: Mutex<BTreeMap<String, u32>>,
    /// Action calls waiting for `plugin.action.result`.
    pub pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    seen_events: Mutex<HashSet<(String, String)>>,
    next_event: AtomicU64,
}

impl Shared {
    pub fn new(
        report: Report,
        validator: Validator,
        manifest: Manifest,
        token: String,
        grant: BTreeSet<String>,
        providing: Vec<String>,
    ) -> Arc<Shared> {
        Arc::new(Shared {
            report: Mutex::new(report),
            validator,
            manifest,
            token,
            grant,
            providing: Mutex::new(providing),
            phase: watch::channel(Phase::Waiting).0,
            hello: Mutex::new(None),
            main: Mutex::new(None),
            counts: Mutex::new(BTreeMap::new()),
            pending: Mutex::new(HashMap::new()),
            seen_events: Mutex::new(HashSet::new()),
            next_event: AtomicU64::new(1),
        })
    }

    pub fn pass(&self, step: &str, detail: impl Into<String>) {
        self.report.lock().unwrap().pass(step, detail);
    }
    pub fn warn(&self, step: &str, detail: impl Into<String>) {
        self.report.lock().unwrap().warn(step, detail);
    }
    pub fn fail(&self, step: &str, detail: impl Into<String>) {
        self.report.lock().unwrap().fail(step, detail);
    }

    /// Sends an event down the hello'd connection. False when there isn't one.
    pub fn send_event(&self, event: &str, data: Value) -> bool {
        let frame = json!({ "event": event, "data": data }).to_string();
        self.main
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|tx| tx.send(Out::Frame(frame)).is_ok())
    }

    pub fn close_main(&self) {
        if let Some(tx) = self.main.lock().unwrap().as_ref() {
            let _ = tx.send(Out::Close);
        }
    }

    fn count(&self, method: &str) {
        *self
            .counts
            .lock()
            .unwrap()
            .entry(method.to_owned())
            .or_default() += 1;
    }

    fn granted(&self, scope: &str) -> bool {
        self.grant.contains(scope)
    }

    fn providing(&self, slot: &str) -> bool {
        self.providing.lock().unwrap().iter().any(|s| s == slot)
    }
}

pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/ws", get(ws))
        .route(
            "/health",
            get(|| async { axum::Json(json!({ "status": "ok" })) }),
        )
        .fallback(other)
        .with_state(shared)
}

/// HTTP routes the fake doesn't serve. The plugin side of v1 is the WebSocket; the HTTP
/// mirrors (`POST /stream-events`, `POST /data`) aren't simulated.
async fn other(State(s): State<Arc<Shared>>, method: Method, uri: Uri) -> Response {
    s.warn(
        "http",
        format!(
            "{method} {} isn't simulated by the fake; use the WebSocket",
            uri.path()
        ),
    );
    (
        StatusCode::NOT_IMPLEMENTED,
        "not simulated by castwright-plugin-fake",
    )
        .into_response()
}

async fn ws(
    State(s): State<Arc<Shared>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match (bearer, q.get("token")) {
        (Some(t), _) if t == s.token => {}
        (None, Some(t)) if *t == s.token => s.warn(
            "connect",
            "authenticated with ?token=; a plugin should send `Authorization: Bearer <token>` (spec §1)",
        ),
        (None, None) => {
            s.fail("connect", "opened /ws without a token");
            return StatusCode::UNAUTHORIZED.into_response();
        }
        _ => {
            s.fail("connect", "opened /ws with the wrong token");
            return StatusCode::UNAUTHORIZED.into_response();
        }
    }
    upgrade.on_upgrade(move |socket| connection(s, socket))
}

async fn connection(s: Arc<Shared>, mut socket: WebSocket) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
    let mut is_main = false;
    loop {
        tokio::select! {
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(text))) => {
                    let reply = handle(&s, &tx, text.as_str(), &mut is_main);
                    if socket.send(Message::text(reply.to_string())).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Binary(_))) => {
                    s.fail("frames", "sent a binary frame; the API is JSON text frames");
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            out = rx.recv() => match out {
                Some(Out::Frame(f)) => {
                    if socket.send(Message::text(f)).await.is_err() {
                        break;
                    }
                }
                Some(Out::Close) | None => {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            },
        }
    }
    if is_main {
        s.main.lock().unwrap().take();
        // Any action still waiting gets nothing; the suite reports the timeout.
        s.phase.send_replace(Phase::Closed);
    }
}

fn error(id: &Value, code: u16, message: impl Into<String>) -> Value {
    json!({ "id": id, "error": { "code": code, "message": message.into() } })
}

/// One frame in, one frame out.
fn handle(s: &Shared, tx: &mpsc::UnboundedSender<Out>, text: &str, is_main: &mut bool) -> Value {
    let frame: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            s.fail("frames", format!("sent a frame that isn't JSON: {e}"));
            return error(&Value::Null, 400, "not JSON");
        }
    };
    let Some(method) = frame["method"].as_str().map(str::to_owned) else {
        s.fail(
            "frames",
            format!("sent a frame that isn't a call ({{id, method, params}}): {text:.200}"),
        );
        return error(&frame["id"], 400, "not a call");
    };
    let id = frame.get("id").cloned().unwrap_or(Value::Null);
    if id.is_null() {
        s.fail(
            "frames",
            format!("called `{method}` without an `id`; results are matched by it"),
        );
    }
    let params = frame.get("params").cloned().unwrap_or(json!({}));
    s.count(&method);

    let phase = s.phase.borrow().clone();
    if method == "plugin.hello" {
        if phase != Phase::Waiting {
            s.fail(
                "hello",
                "sent a second plugin.hello; one connection per plugin (spec §4)",
            );
            return error(&id, 409, "this plugin is already connected");
        }
        return match hello(s, &params) {
            Ok(result) => {
                *is_main = true;
                *s.main.lock().unwrap() = Some(tx.clone());
                s.phase.send_replace(Phase::Running);
                json!({ "id": id, "result": result })
            }
            Err((code, message, data)) => {
                s.phase.send_replace(Phase::Refused);
                let mut e = error(&id, code, message);
                if let Some(d) = data {
                    e["error"]["data"] = d;
                }
                // Refused: the engine closes the socket.
                let _ = tx.send(Out::Close);
                e
            }
        };
    }
    if phase == Phase::Waiting {
        s.fail(
            "hello",
            format!("called `{method}` before plugin.hello; plugin.hello must come first"),
        );
        return error(&id, 403, "say plugin.hello first");
    }
    call(s, &id, &method, params)
}

type Refusal = (u16, String, Option<Value>);

fn hello(s: &Shared, params: &Value) -> Result<Value, Refusal> {
    let m = &s.manifest;
    let refuse = |code: u16, why: String| {
        s.fail("hello", why.clone());
        Err((code, why, None))
    };
    if let Err(e) = s.validator.check("plugin-hello.schema.json", params) {
        return refuse(
            400,
            format!("plugin.hello params don't fit the schema: {e}"),
        );
    }
    let api = params["api"].as_str().unwrap_or_default();
    if !API_VERSIONS.contains(&api) {
        let why = format!("asked for plugin API {api}; this engine speaks 1");
        s.fail("hello", why.clone());
        return Err((409, why, Some(json!({ "api_versions": API_VERSIONS }))));
    }
    if params["id"] != m.id.as_str() {
        return refuse(
            403,
            format!(
                "said id `{}`, but its token was made for `{}`",
                params["id"].as_str().unwrap_or_default(),
                m.id
            ),
        );
    }
    if params["version"] != m.version.as_str() {
        return refuse(
            409,
            format!(
                "said version `{}`; its manifest says `{}`",
                params["version"].as_str().unwrap_or_default(),
                m.version
            ),
        );
    }
    let list = |k: &str| -> Vec<String> {
        params["provides"][k]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    let h = Hello {
        base_url: params["base_url"].as_str().map(str::to_owned),
        sources: list("sources"),
        docks: list("docks"),
        actions: list("actions"),
    };
    let manifest_actions: Vec<String> = m.actions.iter().map(|a| a.id.clone()).collect();
    for (kind, offered, declared, scope) in [
        ("source", &h.sources, &m.sources, "sources:provide"),
        ("dock", &h.docks, &m.docks, "docks:provide"),
        ("action", &h.actions, &manifest_actions, "actions:provide"),
    ] {
        if let Some(x) = offered.iter().find(|x| !declared.contains(x)) {
            return refuse(
                409,
                format!("offers {kind} `{x}`, which its manifest doesn't declare"),
            );
        }
        if !offered.is_empty() && !s.granted(scope) {
            return refuse(
                409,
                format!("offers {kind}s without `{scope}` in its grant"),
            );
        }
    }
    if m.run.as_ref().is_some_and(|r| r.health.is_some()) && h.base_url.is_none() {
        return refuse(
            400,
            "its manifest has a health path, but the hello has no base_url".into(),
        );
    }
    s.pass(
        "hello",
        format!(
            "id `{}` version `{}` api {api}{}",
            m.id,
            m.version,
            h.base_url
                .as_deref()
                .map(|u| format!(", base_url {u}"))
                .unwrap_or_default()
        ),
    );
    *s.hello.lock().unwrap() = Some(h);
    let result = json!({
        "api": api,
        "api_versions": API_VERSIONS,
        "engine": { "version": concat!("fake-", env!("CARGO_PKG_VERSION")) },
        "granted": s.grant.iter().collect::<Vec<_>>(),
        "providing": *s.providing.lock().unwrap(),
    });
    debug_assert!(
        s.validator
            .check("plugin-hello-result.schema.json", &result)
            .is_ok()
    );
    Ok(result)
}

/// A call after hello: the scope, the params schema, then what the engine would do.
fn call(s: &Shared, id: &Value, method: &str, params: Value) -> Value {
    let step = method;
    let Some(scope) = scopes::method(method) else {
        if scopes::ADMIN.contains(&method) {
            s.fail(
                step,
                format!("called `{method}`, which is admin-only; a plugin token always gets 403"),
            );
            return error(id, 403, "admin only");
        }
        s.warn(
            step,
            format!("called `{method}`, which isn't in the v1 spec"),
        );
        return error(id, 404, format!("no method `{method}`"));
    };
    let scope = if scope == "events:publish:<platform>" {
        format!(
            "events:publish:{}",
            params["platform"].as_str().unwrap_or("?")
        )
    } else {
        scope.to_owned()
    };
    if !s.granted(&scope) {
        s.fail(
            step,
            format!(
                "called `{method}` without `{scope}` in its grant (plugin.hello's `granted` says what it holds)"
            ),
        );
        return error(id, 403, format!("needs `{scope}`"));
    }
    if let Some(Some(schema)) = s.validator.method_params(method)
        && let Err(e) = s.validator.check(&schema, &params)
    {
        s.fail(step, format!("params don't fit {schema}: {e}"));
        return error(id, 400, e);
    }

    let result = match method {
        "chat.publish" => chat_publish(s, &params),
        "stream-events.publish" => events_publish(s, &params),
        "stream-events.remove" => events_remove(s, &params),
        "data.set" => match data_set(s, &params) {
            Ok(v) => v,
            Err((code, why)) => return error(id, code, why),
        },
        "plugin.action.result" => {
            let call_id = params["call_id"].as_str().unwrap_or_default();
            match s.pending.lock().unwrap().remove(call_id) {
                Some(waiter) => {
                    let _ = waiter.send(params);
                }
                None => s.warn(
                    step,
                    format!("answered call `{call_id}`, which isn't waiting (late, or never made)"),
                ),
            }
            json!({})
        }
        "chat.get" => json!({ "messages": [] }),
        _ => {
            s.warn(
                step,
                format!("`{method}` isn't simulated; the fake answered {{}}"),
            );
            json!({})
        }
    };
    json!({ "id": id, "result": result })
}

fn dropped(s: &Shared, step: &str, reason: &str, why: String) -> Value {
    s.warn(step, why);
    json!({ "accepted": false, "reason": reason })
}

fn chat_publish(s: &Shared, params: &Value) -> Value {
    let step = "chat.publish";
    let event = params["event"].as_str().unwrap_or_default();
    let data = &params["data"];
    match data["platform"].as_str() {
        Some(p) => {
            let slot = format!("chat.{p}");
            if !s.providing(&slot) {
                return dropped(
                    s,
                    step,
                    "not-provider",
                    format!("published {event} for {p} without the `{slot}` slot; dropped"),
                );
            }
        }
        None if event == "chat.clear" => {}
        None => {}
    }
    if event == "chat.message" {
        let bytes: usize = data["parts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["text"].as_str())
            .map(str::len)
            .sum();
        if bytes > CHAT_TEXT_LIMIT {
            return dropped(
                s,
                step,
                "too-long",
                format!("a message with {bytes} bytes of text; the limit is {CHAT_TEXT_LIMIT}"),
            );
        }
        if data.get("provider").is_some() {
            s.warn(
                step,
                "sent `provider`; the engine sets it and replaces this",
            );
        }
    }
    s.pass(step, format!("{event} accepted"));
    json!({ "accepted": true })
}

/// Fields the engine sets on a StreamEvent and replaces whatever a producer sends (spec §9).
const ENGINE_FIELDS: &[&str] = &["id", "gift_of", "ack", "hidden", "message_removed"];

fn events_slot(s: &Shared, step: &str, platform: &str) -> Option<Value> {
    if platform == "external" {
        return None;
    }
    let slot = format!("events.{platform}");
    (!s.providing(&slot)).then(|| {
        dropped(
            s,
            step,
            "not-provider",
            format!("published for {platform} without the `{slot}` slot; dropped"),
        )
    })
}

fn events_publish(s: &Shared, params: &Value) -> Value {
    let step = "stream-events.publish";
    let platform = params["platform"].as_str().unwrap_or_default();
    if let Some(drop) = events_slot(s, step, platform) {
        return drop;
    }
    for f in ENGINE_FIELDS {
        if params.get(*f).is_some() {
            s.warn(
                step,
                format!("sent `{f}`; the engine sets it and replaces this"),
            );
        }
    }
    if let Some(pid) = params["platform_id"].as_str()
        && !s
            .seen_events
            .lock()
            .unwrap()
            .insert((platform.to_owned(), pid.to_owned()))
    {
        return dropped(
            s,
            step,
            "duplicate",
            format!("published ({platform}, {pid}) twice; the second is a duplicate"),
        );
    }
    let id = s.next_event.fetch_add(1, Ordering::Relaxed);
    s.pass(
        step,
        format!(
            "{platform} {} accepted as event {id}",
            params["kind"].as_str().unwrap_or("?")
        ),
    );
    json!({ "accepted": true, "id": id })
}

fn events_remove(s: &Shared, params: &Value) -> Value {
    let step = "stream-events.remove";
    let platform = params["platform"].as_str().unwrap_or_default();
    if let Some(drop) = events_slot(s, step, platform) {
        return drop;
    }
    s.pass(step, format!("{platform} removal accepted"));
    json!({ "accepted": true })
}

fn data_set(s: &Shared, params: &Value) -> Result<Value, (u16, String)> {
    let step = "data.set";
    let Some(key) = params["key"].as_str() else {
        let why = "data.set needs {key, value}".to_owned();
        s.fail(step, why.clone());
        return Err((400, why));
    };
    if params.get("value").is_none() {
        let why = format!("data.set `{key}` has no `value`");
        s.fail(step, why.clone());
        return Err((400, why));
    }
    let own = format!("plugin.{}.", s.manifest.id);
    // From #238 a slot's provider also writes its count key (spec §10).
    let slot_key = ["viewers.", "subs."]
        .iter()
        .any(|p| key.starts_with(p) && s.providing(key));
    if !key.starts_with(&own) && !slot_key {
        let why = format!("wrote `{key}`; a plugin token writes only under `{own}`");
        s.fail(step, why.clone());
        return Err((403, why));
    }
    s.pass(step, format!("`{key}` written"));
    Ok(json!({
        "value": params["value"],
        "at_ms": 0,
        "by": format!("plugin:{}", s.manifest.id),
        "on_air": false,
    }))
}
