// SPDX-License-Identifier: AGPL-3.0-or-later
//! Goals over the API (#224): a weighted goal across both platforms, a reset, a stream that
//! carries into the next, and what the overlay token may and may not do.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{Controls, Live};
use castwright_core::goals::{Goals, Rates};
use castwright_core::stream_events::{Platform, Removal, Store, StreamEvent, User};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "full-t0k";
const OVERLAY: &str = "overlay-t0k";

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
        let d = std::env::temp_dir().join(format!("cw-api-goals-{name}-{}", std::process::id()));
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
    api: castwright_api::Api,
    _dir: TempDir,
}

async fn serve(name: &str) -> Server {
    let dir = TempDir::new(name);
    let store = Store::open(dir.0.join("events")).unwrap();
    let (goals, _) = Goals::open(
        dir.0.join("goals.json"),
        Rates::new([("EUR".to_string(), 1.10)]),
    );
    let api = castwright_api::Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            live: Some(Arc::new(FakeLive(Mutex::new(None)))),
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            stream_events: Some(Arc::new(Mutex::new(store))),
            goals: Some(Arc::new(Mutex::new(goals))),
            ..Controls::default()
        },
    );
    let app = api.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server {
        addr,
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

/// An event from one of the engine's own platform clients.
fn record(s: &Server, platform: &str, kind: &str, who: &str, pid: &str, amount: Value) {
    let e: StreamEvent = serde_json::from_value(json!({
        "platform_id": pid,
        "at": "2026-12-06T20:00:00Z",
        "platform": platform,
        "kind": kind,
        "user": {"id": who, "display": who},
        "amount": amount,
    }))
    .unwrap();
    s.api.record_stream_event(e).unwrap();
}

fn goal<'a>(v: &'a Value, id: &str) -> &'a Value {
    v["goals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == id)
        .unwrap_or_else(|| panic!("no goal {id} in {v}"))
}

async fn progress(s: &Server, id: &str) -> u64 {
    let (code, v) = http(s.addr, "GET", "/goals", None, TOKEN).await;
    assert_eq!(code, 200, "{v}");
    goal(&v, id)["progress"].as_u64().unwrap()
}

#[tokio::test]
async fn a_weighted_goal_counts_both_platforms_and_resets() {
    let s = serve("weighted").await;
    let (mut ws, hello) = connect(s.addr, &format!("token={TOKEN}")).await;
    assert_eq!(hello["data"]["goals"]["goals"], json!([]), "{hello}");
    let presets = &hello["data"]["goals"]["presets"];
    assert_eq!(presets[0]["id"], "subs", "{presets}");
    assert_eq!(hello["data"]["goals"]["rates"]["EUR"], 1.1);

    let (code, v) = http(
        s.addr,
        "POST",
        "/goals",
        Some(json!({"preset": "subs", "target": 50, "label": "Sub goal"})),
        TOKEN,
    )
    .await;
    assert_eq!(code, 200, "{v}");
    let subs = v["goal"]["id"].as_str().unwrap().to_owned();
    assert_eq!(v["goal"]["unit"], "points");
    assert_eq!(v["goal"]["window"], "stream");
    let changed = next(&mut ws, |v| v["event"] == "goals").await;
    assert_eq!(goal(&changed["data"], &subs)["label"], "Sub goal");

    let support = call(
        &mut ws,
        1,
        "goals.set",
        json!({"id": "tips", "preset": "support", "target": 10000}),
    )
    .await;
    assert_eq!(support["result"]["goal"]["unit"], "usd_cents", "{support}");

    go_live(&s, true, true).await;
    record(
        &s,
        "twitch",
        "sub",
        "a",
        "t1",
        json!({"count": 1, "tier": "Tier 1"}),
    );
    record(
        &s,
        "twitch",
        "gift",
        "b",
        "t2",
        json!({"count": 5, "tier": "Tier 3"}),
    );
    record(&s, "twitch", "cheer", "c", "t3", json!({"bits": 300}));
    record(
        &s,
        "youtube",
        "member",
        "d",
        "y1",
        json!({"count": 1, "tier": "Gold"}),
    );
    record(&s, "youtube", "member_gift", "e", "y2", json!({"count": 2}));
    record(
        &s,
        "youtube",
        "super_chat",
        "f",
        "y3",
        json!({"micros": 5_000_000, "currency": "USD"}),
    );
    record(
        &s,
        "youtube",
        "super_sticker",
        "g",
        "y4",
        json!({"micros": 2_000_000, "currency": "EUR"}),
    );
    record(
        &s,
        "youtube",
        "super_chat",
        "h",
        "y5",
        json!({"micros": 500_000_000, "currency": "JPY"}),
    );
    // A recipient of that gift: already counted in it.
    let r: StreamEvent = serde_json::from_value(json!({
        "platform_id": "t2r",
        "at": "2026-12-06T20:00:01Z",
        "platform": "twitch",
        "kind": "sub",
        "user": {"id": "z", "display": "z"},
        "amount": {"count": 1, "tier": "Tier 3"},
        "gifted": true,
    }))
    .unwrap();
    s.api.record_stream_event(r).unwrap();
    // A redelivery counts once.
    record(
        &s,
        "twitch",
        "gift",
        "b",
        "t2",
        json!({"count": 5, "tier": "Tier 3"}),
    );

    // Twitch: 1 + 5 gifted Tier 3 at 6 points; YouTube: a member and two gifted.
    assert_eq!(progress(&s, &subs).await, 1 + 30 + 1 + 2);
    // 300 bits, $5, €2 at 1.10; the yen has no rate and says so.
    assert_eq!(progress(&s, "tips").await, 300 + 500 + 220);
    let (_, v) = http(s.addr, "GET", "/goals", None, TOKEN).await;
    assert_eq!(goal(&v, "tips")["unpriced"], json!(["JPY"]));
    // The goals event follows the totals.
    let pushed = next(&mut ws, |v| {
        v["event"] == "goals" && goal(&v["data"], "tips")["progress"] == 1020
    })
    .await;
    assert_eq!(goal(&pushed["data"], &subs)["progress"], 34);

    // A removal takes the user off the overlays, not off the bar.
    s.api
        .remove_stream_events(&Removal {
            platform: Platform::Twitch,
            user: User {
                id: Some("b".into()),
                display: "b".into(),
                ..User::default()
            },
            message_id: None,
            event_id: None,
        })
        .unwrap();
    assert_eq!(progress(&s, &subs).await, 34);

    // A test event is shown, not kept.
    let t = call(
        &mut ws,
        2,
        "stream-events.test",
        json!({"kind": "gift", "platform": "twitch", "amount": {"count": 3, "tier": "Tier 2"}}),
    )
    .await;
    let test_id = t["result"]["event"]["id"].clone();
    let shown = next(&mut ws, |v| v["event"] == "goals.test").await;
    assert_eq!(shown["data"]["event"], test_id);
    assert_eq!(shown["data"]["add"], json!({ subs.clone(): 6 }));
    assert_eq!(progress(&s, &subs).await, 34);

    // Reset: back to zero, counting from now.
    let r = call(&mut ws, 3, "goals.reset", json!({"id": subs})).await;
    assert_eq!(r["result"]["reset"], true, "{r}");
    assert_eq!(progress(&s, &subs).await, 0);
    assert_eq!(progress(&s, "tips").await, 1020, "only that goal");
    record(&s, "youtube", "member", "i", "y6", json!({"count": 1}));
    assert_eq!(progress(&s, &subs).await, 1);

    let (code, _) = http(s.addr, "POST", "/goals/nope/reset", None, TOKEN).await;
    assert_eq!(code, 404);
    let (code, v) = http(
        s.addr,
        "POST",
        "/goals",
        Some(json!({"preset": "custom", "target": 5})),
        TOKEN,
    )
    .await;
    assert_eq!(code, 400, "{v}");
    let (code, _) = http(s.addr, "DELETE", "/goals/tips", None, TOKEN).await;
    assert_eq!(code, 200);
    let (_, v) = http(s.addr, "GET", "/goals", None, TOKEN).await;
    assert_eq!(v["goals"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn until_reset_carries_across_streams_and_stream_goals_start_again() {
    let s = serve("windows").await;
    for body in [
        json!({"id": "night", "preset": "followers", "target": 10}),
        json!({"id": "month", "preset": "followers", "target": 100, "window": "until_reset"}),
    ] {
        let (code, v) = http(s.addr, "POST", "/goals", Some(body), TOKEN).await;
        assert_eq!(code, 200, "{v}");
    }
    go_live(&s, true, true).await;
    for i in 0..3 {
        record(
            &s,
            "twitch",
            "follow",
            &format!("f{i}"),
            &format!("a{i}"),
            Value::Null,
        );
    }
    go_live(&s, false, true).await;
    assert_eq!(progress(&s, "night").await, 0);
    assert_eq!(progress(&s, "month").await, 3);

    go_live(&s, true, true).await;
    for i in 0..2 {
        record(
            &s,
            "twitch",
            "follow",
            &format!("g{i}"),
            &format!("b{i}"),
            Value::Null,
        );
    }
    assert_eq!(progress(&s, "night").await, 2);
    assert_eq!(progress(&s, "month").await, 5);
}

#[tokio::test]
async fn the_overlay_token_reads_goals_but_cannot_change_them() {
    let s = serve("overlay").await;
    let (code, v) = http(
        s.addr,
        "POST",
        "/goals",
        Some(json!({"id": "g", "preset": "gifts", "target": 20})),
        TOKEN,
    )
    .await;
    assert_eq!(code, 200, "{v}");

    let (code, v) = http(s.addr, "GET", "/goals", None, OVERLAY).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(goal(&v, "g")["target"], 20);
    for (method, path) in [
        ("POST", "/goals"),
        ("POST", "/goals/g/reset"),
        ("DELETE", "/goals/g"),
    ] {
        let (code, _) = http(
            s.addr,
            method,
            path,
            Some(json!({"preset": "gifts", "target": 1})),
            OVERLAY,
        )
        .await;
        assert_eq!(code, 403, "{method} {path}");
    }

    let (mut ws, hello) = connect(s.addr, &format!("token={OVERLAY}")).await;
    assert_eq!(goal(&hello["data"]["goals"], "g")["progress"], 0, "{hello}");
    let got = call(&mut ws, 1, "goals.get", json!({})).await;
    assert_eq!(goal(&got["result"], "g")["target"], 20, "{got}");
    for (i, method) in ["goals.set", "goals.reset", "goals.delete"]
        .iter()
        .enumerate()
    {
        let r = call(&mut ws, 10 + i as u64, method, json!({"id": "g"})).await;
        assert_eq!(r["error"]["code"], 403, "{method}: {r}");
    }

    // Overlays hear goals change.
    go_live(&s, true, true).await;
    record(&s, "youtube", "member_gift", "m", "y1", json!({"count": 4}));
    let pushed = next(&mut ws, |v| {
        v["event"] == "goals" && goal(&v["data"], "g")["progress"] == 4
    })
    .await;
    assert_eq!(goal(&pushed["data"], "g")["unit"], "gifts");
}

#[tokio::test]
async fn twitch_goals_are_shown_read_only_beside_castwrights() {
    use castwright_core::goals::{PlatformGoal, PlatformGoalUpdate};
    let s = serve("twitch").await;
    let (code, v) = http(
        s.addr,
        "POST",
        "/goals",
        Some(json!({"id": "mine", "preset": "followers", "target": 10})),
        TOKEN,
    )
    .await;
    assert_eq!(code, 200, "{v}");
    let (mut ws, _) = connect(s.addr, &format!("token={OVERLAY}")).await;
    let twitch = |progress| PlatformGoal {
        id: "twitch-abc".into(),
        source: Platform::Twitch,
        kind: "new_bit".into(),
        label: "Bits for a new mic".into(),
        unit: "bits".into(),
        progress,
        target: 1000,
    };
    s.api
        .platform_goals(PlatformGoalUpdate::Seed(Platform::Twitch, vec![twitch(5)]));
    let pushed = next(&mut ws, |v| v["event"] == "goals").await;
    assert_eq!(
        goal(&pushed["data"], "twitch-abc"),
        &json!({"id": "twitch-abc", "source": "twitch", "type": "new_bit",
                "label": "Bits for a new mic", "unit": "bits", "progress": 5, "target": 1000})
    );
    s.api.platform_goals(PlatformGoalUpdate::Set(twitch(250)));
    next(&mut ws, |v| {
        v["event"] == "goals" && goal(&v["data"], "twitch-abc")["progress"] == 250
    })
    .await;

    // Read-only: no set, reset or delete, over HTTP or the socket, even with the full token.
    let (code, v) = http(
        s.addr,
        "POST",
        "/goals",
        Some(json!({"id": "twitch-abc", "preset": "followers", "target": 1})),
        TOKEN,
    )
    .await;
    assert_eq!(code, 400, "{v}");
    assert!(v.to_string().contains("set it on Twitch"), "{v}");
    let (code, _) = http(
        s.addr,
        "POST",
        "/goals",
        Some(json!({"id": "twitch-new", "preset": "followers", "target": 1})),
        TOKEN,
    )
    .await;
    assert_eq!(code, 400, "a Castwright goal can't take a Twitch id");
    let (code, _) = http(s.addr, "POST", "/goals/twitch-abc/reset", None, TOKEN).await;
    assert_eq!(code, 400);
    let (code, _) = http(s.addr, "DELETE", "/goals/twitch-abc", None, TOKEN).await;
    assert_eq!(code, 400);
    let (mut full, _) = connect(s.addr, &format!("token={TOKEN}")).await;
    for (i, method) in ["goals.reset", "goals.delete"].iter().enumerate() {
        let r = call(&mut full, 1 + i as u64, method, json!({"id": "twitch-abc"})).await;
        assert_eq!(r["error"]["code"], 400, "{method}: {r}");
    }
    let (_, v) = http(s.addr, "GET", "/goals", None, TOKEN).await;
    assert_eq!(goal(&v, "twitch-abc")["progress"], 250, "untouched");
    assert_eq!(
        goal(&v, "mine")["target"],
        10,
        "Castwright's own goal is unchanged"
    );
    assert_eq!(v["goals"].as_array().unwrap().len(), 2);

    // The goal bar takes a Twitch goal's id; goal.end drops it.
    let (code, _) = http(
        s.addr,
        "GET",
        &format!("/overlays/goal?token={OVERLAY}&id=twitch-1woowvbkiNv8BRxEWSqmQz6Zk92"),
        None,
        OVERLAY,
    )
    .await;
    assert_eq!(code, 200);
    s.api
        .platform_goals(PlatformGoalUpdate::End("twitch-abc".into()));
    let pushed = next(&mut ws, |v| v["event"] == "goals").await;
    let ids: Vec<_> = pushed["data"]["goals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["id"].clone())
        .collect();
    assert_eq!(ids, [json!("mine")]);
}
