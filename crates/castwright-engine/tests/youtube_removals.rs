// SPDX-License-Identifier: AGPL-3.0-or-later
//! YouTube removals end to end (#256): a fake Data API streams Super Chats into the live chat
//! reader, wired to a real API and store the way the engine wires it, then a `userBannedEvent`
//! and a `tombstone`. Each takes its events off `/stream-events` and the overlay socket, while
//! the money stays in the totals. Nothing here talks to googleapis.com.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{Controls, Live};
use castwright_core::stream_events::{Removal, Store, StreamEvent};
use castwright_engine::youtube::Api as YouTube;
use castwright_engine::youtube_chat::{Cadence, Ledger, Options, Reader};
use futures_util::StreamExt;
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

fn item(id: &str, kind: &str, details: (&str, Value), who: (&str, &str)) -> Value {
    let mut snippet = json!({"type": kind, "liveChatId": "CHAT", "authorChannelId": who.0,
                             "publishedAt": "2026-12-07T09:00:01+00:00",
                             "hasDisplayContent": true, "displayMessage": "shown"});
    if !details.0.is_empty() {
        snippet[details.0] = details.1;
    }
    json!({"kind": "youtube#liveChatMessage", "id": id, "snippet": snippet,
           "authorDetails": {"channelId": who.0, "displayName": who.1}})
}

fn super_chat(id: &str, usd: u64, who: (&str, &str)) -> Value {
    item(
        id,
        "superChatEvent",
        (
            "superChatDetails",
            json!({"amountMicros": (usd * 1_000_000).to_string(), "currency": "USD",
                   "userComment": format!("{id} says hi")}),
        ),
        who,
    )
}

/// A stand-in for the Data API: the broadcast lookup, and `streamList` answering with the
/// three Super Chats, then (once `removals` is set) a ban and a tombstone, then nothing.
fn fake_youtube(removals: Arc<AtomicBool>) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut sent_removals = false;
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let head = String::from_utf8_lossy(&req).to_string();
            let path = head.split(' ').nth(1).unwrap_or_default().to_string();
            let body = if path.starts_with("/liveBroadcasts") {
                json!({"items": [{"id": "B1", "snippet": {"liveChatId": "CHAT"}}]})
            } else if !path.contains("pageToken=") {
                json!({"items": [
                    super_chat("SC1", 5, ("UCviewer", "Viewer")),
                    super_chat("SC2", 10, ("UCtroll", "Troll")),
                    super_chat("SC3", 20, ("UCtroll", "Troll")),
                ], "nextPageToken": "P1"})
            } else if removals.load(Ordering::SeqCst) && !sent_removals {
                sent_removals = true;
                json!({"items": [
                    item("BAN1", "userBannedEvent", ("userBannedDetails", json!({
                        "banType": "permanent",
                        "bannedUserDetails": {"channelId": "UCtroll", "displayName": "Troll"}})),
                        ("UCmod", "Mod")),
                    item("SC1", "tombstone", ("", Value::Null), ("UCviewer", "Viewer")),
                ], "nextPageToken": "P2"})
            } else {
                json!({"items": [], "nextPageToken": if sent_removals { "P2" } else { "P1" }})
            };
            let body = body.to_string();
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    base
}

fn http(addr: std::net::SocketAddr, method: &str, path: &str, body: Option<Value>) -> Value {
    let url = format!("http://{addr}{path}");
    let auth = format!("Bearer {TOKEN}");
    let mut r = match body {
        Some(b) => ureq::post(&url)
            .header("Authorization", &auth)
            .send_json(b)
            .unwrap(),
        None => {
            assert_eq!(method, "GET");
            ureq::get(&url)
                .header("Authorization", &auth)
                .call()
                .unwrap()
        }
    };
    r.body_mut().read_json().unwrap()
}

fn events(addr: std::net::SocketAddr, token: &str) -> Vec<String> {
    let mut r = ureq::get(&format!("http://{addr}/stream-events"))
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .unwrap();
    let v: Value = r.body_mut().read_json().unwrap();
    v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["platform_id"].as_str().unwrap_or_default().to_string())
        .collect()
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn next(ws: &mut Socket, want: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_youtube_ban_and_tombstone_take_events_off_the_feed_and_the_overlays() {
    let dir = TempDir(std::env::temp_dir().join(format!("cw-yt-removals-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    let api = castwright_api::Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            live: Some(Arc::new(FakeLive(Mutex::new(None)))),
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            stream_events: Some(Arc::new(Mutex::new(Store::open(&dir.0).unwrap()))),
            ..Controls::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    tokio::task::spawn_blocking(move || {
        http(
            addr,
            "POST",
            "/live",
            Some(json!({"live": true, "end_broadcast": true})),
        )
    })
    .await
    .unwrap();
    let (mut overlay, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token={OVERLAY}"))
            .await
            .unwrap();

    // The reader, wired as the engine's start_youtube_chat wires it.
    let send_removals = Arc::new(AtomicBool::new(false));
    let base = fake_youtube(send_removals.clone());
    let ledger = Ledger::open(None, 10_000);
    let l = ledger.clone();
    let (recorder, remover) = (api.clone(), api.clone());
    let reader = Reader::spawn_with(
        "B1".into(),
        Arc::new(move || Ok(YouTube::at(&base, "fake-token", Some(l.clone())))),
        ledger,
        Arc::new(move |e: StreamEvent| {
            recorder
                .record_stream_event(e)
                .map(|v| v.get("event").is_some())
                .map_err(|e| e.message)
        }),
        Cadence {
            min: Duration::from_millis(30),
            max: Duration::from_millis(200),
            planned: Duration::from_secs(6 * 3600),
            retry: Duration::from_millis(30),
        },
        Options {
            removals: Some(Arc::new(move |r: Removal| {
                remover
                    .remove_stream_events(&r)
                    .map(|_| ())
                    .map_err(|e| e.message)
            })),
            ..Options::default()
        },
    );

    // The three Super Chats reach the feed and the overlay.
    next(&mut overlay, |v| {
        v["event"] == "stream.event" && v["data"]["platform_id"] == "SC3"
    })
    .await;
    let feed = tokio::task::spawn_blocking(move || events(addr, OVERLAY))
        .await
        .unwrap();
    assert_eq!(feed, ["SC1", "SC2", "SC3"]);

    // The ban hides both of Troll's; the tombstone hides SC1 by its own id. Ids only.
    send_removals.store(true, Ordering::SeqCst);
    let ban = next(&mut overlay, |v| v["event"] == "stream.removed").await;
    assert_eq!(ban["data"], json!({"hidden": [2, 3], "messages": []}));
    assert!(!ban.to_string().contains("Troll"), "ids only: {ban}");
    let tombstone = next(&mut overlay, |v| v["event"] == "stream.removed").await;
    assert_eq!(tombstone["data"], json!({"hidden": [1], "messages": []}));
    let totals = next(&mut overlay, |v| v["event"] == "stream.totals").await;
    assert_eq!(
        totals["data"]["totals"]["usd_cents"], 3500,
        "the money stays counted: {totals}"
    );

    for token in [TOKEN, OVERLAY] {
        let feed = tokio::task::spawn_blocking(move || events(addr, token))
            .await
            .unwrap();
        assert!(feed.is_empty(), "{token}: {feed:?}");
    }
    let st = reader.status();
    assert_eq!(st["removals"], 2, "{st}");
    assert_eq!(st["events"], 3, "{st}");
    reader.stop();
}
