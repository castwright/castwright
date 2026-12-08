// SPDX-License-Identifier: AGPL-3.0-or-later
//! The Super Chat backfill end to end (#257): a fake Data API answers the live chat reader's
//! first open with a backlog and `superChatEvents.list` with what YouTube kept, and the reader
//! is wired to a real API and store the way the engine wires it. A Super Chat in both counts
//! once, one only in the backfill is added once, one from an earlier stream is left out, and
//! a test event never reaches the totals. A second reader (the engine restarted) adds nothing.
//! Nothing here talks to googleapis.com.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use castwright_api::{Controls, Live};
use castwright_core::stream_events::{Amount, Kind, Platform, Store, StreamEvent, User, rfc3339};
use castwright_engine::youtube::Api as YouTube;
use castwright_engine::youtube_chat::{Cadence, Ledger, Options, Reader};
use serde_json::{Value, json};

const TOKEN: &str = "full-t0k";

struct FakeLive(Mutex<Option<SystemTime>>);
impl Live for FakeLive {
    fn live_since(&self) -> Option<SystemTime> {
        *self.0.lock().unwrap()
    }
    fn set_live(&self, live: bool, _end: bool) -> Result<(), String> {
        *self.0.lock().unwrap() = live.then(SystemTime::now);
        Ok(())
    }
}

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn usd(n: u64) -> String {
    (n * 1_000_000).to_string()
}

/// A live chat Super Chat.
fn live_item(id: &str, who: &str, dollars: u64, at: &str) -> Value {
    json!({"kind": "youtube#liveChatMessage", "id": id,
           "snippet": {"type": "superChatEvent", "liveChatId": "CHAT", "authorChannelId": who,
                       "publishedAt": at, "hasDisplayContent": true, "displayMessage": "shown",
                       "superChatDetails": {"amountMicros": usd(dollars), "currency": "USD",
                                            "userComment": "hi"}},
           "authorDetails": {"channelId": who, "displayName": format!("{who} name")}})
}

/// A `superChatEvents.list` item: another id for the same purchase.
fn backfill_item(id: &str, who: &str, dollars: u64, at: &str) -> Value {
    json!({"kind": "youtube#superChatEvent", "id": id,
           "snippet": {"channelId": "UCme",
                       "supporterDetails": {"channelId": who, "displayName": format!("{who} name")},
                       "commentText": "hi", "createdAt": at, "amountMicros": usd(dollars),
                       "currency": "USD", "displayString": "$", "messageType": 1,
                       "isSuperStickerEvent": false}})
}

/// The broadcast lookup; `streamList` with the backlog on a first open (no page token) and
/// nothing after; `superChatEvents.list` with `backfill`, counting its calls.
fn fake_youtube(backlog: Vec<Value>, backfill: Vec<Value>, calls: Arc<AtomicUsize>) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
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
            } else if path.starts_with("/superChatEvents") {
                calls.fetch_add(1, Ordering::SeqCst);
                json!({"kind": "youtube#superChatEventListResponse", "items": backfill})
            } else if !path.contains("pageToken=") {
                json!({"items": backlog, "nextPageToken": "P1"})
            } else {
                json!({"items": [], "nextPageToken": "P1"})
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

fn get(addr: std::net::SocketAddr, path: &str) -> Value {
    ureq::get(&format!("http://{addr}{path}"))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .call()
        .unwrap()
        .body_mut()
        .read_json()
        .unwrap()
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A reader wired as the engine's `start_youtube_chat` wires it.
fn reader(base: &str, api: &castwright_api::Api) -> Reader {
    let ledger = Ledger::open(None, 10_000);
    let (base, l, recorder) = (base.to_string(), ledger.clone(), api.clone());
    Reader::spawn_with(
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
            backfill: true,
            ..Options::default()
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backfilled_super_chats_count_once_and_test_events_never() {
    let dir = TempDir(std::env::temp_dir().join(format!("cw-yt-backfill-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    let api = castwright_api::Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            live: Some(Arc::new(FakeLive(Mutex::new(None)))),
            token: Some(TOKEN.into()),
            stream_events: Some(Arc::new(Mutex::new(Store::open(&dir.0).unwrap()))),
            ..Controls::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let api2 = api.clone();
    tokio::task::spawn_blocking(move || {
        ureq::post(&format!("http://{addr}/live"))
            .header("Authorization", &format!("Bearer {TOKEN}"))
            .send_json(json!({"live": true, "end_broadcast": true}))
            .unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let at = |s: u64| rfc3339(now + s);

        // A test Super Chat shaped exactly like the missed one below: shown, never counted,
        // and it mustn't stand in for the real one.
        api2.record_stream_event(StreamEvent {
            id: 0,
            platform_id: Some("T1".into()),
            at: at(5),
            platform: Platform::Youtube,
            kind: Kind::SuperChat,
            user: User {
                id: Some("UCb".into()),
                display: "UCb name".into(),
                ..User::default()
            },
            amount: Some(Amount::Money {
                micros: 10_000_000,
                currency: "USD".into(),
            }),
            usd_cents: Some(1000),
            message: None,
            gifter_total: None,
            gifted: false,
            gift_platform_id: None,
            gift_of: None,
            test: true,
            ack: false,
            hidden: false,
            message_removed: false,
            refund: false,
        })
        .unwrap();

        // The backlog has L1. The backfill has L1 again under another id and a second later,
        // E2 that the engine missed, and E9 from yesterday's stream.
        let calls = Arc::new(AtomicUsize::new(0));
        let base = fake_youtube(
            vec![live_item("L1", "UCa", 5, &at(2))],
            vec![
                backfill_item("E9", "UCc", 50, &rfc3339(now - 86_400)),
                backfill_item("E2", "UCb", 10, &at(5)),
                backfill_item("E1", "UCa", 5, &at(3)),
            ],
            calls.clone(),
        );
        let check = |calls_now: usize| {
            let v = get(addr, "/stream-events");
            let ids: Vec<_> = v["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["platform_id"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(ids, ["T1", "L1", "superChatEvents:E2"], "{v}");
            let t = &v["totals"];
            assert_eq!(t["counts"]["super_chat"], 2, "{t}");
            assert_eq!(t["usd_cents"], 1500, "L1 and E2, not the test or E9: {t}");
            assert_eq!(t["money"]["USD"], 15_000_000, "{t}");
            assert_eq!(calls.load(Ordering::SeqCst), calls_now);
        };

        let r = reader(&base, &api2);
        wait_for("the backfill", || r.status()["backfilled"] == 1);
        wait_for("another open", || r.status()["opens"].as_u64() >= Some(3));
        let st = r.status();
        assert_eq!(st["events"], 2, "L1 and E2: {st}");
        r.stop();
        check(1);

        // The engine restarts mid-stream: the backlog and the backfill come again.
        let r = reader(&base, &api2);
        wait_for("the second backfill", || calls.load(Ordering::SeqCst) == 2);
        wait_for("another open", || r.status()["opens"].as_u64() >= Some(2));
        let st = r.status();
        assert_eq!(st["events"], 0, "nothing new: {st}");
        assert_eq!(st["backfilled"], 0, "{st}");
        r.stop();
        check(2);
    })
    .await
    .unwrap();
}
