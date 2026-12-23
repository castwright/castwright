// SPDX-License-Identifier: AGPL-3.0-or-later
//! Post-stream recaps over the API (#688): a live recap worked out as it goes, the recap
//! saved at the end and read back after a restart, draft edits, scene changes on the
//! timeline (the auto switcher's marked), markers as chapters, what the overlay token may do, and that the
//! chapters reach YouTube only through `recaps.post`, never by themselves. YouTube here is a
//! fake `StreamInfo` that records what it was asked to write.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{Controls, Live, Program, StreamInfo, SwitchError, Transition};
use castwright_core::stream_events::{Store, StreamEvent};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "full-t0k";
const OVERLAY: &str = "overlay-t0k";
const VIDEO: &str = "vid1";
const CHAPTERS: &str = "0:00 Bench\n5:00 Scope\n10:00 Outro";

/// On air or not, and the YouTube broadcast a go-live goes to (a test may change it).
struct FakeLive(Mutex<Option<std::time::SystemTime>>, Mutex<String>);
impl Live for FakeLive {
    fn live_since(&self) -> Option<std::time::SystemTime> {
        *self.0.lock().unwrap()
    }
    fn set_live(&self, live: bool, _end: bool) -> Result<(), String> {
        *self.0.lock().unwrap() = live.then(std::time::SystemTime::now);
        Ok(())
    }
    fn details(&self) -> Value {
        let id = self.1.lock().unwrap().clone();
        json!({ "youtube": [{ "output": "yt", "state": "live", "broadcast": { "id": id } }] })
    }
}

struct FakeProgram(Mutex<String>);
impl Program for FakeProgram {
    fn scenes(&self) -> Vec<String> {
        ["bench", "scope", "outro"].map(String::from).to_vec()
    }
    fn current(&self) -> String {
        self.0.lock().unwrap().clone()
    }
    fn switch(&self, scene: &str, _t: Transition) -> Result<(), SwitchError> {
        if !self.scenes().iter().any(|s| s == scene) {
            return Err(SwitchError::UnknownScene(scene.into()));
        }
        *self.0.lock().unwrap() = scene.into();
        Ok(())
    }
}

/// YouTube, as far as the recap goes: every write it was asked for.
#[derive(Default)]
struct FakeYouTube(Mutex<Vec<(String, String)>>);
impl StreamInfo for FakeYouTube {
    fn get(&self) -> Value {
        json!({})
    }
    fn set(&self, _change: Value) -> Result<Value, String> {
        Err("not here".into())
    }
    fn write_vod_chapters(&self, video_id: &str, chapters: &str) -> Result<bool, String> {
        self.0
            .lock()
            .unwrap()
            .push((video_id.into(), chapters.into()));
        Ok(true)
    }
}

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("cw-api-recap-{name}-{}", std::process::id()));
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
    youtube: Arc<FakeYouTube>,
    live: Arc<FakeLive>,
}

async fn serve(dir: &TempDir) -> Server {
    let store = Store::open(dir.0.join("events")).unwrap();
    let youtube = Arc::new(FakeYouTube::default());
    let live = Arc::new(FakeLive(Mutex::new(None), Mutex::new(VIDEO.into())));
    let api = castwright_api::Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            live: Some(live.clone()),
            program: Some(Arc::new(FakeProgram(Mutex::new("bench".into())))),
            stream_info: Some(youtube.clone()),
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            stream_events: Some(Arc::new(Mutex::new(store))),
            markers: Some(Arc::new(Mutex::new(
                castwright_core::markers::Store::open(dir.0.join("events/markers")).unwrap(),
            ))),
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
        youtube,
        live,
    }
}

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

async fn ok(s: &Server, method: &str, path: &str, body: Option<Value>) -> Value {
    let (code, v) = http(s.addr, method, path, body, TOKEN).await;
    assert_eq!(code, 200, "{method} {path}: {v}");
    v
}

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

async fn live(s: &Server, live: bool, end_broadcast: bool) {
    ok(
        s,
        "POST",
        "/live",
        Some(json!({"live": live, "end_broadcast": end_broadcast})),
    )
    .await;
}

fn timeline(dir: &TempDir, session: u64) -> Vec<Value> {
    std::fs::read_to_string(
        dir.0
            .join("events/recaps")
            .join(format!("{session}.timeline.jsonl")),
    )
    .unwrap()
    .lines()
    .map(|l| serde_json::from_str(l).unwrap())
    .collect()
}

#[tokio::test]
async fn a_stream_gets_a_recap_that_only_an_explicit_post_writes_to_youtube() {
    let dir = TempDir::new("flow");
    let s = serve(&dir).await;

    // Off air: nothing yet.
    assert_eq!(ok(&s, "GET", "/recaps", None).await["recaps"], json!([]));

    live(&s, true, true).await;
    ok(
        &s,
        "POST",
        "/program/scene",
        Some(json!({"scene": "scope"})),
    )
    .await;
    s.api
        .switch_program_with("bench", castwright_core::switch_rules::TransitionSpec::Cut)
        .unwrap();
    record(&s, "twitch", "follow", "pat", "f1", Value::Null);
    ok(
        &s,
        "POST",
        "/markers",
        Some(json!({"note": "Found the <bad> cap"})),
    )
    .await;
    record(&s, "twitch", "raid", "felix", "r1", json!({"viewers": 34}));
    record(
        &s,
        "youtube",
        "super_chat",
        "bo",
        "sc1",
        json!({"micros": 5_000_000, "currency": "USD"}),
    );

    // While live the recap is worked out as it goes; posting waits for the end.
    let list = ok(&s, "GET", "/recaps", None).await["recaps"].clone();
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list[0]["live"], true);
    let session = list[0]["session"].as_u64().unwrap();
    let r = ok(&s, "GET", &format!("/recaps/{session}"), None).await;
    assert_eq!(r["recap"]["summary"]["followers"]["count"], 1);
    assert_eq!(r["recap"]["summary"]["raiders"][0]["from"], "felix");
    assert_eq!(r["recap"]["not_recorded"], json!([]));
    assert_eq!(r["recap"]["summary"]["top_chatters"], json!([]));
    assert_eq!(r["recap"]["youtube_videos"], json!([VIDEO]));
    // The marker (#687) is a chapter, outranking the scene changes around it. When go-live
    // and the marker fall either side of a second boundary, the marker is a 0-second last
    // chapter of a 1-second stream and is left out on purpose, with a note saying so.
    let chapters = r["recap"]["chapters"].as_array().unwrap();
    let notes = r["recap"]["chapter_notes"].as_array().unwrap();
    assert!(
        chapters
            .iter()
            .any(|c| c["source"] == "marker" && c["title"] == "Found the bad cap")
            || notes.iter().any(|n| n
                .as_str()
                .is_some_and(|n| n.contains("left out marker `Found the bad cap`"))),
        "{chapters:?} {notes:?}"
    );
    let (code, v) = http(
        s.addr,
        "POST",
        &format!("/recaps/{session}/post"),
        None,
        TOKEN,
    )
    .await;
    assert_eq!(code, 409, "{v}");
    assert!(v["error"].as_str().unwrap().contains("still live"));

    // The timeline: go-live on bench, a switch by hand, one by the engine (auto), the video.
    let t = timeline(&dir, session);
    assert_eq!(t[0]["t"], "live");
    assert_eq!(t[0]["scene"], "bench");
    let scenes: Vec<&Value> = t.iter().filter(|m| m["t"] == "scene").collect();
    assert_eq!(scenes.len(), 2, "{t:?}");
    assert_eq!(scenes[0]["scene"], "scope");
    assert!(scenes[0].get("auto").is_none());
    assert_eq!(
        (scenes[1]["scene"].as_str(), &scenes[1]["auto"]),
        (Some("bench"), &json!(true))
    );
    assert!(t.iter().any(|m| m["t"] == "video" && m["id"] == VIDEO));

    live(&s, false, true).await;

    // Saved at the end; switches seconds apart aren't chapters YouTube would take.
    let saved = dir.0.join(format!("events/recaps/{session}.json"));
    assert!(saved.exists());
    let r = ok(&s, "GET", &format!("/recaps/{session}"), None).await;
    assert_eq!(r["recap"]["live"], false);
    assert!(r["recap"]["ended_ms"].is_u64());
    assert_eq!(r["recap"]["youtube_ok"], false);
    assert_eq!(r["recap"]["drafts"]["youtube"], "");
    assert!(r["youtube_check"].is_string());
    let twitch = r["recap"]["drafts"]["twitch"].as_str().unwrap();
    assert!(twitch.contains("1 new follower"), "{twitch}");
    assert!(twitch.contains("raided by felix (34)"), "{twitch}");
    let (code, v) = http(
        s.addr,
        "POST",
        &format!("/recaps/{session}/post"),
        None,
        TOKEN,
    )
    .await;
    assert_eq!(code, 409, "{v}");
    assert!(v["error"].as_str().unwrap().contains("wouldn't take"));

    // Edits: checked, saved, and the YouTube draft reports whether YouTube would take it.
    let (code, _) = http(
        s.addr,
        "POST",
        &format!("/recaps/{session}"),
        Some(json!({"twitch": "x".repeat(501)})),
        TOKEN,
    )
    .await;
    assert_eq!(code, 400);
    let (code, _) = http(
        s.addr,
        "POST",
        &format!("/recaps/{session}"),
        Some(json!({"clear": ["tiktok"]})),
        TOKEN,
    )
    .await;
    assert_eq!(code, 400);
    let r = ok(
        &s,
        "POST",
        &format!("/recaps/{session}"),
        Some(json!({"youtube": CHAPTERS, "twitch": "GG, thanks all"})),
    )
    .await;
    assert_eq!(r["recap"]["drafts"]["youtube"], CHAPTERS);
    assert_eq!(r["recap"]["edits"]["twitch"], "GG, thanks all");
    assert!(r["youtube_check"].is_null(), "{r}");

    // Nothing has gone to YouTube: not at the end, not on an edit.
    assert!(s.youtube.0.lock().unwrap().is_empty());

    let (code, _) = http(
        s.addr,
        "POST",
        &format!("/recaps/{session}/post"),
        Some(json!({"video_id": "bad id/../x"})),
        TOKEN,
    )
    .await;
    assert_eq!(code, 400);
    let p = ok(&s, "POST", &format!("/recaps/{session}/post"), None).await;
    assert_eq!(p["posted"][0]["video_id"], VIDEO);
    assert_eq!(
        *s.youtube.0.lock().unwrap(),
        [(VIDEO.to_string(), CHAPTERS.to_string())]
    );

    // A restart reads the saved recap back, edits and post included.
    drop(s);
    let s = serve(&dir).await;
    let r = ok(&s, "GET", &format!("/recaps/{session}"), None).await;
    assert_eq!(r["recap"]["drafts"]["twitch"], "GG, thanks all");
    assert_eq!(r["recap"]["posted"][0]["video_id"], VIDEO);
    let list = ok(&s, "GET", "/recaps", None).await;
    assert_eq!(list["recaps"][0]["posted"], true);
    assert!(
        s.youtube.0.lock().unwrap().is_empty(),
        "a restart posts nothing"
    );
    let (code, _) = http(s.addr, "GET", "/recaps/12345", None, TOKEN).await;
    assert_eq!(code, 404);
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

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

#[tokio::test]
async fn the_overlay_token_reads_recaps_but_cannot_edit_or_post() {
    let dir = TempDir::new("overlay");
    let s = serve(&dir).await;
    live(&s, true, true).await;
    record(&s, "twitch", "follow", "pat", "f1", Value::Null);

    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{}/ws?token={OVERLAY}", s.addr))
            .await
            .unwrap();
    live(&s, false, true).await;
    // The end's `recap` event reaches the overlay token.
    let ev = next(&mut ws, |v| v["event"] == "recap").await;
    let session = ev["data"]["session"].as_u64().unwrap();
    assert_eq!(ev["data"]["live"], false);

    let r = call(&mut ws, 1, "recaps.get", json!({"session": session})).await;
    assert_eq!(
        r["result"]["recap"]["summary"]["followers"]["count"], 1,
        "{r}"
    );
    let r = call(&mut ws, 2, "recaps.list", json!({})).await;
    assert_eq!(r["result"]["recaps"][0]["session"], session);
    for (id, m, p) in [
        (
            3,
            "recaps.edit",
            json!({"session": session, "twitch": "hi"}),
        ),
        (4, "recaps.post", json!({"session": session})),
    ] {
        let r = call(&mut ws, id, m, p).await;
        assert!(r["error"].is_object(), "{m}: {r}");
    }
    let (code, _) = http(s.addr, "GET", "/recaps", None, OVERLAY).await;
    assert_eq!(code, 200);
    for path in [
        format!("/recaps/{session}"),
        format!("/recaps/{session}/post"),
    ] {
        let (code, _) = http(s.addr, "POST", &path, Some(json!({})), OVERLAY).await;
        assert_eq!(code, 403, "{path}");
    }
    assert!(s.youtube.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_stop_that_keeps_the_broadcast_keeps_the_recap_going() {
    let dir = TempDir::new("keep");
    let s = serve(&dir).await;
    live(&s, true, true).await;
    let session = ok(&s, "GET", "/recaps", None).await["recaps"][0]["session"]
        .as_u64()
        .unwrap();
    live(&s, false, false).await;
    live(&s, true, true).await;
    let list = ok(&s, "GET", "/recaps", None).await["recaps"].clone();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["session"], session);
    let kinds: Vec<String> = timeline(&dir, session)
        .iter()
        .map(|m| m["t"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        kinds.iter().filter(|k| *k == "live").count(),
        2,
        "{kinds:?}"
    );
    assert!(kinds.contains(&"off".to_string()));
    assert!(!kinds.contains(&"end".to_string()));
}

#[tokio::test]
async fn a_new_broadcast_after_a_kept_stop_gets_its_own_chapters_when_posted() {
    let dir = TempDir::new("vods");
    let s = serve(&dir).await;

    // On air, a QA stop that keeps the broadcast, back on the same broadcast, another stop,
    // then on air again on a new one (the old one was ended in Studio).
    live(&s, true, true).await;
    live(&s, false, false).await;
    live(&s, true, true).await;
    live(&s, false, false).await;
    *s.live.1.lock().unwrap() = "vid2".into();
    live(&s, true, true).await;
    let session = ok(&s, "GET", "/recaps", None).await["recaps"][0]["session"]
        .as_u64()
        .unwrap();
    live(&s, false, true).await;

    // Each go-live records its videos, a reused one too, so the recap can tell them apart.
    let t = timeline(&dir, session);
    let ids: Vec<&str> = t
        .iter()
        .filter(|m| m["t"] == "video")
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(ids, [VIDEO, VIDEO, "vid2"], "{t:?}");

    let r = ok(&s, "GET", &format!("/recaps/{session}"), None).await;
    assert_eq!(r["recap"]["youtube_videos"], json!([VIDEO, "vid2"]));
    let yt: Vec<&Value> = r["recap"]["vods"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["platform"] == "youtube")
        .collect();
    assert_eq!(yt.len(), 2, "{r}");
    assert_eq!(yt[0]["video_ids"], json!([VIDEO]));
    assert_eq!(yt[0]["gaps"].as_array().unwrap().len(), 1);
    assert_eq!(yt[1]["video_ids"], json!(["vid2"]));

    // The edited draft goes to the first broadcast; the second gets its own generated
    // chapters, which a few seconds of stream can't make YouTube-ready, so it's refused alone.
    ok(
        &s,
        "POST",
        &format!("/recaps/{session}"),
        Some(json!({"youtube": CHAPTERS})),
    )
    .await;
    let v = ok(&s, "POST", &format!("/recaps/{session}/post"), None).await;
    assert_eq!(v["posted"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["posted"][0]["video_id"], VIDEO);
    assert_eq!(v["errors"][0]["video_id"], "vid2");
    assert!(
        v["errors"][0]["error"]
            .as_str()
            .unwrap()
            .contains("this VOD's chapters"),
        "{v}"
    );
    assert_eq!(
        *s.youtube.0.lock().unwrap(),
        [(VIDEO.to_string(), CHAPTERS.to_string())]
    );
}
