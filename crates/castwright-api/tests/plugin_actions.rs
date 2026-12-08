// SPDX-License-Identifier: AGPL-3.0-or-later
//! `plugins.*` and plugin actions (#236) against a real listener. The plugin is the reference
//! plugin's folder (`examples/plugins/echo`: its manifest and its `echo` params schema), with
//! this test playing the plugin's side of the socket; the caller is a Stream Deck-style
//! token holding only `actions:invoke`. Every token is made up or made here.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::plugins::PluginControl;
use castwright_api::{Api, Controls, SharedPlugins};
use castwright_core::plugins::{MANIFEST, Registry};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "admin-t0k-5e1f";

struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let d =
            std::env::temp_dir().join(format!("cw-plugin-actions-{name}-{}", std::process::id()));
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

/// The plugin's manifest and its `schemas/` folder: all the engine reads of it.
fn copy_plugin(from: &Path, to: &Path) {
    std::fs::create_dir_all(to.join("schemas")).unwrap();
    std::fs::copy(from.join(MANIFEST), to.join(MANIFEST)).unwrap();
    for e in std::fs::read_dir(from.join("schemas")).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), to.join("schemas").join(e.file_name())).unwrap();
    }
}

/// The supervisor's side, as the API sees it: counts restarts, serves a canned log.
#[derive(Default)]
struct FakeControl {
    restarts: Mutex<Vec<String>>,
}

impl PluginControl for FakeControl {
    fn restart(&self, id: &str) -> Result<(), String> {
        self.restarts.lock().unwrap().push(id.to_string());
        Ok(())
    }
    fn log(&self, _id: &str, lines: usize) -> Result<Vec<String>, String> {
        let all = ["one", "two", "token [token]"];
        Ok(all[all.len().saturating_sub(lines)..]
            .iter()
            .map(|s| s.to_string())
            .collect())
    }
}

struct Engine {
    tmp: TempDir,
    addr: std::net::SocketAddr,
    api: Api,
    registry: SharedPlugins,
    control: Arc<FakeControl>,
}

/// An engine with the echo plugin in its folder: enabled with `actions:provide` and
/// `sources:provide` when `enabled`, else just found.
async fn engine(name: &str, enabled: bool) -> Engine {
    let tmp = TempDir::new(name);
    let plugins = tmp.0.join("plugins");
    let echo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/echo");
    copy_plugin(&echo, &plugins.join("echo"));
    let extra: toml::Table = if enabled {
        toml::from_str(
            "[plugins.echo]\nenabled = true\ngranted = ['actions:provide', 'sources:provide']\n\
             asked = ['chat:publish', 'events:publish:external', 'data:write:own', \
             'actions:provide', 'sources:provide']\n",
        )
        .unwrap()
    } else {
        toml::Table::new()
    };
    let (registry, problems) = Registry::from_config(Some(plugins), &extra);
    assert!(problems.is_empty(), "{problems:?}");
    let registry: SharedPlugins = Arc::new(Mutex::new(registry));
    let (api, problems) = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            token: Some(TOKEN.into()),
            plugins: Some(registry.clone()),
            ..Controls::default()
        },
    )
    .with_plugins_file(tmp.0.join("state").join("plugins.json"));
    assert!(problems.is_empty(), "{problems:?}");
    let control = Arc::new(FakeControl::default());
    api.set_plugin_control(control.clone());
    let app = api.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Engine {
        tmp,
        addr,
        api,
        registry,
        control,
    }
}

/// A request over a raw socket with a JSON body: `(status, body)`.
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

async fn make_token(addr: std::net::SocketAddr, id: &str, scopes: &[&str]) -> String {
    let (code, r) = call(
        addr,
        "POST",
        "/tokens",
        TOKEN,
        Some(json!({ "id": id, "scopes": scopes })),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    r["token"].as_str().unwrap().to_string()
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

/// The echo plugin connected and hello'd, offering its card and both actions.
async fn plugin(addr: std::net::SocketAddr) -> Socket {
    let token = make_token(addr, "echo", &["actions:provide", "sources:provide"]).await;
    let mut ws = open(addr, &token).await;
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

/// A Stream Deck key's connection: `actions:invoke` only.
async fn deck(addr: std::net::SocketAddr) -> (Socket, String) {
    let token = make_token(addr, "deck", &["actions:invoke"]).await;
    let mut ws = open(addr, &token).await;
    next(&mut ws, |v| v["event"] == "hello").await;
    (ws, token)
}

#[tokio::test]
async fn invoke_round_trip_over_ws_and_http() {
    let e = engine("round-trip", true).await;
    let mut p = plugin(e.addr).await;
    let (mut d, deck_token) = deck(e.addr).await;

    // The key can find what to call without `admin`.
    let r = rpc(&mut d, 2, "plugins.actions", json!({})).await;
    let plugins = r["result"]["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 1, "{r}");
    assert_eq!(plugins[0]["id"], "echo");
    assert_eq!(plugins[0]["name"], "Echo");
    assert_eq!(plugins[0]["actions"][0]["id"], "echo");
    assert_eq!(
        plugins[0]["actions"][0]["params"]["required"],
        json!(["text"])
    );
    assert!(plugins[0]["actions"][1].get("params").is_none());
    let (code, r) = call(e.addr, "GET", "/actions", &deck_token, None).await;
    assert_eq!(code, 200);
    assert_eq!(r["plugins"][0]["actions"][1]["id"], "fail");
    // …but it can't manage plugins.
    let r = rpc(&mut d, 3, "plugins.list", json!({})).await;
    assert_eq!(r["error"]["code"], 403, "{r}");

    // Over the socket.
    send(
        &mut d,
        4,
        "plugins.invoke",
        json!({ "plugin": "echo", "action": "echo", "params": { "text": "BRB, swapping the board" } }),
    )
    .await;
    let call_ev = next(&mut p, |v| v["event"] == "plugin.action").await;
    assert_eq!(call_ev["data"]["action"], "echo");
    assert_eq!(call_ev["data"]["params"]["text"], "BRB, swapping the board");
    assert_eq!(call_ev["data"]["timeout_ms"], 5000);
    let call_id = call_ev["data"]["call_id"].clone();
    let r = rpc(
        &mut p,
        2,
        "plugin.action.result",
        json!({ "call_id": call_id, "result": { "echo": "BRB, swapping the board" } }),
    )
    .await;
    assert_eq!(r["result"], json!({}));
    let r = next(&mut d, |v| v["id"] == 4).await;
    assert_eq!(
        r["result"],
        json!({ "result": { "echo": "BRB, swapping the board" } })
    );

    // Over HTTP, from a task, while the plugin answers here.
    let addr = e.addr;
    let t = deck_token.clone();
    let http = tokio::spawn(async move {
        call(
            addr,
            "POST",
            "/plugins/echo/actions/echo",
            &t,
            Some(json!({ "text": "hi" })),
        )
        .await
    });
    let call_ev = next(&mut p, |v| v["event"] == "plugin.action").await;
    assert_eq!(call_ev["data"]["params"], json!({ "text": "hi" }));
    rpc(
        &mut p,
        3,
        "plugin.action.result",
        json!({ "call_id": call_ev["data"]["call_id"], "result": { "echo": "hi" } }),
    )
    .await;
    let (code, r) = http.await.unwrap();
    assert_eq!(code, 200, "{r}");
    assert_eq!(r, json!({ "result": { "echo": "hi" } }));

    // The plugin's own error passes through, code and message.
    send(
        &mut d,
        5,
        "plugins.invoke",
        json!({ "plugin": "echo", "action": "fail" }),
    )
    .await;
    let call_ev = next(&mut p, |v| v["event"] == "plugin.action").await;
    assert_eq!(call_ev["data"]["params"], json!({}));
    rpc(
        &mut p,
        4,
        "plugin.action.result",
        json!({ "call_id": call_ev["data"]["call_id"],
                "error": { "code": 502, "message": "YouTube refused the message" } }),
    )
    .await;
    let r = next(&mut d, |v| v["id"] == 5).await;
    assert_eq!(r["error"]["code"], 502);
    assert_eq!(r["error"]["message"], "YouTube refused the message");

    // Another token can't answer the plugin's calls.
    let r = rpc(
        &mut d,
        6,
        "plugin.action.result",
        json!({ "call_id": "c-1", "result": {} }),
    )
    .await;
    assert_eq!(r["error"]["code"], 403, "{r}");
}

#[tokio::test]
async fn bad_params_unknown_actions_and_down_plugins() {
    let e = engine("refusals", true).await;
    let (mut d, _) = deck(e.addr).await;

    // Not running yet: 503. Not a plugin at all: 404.
    let r = rpc(
        &mut d,
        1,
        "plugins.invoke",
        json!({ "plugin": "echo", "action": "echo", "params": { "text": "x" } }),
    )
    .await;
    assert_eq!(r["error"]["code"], 503, "{r}");
    let r = rpc(
        &mut d,
        2,
        "plugins.invoke",
        json!({ "plugin": "nope", "action": "echo" }),
    )
    .await;
    assert_eq!(r["error"]["code"], 404, "{r}");
    let r = rpc(&mut d, 3, "plugins.actions", json!({})).await;
    assert_eq!(r["result"]["plugins"], json!([]));

    let mut p = plugin(e.addr).await;
    // Params that don't fit the schema never reach the plugin.
    for (i, params) in [
        json!({}),
        json!({ "text": "" }),
        json!({ "text": 7 }),
        json!({ "text": "x", "more": 1 }),
    ]
    .into_iter()
    .enumerate()
    {
        let r = rpc(
            &mut d,
            10 + i as u64,
            "plugins.invoke",
            json!({ "plugin": "echo", "action": "echo", "params": params }),
        )
        .await;
        assert_eq!(r["error"]["code"], 400, "{r}");
    }
    // An action the plugin doesn't offer.
    let r = rpc(
        &mut d,
        20,
        "plugins.invoke",
        json!({ "plugin": "echo", "action": "nope" }),
    )
    .await;
    assert_eq!(r["error"]["code"], 404, "{r}");
    // The plugin saw none of it.
    let quiet = tokio::time::timeout(Duration::from_millis(300), p.next()).await;
    assert!(quiet.is_err(), "the plugin heard {quiet:?}");
}

#[tokio::test]
async fn timeout_and_a_late_answer() {
    let e = engine("timeout", true).await;
    let mut p = plugin(e.addr).await;
    let (mut d, _) = deck(e.addr).await;
    let started = std::time::Instant::now();
    send(
        &mut d,
        1,
        "plugins.invoke",
        json!({ "plugin": "echo", "action": "fail" }),
    )
    .await;
    let call_ev = next(&mut p, |v| v["event"] == "plugin.action").await;
    // The caller's socket isn't held while it waits: its other calls answer meanwhile.
    let r = rpc(&mut d, 2, "plugins.actions", json!({})).await;
    assert_eq!(r["result"]["plugins"][0]["id"], "echo", "{r}");
    assert!(started.elapsed() < Duration::from_secs(2));
    let r = next(&mut d, |v| v["id"] == 1).await;
    assert_eq!(r["error"]["code"], 504, "{r}");
    assert!(started.elapsed() >= Duration::from_millis(4900));
    // A late answer is dropped, and the plugin's told nothing's wrong.
    let r = rpc(
        &mut p,
        2,
        "plugin.action.result",
        json!({ "call_id": call_ev["data"]["call_id"], "result": {} }),
    )
    .await;
    assert_eq!(r["result"], json!({}));
}

#[tokio::test]
async fn a_plugin_that_hangs_up_mid_call() {
    let e = engine("hang-up", true).await;
    let mut p = plugin(e.addr).await;
    let (mut d, _) = deck(e.addr).await;
    let started = std::time::Instant::now();
    send(
        &mut d,
        1,
        "plugins.invoke",
        json!({ "plugin": "echo", "action": "echo", "params": { "text": "x" } }),
    )
    .await;
    next(&mut p, |v| v["event"] == "plugin.action").await;
    p.close(None).await.unwrap();
    drop(p);
    let r = next(&mut d, |v| v["id"] == 1).await;
    assert_eq!(r["error"]["code"], 504, "{r}");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("disconnected"),
        "{r}"
    );
    assert!(started.elapsed() < Duration::from_secs(4));
    let r = rpc(
        &mut d,
        2,
        "plugins.invoke",
        json!({ "plugin": "echo", "action": "echo", "params": { "text": "x" } }),
    )
    .await;
    assert_eq!(r["error"]["code"], 503, "{r}");
}

#[tokio::test]
async fn list_shows_what_a_running_plugin_offers() {
    let e = engine("list", true).await;
    let (code, r) = call(e.addr, "GET", "/plugins", TOKEN, None).await;
    assert_eq!(code, 200);
    assert_eq!(r["plugins"][0]["provides"], json!({}));
    let _p = plugin(e.addr).await;
    let (_, r) = call(e.addr, "GET", "/plugins", TOKEN, None).await;
    let echo = &r["plugins"][0];
    assert_eq!(echo["base_url"], "http://127.0.0.1:4931");
    assert_eq!(
        echo["provides"]["sources"],
        json!([{ "id": "card", "name": "Echo card", "path": "/card", "size": [480, 120],
                 "url": "plugin://echo/card" }])
    );
    assert_eq!(echo["provides"]["docks"], json!([]));
    assert_eq!(echo["provides"]["actions"][0]["id"], "echo");
    assert_eq!(
        echo["provides"]["actions"][0]["description"],
        "Answers with the text it was given."
    );
    assert_eq!(echo["provides"]["actions"][0]["params"]["type"], "object");
}

#[tokio::test]
async fn enable_grant_disable_restart_and_log() {
    let e = engine("manage", false).await;
    let mut admin = open(e.addr, TOKEN).await;
    next(&mut admin, |v| v["event"] == "hello").await;

    // Enable with a grant: intersected with the manifest; `admin` isn't a plugin scope.
    let r = rpc(
        &mut admin,
        1,
        "plugins.enable",
        json!({ "id": "echo", "scopes": ["admin"] }),
    )
    .await;
    assert_eq!(r["error"]["code"], 400, "{r}");
    let r = rpc(
        &mut admin,
        2,
        "plugins.enable",
        json!({ "id": "echo", "scopes": ["actions:provide", "state:read", "actions:provide"] }),
    )
    .await;
    assert_eq!(r["result"]["state"], "enabled", "{r}");
    assert_eq!(r["result"]["granted"], json!(["actions:provide"]));
    let ev = next(&mut admin, |v| v["event"] == "plugin.state").await;
    assert_eq!(ev["data"]["id"], "echo");
    assert_eq!(ev["data"]["state"], "enabled");

    // Grant over HTTP; then disable keeps it.
    let (code, r) = call(
        e.addr,
        "POST",
        "/plugins/echo/grant",
        TOKEN,
        Some(json!({ "scopes": ["actions:provide", "sources:provide"] })),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["granted"], json!(["actions:provide", "sources:provide"]));
    let (code, r) = call(e.addr, "POST", "/plugins/echo/disable", TOKEN, None).await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["state"], "found");
    assert_eq!(r["granted"], json!(["actions:provide", "sources:provide"]));
    assert_eq!(
        e.registry.lock().unwrap().config("echo").unwrap().granted,
        ["actions:provide", "sources:provide"]
    );

    // Restart: not while it's off; a managed one goes to the supervisor.
    let r = rpc(&mut admin, 3, "plugins.restart", json!({ "id": "echo" })).await;
    assert_eq!(r["error"]["code"], 409, "{r}");
    let (code, r) = call(e.addr, "POST", "/plugins/echo/enable", TOKEN, None).await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["granted"], json!(["actions:provide", "sources:provide"]));
    let r = rpc(&mut admin, 4, "plugins.restart", json!({ "id": "echo" })).await;
    assert!(r["result"].is_object(), "{r}");
    assert_eq!(*e.control.restarts.lock().unwrap(), ["echo"]);
    let r = rpc(&mut admin, 5, "plugins.restart", json!({ "id": "nope" })).await;
    assert_eq!(r["error"]["code"], 404, "{r}");

    // Its log.
    let r = rpc(
        &mut admin,
        6,
        "plugins.log",
        json!({ "id": "echo", "lines": 2 }),
    )
    .await;
    assert_eq!(r["result"]["lines"], json!(["two", "token [token]"]));
    let (code, r) = call(e.addr, "GET", "/plugins/echo/log", TOKEN, None).await;
    assert_eq!(code, 200);
    assert_eq!(r["lines"].as_array().unwrap().len(), 3);
    let r = rpc(
        &mut admin,
        7,
        "plugins.log",
        json!({ "id": "echo", "lines": 2001 }),
    )
    .await;
    assert_eq!(r["error"]["code"], 400, "{r}");

    // It all lasts: a new engine on the same plugins.json starts it enabled with the grant.
    let saved = e.tmp.0.join("state").join("plugins.json");
    let (registry, _) = Registry::from_config(Some(e.tmp.0.join("plugins")), &toml::Table::new());
    let registry: SharedPlugins = Arc::new(Mutex::new(registry));
    let (_again, problems) = Api::new(
        Arc::new(|| json!({})),
        Controls {
            plugins: Some(registry.clone()),
            ..Controls::default()
        },
    )
    .with_plugins_file(saved);
    assert!(problems.is_empty(), "{problems:?}");
    let r = registry.lock().unwrap();
    let echo = r.get("echo").unwrap();
    assert_eq!(echo.state.as_str(), "enabled");
    assert_eq!(echo.granted, ["actions:provide", "sources:provide"]);
    drop(r);
    let _ = &e.api;
}

#[tokio::test]
async fn restarting_an_attached_plugin_hangs_it_up() {
    let e = engine("attached", true).await;
    // The echo manifest is managed; make it attached by dropping `[run]`.
    let m = e.tmp.0.join("plugins").join("echo").join(MANIFEST);
    let text = std::fs::read_to_string(&m).unwrap();
    let cut = text.find("[run]").unwrap();
    let rest = &text[cut..];
    let next_table = rest[5..].find('[').map_or(rest.len(), |i| i + 5);
    std::fs::write(&m, format!("{}{}", &text[..cut], &rest[next_table..])).unwrap();
    let (code, r) = call(e.addr, "POST", "/plugins/rescan", TOKEN, None).await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["plugins"][0]["mode"], "attached", "{r}");

    let r = rpc(
        &mut open(e.addr, TOKEN).await,
        1,
        "plugins.restart",
        json!({ "id": "echo" }),
    )
    .await;
    assert_eq!(r["error"]["code"], 409, "not connected: {r}");
    let mut p = plugin(e.addr).await;
    let (code, r) = call(e.addr, "POST", "/plugins/echo/restart", TOKEN, None).await;
    assert_eq!(code, 200, "{r}");
    let ev = next(&mut p, |v| v["event"] == "plugin.shutdown").await;
    assert_eq!(ev["data"]["reason"], "restart");
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match p.next().await {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                _ => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok());
    assert!(e.control.restarts.lock().unwrap().is_empty());
}

/// A Stream Deck key with only `actions:invoke` hears no `status`, so it pings a quiet
/// connection (#241): the engine has to pong.
#[tokio::test]
async fn a_quiet_scoped_socket_answers_pings() {
    let e = engine("ping", true).await;
    let (mut d, _) = deck(e.addr).await;
    d.send(Message::Ping(b"deck".to_vec().into()))
        .await
        .unwrap();
    let pong = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match d.next().await {
                Some(Ok(Message::Pong(p))) => return p,
                Some(Ok(_)) => continue,
                other => panic!("socket ended: {other:?}"),
            }
        }
    })
    .await
    .expect("no pong");
    assert_eq!(&pong[..], b"deck");
}
