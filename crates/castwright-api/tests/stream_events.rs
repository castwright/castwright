// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stream events over the API (#215): the methods and routes, ingest checks, the overlay
//! token's refusals and the count keys, against a real listener.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{Controls, Live};
use castwright_core::data::DataStore;
use castwright_core::stream_events::{Platform, Removal, Store, StreamEvent, User, keys};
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
        let d = std::env::temp_dir().join(format!("cw-api-se-{name}-{}", std::process::id()));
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

/// Every frame that arrives within `wait`.
async fn drain(ws: &mut Socket, wait: Duration) -> Vec<Value> {
    let mut out = Vec::new();
    let _ = tokio::time::timeout(wait, async {
        while let Some(Ok(Message::Text(t))) = ws.next().await {
            out.push(serde_json::from_str(&t).unwrap());
        }
    })
    .await;
    out
}

async fn call(ws: &mut Socket, id: u64, method: &str, params: Value) -> Value {
    ws.send(Message::text(
        json!({"id": id, "method": method, "params": params}).to_string(),
    ))
    .await
    .unwrap();
    next(ws, |v| v["id"] == id).await
}

fn gift(n: u32, who: &str) -> Value {
    json!({
        "platform_id": format!("g-{who}-{n}"),
        "kind": "gift",
        "user": {"id": who, "display": who},
        "amount": {"count": n},
        "message": "thanks for the stream",
    })
}

#[tokio::test]
async fn events_are_ingested_counted_acked_and_announced() {
    let s = serve("flow").await;
    let (mut ws, hello) = connect(s.addr, &format!("token={TOKEN}")).await;
    assert!(
        hello["data"]["stream_events"]["session"].is_null(),
        "{hello}"
    );

    // Off air only test events are taken.
    let (code, body) = http(
        s.addr,
        "POST",
        "/stream-events",
        Some(gift(1, "Max")),
        TOKEN,
    )
    .await;
    assert_eq!(code, 409, "{body}");

    go_live(&s, true, true).await;
    let opened = next(&mut ws, |v| v["event"] == "stream.totals").await;
    assert!(opened["data"]["session"].is_u64(), "{opened}");

    // A producer can't speak for Twitch, and a missing `at` is now.
    let mut claimed = gift(5, "Max");
    claimed["platform"] = "twitch".into();
    let (code, body) = http(
        s.addr,
        "POST",
        "/stream-events",
        Some(claimed.clone()),
        TOKEN,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let e = &body["event"];
    assert_eq!(e["platform"], "external");
    assert!(e["at"].as_str().unwrap().ends_with('Z'));
    assert!(e["id"].as_u64().unwrap() > 0);
    let announced = next(&mut ws, |v| v["event"] == "stream.event").await;
    assert_eq!(announced["data"]["id"], e["id"]);
    assert_eq!(announced["data"]["message"], "thanks for the stream");

    // The same platform id again is a redelivery.
    let (code, body) = http(s.addr, "POST", "/stream-events", Some(claimed), TOKEN).await;
    assert_eq!((code, &body), (200, &json!({"duplicate": true})));

    let totals = next(&mut ws, |v| {
        v["event"] == "stream.totals" && v["data"]["totals"]["gifts"] == 5
    })
    .await;
    assert_eq!(totals["data"]["leaderboard"][0]["display"], "Max");

    // A test event shows but isn't counted.
    let r = call(&mut ws, 1, "stream-events.test", json!({"kind": "cheer"})).await;
    assert_eq!(r["result"]["event"]["test"], true);
    assert_eq!(r["result"]["event"]["amount"]["bits"], 100);

    let id = e["id"].as_u64().unwrap();
    let r = call(&mut ws, 2, "stream-events.ack", json!({"id": id})).await;
    assert_eq!(r["result"], json!({"id": id, "ack": true}));
    let acked = next(&mut ws, |v| v["event"] == "stream.ack").await;
    assert_eq!(acked["data"]["id"], id);
    let r = call(&mut ws, 3, "stream-events.ack", json!({"id": 9999})).await;
    assert_eq!(r["error"]["code"], 404);

    let r = call(&mut ws, 4, "stream-events.get", json!({})).await;
    let events = r["result"]["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["ack"], true);
    assert_eq!(r["result"]["totals"]["gifts"], 5);
    assert_eq!(
        r["result"]["totals"]["bits"], 0,
        "test events aren't counted"
    );
    let r = call(
        &mut ws,
        5,
        "stream-events.get",
        json!({"since": id, "kinds": ["cheer"]}),
    )
    .await;
    assert_eq!(r["result"]["events"].as_array().unwrap().len(), 1);

    // Over HTTP too.
    let (code, body) = http(
        s.addr,
        "GET",
        "/stream-events?kinds=gift&limit=1",
        None,
        TOKEN,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(body["events"].as_array().unwrap().len(), 1);
    let (code, body) = http(s.addr, "GET", "/stream-events?kinds=nope", None, TOKEN).await;
    assert_eq!(code, 400, "{body}");
    let (code, body) = http(s.addr, "GET", "/stream-events/totals", None, TOKEN).await;
    assert_eq!(code, 200);
    assert_eq!(body["totals"]["gifts"], 5);

    // A new connection's hello has the totals and the events.
    let (_ws2, hello) = connect(s.addr, &format!("token={TOKEN}")).await;
    assert_eq!(hello["data"]["stream_events"]["totals"]["gifts"], 5);
    assert_eq!(
        hello["data"]["stream_events"]["events"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn ingest_refuses_events_that_dont_fit_the_model() {
    let s = serve("ingest").await;
    go_live(&s, true, true).await;
    for (body, says) in [
        (json!({"kind": "follow", "amount": {"bits": 5}}), "`follow`"),
        (json!({"kind": "cheer", "at": "last tuesday"}), "RFC 3339"),
        (json!({"kind": "mystery"}), "unknown variant"),
        (
            json!({"kind": "donation", "amount": {"micros": 1, "currency": "dollars"}}),
            "currency",
        ),
        (
            json!({"kind": "follow", "user": {"display": "x".repeat(101)}}),
            "user.display",
        ),
        (json!([1, 2]), "JSON object"),
    ] {
        let (code, reply) = http(s.addr, "POST", "/stream-events", Some(body.clone()), TOKEN).await;
        assert_eq!(code, 400, "{body} → {reply}");
        let msg = reply["error"].as_str().unwrap_or_default();
        assert!(msg.contains(says), "{body}: {msg}");
    }
    // Nothing got in.
    let (_, body) = http(s.addr, "GET", "/stream-events", None, TOKEN).await;
    assert!(body["events"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn totals_are_coalesced_and_the_session_keys_follow_them() {
    let s = serve("totals").await;
    go_live(&s, true, true).await;
    let (mut ws, _) = connect(s.addr, &format!("token={TOKEN}")).await;
    // The burst goes in all at once, so it spans as few throttle windows as the runner allows.
    let started = std::time::Instant::now();
    let posts = (0..10).map(|n| {
        let mut e = gift(1, "Max");
        e["platform_id"] = format!("burst-{n}").into();
        http(s.addr, "POST", "/stream-events", Some(e), TOKEN)
    });
    for (code, body) in futures_util::future::join_all(posts).await {
        assert_eq!(code, 200, "{body}");
    }
    let is_totals = |v: &Value| v["event"] == "stream.totals";
    let mut frames = drain(&mut ws, Duration::from_millis(700)).await;
    // A slow runner: keep reading until the trailing one (all ten) is in.
    while frames
        .iter()
        .rfind(|v| is_totals(v))
        .is_none_or(|v| v["data"]["totals"]["gifts"] != 10)
    {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no totals for all ten"
        );
        frames.extend(drain(&mut ws, Duration::from_millis(250)).await);
    }
    let elapsed = started.elapsed();
    let totals: Vec<&Value> = frames.iter().filter(|v| is_totals(v)).collect();
    // At most one per 250 ms throttle window over the time this actually took: four in the
    // ~750 ms a quick runner needs, more only if the runner stretched the burst out.
    let most = (elapsed.as_millis() / 250) as usize + 1;
    assert!(
        !totals.is_empty() && totals.len() <= most,
        "{} stream.totals for 10 events in {elapsed:?} (at most {most})",
        totals.len()
    );
    assert_eq!(totals.last().unwrap()["data"]["totals"]["gifts"], 10);

    let gifts = s.data.get(keys::SESSION_GIFTS).unwrap();
    assert_eq!(gifts.value, 10);
    assert!(gifts.on_air, "session counts go on air by default");
    assert_eq!(s.data.get(keys::SESSION_BITS).unwrap().value, 0);

    // The platform clients' counts: subs on air, viewers not.
    s.data
        .set(keys::VIEWERS_TWITCH, 12.into(), "twitch")
        .unwrap();
    s.data.set(keys::SUBS_TWITCH, 340.into(), "twitch").unwrap();
    s.data
        .set(keys::FOLLOWERS_TWITCH, 900.into(), "twitch")
        .unwrap();
    assert!(!s.data.get(keys::VIEWERS_TWITCH).unwrap().on_air);
    assert!(!s.data.get(keys::FOLLOWERS_TWITCH).unwrap().on_air);
    assert!(s.data.get(keys::SUBS_TWITCH).unwrap().on_air);
}

#[tokio::test]
async fn an_end_that_keeps_the_broadcast_keeps_the_session() {
    let s = serve("end").await;
    go_live(&s, true, true).await;
    let (code, _) = http(
        s.addr,
        "POST",
        "/stream-events",
        Some(gift(3, "Max")),
        TOKEN,
    )
    .await;
    assert_eq!(code, 200);

    go_live(&s, false, false).await;
    let (_, body) = http(s.addr, "GET", "/stream-events/totals", None, TOKEN).await;
    assert_eq!(body["totals"]["gifts"], 3, "a QA stop keeps the session");

    go_live(&s, true, true).await;
    go_live(&s, false, true).await;
    let (_, body) = http(s.addr, "GET", "/stream-events/totals", None, TOKEN).await;
    assert!(body["session"].is_null(), "{body}");
    assert_eq!(body["all_time"][0]["count"], 3);
}

#[tokio::test]
async fn the_engines_own_clients_keep_their_platform() {
    let s = serve("engine").await;
    go_live(&s, true, true).await;
    let r = s
        .api
        .record_stream_event(StreamEvent {
            id: 0,
            platform_id: Some("tw-1".into()),
            at: "2026-12-06T20:00:00Z".into(),
            platform: Platform::Twitch,
            kind: castwright_core::stream_events::Kind::Follow,
            user: User {
                display: "Fen".into(),
                ..User::default()
            },
            amount: None,
            usd_cents: None,
            message: None,
            gifter_total: None,
            gifted: false,
            gift_platform_id: None,
            gift_of: None,
            reward: None,
            test: false,
            ack: false,
            hidden: false,
            message_removed: false,
            refund: false,
        })
        .unwrap();
    assert_eq!(r["event"]["platform"], "twitch");
}

#[tokio::test]
async fn a_removed_user_leaves_the_feed_and_the_boards_but_not_the_totals() {
    let s = serve("removal").await;
    go_live(&s, true, true).await;
    let (mut overlay, _) = connect(s.addr, &format!("token={OVERLAY}")).await;
    for (n, who) in [(5, "Troll"), (2, "Pat")] {
        let (code, body) = http(s.addr, "POST", "/stream-events", Some(gift(n, who)), TOKEN).await;
        assert_eq!(code, 200, "{body}");
    }

    // The engine's clients speak for a platform; ingested events are `external`.
    let troll = User {
        id: Some("Troll".into()),
        display: "Troll".into(),
        ..User::default()
    };
    let removed = s
        .api
        .remove_stream_events(&Removal {
            platform: Platform::External,
            user: troll.clone(),
            message_id: None,
            event_id: None,
        })
        .unwrap();
    assert_eq!(removed, json!({"hidden": [1], "messages": []}));

    let frame = next(&mut overlay, |v| v["event"] == "stream.removed").await;
    assert_eq!(frame["data"], json!({"hidden": [1], "messages": []}));
    assert!(!frame.to_string().contains("Troll"), "ids only: {frame}");
    let totals = next(&mut overlay, |v| {
        v["event"] == "stream.totals"
            && v["data"]["leaderboard"].as_array().map(Vec::len) == Some(1)
    })
    .await;
    assert_eq!(totals["data"]["totals"]["gifts"], 7, "{totals}");
    assert_eq!(totals["data"]["leaderboard"][0]["display"], "Pat");

    for token in [TOKEN, OVERLAY] {
        let (code, body) = http(s.addr, "GET", "/stream-events", None, token).await;
        assert_eq!(code, 200, "{body}");
        let ids: Vec<u64> = body["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, [2], "{body}");
    }
    let (_late, hello) = connect(s.addr, &format!("token={OVERLAY}")).await;
    assert_eq!(
        hello["data"]["stream_events"]["events"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{hello}"
    );

    // One deleted message: text only, and nothing at all when it matches nothing.
    let pat = User {
        id: Some("Pat".into()),
        ..User::default()
    };
    let removed = s
        .api
        .remove_stream_events(&Removal {
            platform: Platform::External,
            user: pat,
            message_id: Some("chat-1".into()),
            event_id: None,
        })
        .unwrap();
    assert_eq!(removed, json!({"hidden": [], "messages": [2]}));
    let frame = next(&mut overlay, |v| v["event"] == "stream.removed").await;
    assert_eq!(frame["data"]["messages"], json!([2]));
    let (_, body) = http(s.addr, "GET", "/stream-events", None, TOKEN).await;
    assert!(body["events"][0].get("message").is_none(), "{body}");
    assert_eq!(body["events"][0]["message_removed"], true);

    let removed = s
        .api
        .remove_stream_events(&Removal {
            platform: Platform::Twitch,
            user: troll,
            message_id: None,
            event_id: None,
        })
        .unwrap();
    assert_eq!(removed, json!({"hidden": [], "messages": []}));
    assert!(
        drain(&mut overlay, Duration::from_millis(300))
            .await
            .iter()
            .all(|v| v["event"] != "stream.removed"),
        "a removal that changes nothing says nothing"
    );
}

#[tokio::test]
async fn the_overlay_token_only_reads_stream_events_and_on_air_data() {
    let s = serve("overlay").await;
    go_live(&s, true, true).await;
    s.data.set("psu.watts", 41.into(), "benchhud").unwrap();
    s.data
        .set(keys::VIEWERS_TWITCH, 12.into(), "twitch")
        .unwrap();

    // HTTP: reads yes, anything else no.
    for (method, path, body) in [
        ("POST", "/stream-events", Some(gift(1, "Max"))),
        (
            "POST",
            "/data",
            Some(json!({"key": "psu.watts", "value": 1})),
        ),
        ("POST", "/live", Some(json!({"live": false}))),
        ("GET", "/live", None),
        ("GET", "/status", None),
        ("POST", "/program", Some(json!({"scene": "x"}))),
    ] {
        let (code, reply) = http(s.addr, method, path, body, OVERLAY).await;
        assert_eq!(code, 403, "{method} {path}: {reply}");
    }
    let (code, _) = http(s.addr, "GET", "/stream-events", None, "wrong").await;
    assert_eq!(code, 401);
    let (code, _) = http(s.addr, "GET", "/stream-events/totals", None, OVERLAY).await;
    assert_eq!(code, 200);

    let (code, body) = http(s.addr, "GET", "/data", None, OVERLAY).await;
    assert_eq!(code, 200);
    let keys_seen: Vec<&String> = body["values"].as_object().unwrap().keys().collect();
    assert!(keys_seen.contains(&&"psu.watts".to_string()), "{body}");
    assert!(
        !keys_seen.contains(&&keys::VIEWERS_TWITCH.to_string()),
        "off-air keys stay hidden: {body}"
    );
    let (code, _) = http(s.addr, "GET", "/data/viewers.twitch", None, OVERLAY).await;
    assert_eq!(code, 404);
    let (code, _) = http(s.addr, "GET", "/data/viewers.twitch", None, TOKEN).await;
    assert_eq!(code, 200);

    // WebSocket: a read-only hello, read-only methods, stream events without messages.
    let (mut ws, hello) = connect(s.addr, &format!("token={OVERLAY}")).await;
    let data = hello["data"].as_object().unwrap();
    assert!(data.contains_key("stream_events"));
    assert!(!data.contains_key("program") && !data.contains_key("status"));
    for (i, (method, params)) in [
        ("live.set", json!({"live": false})),
        ("program.switch", json!({"scene": "x"})),
        ("data.set", json!({"key": "psu.watts", "value": 1})),
        ("stream-events.ack", json!({"id": 1})),
        ("stream-events.test", json!({"kind": "cheer"})),
    ]
    .into_iter()
    .enumerate()
    {
        let r = call(&mut ws, i as u64 + 1, method, params).await;
        assert_eq!(r["error"]["code"], 403, "{method}: {r}");
    }
    let r = call(&mut ws, 10, "data.watch", json!({"keys": ["*"]})).await;
    assert!(r["result"]["values"]["viewers.twitch"].is_null(), "{r}");
    assert_eq!(r["result"]["values"]["psu.watts"]["value"], 41);

    let (mut with_messages, _) = connect(s.addr, &format!("token={OVERLAY}&messages=1")).await;
    s.data
        .set(keys::VIEWERS_TWITCH, 13.into(), "twitch")
        .unwrap();
    s.data.set("psu.watts", 42.into(), "benchhud").unwrap();
    let (code, _) = http(
        s.addr,
        "POST",
        "/stream-events",
        Some(gift(2, "Max")),
        TOKEN,
    )
    .await;
    assert_eq!(code, 200);

    let frames = drain(&mut ws, Duration::from_millis(500)).await;
    let ev = frames
        .iter()
        .find(|v| v["event"] == "stream.event")
        .expect("the overlay hears stream events");
    assert!(ev["data"].get("message").is_none(), "{ev}");
    assert!(frames.iter().any(|v| v["event"] == "stream.totals"));
    let changed: Vec<&Value> = frames
        .iter()
        .filter(|v| v["event"] == "data.changed")
        .map(|v| &v["data"]["key"])
        .collect();
    assert!(changed.contains(&&json!("psu.watts")), "{changed:?}");
    assert!(!changed.contains(&&json!("viewers.twitch")), "{changed:?}");
    assert!(
        frames
            .iter()
            .all(|v| v["event"] != "status" && v["event"] != "live"),
        "an overlay hears nothing else"
    );

    let ev = next(&mut with_messages, |v| v["event"] == "stream.event").await;
    assert_eq!(ev["data"]["message"], "thanks for the stream");
}

#[tokio::test]
async fn recipients_that_come_before_their_gift_are_linked_when_it_arrives() {
    let s = serve("linked").await;
    go_live(&s, true, true).await;
    let (mut overlay, _) = connect(s.addr, &format!("token={OVERLAY}")).await;
    let post = |body: Value| async move {
        let (code, body) = http(s.addr, "POST", "/stream-events", Some(body), TOKEN).await;
        assert_eq!(code, 200, "{body}");
        body
    };
    // External producers link exactly, like YouTube: by the gift's own platform id.
    let early = post(
        json!({"platform_id": "r1", "kind": "member", "gifted": true,
                            "gift_platform_id": "g1", "user": {"display": "Early"},
                            "amount": {"count": 1}}),
    )
    .await;
    assert!(early["event"].get("gift_of").is_none());
    let mut g = gift(3, "Gifter");
    g["platform_id"] = "g1".into();
    let g = post(g).await["event"]["id"].clone();
    let frame = next(&mut overlay, |v| v["event"] == "stream.linked").await;
    assert_eq!(
        frame["data"],
        json!({"gift": g, "recipients": [early["event"]["id"]]})
    );
    let late = post(
        json!({"platform_id": "r2", "kind": "member", "gifted": true,
                           "gift_platform_id": "g1", "user": {"display": "Late"},
                           "amount": {"count": 1}}),
    )
    .await;
    assert_eq!(
        late["event"]["gift_of"], g,
        "a later one carries its link itself"
    );

    let (code, body) = http(s.addr, "GET", "/stream-events", None, TOKEN).await;
    assert_eq!(code, 200);
    let events = body["events"].as_array().unwrap();
    let linked: Vec<_> = events.iter().map(|e| e["gift_of"].clone()).collect();
    assert_eq!(linked, [g.clone(), Value::Null, g.clone()]);
    assert_eq!(body["totals"]["gifts"], 3, "recipients never count");
    assert!(body["totals"]["counts"].get("member").is_none());
}
