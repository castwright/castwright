// SPDX-License-Identifier: AGPL-3.0-or-later
//! Scoped tokens (#233) against a real listener: every route and WebSocket method needs its
//! scope from `castwright_api::scopes`, `data:write:own` stays under `plugin.<id>.`, extra
//! tokens are made, listed and revoked by the API token only, and no secret reaches a log.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::Controls;
use castwright_api::scopes::{ADMIN, ANY, METHODS, OPEN, PER_PLATFORM, ROUTES, SCOPES};
use castwright_core::data::{DataStore, Whitelist};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "full-t0k-7d3a";
const OVERLAY: &str = "overlay-t0k-19c4";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Every log line, at every level, except this test's own WebSocket client's handshake.
fn logs() -> &'static Captured {
    static LOGS: std::sync::OnceLock<Captured> = std::sync::OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Captured::default();
        let sink = logs.clone();
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(
                "trace,tungstenite::handshake::client=off",
            ))
            .with_writer(move || sink.clone())
            .with_ansi(false)
            .init();
        logs
    })
}

async fn serve(tokens_file: Option<std::path::PathBuf>) -> std::net::SocketAddr {
    logs();
    let mut api = castwright_api::Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            data: Some(Arc::new(DataStore::new(Whitelist::new(["show.*"])))),
            ..Controls::default()
        },
    );
    if let Some(path) = tokens_file {
        api = api.with_tokens_file(path);
    }
    let app = api.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// A request over a raw socket with a JSON body: `(status, body)`.
async fn call(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

/// Makes a token with the API token; returns the secret.
async fn make(addr: std::net::SocketAddr, id: &str, scopes: &[&str]) -> String {
    let (code, r) = call(
        addr,
        "POST",
        "/tokens",
        Some(TOKEN),
        Some(json!({ "id": id, "scopes": scopes })),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    r["token"].as_str().unwrap().to_string()
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn ws(addr: std::net::SocketAddr, token: &str) -> (Socket, Value) {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token={token}"))
        .await
        .unwrap();
    let hello = next(&mut ws, |v| v["event"] == "hello").await;
    (ws, hello)
}

async fn next(ws: &mut Socket, want: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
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

async fn rpc(ws: &mut Socket, id: u64, method: &str, params: Value) -> Value {
    ws.send(Message::text(
        json!({ "id": id, "method": method, "params": params }).to_string(),
    ))
    .await
    .unwrap();
    next(ws, |v| v["id"] == id).await
}

async fn closes(ws: &mut Socket) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return true,
                Some(Ok(_)) => {}
            }
        }
    })
    .await
    .unwrap_or(false)
}

/// Whether a reply is the auth check refusing (401, or a 403 for a missing scope), as
/// opposed to a handler's own refusal (say, shared memory over a non-loopback socket).
fn refused(code: u16, r: &Value) -> bool {
    let msg = r["error"]["message"]
        .as_str()
        .or(r["error"].as_str())
        .unwrap_or_default();
    code == 401
        || (code == 403
            && (msg.contains("scope")
                || msg.contains("only the API token")
                || msg.contains("overlay token can only")))
}

/// The route's path with every `{param}` filled in.
fn concrete(path: &str) -> String {
    let path = path.replace("{folder}", "fonts");
    let mut out = String::new();
    let mut in_param = false;
    for c in path.chars() {
        match c {
            '{' => {
                in_param = true;
                out.push('x');
            }
            '}' => in_param = false,
            c if !in_param => out.push(c),
            _ => {}
        }
    }
    out
}

/// Every scope a table names, without `admin` and the markers.
/// A scope a token can carry for a table entry: `events:publish:<platform>` stands for any
/// platform's, so `external`'s.
fn real(s: &'static str) -> &'static str {
    if s == PER_PLATFORM {
        "events:publish:external"
    } else {
        s
    }
}

fn table_scopes() -> Vec<&'static str> {
    let mut s: Vec<&str> = ROUTES
        .iter()
        .map(|(_, _, s)| real(s))
        .chain(METHODS.iter().map(|(_, s)| real(s)))
        .filter(|s| *s != ADMIN && *s != OPEN && *s != ANY)
        .collect();
    s.sort();
    s.dedup();
    s
}

/// Every scope but `admin` and `but`.
fn all_but(but: &str) -> Vec<&'static str> {
    let mut s: Vec<&str> = SCOPES
        .iter()
        .copied()
        .chain(table_scopes())
        .filter(|s| *s != ADMIN && *s != but)
        .collect();
    s.sort();
    s.dedup();
    s
}

fn token_id(scope: &str, kind: &str) -> String {
    format!("{kind}-{}", scope.replace(':', "-"))
}

#[tokio::test]
async fn every_route_needs_its_scope() {
    let addr = serve(None).await;
    let mut only = std::collections::HashMap::new();
    let mut without = std::collections::HashMap::new();
    for s in table_scopes() {
        only.insert(s, make(addr, &token_id(s, "only"), &[s]).await);
        without.insert(s, make(addr, &token_id(s, "without"), &all_but(s)).await);
    }
    let everything = make(addr, "everything", &all_but(ADMIN)).await;

    for (method, path, scope) in ROUTES {
        let p = concrete(path);
        let body = (*method != "GET").then(|| json!({}));
        let (code, r) = call(addr, method, &p, Some(TOKEN), body.clone()).await;
        assert!(
            !refused(code, &r),
            "the API token got {code} on {method} {path}: {r}"
        );
        match *scope {
            OPEN => {
                let (code, _) = call(addr, method, &p, None, body).await;
                assert_ne!(code, 401, "{method} {path} is open");
            }
            ANY => {
                let (code, _) = call(addr, method, &p, Some(&only["state:read"]), body).await;
                assert!(code != 401 && code != 403, "{method} {path}: {code}");
            }
            ADMIN => {
                let (code, r) = call(addr, method, &p, Some(&everything), body).await;
                assert!(
                    refused(code, &r) && code == 403,
                    "{method} {path} is admin only: {r}"
                );
            }
            s => {
                let s = real(s);
                let (code, r) = call(addr, method, &p, Some(&only[s]), body.clone()).await;
                assert!(
                    !refused(code, &r),
                    "`{s}` alone got {code} on {method} {path}: {r}"
                );
                let (code, r) = call(addr, method, &p, Some(&without[s]), body).await;
                assert!(
                    refused(code, &r) && code == 403,
                    "everything but `{s}` on {method} {path}: {r}"
                );
            }
        }
    }
    let (code, _) = call(addr, "GET", "/status", None, None).await;
    assert_eq!(code, 401, "no token");
    let (code, _) = call(addr, "GET", "/status", Some("cwt_nope"), None).await;
    assert_eq!(code, 401, "a wrong token");
}

#[tokio::test]
async fn every_method_needs_its_scope() {
    let addr = serve(None).await;
    let everything = make(addr, "everything", &all_but(ADMIN)).await;
    let (mut admin, _) = ws(addr, TOKEN).await;
    let (mut most, _) = ws(addr, &everything).await;
    let mut n = 0;
    for (method, scope) in METHODS {
        n += 1;
        let r = rpc(&mut admin, n, method, json!({})).await;
        let code = |r: &Value| r["error"]["code"].as_u64().unwrap_or(200) as u16;
        assert!(!refused(code(&r), &r), "the API token on `{method}`: {r}");
        if *scope == ADMIN {
            n += 1;
            let r = rpc(&mut most, n, method, json!({})).await;
            assert!(refused(code(&r), &r), "`{method}` is admin only: {r}");
            continue;
        }
        let scope = real(scope);
        let id = format!("m{n}");
        let (mut only, _) = ws(addr, &make(addr, &format!("{id}-only"), &[scope]).await).await;
        n += 1;
        let r = rpc(&mut only, n, method, json!({})).await;
        assert!(!refused(code(&r), &r), "`{scope}` alone on `{method}`: {r}");
        let (mut but, _) = ws(
            addr,
            &make(addr, &format!("{id}-but"), &all_but(scope)).await,
        )
        .await;
        n += 1;
        let r = rpc(&mut but, n, method, json!({})).await;
        assert!(
            refused(code(&r), &r),
            "everything but `{scope}` on `{method}`: {r}"
        );
    }
}

#[tokio::test]
async fn a_state_read_token_cannot_go_live_switch_or_write_data() {
    let addr = serve(None).await;
    let t = make(addr, "watcher", &["state:read"]).await;
    let (code, _) = call(addr, "GET", "/status", Some(&t), None).await;
    assert_eq!(code, 200);
    for (method, path, body) in [
        ("POST", "/live", json!({"live": true})),
        ("POST", "/program/scene", json!({"scene": "x"})),
        (
            "POST",
            "/data",
            json!({"key": "plugin.watcher.x", "value": 1}),
        ),
    ] {
        let (code, r) = call(addr, method, path, Some(&t), Some(body)).await;
        assert_eq!(code, 403, "{method} {path}: {r}");
    }
    let (mut s, hello) = ws(addr, &t).await;
    assert!(hello["data"]["status"].is_object(), "{hello}");
    assert!(hello["data"].get("stream_events").is_none(), "{hello}");
    for (i, (method, params)) in [
        ("live.set", json!({"live": true})),
        ("program.switch", json!({"scene": "x"})),
        ("data.set", json!({"key": "plugin.watcher.x", "value": 1})),
    ]
    .into_iter()
    .enumerate()
    {
        let r = rpc(&mut s, i as u64, method, params).await;
        assert_eq!(r["error"]["code"], 403, "{method}: {r}");
    }
    // It hears the status ticks a state reader is for.
    next(&mut s, |v| v["event"] == "status").await;
}

#[tokio::test]
async fn data_write_own_stays_under_its_prefix() {
    let addr = serve(None).await;
    let t = make(addr, "duplexchat", &["data:write:own", "data:read"]).await;
    let set = |key: &str| json!({ "key": key, "value": 7 });
    let (code, r) = call(
        addr,
        "POST",
        "/data",
        Some(&t),
        Some(set("plugin.duplexchat.viewers")),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["by"], "plugin:duplexchat", "{r}");
    for key in [
        "psu.volts",
        "plugin.other.x",
        "plugin.duplexchatx.y",
        "show.title",
    ] {
        let (code, r) = call(addr, "POST", "/data", Some(&t), Some(set(key))).await;
        assert_eq!(code, 403, "{key}: {r}");
    }
    let (mut s, _) = ws(addr, &t).await;
    let r = rpc(&mut s, 1, "data.set", set("plugin.duplexchat.chatters")).await;
    assert!(r["result"].is_object(), "{r}");
    let r = rpc(&mut s, 2, "data.set", set("plugin.other.x")).await;
    assert_eq!(r["error"]["code"], 403, "{r}");

    // It reads its own keys and on-air ones, not others' off-air keys.
    call(
        addr,
        "POST",
        "/data",
        Some(TOKEN),
        Some(set("job.customer")),
    )
    .await;
    call(addr, "POST", "/data", Some(TOKEN), Some(set("show.title"))).await;
    let (_, r) = call(addr, "GET", "/data", Some(&t), None).await;
    let values = r["values"].as_object().unwrap();
    assert!(values.contains_key("plugin.duplexchat.viewers"), "{r}");
    assert!(values.contains_key("show.title"), "{r}");
    assert!(!values.contains_key("job.customer"), "{r}");
    // The overlay token still sees on-air keys only.
    let (_, r) = call(addr, "GET", "/data", Some(OVERLAY), None).await;
    let values = r["values"].as_object().unwrap();
    assert!(values.contains_key("show.title"), "{r}");
    assert!(!values.contains_key("plugin.duplexchat.viewers"), "{r}");
}

#[tokio::test]
async fn tokens_are_made_listed_and_revoked_by_the_api_token_only() {
    let dir = std::env::temp_dir().join(format!("cw-scoped-tokens-{}", std::process::id()));
    let path = dir.join("tokens.json");
    let addr = serve(Some(path.clone())).await;
    let (mut admin, _) = ws(addr, TOKEN).await;
    let t = make(addr, "deck", &["scenes:switch", "state:read"]).await;
    let heard = next(&mut admin, |v| v["event"] == "tokens").await;
    assert_eq!(heard["data"]["tokens"][0]["id"], "deck", "{heard}");

    let (code, list) = call(addr, "GET", "/tokens", Some(TOKEN), None).await;
    assert_eq!(code, 200);
    assert_eq!(
        list["tokens"][0]["scopes"],
        json!(["scenes:switch", "state:read"])
    );
    assert!(!list.to_string().contains(&t), "never shown again");
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert!(!on_disk.contains(&t), "only its hash is kept");

    // Only the API token manages tokens; the overlay token and extra tokens get 403.
    for bearer in [OVERLAY, t.as_str()] {
        assert_eq!(
            call(addr, "GET", "/tokens", Some(bearer), None).await.0,
            403
        );
        let made = call(
            addr,
            "POST",
            "/tokens",
            Some(bearer),
            Some(json!({"id": "x", "scopes": ["state:read"]})),
        )
        .await;
        assert_eq!(made.0, 403);
        assert_eq!(
            call(addr, "DELETE", "/tokens/deck", Some(bearer), None)
                .await
                .0,
            403
        );
    }
    let (code, r) = call(
        addr,
        "POST",
        "/tokens",
        Some(TOKEN),
        Some(json!({"id": "root", "scopes": ["admin"]})),
    )
    .await;
    assert_eq!(code, 400, "no extra admin tokens: {r}");
    let (code, _) = call(
        addr,
        "POST",
        "/tokens",
        Some(TOKEN),
        Some(json!({"id": "deck", "scopes": ["state:read"]})),
    )
    .await;
    assert_eq!(code, 409, "the id is taken");

    // Revoking: it stops at once, over HTTP and on open sockets.
    let (mut s, _) = ws(addr, &t).await;
    let r = rpc(&mut admin, 1, "tokens.revoke", json!({"id": "deck"})).await;
    assert_eq!(r["result"]["revoked"], "deck", "{r}");
    assert!(closes(&mut s).await, "its WebSocket was closed");
    assert_eq!(call(addr, "GET", "/status", Some(&t), None).await.0, 401);
    let r = rpc(&mut admin, 2, "tokens.list", json!({})).await;
    assert_eq!(r["result"]["tokens"], json!([]), "{r}");

    let logs = logs();
    let text = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(
        text.contains("token made"),
        "it does log that a token was made"
    );
    assert!(!text.contains(&t), "but never the secret");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn tokens_survive_a_restart() {
    let dir = std::env::temp_dir().join(format!("cw-scoped-restart-{}", std::process::id()));
    let path = dir.join("tokens.json");
    let first = serve(Some(path.clone())).await;
    let t = make(first, "bench", &["state:read"]).await;
    let second = serve(Some(path)).await;
    assert_eq!(call(second, "GET", "/status", Some(&t), None).await.0, 200);
    assert_eq!(
        call(second, "GET", "/live", Some(&t), None).await.0,
        404,
        "no live control, but past auth"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn the_overlay_token_is_events_read_and_data_read() {
    let addr = serve(None).await;
    for path in [
        "/stream-events/totals",
        "/goals",
        "/credits",
        "/data",
        "/overlays",
        "/themes/active.css",
    ] {
        let (code, r) = call(addr, "GET", path, Some(OVERLAY), None).await;
        assert!(code != 401 && code != 403, "{path}: {code} {r}");
    }
    for path in [
        "/status",
        "/themes/dark.css",
        "/stream-events/alerts",
        "/tokens",
    ] {
        let (code, _) = call(addr, "GET", path, Some(OVERLAY), None).await;
        assert_eq!(code, 403, "{path}");
    }
    let (_, hello) = ws(addr, OVERLAY).await;
    let mut keys: Vec<_> = hello["data"].as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        ["goals", "polls", "predictions", "stream_events", "version"],
        "{hello}"
    );
}
