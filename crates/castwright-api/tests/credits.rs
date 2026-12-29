// SPDX-License-Identifier: AGPL-3.0-or-later
//! End-of-stream credits over the API (#226): grouped and de-duplicated across both
//! platforms, the same after an engine restart and after the stream ends, the roll cue, the
//! credits page in the overlay index, and what the overlay token may and may not do.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{Controls, Live};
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
        let d = std::env::temp_dir().join(format!("cw-api-credits-{name}-{}", std::process::id()));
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
}

/// An engine's API over the stream events in `dir`, as a fresh start would open them.
async fn serve(dir: &TempDir, live: bool) -> Server {
    let store = Store::open(dir.0.join("events")).unwrap();
    let since = live.then(std::time::SystemTime::now);
    let api = castwright_api::Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            live: Some(Arc::new(FakeLive(Mutex::new(since)))),
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            stream_events: Some(Arc::new(Mutex::new(store))),
            ..Controls::default()
        },
    );
    let app = api.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server { addr, api }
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

/// Each group's names, in order: {"gifts": ["Pat", …], …}.
fn names(credits: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for g in credits["groups"].as_array().unwrap() {
        let n: Vec<Value> = g["names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["display"].clone())
            .collect();
        out.insert(g["group"].as_str().unwrap().to_owned(), n.into());
    }
    out.into()
}

async fn credits(s: &Server, token: &str) -> Value {
    let (code, v) = http(s.addr, "GET", "/credits", None, token).await;
    assert_eq!(code, 200, "{v}");
    v["credits"].clone()
}

/// A stream with a little of everything, a redelivery and a moderator's removal.
fn a_stream(s: &Server) {
    record(s, "twitch", "follow", "lurker", "t0", Value::Null);
    record(s, "twitch", "gift", "pat", "t1", json!({"count": 5}));
    record(
        s,
        "youtube",
        "member_gift",
        "sam",
        "y1",
        json!({"count": 2}),
    );
    record(s, "twitch", "sub", "ana", "t2", json!({"count": 1}));
    record(s, "youtube", "member", "cy", "y2", Value::Null);
    record(s, "twitch", "cheer", "ed", "t3", json!({"bits": 100}));
    record(s, "twitch", "cheer", "ed", "t4", json!({"bits": 500}));
    record(s, "twitch", "cheer", "troll", "t5", json!({"bits": 1}));
    record(
        s,
        "youtube",
        "super_chat",
        "gus",
        "y3",
        json!({"micros": 5_000_000, "currency": "USD"}),
    );
    record(s, "twitch", "raid", "jo", "t6", json!({"viewers": 40}));
    // Twitch redelivers; the gift's recipients are someone else's support.
    record(s, "twitch", "gift", "pat", "t1", json!({"count": 5}));
    let gifted: StreamEvent = serde_json::from_value(json!({
        "platform_id": "t7", "at": "2026-12-06T20:00:00Z", "platform": "twitch",
        "kind": "sub", "user": {"id": "lucky", "display": "lucky"}, "gifted": true,
        "amount": {"count": 1},
    }))
    .unwrap();
    s.api.record_stream_event(gifted).unwrap();
    s.api
        .remove_stream_events(&Removal {
            platform: Platform::Twitch,
            user: User {
                id: Some("troll".into()),
                ..User::default()
            },
            message_id: None,
            event_id: None,
        })
        .unwrap();
}

#[tokio::test]
async fn credits_group_and_dedupe_and_survive_restarts_and_the_end() {
    let dir = TempDir::new("restart");
    let s = serve(&dir, false).await;
    assert_eq!(credits(&s, TOKEN).await, Value::Null, "no stream yet");

    go_live(&s, true, true).await;
    a_stream(&s);
    let live = credits(&s, TOKEN).await;
    assert_eq!(live["live"], true);
    let want = json!({
        "gifts": ["pat", "sam"],
        "subs": ["ana", "cy"],
        "cheers": ["ed"],
        "super_chats": ["gus"],
        "raids": ["jo"],
    });
    assert_eq!(names(&live), want, "{live}");
    // Names only.
    let text = live.to_string();
    for leak in [
        "bits", "micros", "viewers", "count", "lurker", "lucky", "troll",
    ] {
        assert!(!text.contains(leak), "{leak} in {text}");
    }
    // The totals carry them too, for pages.
    let (_, totals) = http(s.addr, "GET", "/stream-events/totals", None, TOKEN).await;
    assert_eq!(totals["credits"], live);

    // The engine restarts mid-stream: the same credits, from disk.
    drop(s);
    let s = serve(&dir, true).await;
    assert_eq!(credits(&s, TOKEN).await, live);

    // The stream ends: still there for the outro, now marked as ended.
    go_live(&s, false, true).await;
    let ended = credits(&s, TOKEN).await;
    assert_eq!(ended["live"], false);
    assert_eq!(names(&ended), want);

    // And after a restart off air.
    drop(s);
    let s = serve(&dir, false).await;
    assert_eq!(credits(&s, OVERLAY).await, ended);

    // The next stream starts with nobody.
    go_live(&s, true, true).await;
    let next = credits(&s, TOKEN).await;
    assert_eq!(next["groups"], json!([]));
    assert_ne!(next["session"], ended["session"]);
}

#[tokio::test]
async fn the_roll_cue_reaches_overlays_but_only_the_full_token_sends_it() {
    let dir = TempDir::new("cue");
    let s = serve(&dir, false).await;
    go_live(&s, true, true).await;
    record(&s, "twitch", "cheer", "ed", "t1", json!({"bits": 100}));

    let (mut overlay, hello) = connect(s.addr, &format!("token={OVERLAY}")).await;
    assert_eq!(
        names(&hello["data"]["stream_events"]["credits"]),
        json!({"cheers": ["ed"]}),
        "{hello}"
    );
    assert_eq!(hello["data"]["stream_events"].get("credits_cue"), None);
    let got = call(&mut overlay, 1, "credits.get", json!({})).await;
    assert_eq!(names(&got["result"]["credits"]), json!({"cheers": ["ed"]}));

    // Overlays can't cue the roll.
    let r = call(&mut overlay, 2, "credits.roll", json!({})).await;
    assert_eq!(r["error"]["code"], 403, "{r}");
    let (code, _) = http(s.addr, "POST", "/credits/roll", None, OVERLAY).await;
    assert_eq!(code, 403);

    // New names reach overlays with the totals.
    record(
        &s,
        "youtube",
        "super_chat",
        "gus",
        "y1",
        json!({"micros": 1, "currency": "USD"}),
    );
    next(&mut overlay, |v| {
        v["event"] == "stream.totals"
            && names(&v["data"]["credits"]) == json!({"cheers": ["ed"], "super_chats": ["gus"]})
    })
    .await;

    // The desk cues the roll over the socket and over HTTP; overlays hear both.
    let (mut desk, _) = connect(s.addr, &format!("token={TOKEN}")).await;
    let r = call(&mut desk, 1, "credits.roll", json!({})).await;
    assert_eq!(r["result"]["action"], "roll", "{r}");
    let cue = next(&mut overlay, |v| v["event"] == "credits").await;
    assert_eq!(cue["data"]["action"], "roll");
    assert!(cue["data"]["at_ms"].as_u64().unwrap() > 0);

    let (code, v) = http(
        s.addr,
        "POST",
        "/credits/roll",
        Some(json!({"action": "stop"})),
        TOKEN,
    )
    .await;
    assert_eq!(code, 200, "{v}");
    let cue = next(&mut overlay, |v| v["event"] == "credits").await;
    assert_eq!(cue["data"]["action"], "stop");

    // A page that connects just after a cue still gets it, the newest one (#911).
    let (_late, hello) = connect(s.addr, &format!("token={OVERLAY}")).await;
    assert_eq!(hello["data"]["stream_events"]["credits_cue"], cue["data"]);

    let r = call(&mut desk, 2, "credits.roll", json!({"action": "rewind"})).await;
    assert_eq!(r["error"]["code"], 400, "{r}");
}

#[tokio::test]
async fn a_new_patreon_roster_reaches_the_pages_by_tier() {
    let dir = TempDir::new("patrons");
    let s = serve(&dir, false).await;
    go_live(&s, true, false).await;
    let (mut ws, _) = connect(s.addr, &format!("token={OVERLAY}")).await;
    record(&s, "twitch", "sub", "Ana", "t1", Value::Null);
    let _ = next(&mut ws, |v| v["event"] == "stream.totals").await;

    s.api
        .set_patrons(Some(castwright_core::credits::Roster::from_patrons([
            ("Bea".to_owned(), Some("Bench Buddy".to_owned()), 500),
            ("Amy".to_owned(), Some("Solder Sponsor".to_owned()), 2500),
        ])));
    let totals = next(&mut ws, |v| v["event"] == "stream.totals").await;
    let groups = totals["data"]["credits"]["groups"].clone();
    let shown: Vec<(Value, Value, Value)> = groups
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["group"].clone(), g["tier"].clone(), g["heading"].clone()))
        .collect();
    assert_eq!(
        shown,
        [
            (
                json!("patrons"),
                json!("Solder Sponsor"),
                json!("Patreon — Solder Sponsor")
            ),
            (
                json!("patrons"),
                json!("Bench Buddy"),
                json!("Patreon — Bench Buddy")
            ),
            (json!("subs"), Value::Null, json!("Subs & members")),
        ]
    );
    assert_eq!(credits(&s, OVERLAY).await["groups"], groups);

    // The same roster again is no news.
    s.api
        .set_patrons(Some(castwright_core::credits::Roster::from_patrons([
            ("Bea".to_owned(), Some("Bench Buddy".to_owned()), 500),
            ("Amy".to_owned(), Some("Solder Sponsor".to_owned()), 2500),
        ])));
    record(&s, "twitch", "cheer", "Ed", "t2", json!({"bits": 100}));
    let after = next(&mut ws, |v| v["event"] == "stream.totals").await;
    assert_eq!(
        after["data"]["credits"]["groups"].as_array().unwrap().len(),
        4,
        "{after}"
    );
}

#[tokio::test]
async fn the_credits_page_is_listed_and_served_like_the_others() {
    let dir = TempDir::new("page");
    let s = serve(&dir, false).await;
    let (code, v) = http(s.addr, "GET", "/overlays", None, OVERLAY).await;
    assert_eq!(code, 200);
    let page = v["overlays"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "credits")
        .expect("credits listed");
    assert_eq!(page["path"], "/overlays/credits");
    let opt = |name: &str| {
        page["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["name"] == name)
            .unwrap_or_else(|| panic!("no option {name}"))
            .clone()
    };
    assert_eq!(opt("kinds")["type"], "many");
    assert_eq!(
        opt("kinds")["choices"],
        json!([
            "patrons",
            "gifts",
            "subs",
            "cheers",
            "super_chats",
            "tips",
            "raids"
        ])
    );
    assert_eq!(opt("end")["choices"], json!(["stop", "loop", "clear"]));
    assert_eq!(opt("start")["choices"], json!(["auto", "command"]));
    assert_eq!(opt("speed")["type"], "int");

    let (code, _) = http(
        s.addr,
        "GET",
        &format!("/overlays/credits?token={OVERLAY}&speed=120&kinds=raids,gifts&end=loop"),
        None,
        OVERLAY,
    )
    .await;
    assert_eq!(code, 200);
    let (code, v) = http(
        s.addr,
        "GET",
        "/overlays/credits?kinds=gifts,follows",
        None,
        OVERLAY,
    )
    .await;
    assert_eq!(code, 400);
    assert!(v["error"].as_str().unwrap().contains("raids"), "{v}");
}

/// Raw HTTP GET with the token in the query, as a page's <img> asks: status, type and body.
async fn get_raw(addr: std::net::SocketAddr, path: &str) -> (u16, String, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let req = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let at = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..at]).to_string();
    let code = head[9..12].parse().unwrap();
    let kind = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-type: ")
                .map(str::to_string)
        })
        .unwrap_or_default();
    (code, kind, out[at + 4..].to_vec())
}

#[tokio::test]
async fn the_streamers_logos_reach_the_credits_page() {
    use castwright_core::credits::{CreditLogo, CreditsConfig};
    let dir = TempDir::new("logos");
    std::fs::create_dir_all(&dir.0).unwrap();
    let svg = dir.0.join("shop.svg");
    std::fs::write(&svg, "<svg xmlns='http://www.w3.org/2000/svg'/>").unwrap();
    let api = castwright_api::Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            stream_events: Some(Arc::new(Mutex::new(
                Store::open(dir.0.join("events")).unwrap(),
            ))),
            credits_config: CreditsConfig {
                logos: vec![
                    CreditLogo {
                        name: "The Shop".into(),
                        file: svg,
                    },
                    CreditLogo {
                        name: "Gone".into(),
                        file: dir.0.join("missing.png"),
                    },
                ],
            },
            ..Controls::default()
        },
    );
    let app = api.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // The page learns them from hello.
    let (_ws, hello) = connect(addr, &format!("token={OVERLAY}")).await;
    assert_eq!(
        hello["data"]["stream_events"]["credit_logos"],
        json!([
            {"name": "The Shop", "src": "/overlays/logos/0"},
            {"name": "Gone", "src": "/overlays/logos/1"},
        ])
    );

    // The overlay token gets the file, as an SVG; no token gets nothing.
    let (code, kind, body) = get_raw(addr, &format!("/overlays/logos/0?token={OVERLAY}")).await;
    assert_eq!(code, 200);
    assert_eq!(kind, "image/svg+xml");
    assert!(body.starts_with(b"<svg"));
    let (code, _, _) = get_raw(addr, "/overlays/logos/0").await;
    assert_eq!(code, 401);
    // A missing file, or past the end of the list, is a 404.
    let (code, _, _) = get_raw(addr, &format!("/overlays/logos/1?token={OVERLAY}")).await;
    assert_eq!(code, 404);
    let (code, _, _) = get_raw(addr, &format!("/overlays/logos/9?token={OVERLAY}")).await;
    assert_eq!(code, 404);

    // The tools' own logos are built in and open, like the page's other files.
    let (code, kind, _) = get_raw(addr, "/overlays/assets/logo-castwright.svg").await;
    assert_eq!((code, kind.as_str()), (200, "image/svg+xml"));
}

#[tokio::test]
async fn without_logos_hello_leaves_them_out() {
    let dir = TempDir::new("nologos");
    let s = serve(&dir, false).await;
    let (_ws, hello) = connect(s.addr, &format!("token={OVERLAY}")).await;
    assert_eq!(hello["data"]["stream_events"].get("credit_logos"), None);
}

#[tokio::test]
async fn hello_says_which_plugins_are_on() {
    let dir = TempDir::new("pluginson");
    let s = serve(&dir, false).await;
    let (_ws, hello) = connect(s.addr, &format!("token={OVERLAY}")).await;
    // No plugins folder: an empty list, so `tools=auto` is Castwright and Booth.
    assert_eq!(hello["data"]["stream_events"]["plugins_on"], json!([]));
}
