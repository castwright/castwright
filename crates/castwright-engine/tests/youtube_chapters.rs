// SPDX-License-Identifier: AGPL-3.0-or-later
//! Writing VOD chapters into a YouTube description (#688) against a fake Data API on
//! loopback: the block goes in and is replaced without touching the rest, the snippet keeps
//! everything writable and sends nothing read-only, the same chapters twice cost no update,
//! and the quota ledger is charged and respected. Nothing here talks to googleapis.com.

mod common;

use std::sync::{Arc, Mutex};

use castwright_core::recap::{BLOCK_END, BLOCK_START};
use castwright_engine::youtube::Api;
use castwright_engine::youtube_chat::Ledger;
use serde_json::{Value, json};

const VIDEO: &str = "vod-abc_123";
const DESCRIPTION: &str = "Restoring a Marantz 2230.\n\nParts: https://example.com/parts";

#[derive(Default)]
struct World {
    description: String,
    /// Every request as "METHOD path".
    calls: Vec<String>,
    /// The body of each `videos.update`.
    updates: Vec<Value>,
}

type Shared = Arc<Mutex<World>>;

fn answer(world: &Shared, method: &str, target: &str, body: &str) -> (u16, Value) {
    let path = target.split('?').next().unwrap_or_default();
    let mut w = world.lock().unwrap();
    w.calls.push(format!("{method} {path}"));
    match (method, path) {
        ("GET", "/youtube/v3/videos") => {
            if !target.contains(&format!("id={VIDEO}")) {
                return (200, json!({ "items": [] }));
            }
            (
                200,
                json!({ "items": [{ "id": VIDEO, "snippet": {
                    "title": "Marantz 2230 restoration",
                    "description": w.description,
                    "categoryId": "28",
                    "tags": ["repair", "audio"],
                    "defaultAudioLanguage": "en",
                    // Read-only: must not be sent back.
                    "channelTitle": "YOLO Repair",
                    "publishedAt": "2026-12-06T20:00:00Z",
                    "thumbnails": { "default": { "url": "https://example.com/t.jpg" } },
                    "liveBroadcastContent": "none",
                }}]}),
            )
        }
        ("PUT", "/youtube/v3/videos") => {
            let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            w.description = v["snippet"]["description"]
                .as_str()
                .unwrap_or_default()
                .into();
            w.updates.push(v.clone());
            (200, v)
        }
        _ => (404, json!({ "error": { "message": "not faked" } })),
    }
}

fn fake(world: Shared) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/youtube/v3", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let (head, sent) = common::read_request(&mut c);
            let mut first = head.lines().next().unwrap_or_default().split(' ');
            let method = first.next().unwrap_or_default().to_string();
            let target = first.next().unwrap_or_default().to_string();
            let (status, body) = answer(&world, &method, &target, &sent);
            let out = body.to_string();
            common::respond(
                &mut c,
                &format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                ),
            );
        }
    });
    base
}

fn world(description: &str) -> Shared {
    Arc::new(Mutex::new(World {
        description: description.into(),
        ..World::default()
    }))
}

#[test]
fn chapters_go_in_a_block_and_are_replaced_without_touching_the_rest() {
    let w = world(DESCRIPTION);
    let ledger = Ledger::open(None, 10_000);
    let api = Api::at(&fake(w.clone()), "fake-token", Some(ledger.clone()));

    assert_eq!(
        api.write_chapters(VIDEO, "0:00 Bench\n5:00 Scope\n9:00 Outro"),
        Ok(true)
    );
    {
        let w = w.lock().unwrap();
        assert_eq!(
            w.description,
            format!(
                "{DESCRIPTION}\n\n{BLOCK_START}\n0:00 Bench\n5:00 Scope\n9:00 Outro\n{BLOCK_END}"
            )
        );
        let sent = &w.updates[0];
        assert_eq!(sent["id"], VIDEO);
        let snippet = sent["snippet"].as_object().unwrap();
        // Everything writable kept, nothing read-only sent.
        assert_eq!(snippet["title"], "Marantz 2230 restoration");
        assert_eq!(snippet["categoryId"], "28");
        assert_eq!(snippet["tags"], json!(["repair", "audio"]));
        assert_eq!(snippet["defaultAudioLanguage"], "en");
        for k in [
            "channelTitle",
            "publishedAt",
            "thumbnails",
            "liveBroadcastContent",
        ] {
            assert!(!snippet.contains_key(k), "sent read-only `{k}`");
        }
    }
    assert_eq!(ledger.used(), 51, "a list and an update");

    // Studio adds a line after the block; new chapters replace the block and keep it.
    {
        let mut w = w.lock().unwrap();
        w.description
            .push_str("\n\nTip jar: https://example.com/tip");
    }
    assert_eq!(
        api.write_chapters(VIDEO, "0:00 Intro\n1:00 Bench\n9:00 Outro"),
        Ok(true)
    );
    assert_eq!(
        w.lock().unwrap().description,
        format!(
            "{DESCRIPTION}\n\n{BLOCK_START}\n0:00 Intro\n1:00 Bench\n9:00 Outro\n{BLOCK_END}\n\nTip jar: https://example.com/tip"
        )
    );

    // The same chapters again: read, nothing written.
    let updates = w.lock().unwrap().updates.len();
    assert_eq!(
        api.write_chapters(VIDEO, "0:00 Intro\n1:00 Bench\n9:00 Outro"),
        Ok(false)
    );
    assert_eq!(w.lock().unwrap().updates.len(), updates);
    assert_eq!(ledger.used(), 51 + 51 + 1);
}

#[test]
fn no_quota_means_no_call_at_all() {
    let w = world(DESCRIPTION);
    let ledger = Ledger::open(None, 10_000);
    ledger.charge(10_000 - 50);
    let api = Api::at(&fake(w.clone()), "fake-token", Some(ledger.clone()));
    let e = api
        .write_chapters(VIDEO, "0:00 A\n0:10 B\n0:20 C")
        .unwrap_err();
    assert!(e.contains("quota"), "{e}");
    assert!(w.lock().unwrap().calls.is_empty());
}

#[test]
fn an_unknown_video_or_a_broken_block_is_refused_without_an_update() {
    let w = world(&format!("{DESCRIPTION}\n\n{BLOCK_START}\n0:00 Old"));
    let api = Api::at(&fake(w.clone()), "fake-token", None);
    let e = api
        .write_chapters("someone-elses", "0:00 A\n0:10 B\n0:20 C")
        .unwrap_err();
    assert!(e.contains("not found"), "{e}");
    let e = api
        .write_chapters(VIDEO, "0:00 A\n0:10 B\n0:20 C")
        .unwrap_err();
    assert!(e.contains("no `--- End of chapters ---`"), "{e}");
    assert!(w.lock().unwrap().updates.is_empty());
}
