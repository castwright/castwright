// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bench streams through the API (#686): the job card over HTTP, RPC and events; meter
//! commands from chat in to replies out, gated by the title and the whitelist. Local fakes
//! only: nothing here reaches a platform.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use castwright_core::bench::BenchConfig;
use castwright_core::data::{DataStore, Whitelist};
use castwright_core::plugins::{Providers, Registry};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::auth::Role;
use crate::scopes::Scopes;
use crate::{Api, Controls, StreamInfo};

/// The platforms' titles, and how often they were asked.
struct Info {
    now: Mutex<Value>,
    asked: AtomicUsize,
}

impl StreamInfo for Info {
    fn get(&self) -> Value {
        self.asked.fetch_add(1, Ordering::Relaxed);
        self.now.lock().unwrap().clone()
    }
    fn set(&self, change: Value) -> Result<Value, String> {
        let mut now = self.now.lock().unwrap();
        for p in ["twitch", "youtube"] {
            if let Some(t) = change[p]["title"].as_str() {
                now[p]["title"] = t.into();
            }
        }
        Ok(now.clone())
    }
}

struct Rig {
    api: Api,
    data: Arc<DataStore>,
    info: Arc<Info>,
}

fn rig(titles: Value, config: BenchConfig, whitelist: Whitelist) -> Rig {
    let data = Arc::new(DataStore::new(whitelist));
    let info = Arc::new(Info {
        now: Mutex::new(titles),
        asked: AtomicUsize::new(0),
    });
    let api = Api::new(
        Arc::new(|| json!({})),
        Controls {
            plugins: Some(Arc::new(Mutex::new(Registry::new(
                None,
                Default::default(),
                Providers::default(),
            )))),
            data: Some(data.clone()),
            stream_info: Some(info.clone()),
            bench: config,
            ..Default::default()
        },
    );
    Rig { api, data, info }
}

fn bench_titles() -> Value {
    json!({"twitch": {"title": "BENCH: iPhone 12 no power"},
           "youtube": {"title": "BENCH: iPhone 12 no power"}})
}

/// benchhud's feeds as the engine would set them, PII and all.
fn feed(data: &DataStore) {
    for (k, v) in [
        ("benchhud.meter", json!(true)),
        ("psu.voltage", json!("12.00 V")),
        ("psu.current", json!("0.512 A")),
        ("dmm.value", json!("3.301")),
        ("dmm.unit", json!("V")),
        ("thermal.board", json!(41.2)),
        ("job.selected", json!(true)),
        ("job.id", json!(42)),
        ("job.device", json!("iPhone 12")),
        ("job.status", json!("awaiting_parts")),
        ("job.customer", json!("Jo Bloggs")),
    ] {
        data.set(k, v, "benchhud").unwrap();
    }
}

fn role(id: &str, scopes: &[&str]) -> Role {
    Role::token(
        crate::tokens::Found {
            id: id.into(),
            hash: "h".into(),
            scopes: Scopes::of(scopes.iter().copied()),
        },
        false,
    )
}

async fn rpc(api: &Api, role: &Role, method: &str, params: Value) -> Value {
    api.state
        .handle(
            &json!({"id": 1, "method": method, "params": params}).to_string(),
            true,
            role,
        )
        .await
}

fn line(platform: &str, user: &str, text: &str, roles: &[&str]) -> Value {
    static N: AtomicU32 = AtomicU32::new(0);
    json!({
        "id": format!("m{}", N.fetch_add(1, Ordering::Relaxed)), "at": "2026-12-20T20:00:00Z",
        "platform": platform, "channel": "c",
        "user": {"id": format!("id-{user}"), "display": user, "roles": roles},
        "parts": [{"type": "text", "text": text}], "kind": "chat"
    })
}

fn message(platform: &str, user: &str, text: &str) -> castwright_core::chat::ChatMessage {
    serde_json::from_value(line(platform, user, text, &[])).unwrap()
}

async fn ask(api: &Api, platform: &str, user: &str, text: &str) -> Result<String, String> {
    api.state
        .bench_command(&message(platform, user, text))
        .await
        .map(|r| format!("{}: {}", r.platform.as_str(), r.text))
        .map_err(|q| format!("{q:?}"))
}

#[tokio::test]
async fn the_job_card_is_on_http_rpc_and_events_with_on_air_fields_only() {
    let r = rig(bench_titles(), BenchConfig::default(), Whitelist::default());
    let mut events = r.api.state.events.subscribe();
    // Nothing on the bench yet.
    let overlay = role("overlay", &["events:read", "data:read"]);
    let got = rpc(&r.api, &overlay, "bench.job", json!({})).await;
    assert_eq!(got["result"], json!({"job": null}), "{got}");

    feed(&r.data);
    r.data
        .set("job.fault", json!("No power after a drop"), "api")
        .unwrap();
    let got = rpc(&r.api, &overlay, "bench.job", json!({})).await;
    let job = &got["result"]["job"];
    assert_eq!(job["device"], "iPhone 12");
    assert_eq!(job["status"], "waiting_on_parts");
    assert_eq!(job["status_label"], "Waiting on parts");
    assert_eq!(job["fault"], "No power after a drop");
    assert!(!got.to_string().contains("Jo Bloggs"), "{got}");

    // Each change to the card is a `bench.job` event the overlay hears; a change to
    // something off the card (a meter, the customer) isn't.
    let mut jobs = Vec::new();
    while let Ok(e) = events.try_recv() {
        if e.event == "bench.job" {
            assert!(crate::ws::for_role(&e, &overlay).is_some());
            assert!(crate::ws::for_role(&e, &role("x", &["state:read"])).is_none());
            jobs.push(e.data);
        }
    }
    assert!(!jobs.is_empty());
    assert_eq!(jobs.last().unwrap(), &got["result"]);
    r.data
        .set("psu.voltage", json!("5.00 V"), "benchhud")
        .unwrap();
    r.data.set("job.customer", json!("Someone"), "api").unwrap();
    while let Ok(e) = events.try_recv() {
        assert_ne!(e.event, "bench.job", "{:?}", e.data);
    }
    r.data.set("job.status", json!("done"), "benchhud").unwrap();
    let e = std::iter::from_fn(|| events.try_recv().ok())
        .find(|e| e.event == "bench.job")
        .unwrap();
    assert_eq!(e.data["job"]["status"], "fixed");

    // Over HTTP too.
    let res = r
        .api
        .router()
        .oneshot(Request::get("/bench/job").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["job"]["status"], "fixed");

    // A token without data:read can't read it.
    let got = rpc(&r.api, &role("x", &["state:read"]), "bench.job", json!({})).await;
    assert_eq!(got["error"]["code"], 403);
}

#[tokio::test]
async fn meter_commands_answer_from_the_feed_on_a_bench_stream() {
    let r = rig(bench_titles(), BenchConfig::default(), Whitelist::default());
    feed(&r.data);
    assert_eq!(
        ask(&r.api, "twitch", "a", "!volts").await.unwrap(),
        "twitch: @a PSU 12.00 V · DMM 3.301 V"
    );
    assert_eq!(
        ask(&r.api, "youtube", "b", "!amps").await.unwrap(),
        "youtube: @b PSU 0.512 A"
    );
    assert_eq!(
        ask(&r.api, "youtube", "b", "!temp").await.unwrap(),
        "youtube: @b board 41.2 °C"
    );
    // The same command again on Twitch is cooling down.
    assert_eq!(
        ask(&r.api, "twitch", "c", "!volts").await.unwrap_err(),
        "Cooldown"
    );
    // The titles were read once and kept.
    assert_eq!(r.info.asked.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn no_bench_in_the_title_no_answer_until_the_title_changes() {
    let r = rig(
        json!({"twitch": {"title": "DJ set"}, "youtube": {"error": "not signed in"}}),
        BenchConfig::default(),
        Whitelist::default(),
    );
    feed(&r.data);
    assert_eq!(
        ask(&r.api, "twitch", "a", "!volts").await.unwrap_err(),
        "NotABenchStream"
    );
    // YouTube can't be read, so it goes by Twitch's title: still not a bench stream.
    assert_eq!(
        ask(&r.api, "youtube", "a", "!volts").await.unwrap_err(),
        "NotABenchStream"
    );
    // Setting the title through the API is seen at once, without asking again.
    let got = rpc(
        &r.api,
        &Role::admin(),
        "stream-info.set",
        json!({"twitch": {"title": "BENCH: Switch no HDMI"}}),
    )
    .await;
    assert!(got["error"].is_null(), "{got}");
    let asked = r.info.asked.load(Ordering::Relaxed);
    assert!(ask(&r.api, "twitch", "a", "!volts").await.is_ok());
    assert!(ask(&r.api, "youtube", "a", "!volts").await.is_ok());
    assert_eq!(r.info.asked.load(Ordering::Relaxed), asked);
}

/// Off air, YouTube's title is empty until one's set for the next go-live (#940).
#[tokio::test]
async fn an_empty_youtube_title_goes_by_twitchs() {
    let r = rig(
        json!({"twitch": {"title": "BENCH: Switch no HDMI"}, "youtube": {"title": "", "pending": true}}),
        BenchConfig::default(),
        Whitelist::default(),
    );
    feed(&r.data);
    assert!(ask(&r.api, "youtube", "a", "!volts").await.is_ok());
}

#[tokio::test]
async fn only_whitelisted_readings_are_given() {
    // Only the PSU goes on air here.
    let r = rig(
        bench_titles(),
        BenchConfig::default(),
        Whitelist::new(["psu.*", "job.*"]),
    );
    feed(&r.data);
    assert_eq!(
        ask(&r.api, "twitch", "a", "!volts").await.unwrap(),
        "twitch: @a PSU 12.00 V"
    );
    assert_eq!(
        ask(&r.api, "twitch", "a", "!temp").await.unwrap(),
        "twitch: @a no live temp reading right now."
    );
}

#[tokio::test]
async fn a_command_in_chat_goes_back_out_through_the_chat_provider() {
    let r = rig(bench_titles(), BenchConfig::default(), Whitelist::default());
    feed(&r.data);
    let dx = role("duplexchat", &["chat:publish"]);
    for (text, roles) in [
        ("!volts", vec![]),
        ("!volts", vec![]),
        ("hello", vec!["moderator"]),
    ] {
        let got = rpc(
            &r.api,
            &dx,
            "chat.publish",
            json!({"event": "chat.message", "data": line("twitch", "a", text, &roles)}),
        )
        .await;
        assert_eq!(got["result"]["accepted"], true, "{got}");
    }
    // Answered in the background; once, the second one cooling down.
    for _ in 0..100 {
        if !r.api.state.bench_said.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let said = r.api.state.bench_said.lock().unwrap().clone();
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0].text, "@a PSU 12.00 V · DMM 3.301 V");
    // Chat never becomes a data key.
    assert!(r.data.all().keys().all(|k| !k.starts_with("chat")));
}

#[tokio::test]
async fn meters_off_means_no_answer_and_no_title_lookups() {
    let r = rig(
        bench_titles(),
        BenchConfig {
            meters: false,
            ..BenchConfig::default()
        },
        Whitelist::default(),
    );
    feed(&r.data);
    let dx = role("duplexchat", &["chat:publish"]);
    rpc(
        &r.api,
        &dx,
        "chat.publish",
        json!({"event": "chat.message", "data": line("twitch", "a", "!volts", &[])}),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(r.api.state.bench_said.lock().unwrap().is_empty());
    assert_eq!(r.info.asked.load(Ordering::Relaxed), 0);
}
