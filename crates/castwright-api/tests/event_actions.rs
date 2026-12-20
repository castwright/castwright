// SPDX-License-Identifier: AGPL-3.0-or-later
//! Event rules (#683) against a real listener: a stream event fires the reference plugin's
//! `echo` action through `[[alerts.actions]]`. The plugin is `examples/plugins/echo`'s folder,
//! with this test playing its side of the socket. Every token is made up or made here.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{Api, Controls, Live, SharedPlugins};
use castwright_core::alerts::AlertsConfig;
use castwright_core::plugins::{MANIFEST, Registry};
use castwright_core::stream_events::Store;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "admin-t0k-e683";

const RULES: &str = r#"
[[alerts.actions]]
id = "raid-echo"
kind = "raid"
min = 5
plugin = "echo"
action = "echo"
params = { text = "{user_login} ({user_id}) raided with {viewers}" }

[[alerts.actions]]
id = "off-echo"
enabled = false
kind = "follow"
plugin = "echo"
action = "echo"
params = { text = "hi {user}" }

[[alerts.actions]]
id = "ghost"
kind = "raid"
plugin = "ghost"
action = "boo"

[[alerts.actions]]
id = "bad-params"
kind = "cheer"
plugin = "echo"
action = "echo"
params = { text = "{bits}" }
"#;

struct FakeLive(Mutex<Option<std::time::SystemTime>>);
impl Live for FakeLive {
    fn live_since(&self) -> Option<std::time::SystemTime> {
        *self.0.lock().unwrap()
    }
    fn set_live(&self, live: bool, _end: bool) -> Result<(), String> {
        *self.0.lock().unwrap() = live.then(std::time::SystemTime::now);
        Ok(())
    }
}

/// The config document, as the engine edits it (no running sources to bring in line).
struct Editing(Mutex<castwright_core::edit::Document>);
impl castwright_api::Editor for Editing {
    fn state(&self) -> castwright_api::EditState {
        let d = self.0.lock().unwrap();
        castwright_api::EditState {
            seq: d.seq(),
            can_undo: d.can_undo(),
            can_redo: d.can_redo(),
        }
    }
    fn config(&self) -> castwright_core::Config {
        self.0.lock().unwrap().config().clone()
    }
    fn apply(
        &self,
        op: castwright_core::edit::Op,
    ) -> Result<castwright_core::edit::Change, String> {
        self.0.lock().unwrap().apply(op).map_err(|e| e.to_string())
    }
    fn undo(&self) -> Result<castwright_core::edit::Change, String> {
        self.0.lock().unwrap().undo().map_err(|e| e.to_string())
    }
    fn redo(&self) -> Result<castwright_core::edit::Change, String> {
        self.0.lock().unwrap().redo().map_err(|e| e.to_string())
    }
}

struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let d =
            std::env::temp_dir().join(format!("cw-event-actions-{name}-{}", std::process::id()));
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

fn copy_plugin(from: &Path, to: &Path) {
    std::fs::create_dir_all(to.join("schemas")).unwrap();
    std::fs::copy(from.join(MANIFEST), to.join(MANIFEST)).unwrap();
    for e in std::fs::read_dir(from.join("schemas")).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), to.join("schemas").join(e.file_name())).unwrap();
    }
}

struct Engine {
    tmp: TempDir,
    addr: std::net::SocketAddr,
    _registry: SharedPlugins,
}

async fn engine(name: &str) -> Engine {
    let tmp = TempDir::new(name);
    let plugins = tmp.0.join("plugins");
    let echo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/echo");
    copy_plugin(&echo, &plugins.join("echo"));
    let extra: toml::Table = toml::from_str(
        "[plugins.echo]\nenabled = true\ngranted = ['actions:provide', 'sources:provide']\n\
         asked = ['chat:publish', 'events:publish:external', 'data:write:own', \
         'actions:provide', 'sources:provide']\n",
    )
    .unwrap();
    let (registry, problems) = Registry::from_config(Some(plugins), &extra);
    assert!(problems.is_empty(), "{problems:?}");
    let registry: SharedPlugins = Arc::new(Mutex::new(registry));

    #[derive(serde::Deserialize)]
    struct W {
        alerts: AlertsConfig,
    }
    let alerts = toml::from_str::<W>(RULES).unwrap().alerts;
    assert!(alerts.problems().is_empty(), "{:?}", alerts.problems());
    std::fs::create_dir_all(tmp.0.join("events")).unwrap();
    let store = Store::open(tmp.0.join("events")).unwrap();
    // The config file the rules live in: the bench fixture with them added.
    let file = tmp.0.join("castwright.toml");
    let bench = include_str!("../../castwright-core/tests/fixtures/bench.toml");
    std::fs::write(&file, format!("{bench}\n{RULES}")).unwrap();
    let doc = castwright_core::edit::Document::open(&file).unwrap();
    assert_eq!(doc.config().alerts.actions, alerts.actions);

    let (api, problems) = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            token: Some(TOKEN.into()),
            live: Some(Arc::new(FakeLive(Mutex::new(None)))),
            plugins: Some(registry.clone()),
            stream_events: Some(Arc::new(Mutex::new(store))),
            alerts,
            editor: Some(Arc::new(Editing(Mutex::new(doc)))),
            ..Controls::default()
        },
    )
    .with_plugins_file(tmp.0.join("state").join("plugins.json"));
    assert!(problems.is_empty(), "{problems:?}");
    let app = api.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Engine {
        tmp,
        addr,
        _registry: registry,
    }
}

async fn call(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    bearer: &str,
    body: Option<Value>,
) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {bearer}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let out = String::from_utf8_lossy(&out);
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    let code = head[9..12].parse().unwrap();
    (code, serde_json::from_str(body).unwrap_or(Value::Null))
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open(addr: std::net::SocketAddr, token: &str) -> Socket {
    tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token={token}"))
        .await
        .unwrap()
        .0
}

async fn next(ws: &mut Socket, want: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let Some(Ok(Message::Text(t))) = ws.next().await else {
                panic!("socket closed")
            };
            let v: Value = serde_json::from_str(&t).unwrap();
            if want(&v) {
                return v;
            }
        }
    })
    .await
    .expect("timed out")
}

/// The next `plugin.action`, or `None` if none comes within `wait`.
async fn maybe_action(ws: &mut Socket, wait: Duration) -> Option<Value> {
    tokio::time::timeout(wait, next(ws, |v| v["event"] == "plugin.action"))
        .await
        .ok()
}

async fn send(ws: &mut Socket, id: u64, method: &str, params: Value) {
    ws.send(Message::text(
        json!({ "id": id, "method": method, "params": params }).to_string(),
    ))
    .await
    .unwrap();
}

async fn rpc(ws: &mut Socket, id: u64, method: &str, params: Value) -> Value {
    send(ws, id, method, params).await;
    next(ws, |v| v["id"] == id).await
}

/// The echo plugin, connected and hello'd.
async fn plugin(addr: std::net::SocketAddr) -> Socket {
    let (code, r) = call(
        addr,
        "POST",
        "/tokens",
        TOKEN,
        Some(json!({ "id": "echo", "scopes": ["actions:provide", "sources:provide"] })),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    let mut ws = open(addr, r["token"].as_str().unwrap()).await;
    let r = rpc(
        &mut ws,
        1,
        "plugin.hello",
        json!({
            "id": "echo", "version": "0.1.0", "api": "1",
            "base_url": "http://127.0.0.1:4931",
            "provides": { "sources": ["card"], "actions": ["echo", "fail"] },
        }),
    )
    .await;
    assert!(r["result"].is_object(), "{r}");
    ws
}

async fn answer(ws: &mut Socket, id: u64, call: &Value) {
    let text = call["data"]["params"]["text"].clone();
    let r = rpc(
        ws,
        id,
        "plugin.action.result",
        json!({ "call_id": call["data"]["call_id"], "result": { "echo": text } }),
    )
    .await;
    assert_eq!(r["result"], json!({}), "{r}");
}

#[tokio::test]
async fn a_matching_event_calls_the_plugin_with_a_trigger() {
    let e = engine("fires").await;
    let mut p = plugin(e.addr).await;
    let mut desk = open(e.addr, TOKEN).await;

    // Below the rule's minimum, and a kind whose only rule is off: nothing.
    let r = rpc(
        &mut desk,
        1,
        "stream-events.test",
        json!({ "kind": "raid", "amount": { "viewers": 2 } }),
    )
    .await;
    assert!(r["result"].is_object(), "{r}");
    let r = rpc(
        &mut desk,
        2,
        "stream-events.test",
        json!({ "kind": "follow" }),
    )
    .await;
    assert!(r["result"].is_object(), "{r}");
    assert!(
        maybe_action(&mut p, Duration::from_millis(300))
            .await
            .is_none()
    );

    // On air, a raid big enough: the plugin hears it, with the raider's ids filled in. The ghost rule
    // names a plugin that isn't there: a warning, and the echo rule still fires.
    let raid = json!({
        "at": "2026-12-20T20:00:00Z", "kind": "raid",
        "user": { "id": "41245072", "login": "solder_fumes", "display": "Solder_Fumes" },
        "amount": { "viewers": 12 },
    });
    let (code, r) = call(
        e.addr,
        "POST",
        "/live",
        TOKEN,
        Some(json!({ "live": true, "end_broadcast": true })),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    let (code, r) = call(e.addr, "POST", "/stream-events", TOKEN, Some(raid)).await;
    assert_eq!(code, 200, "{r}");
    let id = r["event"]["id"].as_u64().unwrap();
    let c = next(&mut p, |v| v["event"] == "plugin.action").await;
    assert_eq!(c["data"]["action"], "echo");
    assert_eq!(
        c["data"]["params"],
        json!({ "text": "solder_fumes (41245072) raided with 12" })
    );
    assert_eq!(
        c["data"]["trigger"],
        json!({ "rule": "raid-echo", "kind": "raid", "platform": "external", "event_id": id, "test": false })
    );
    answer(&mut p, 5, &c).await;

    // Params that don't fit the action's schema never reach the plugin.
    let r = rpc(
        &mut desk,
        3,
        "stream-events.test",
        json!({ "kind": "cheer" }),
    )
    .await;
    assert!(r["result"].is_object(), "{r}");
    assert!(
        maybe_action(&mut p, Duration::from_millis(300))
            .await
            .is_none()
    );

    // A person's call has no trigger, as before.
    send(
        &mut desk,
        4,
        "plugins.invoke",
        json!({ "plugin": "echo", "action": "echo", "params": { "text": "by hand" } }),
    )
    .await;
    let c = next(&mut p, |v| v["event"] == "plugin.action").await;
    assert!(c["data"].get("trigger").is_none(), "{c}");
    answer(&mut p, 6, &c).await;
    let r = next(&mut desk, |v| v["id"] == 4).await;
    assert_eq!(r["result"]["result"]["echo"], "by hand");
}

#[tokio::test]
async fn rules_are_listed_with_why_they_cant_fire() {
    let e = engine("list").await;
    let (code, r) = call(e.addr, "GET", "/stream-events/actions", TOKEN, None).await;
    assert_eq!(code, 200, "{r}");
    let rules = r["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 4);
    assert_eq!(rules[0]["id"], "raid-echo");
    assert_eq!(rules[0]["ready"], false);
    assert_eq!(rules[0]["why"], "`echo` isn't running");
    assert_eq!(rules[2]["why"], "no plugin `ghost` is installed");
    assert_eq!(r["plugins"], json!([]));

    let mut p = plugin(e.addr).await;
    let mut desk = open(e.addr, TOKEN).await;
    let r = rpc(&mut desk, 1, "stream-events.actions", json!({})).await;
    let r = &r["result"];
    assert_eq!(r["rules"][0]["ready"], true, "{r}");
    assert!(r["rules"][0].get("why").is_none());
    assert_eq!(r["rules"][1]["enabled"], false);
    assert_eq!(
        r["rules"][0]["params"]["text"],
        "{user_login} ({user_id}) raided with {viewers}"
    );
    assert_eq!(r["plugins"][0]["id"], "echo");
    assert_eq!(r["plugins"][0]["actions"][0]["id"], "echo");

    // Nobody but admin.
    let (code, t) = call(
        e.addr,
        "POST",
        "/tokens",
        TOKEN,
        Some(json!({ "id": "deck", "scopes": ["actions:invoke"] })),
    )
    .await;
    assert_eq!(code, 200);
    let (code, _) = call(
        e.addr,
        "GET",
        "/stream-events/actions",
        t["token"].as_str().unwrap(),
        None,
    )
    .await;
    assert_eq!(code, 403);
    drop(p.close(None).await);
}

#[tokio::test]
async fn the_test_endpoint_fires_rules_alone() {
    let e = engine("test").await;
    let mut p = plugin(e.addr).await;

    // Over HTTP, while the plugin answers on its socket.
    let addr = e.addr;
    let fired = tokio::spawn(async move {
        call(
            addr,
            "POST",
            "/stream-events/actions/test",
            TOKEN,
            Some(
                json!({ "kind": "raid", "user_login": "solder_fumes", "user_id": "41245072",
                         "amount": { "viewers": 30 } }),
            ),
        )
        .await
    });
    let c = next(&mut p, |v| v["event"] == "plugin.action").await;
    assert_eq!(
        c["data"]["trigger"],
        json!({ "rule": "raid-echo", "kind": "raid", "platform": "external", "test": true })
    );
    answer(&mut p, 5, &c).await;
    let (code, r) = fired.await.unwrap();
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["event"]["test"], true);
    let fired = r["fired"].as_array().unwrap();
    assert_eq!(fired.len(), 2, "{r}");
    assert_eq!(fired[0]["rule"], "raid-echo");
    assert_eq!(
        fired[0]["result"]["echo"],
        "solder_fumes (41245072) raided with 30"
    );
    assert_eq!(fired[1]["rule"], "ghost");
    assert_eq!(fired[1]["error"]["code"], 404);

    // Nothing was recorded.
    let (_, r) = call(e.addr, "GET", "/stream-events", TOKEN, None).await;
    assert_eq!(r["events"], json!([]), "{r}");

    // One rule by name, even while it's off; the event is made up so the plugin sees no id.
    let mut desk = open(e.addr, TOKEN).await;
    send(
        &mut desk,
        1,
        "stream-events.actions.test",
        json!({ "kind": "follow", "user": "Flux Pen", "rule": "off-echo" }),
    )
    .await;
    let c = next(&mut p, |v| v["event"] == "plugin.action").await;
    assert_eq!(c["data"]["params"]["text"], "hi Flux Pen");
    assert!(c["data"]["trigger"].get("event_id").is_none());
    answer(&mut p, 6, &c).await;
    let r = next(&mut desk, |v| v["id"] == 1).await;
    assert_eq!(
        r["result"]["fired"][0]["result"]["echo"], "hi Flux Pen",
        "{r}"
    );

    // A schema mismatch comes back as the plugin call's 400; an unknown rule is a 404.
    let r = rpc(
        &mut desk,
        2,
        "stream-events.actions.test",
        json!({ "kind": "cheer", "rule": "bad-params" }),
    )
    .await;
    assert_eq!(r["result"]["fired"][0]["error"]["code"], 400, "{r}");
    let r = rpc(
        &mut desk,
        3,
        "stream-events.actions.test",
        json!({ "kind": "cheer", "rule": "nope" }),
    )
    .await;
    assert_eq!(r["error"]["code"], 404, "{r}");
}

#[tokio::test]
async fn the_rule_editor_saves_rules_and_they_fire() {
    let e = engine("set").await;
    let mut p = plugin(e.addr).await;
    let mut desk = open(e.addr, TOKEN).await;

    // A bad rule: 400, every problem named, nothing changed.
    let (code, r) = call(
        e.addr,
        "PUT",
        "/stream-events/actions",
        TOKEN,
        Some(json!({ "rules": [
            { "kind": "subb", "plugin": "echo", "action": "echo" },
            { "kind": "follow", "min": 3, "plugin": "echo", "action": "echo",
              "params": { "text": "{nope}", "x": null } },
        ] })),
    )
    .await;
    assert_eq!(code, 400, "{r}");
    let err = r["error"].as_str().unwrap();
    assert!(err.contains("alerts.actions[0].kind `subb`"), "{err}");
    assert!(
        err.contains("alerts.actions[1].min: a follow has no amount"),
        "{err}"
    );
    assert!(err.contains("`{nope}`"), "{err}");
    assert!(err.contains("can't hold null"), "{err}");
    let (_, r) = call(e.addr, "GET", "/stream-events/actions", TOKEN, None).await;
    assert_eq!(r["rules"].as_array().unwrap().len(), 4);

    // One good rule replaces them all: saved to the file, and live for the next event.
    let r = rpc(
        &mut desk,
        1,
        "stream-events.actions.set",
        json!({ "rules": [
            { "id": "follow-echo", "kind": "follow", "plugin": "echo", "action": "echo",
              "params": { "text": "welcome {user}" } },
        ] }),
    )
    .await;
    let res = &r["result"];
    assert_eq!(res["rules"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(res["rules"][0]["id"], "follow-echo");
    assert_eq!(res["rules"][0]["ready"], true);
    assert_eq!(res["change"]["op"]["op"], "set-event-actions");
    assert_eq!(res["state"]["can_undo"], true);
    let saved = std::fs::read_to_string(e.tmp.0.join("castwright.toml")).unwrap();
    assert!(saved.contains("follow-echo"), "{saved}");
    assert!(!saved.contains("raid-echo"), "{saved}");

    let r = rpc(
        &mut desk,
        2,
        "stream-events.test",
        json!({ "kind": "follow", "user": "Flux Pen" }),
    )
    .await;
    assert!(r["result"].is_object(), "{r}");
    let c = next(&mut p, |v| v["event"] == "plugin.action").await;
    assert_eq!(c["data"]["params"]["text"], "welcome Flux Pen");
    assert_eq!(c["data"]["trigger"]["rule"], "follow-echo");
    answer(&mut p, 5, &c).await;

    // Undo, from the shared history, brings the old rules back.
    let r = rpc(&mut desk, 3, "edit.undo", json!({})).await;
    assert!(r["result"].is_object(), "{r}");
    let r = rpc(&mut desk, 4, "stream-events.actions", json!({})).await;
    assert_eq!(r["result"]["rules"][0]["id"], "raid-echo", "{r}");

    // `scenes:edit` can't reach them through edit.apply, and can't call set at all.
    let (code, t) = call(
        e.addr,
        "POST",
        "/tokens",
        TOKEN,
        Some(json!({ "id": "editor", "scopes": ["scenes:edit"] })),
    )
    .await;
    assert_eq!(code, 200, "{t}");
    let t = t["token"].as_str().unwrap();
    let (code, r) = call(
        e.addr,
        "POST",
        "/edit",
        t,
        Some(json!({ "op": "batch", "ops": [{ "op": "set-event-actions", "rules": [] }] })),
    )
    .await;
    assert_eq!(code, 403, "{r}");
    let (code, _) = call(
        e.addr,
        "PUT",
        "/stream-events/actions",
        t,
        Some(json!({ "rules": [] })),
    )
    .await;
    assert_eq!(code, 403);
    let (_, r) = call(e.addr, "GET", "/stream-events/actions", TOKEN, None).await;
    assert_eq!(r["rules"].as_array().unwrap().len(), 4);
    drop(p.close(None).await);
}
