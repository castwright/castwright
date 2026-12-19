// SPDX-License-Identifier: AGPL-3.0-or-later
//! The alert box's queue (#223) against a real listener: one alert at a time, removals pull
//! queued alerts before they play, pause and skip, replay that never counts, the overlay
//! token's view, and the sound route.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{Controls, Live};
use castwright_core::alerts::AlertsConfig;
use castwright_core::data::DataStore;
use castwright_core::stream_events::{Platform, Removal, Store, User};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "full-t0k";
const OVERLAY: &str = "overlay-t0k";

/// Follows, gifts and cheers (100 bits or more) on, a second each, no gap; a sound for follows.
fn alerts_config(dir: &std::path::Path) -> AlertsConfig {
    std::fs::create_dir_all(dir).unwrap();
    let sound = dir.join("ding.ogg");
    std::fs::write(&sound, b"OggS-not-really").unwrap();
    #[derive(serde::Deserialize)]
    struct W {
        alerts: AlertsConfig,
    }
    let text = format!(
        "[alerts]\ngap_ms = 0\n\
         [alerts.kinds.follow]\nenabled = true\nduration_ms = 1000\nsound = {:?}\n\
         [alerts.kinds.gift]\nenabled = true\nduration_ms = 1000\n\
         [alerts.kinds.cheer]\nenabled = true\nmin = 100\nduration_ms = 1000\n\
         template = \"{{user}} threw {{bits}} bits\"\n\
         [alerts.kinds.sub]\nduration_ms = 1000\n",
        sound.display().to_string()
    );
    toml::from_str::<W>(&text).unwrap().alerts
}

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

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("cw-api-alerts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Self(d)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server {
    addr: std::net::SocketAddr,
    #[allow(dead_code)]
    data: Arc<DataStore>,
    api: castwright_api::Api,
    _dir: TempDir,
}

async fn serve(name: &str) -> Server {
    let dir = TempDir::new(name);
    let data = Arc::new(DataStore::default());
    let api = castwright_api::Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            live: Some(Arc::new(FakeLive(Mutex::new(None)))),
            data: Some(data.clone()),
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            stream_events: Some(Arc::new(Mutex::new(Store::open(&dir.0).unwrap()))),
            alerts: alerts_config(&dir.0),
            ..Controls::default()
        },
    );
    let app = api.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server {
        addr,
        data,
        api,
        _dir: dir,
    }
}

/// Minimal HTTP/1.1 over a raw socket: the status and the JSON body.
async fn http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: &str,
) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let code = out[9..12].parse().unwrap();
    let json = out
        .split_once("\r\n\r\n")
        .and_then(|(_, b)| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    (code, json)
}

async fn go_live(s: &Server, live: bool, end_broadcast: bool) {
    let (code, body) = http(
        s.addr,
        "POST",
        "/live",
        Some(json!({"live": live, "end_broadcast": end_broadcast})),
        TOKEN,
    )
    .await;
    assert_eq!(code, 200, "{body}");
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: std::net::SocketAddr, query: &str) -> (Socket, Value) {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?{query}"))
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
    .expect("timed out waiting for a frame")
}

async fn call(ws: &mut Socket, id: u64, method: &str, params: Value) -> Value {
    ws.send(Message::text(
        json!({"id": id, "method": method, "params": params}).to_string(),
    ))
    .await
    .unwrap();
    next(ws, |v| v["id"] == id).await
}

fn follow(who: &str) -> Value {
    json!({
        "platform_id": format!("f-{who}"),
        "kind": "follow",
        "user": {"id": who, "display": who},
        "message": format!("hi from {who}"),
    })
}

async fn post(s: &Server, path: &str, body: Value) -> Value {
    let (code, v) = http(s.addr, "POST", path, Some(body), TOKEN).await;
    assert_eq!(code, 200, "{path}: {v}");
    v
}

/// The `stream.alerts` frames until one says the screen is free and nothing waits.
async fn until_idle(ws: &mut Socket) -> Vec<Value> {
    let mut seen = Vec::new();
    loop {
        let f = next(ws, |v| v["event"] == "stream.alerts").await;
        let d = f["data"].clone();
        seen.push(d.clone());
        if d["current"].is_null() && d["queued"] == 0 && d["paused"] == false {
            return seen;
        }
    }
}

#[tokio::test]
async fn a_removed_users_queued_alert_never_shows() {
    let s = serve("removal").await;
    go_live(&s, true, true).await;
    let (mut ws, hello) = connect(s.addr, &format!("token={TOKEN}")).await;
    assert_eq!(
        hello["data"]["stream_events"]["alerts"],
        json!({"paused": false, "queued": 0, "current": null})
    );

    // Hold the queue so both wait, then remove one of them.
    let st = post(&s, "/stream-events/alerts", json!({"pause": true})).await;
    assert_eq!(st["paused"], true);
    post(&s, "/stream-events", follow("Troll")).await;
    post(&s, "/stream-events", follow("Pat")).await;
    let (_, st) = http(s.addr, "GET", "/stream-events/alerts", None, TOKEN).await;
    assert_eq!(st["queued"], 2);

    s.api
        .remove_stream_events(&Removal {
            platform: Platform::External,
            user: User {
                id: Some("Troll".into()),
                display: "Troll".into(),
                ..User::default()
            },
            message_id: None,
            event_id: None,
        })
        .unwrap();
    let pulled = next(&mut ws, |v| {
        v["event"] == "stream.alerts" && v["data"]["queued"] == 1
    })
    .await;
    assert_eq!(pulled["data"]["current"], Value::Null);

    post(&s, "/stream-events/alerts", json!({"pause": false})).await;
    let seen = until_idle(&mut ws).await;
    let shown: Vec<&str> = seen
        .iter()
        .filter_map(|d| d["current"]["user"].as_str())
        .collect();
    assert!(shown.contains(&"Pat"), "{seen:?}");
    assert!(
        !shown.contains(&"Troll"),
        "a removed user's alert played: {seen:?}"
    );
}

#[tokio::test]
async fn one_alert_at_a_time_a_gift_is_one_and_minimums_hold() {
    let s = serve("queue").await;
    go_live(&s, true, true).await;
    let (mut ws, _) = connect(s.addr, &format!("token={TOKEN}")).await;
    // Hold the queue while posting: a slow runner could otherwise finish the gift's second
    // before the cheer is in, and the queue would go idle between them.
    post(&s, "/stream-events/alerts", json!({"pause": true})).await;
    post(
        &s,
        "/stream-events",
        json!({"platform_id": "g1", "kind": "gift", "user": {"display": "Gifty"},
               "amount": {"count": 20}}),
    )
    .await;
    // Below the minimum, and a kind that's off: neither makes an alert.
    post(
        &s,
        "/stream-events",
        json!({"platform_id": "c1", "kind": "cheer", "user": {"display": "Small"},
               "amount": {"bits": 50}}),
    )
    .await;
    post(
        &s,
        "/stream-events",
        json!({"platform_id": "s1", "kind": "sub", "user": {"display": "Subby"}}),
    )
    .await;
    post(
        &s,
        "/stream-events",
        json!({"platform_id": "c2", "kind": "cheer", "user": {"display": "Big"},
               "amount": {"bits": 500}}),
    )
    .await;
    let (_, st) = http(s.addr, "GET", "/stream-events/alerts", None, TOKEN).await;
    assert_eq!(st["queued"], 2, "{st}");
    assert_eq!(st["current"], Value::Null, "{st}");
    post(&s, "/stream-events/alerts", json!({"pause": false})).await;

    let seen = until_idle(&mut ws).await;
    let mut plays: Vec<(u64, String)> = seen
        .iter()
        .filter_map(|d| {
            Some((
                d["current"]["seq"].as_u64()?,
                d["current"]["text"].as_str()?.to_owned(),
            ))
        })
        .collect();
    plays.dedup();
    assert_eq!(
        plays.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
        ["Gifty gifted 20 subs", "Big threw 500 bits"],
        "{seen:?}"
    );
    for d in &seen {
        if !d["current"].is_null() {
            assert!(d["queued"].as_u64().unwrap() <= 1, "never two at once: {d}");
        }
    }
}

#[tokio::test]
async fn skip_ends_the_alert_now_and_replay_never_counts() {
    let s = serve("replay").await;
    go_live(&s, true, true).await;
    let (mut ws, _) = connect(s.addr, &format!("token={TOKEN}")).await;
    let ev = post(
        &s,
        "/stream-events",
        json!({"platform_id": "c1", "kind": "cheer", "user": {"display": "Small"},
               "amount": {"bits": 50}}),
    )
    .await;
    let id = ev["event"]["id"].as_u64().unwrap();
    let (_, before) = http(s.addr, "GET", "/stream-events/totals", None, TOKEN).await;

    // Below the minimum live, but a replay is asked for by hand.
    let mut c = call(&mut ws, 1, "stream-events.replay", json!({"id": id})).await;
    assert_eq!(c["result"]["current"]["replay"], true, "{c}");
    assert_eq!(c["result"]["current"]["text"], "Small threw 50 bits");
    c = call(&mut ws, 2, "stream-events.alerts", json!({"skip": true})).await;
    assert_eq!(c["result"]["current"], Value::Null, "{c}");

    let (_, after) = http(s.addr, "GET", "/stream-events/totals", None, TOKEN).await;
    assert_eq!(before["totals"], after["totals"], "a replay never counts");
    let (_, events) = http(s.addr, "GET", "/stream-events", None, TOKEN).await;
    assert_eq!(events["events"].as_array().unwrap().len(), 1);

    // A kind that's off can't be replayed; an unknown id is a 404.
    let sub = post(
        &s,
        "/stream-events",
        json!({"platform_id": "s1", "kind": "sub", "user": {"display": "Subby"}}),
    )
    .await;
    let c = call(
        &mut ws,
        3,
        "stream-events.replay",
        json!({"id": sub["event"]["id"]}),
    )
    .await;
    assert_eq!(c["error"]["code"], 409, "{c}");
    let c = call(&mut ws, 4, "stream-events.replay", json!({"id": 9999})).await;
    assert_eq!(c["error"]["code"], 404, "{c}");
}

#[tokio::test]
async fn overlays_read_alerts_without_messages_and_cant_control_them() {
    let s = serve("overlay").await;
    go_live(&s, true, true).await;
    let (mut ov, hello) = connect(s.addr, &format!("token={OVERLAY}")).await;
    assert!(hello["data"]["stream_events"]["alerts"].is_object());
    let (mut chatty, _) = connect(s.addr, &format!("token={OVERLAY}&messages=1")).await;
    post(&s, "/stream-events", follow("Pat")).await;

    let f = next(&mut ov, |v| {
        v["event"] == "stream.alerts" && !v["data"]["current"].is_null()
    })
    .await;
    assert_eq!(f["data"]["current"]["user"], "Pat");
    assert!(f["data"]["current"].get("message").is_none(), "{f}");
    assert_eq!(f["data"]["current"]["sound"], "/overlays/sounds/follow");
    let f = next(&mut chatty, |v| {
        v["event"] == "stream.alerts" && !v["data"]["current"].is_null()
    })
    .await;
    assert_eq!(f["data"]["current"]["message"], "hi from Pat");

    let c = call(&mut ov, 1, "stream-events.alerts", json!({"skip": true})).await;
    assert_eq!(c["error"]["code"], 403, "{c}");
    let (code, _) = http(
        s.addr,
        "POST",
        "/stream-events/alerts",
        Some(json!({"skip": true})),
        OVERLAY,
    )
    .await;
    assert_eq!(code, 403);

    // The sound: with a token, from the file the config names; none for a kind without one.
    let (code, _) = http(s.addr, "GET", "/overlays/sounds/follow", None, OVERLAY).await;
    assert_eq!(code, 200);
    let (code, _) = http(s.addr, "GET", "/overlays/sounds/gift", None, OVERLAY).await;
    assert_eq!(code, 404);
    let (code, _) = http(s.addr, "GET", "/overlays/sounds/follow", None, "wrong").await;
    assert_eq!(code, 401);
    let (code, _) = http(s.addr, "GET", "/overlays/alerts?text=on", None, OVERLAY).await;
    assert_eq!(code, 200);
}

#[tokio::test]
async fn a_quiet_event_is_on_the_hit_list_but_never_alerted() {
    // A Patreon pledge that came in off air is recorded on go-live without an alert (#434).
    let s = serve("quiet").await;
    go_live(&s, true, true).await;
    post(&s, "/stream-events/alerts", json!({"pause": true})).await;
    let pledge = || -> castwright_core::stream_events::StreamEvent {
        serde_json::from_value(json!({
            "id": 0, "platform_id": "patreon:create:m1", "at": "2026-12-11T03:00:00Z",
            "platform": "external", "kind": "follow",
            "user": {"display": "Overnight", "anonymous": false},
        }))
        .unwrap()
    };
    let r = s.api.record_stream_event_quietly(pledge()).unwrap();
    assert_eq!(r["event"]["user"]["display"], "Overnight");
    let (_, st) = http(s.addr, "GET", "/stream-events/alerts", None, TOKEN).await;
    assert_eq!(st["queued"], 0, "a quiet event queues no alert: {st}");
    // A redelivery is still a duplicate, quiet or not.
    assert_eq!(
        s.api.record_stream_event_quietly(pledge()).unwrap()["duplicate"],
        true
    );
    post(&s, "/stream-events", follow("Live")).await;
    let (_, st) = http(s.addr, "GET", "/stream-events/alerts", None, TOKEN).await;
    assert_eq!(st["queued"], 1, "a live one still does: {st}");
    let (_, list) = http(s.addr, "GET", "/stream-events", None, TOKEN).await;
    let names: Vec<&str> = list["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["user"]["display"].as_str())
        .collect();
    assert_eq!(names, ["Overnight", "Live"]);
}
