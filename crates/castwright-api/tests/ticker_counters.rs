// SPDX-License-Identifier: AGPL-3.0-or-later
//! What the ticker and the counter strip (#225) read, over a real listener with the overlay
//! token: the newest event per slot from `stream-events.get` {kinds, limit}, test events and
//! removals as they happen, and `viewers.*` through `data.watch` once it may go on air.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{Controls, Live};
use castwright_core::data::{DataStore, Whitelist};
use castwright_core::stream_events::{Kind, Platform, Removal, Store, StreamEvent, User, keys};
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

async fn serve(name: &str, on_air: Option<&[&str]>) -> Server {
    let dir = std::env::temp_dir().join(format!("cw-api-tc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let data = Arc::new(match on_air {
        Some(keys) => DataStore::new(Whitelist::new(keys.iter().copied())),
        None => DataStore::default(),
    });
    let api = castwright_api::Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            live: Some(Arc::new(FakeLive(Mutex::new(None)))),
            data: Some(data.clone()),
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            stream_events: Some(Arc::new(Mutex::new(Store::open(&dir).unwrap()))),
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
        _dir: TempDir(dir),
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: std::net::SocketAddr, token: &str) -> Socket {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token={token}"))
        .await
        .unwrap();
    next(&mut ws, |v| v["event"] == "hello").await;
    ws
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

fn event(platform: Platform, kind: Kind, who: &str, amount: Value) -> StreamEvent {
    StreamEvent {
        id: 0,
        platform_id: Some(format!("{who}-{kind:?}")),
        at: "2026-12-07T20:00:00Z".into(),
        platform,
        kind,
        user: User {
            id: Some(who.into()),
            display: who.into(),
            ..User::default()
        },
        amount: serde_json::from_value(amount).ok(),
        usd_cents: None,
        message: Some("hi chat".into()),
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
    }
}

/// The ticker's question for one slot: the newest event of these kinds.
async fn latest(ws: &mut Socket, id: u64, kinds: &[&str]) -> Value {
    let r = call(
        ws,
        id,
        "stream-events.get",
        json!({"kinds": kinds, "limit": 1}),
    )
    .await;
    assert!(r["error"].is_null(), "the overlay token may ask: {r}");
    let evs = r["result"]["events"].as_array().unwrap();
    assert!(evs.len() <= 1, "{r}");
    evs.first().cloned().unwrap_or(Value::Null)
}

#[tokio::test]
async fn the_ticker_gets_the_newest_event_of_each_slot_across_platforms() {
    let s = serve("slots", None).await;
    let (code, _) = live(&s).await;
    assert_eq!(code, 200);
    for e in [
        event(Platform::Twitch, Kind::Cheer, "Ash", json!({"bits": 100})),
        event(Platform::Youtube, Kind::Follow, "Bea", Value::Null),
        event(
            Platform::Youtube,
            Kind::SuperChat,
            "Cal",
            json!({"micros": 5_000_000, "currency": "USD"}),
        ),
        event(Platform::Twitch, Kind::Cheer, "Dee", json!({"bits": 500})),
        event(Platform::Twitch, Kind::Raid, "Eve", json!({"viewers": 42})),
        event(
            Platform::Youtube,
            Kind::MemberGift,
            "Fox",
            json!({"count": 5}),
        ),
    ] {
        s.api.record_stream_event(e).unwrap();
    }
    let mut ws = connect(s.addr, OVERLAY).await;

    let cheer = latest(&mut ws, 1, &["cheer"]).await;
    assert_eq!(cheer["user"]["display"], "Dee", "the newest, not the first");
    assert_eq!(cheer["platform"], "twitch");
    assert_eq!(cheer["amount"]["bits"], 500);
    assert!(cheer.get("message").is_none(), "no viewer text: {cheer}");

    let chat = latest(&mut ws, 2, &["super_chat", "super_sticker"]).await;
    assert_eq!(chat["platform"], "youtube");
    assert_eq!(
        chat["amount"],
        json!({"micros": 5_000_000, "currency": "USD"})
    );
    let raid = latest(&mut ws, 3, &["raid"]).await;
    assert_eq!(raid["amount"]["viewers"], 42);
    let gift = latest(&mut ws, 4, &["gift", "member_gift"]).await;
    assert_eq!(gift["user"]["display"], "Fox");
    assert_eq!(gift["amount"]["count"], 5);
    assert_eq!(
        latest(&mut ws, 5, &["follow"]).await["user"]["display"],
        "Bea"
    );
    assert!(latest(&mut ws, 6, &["donation", "charity"]).await.is_null());
}

#[tokio::test]
async fn test_events_reach_the_ticker_and_a_removal_sends_it_back_a_step() {
    let s = serve("test-removal", None).await;
    let (code, _) = live(&s).await;
    assert_eq!(code, 200);
    s.api
        .record_stream_event(event(Platform::Twitch, Kind::Follow, "Kit", Value::Null))
        .unwrap();
    s.api
        .record_stream_event(event(Platform::Twitch, Kind::Follow, "Troll", Value::Null))
        .unwrap();
    let mut overlay = connect(s.addr, OVERLAY).await;
    let mut desk = connect(s.addr, TOKEN).await;

    // The desk's Test button: the overlay hears it as it happens, flagged.
    let r = call(
        &mut desk,
        1,
        "stream-events.test",
        json!({"kind": "raid", "platform": "youtube", "user": "Tester"}),
    )
    .await;
    assert!(r["error"].is_null(), "{r}");
    let ev = next(&mut overlay, |v| v["event"] == "stream.event").await;
    assert_eq!(ev["data"]["test"], true);
    assert_eq!(ev["data"]["kind"], "raid");
    assert_eq!(ev["data"]["platform"], "youtube");
    assert_eq!(ev["data"]["user"]["display"], "Tester");
    assert!(ev["data"]["amount"]["viewers"].is_u64(), "{ev}");
    // Live, a test event is kept in the session too, so a reload still shows it.
    assert_eq!(latest(&mut overlay, 2, &["raid"]).await["test"], true);

    let troll = latest(&mut overlay, 3, &["follow"]).await;
    assert_eq!(troll["user"]["display"], "Troll");
    s.api
        .remove_stream_events(&Removal {
            platform: Platform::Twitch,
            user: User {
                id: Some("Troll".into()),
                display: "Troll".into(),
                ..User::default()
            },
            message_id: None,
            event_id: None,
        })
        .unwrap();
    let gone = next(&mut overlay, |v| v["event"] == "stream.removed").await;
    assert_eq!(gone["data"]["hidden"], json!([troll["id"]]));
    assert_eq!(
        latest(&mut overlay, 4, &["follow"]).await["user"]["display"],
        "Kit",
        "the slot falls back to the one before"
    );
}

#[tokio::test]
async fn off_air_a_test_event_is_heard_but_not_kept() {
    let s = serve("off-air", None).await;
    let mut overlay = connect(s.addr, OVERLAY).await;
    let mut desk = connect(s.addr, TOKEN).await;
    let r = call(&mut desk, 1, "stream-events.test", json!({"kind": "cheer"})).await;
    assert!(r["error"].is_null(), "{r}");
    let ev = next(&mut overlay, |v| v["event"] == "stream.event").await;
    assert_eq!(ev["data"]["amount"]["bits"], 100);
    assert!(latest(&mut overlay, 2, &["cheer"]).await.is_null());
}

#[tokio::test]
async fn the_counter_strip_reads_viewers_once_they_may_go_on_air() {
    let s = serve("viewers", Some(&["viewers.*"])).await;
    s.data
        .set(keys::VIEWERS_TWITCH, 12.into(), "twitch")
        .unwrap();
    s.data
        .set(keys::VIEWERS_YOUTUBE, Value::Null, "youtube")
        .unwrap();
    s.data
        .set(keys::VIEWERS_TOTAL, 12.into(), "engine")
        .unwrap();
    s.data.set("psu.watts", 41.into(), "benchhud").unwrap();

    let mut ws = connect(s.addr, OVERLAY).await;
    let r = call(&mut ws, 1, "data.watch", json!({"keys": ["viewers.*"]})).await;
    let values = r["result"]["values"].as_object().expect("values");
    assert_eq!(values["viewers.twitch"]["value"], 12);
    assert!(
        values["viewers.youtube"]["value"].is_null(),
        "not live: null"
    );
    assert_eq!(values["viewers.total"]["value"], 12);
    assert!(!values.contains_key("psu.watts"), "only what it watches");

    s.data
        .set(keys::VIEWERS_YOUTUBE, 30.into(), "youtube")
        .unwrap();
    s.data
        .set(keys::VIEWERS_TOTAL, 42.into(), "engine")
        .unwrap();
    s.data.set("psu.watts", 42.into(), "benchhud").unwrap();
    let frames = drain(&mut ws, Duration::from_millis(400)).await;
    let changed: Vec<(&Value, &Value)> = frames
        .iter()
        .filter(|v| v["event"] == "data.changed")
        .map(|v| (&v["data"]["key"], &v["data"]["value"]))
        .collect();
    assert_eq!(
        changed,
        [
            (&json!("viewers.youtube"), &json!(30)),
            (&json!("viewers.total"), &json!(42)),
        ]
    );
}

#[tokio::test]
async fn by_default_the_counter_strip_sees_no_viewers() {
    let s = serve("viewers-off", None).await;
    s.data
        .set(keys::VIEWERS_TWITCH, 12.into(), "twitch")
        .unwrap();
    let mut ws = connect(s.addr, OVERLAY).await;
    let r = call(&mut ws, 1, "data.watch", json!({"keys": ["viewers.*"]})).await;
    assert_eq!(
        r["result"]["values"],
        json!({}),
        "viewers.* is off air: {r}"
    );
    s.data
        .set(keys::VIEWERS_TWITCH, 13.into(), "twitch")
        .unwrap();
    let frames = drain(&mut ws, Duration::from_millis(300)).await;
    assert!(frames.iter().all(|v| v["event"] != "data.changed"));
}

async fn live(s: &Server) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = json!({"live": true, "end_broadcast": true}).to_string();
    let req = format!(
        "POST /live HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut sock = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    sock.read_to_string(&mut out).await.unwrap();
    (out[9..12].parse().unwrap(), out)
}
