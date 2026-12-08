// SPDX-License-Identifier: AGPL-3.0-or-later
//! Ko-fi through `castwright-relay` into the hit list (#243), with the relay and the engine's
//! API both in this process on loopback. Ko-fi's posts are the recorded payloads in
//! `castwright-relay/tests/fixtures/kofi.json`; nothing here talks to ko-fi.com, and every
//! token is made up.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{Api, Controls};
use castwright_core::stream_events::Store;
use castwright_engine::relay::{Config, RelayClient, delivery};
use castwright_relay::Relay;
use serde_json::{Value, json};

const API_TOKEN: &str = "test-api-token";
const ENGINE_TOKEN: &str = "made-up-engine-token-0123456789";
const KOFI_TOKEN: &str = "made-up-verification-token";
const WAIT: Duration = Duration::from_secs(10);

struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("cw-relay-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Self(d)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(name: &str) -> Value {
    let all: Value = serde_json::from_str(include_str!(
        "../../castwright-relay/tests/fixtures/kofi.json"
    ))
    .unwrap();
    assert!(all[name].is_object(), "no fixture {name}");
    all[name].clone()
}

/// A relay on loopback, serving the queue in `dir`.
async fn relay(dir: &std::path::Path) -> (Relay, SocketAddr) {
    let mut cfg = castwright_relay::Config::new(dir, ENGINE_TOKEN);
    cfg.kofi_token = Some(KOFI_TOKEN.into());
    cfg.ping = Duration::from_millis(200);
    let relay = Relay::open(cfg).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = relay.router();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (relay, addr)
}

/// Posts `data` as Ko-fi does: a form with one `data` field of JSON. The HTTP status.
async fn post_kofi(addr: SocketAddr, data: Value) -> u16 {
    tokio::task::spawn_blocking(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        agent
            .post(&format!("http://{addr}/hooks/kofi"))
            .send_form([("data", data.to_string())])
            .unwrap()
            .status()
            .as_u16()
    })
    .await
    .unwrap()
}

/// The engine's API over a stream events store, on loopback.
async fn engine_api(dir: &std::path::Path, live: bool) -> (Api, Arc<Mutex<Store>>, SocketAddr) {
    let mut store = Store::open(dir).unwrap();
    if live {
        store.open_session(1).unwrap();
    }
    let store = Arc::new(Mutex::new(store));
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            token: Some(API_TOKEN.into()),
            stream_events: Some(store.clone()),
            ..Controls::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (api, store, addr)
}

/// The relay client, wired as the engine's `run` wires it.
fn client(api: &Api, relay: SocketAddr, token: &str) -> RelayClient {
    let cfg = Config {
        url: Some(format!("ws://{relay}/engine")),
        backoff: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        wait_ready: Duration::from_millis(100),
        retry_later: Duration::from_millis(100),
        quiet: Duration::from_secs(5),
        ..Config::default()
    };
    let token = token.to_string();
    let recorder = api.clone();
    let c = RelayClient::new();
    c.spawn(
        cfg,
        Arc::new(move || Ok(Some(token.clone()))),
        Arc::new(move |e| delivery(recorder.record_stream_event(e))),
    );
    c
}

/// The hit list: `GET /stream-events` on the engine's API.
async fn hit_list(addr: SocketAddr) -> Vec<Value> {
    tokio::task::spawn_blocking(move || {
        let mut r = ureq::get(&format!("http://{addr}/stream-events"))
            .header("Authorization", &format!("Bearer {API_TOKEN}"))
            .call()
            .unwrap();
        let v: Value = r.body_mut().read_json().unwrap();
        v["events"].as_array().cloned().unwrap_or_default()
    })
    .await
    .unwrap()
}

async fn until<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    let end = tokio::time::Instant::now() + WAIT;
    while !f().await {
        assert!(
            tokio::time::Instant::now() < end,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn ids(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .map(|e| e["platform_id"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kofi_webhook_reaches_the_hit_list_through_the_relay() {
    let (rd, ed) = (TempDir::new("hit-relay"), TempDir::new("hit-engine"));
    let (relay, raddr) = relay(&rd.0).await;
    let (api, _store, eaddr) = engine_api(&ed.0, true).await;
    let c = client(&api, raddr, ENGINE_TOKEN);
    until("the relay socket", || {
        let s = c.status();
        async move { s.state == "live" }
    })
    .await;

    assert_eq!(post_kofi(raddr, fixture("donation")).await, 200);
    assert_eq!(post_kofi(raddr, fixture("private")).await, 200);
    assert_eq!(post_kofi(raddr, fixture("subscription")).await, 200);
    // Ko-fi retries a post it didn't hear back about: taken once.
    assert_eq!(post_kofi(raddr, fixture("donation")).await, 200);

    until("three events on the hit list", || async {
        hit_list(eaddr).await.len() == 3
    })
    .await;
    let events = hit_list(eaddr).await;
    assert_eq!(
        ids(&events),
        [
            "kofi:00000000-1111-2222-3333-444444444444",
            "kofi:aaaaaaaa-0000-4000-8000-000000000002",
            "kofi:aaaaaaaa-0000-4000-8000-000000000003",
        ]
    );
    let d = &events[0];
    assert_eq!(
        (d["platform"].as_str(), d["kind"].as_str()),
        (Some("external"), Some("donation"))
    );
    assert_eq!(d["user"]["display"], "Ko-fi Team");
    assert_eq!(d["message"], "Good luck with the integration!");
    let p = &events[1];
    assert_eq!(p["user"]["display"], "Anonymous");
    assert_eq!(p["user"]["anonymous"], true);
    assert!(p.get("message").is_none_or(Value::is_null));
    assert_eq!(events[2]["kind"], "member");

    until("the relay to let them go", || {
        let n = relay.held();
        async move { n == 0 }
    })
    .await;
    assert_eq!(c.status().events, 3);
    // The queue file never holds a token or an e-mail address.
    let disk = std::fs::read_to_string(rd.0.join("queue.json")).unwrap();
    assert!(!disk.contains(KOFI_TOKEN) && !disk.contains("@example.com"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_verification_token_or_engine_token_is_refused() {
    let rd = TempDir::new("refused");
    let (relay, raddr) = relay(&rd.0).await;
    let mut forged = fixture("donation");
    forged["verification_token"] = "guessed".into();
    assert_eq!(post_kofi(raddr, forged).await, 401);
    let mut none = fixture("donation");
    none.as_object_mut().unwrap().remove("verification_token");
    assert_eq!(post_kofi(raddr, none).await, 401);
    assert_eq!(relay.held(), 0, "nothing refused is held");

    // An engine with the wrong token waits for a new one, and gets nothing.
    let ed = TempDir::new("refused-engine");
    let (api, _store, eaddr) = engine_api(&ed.0, true).await;
    assert_eq!(post_kofi(raddr, fixture("donation")).await, 200);
    let c = client(&api, raddr, "not-the-engine-token-at-all");
    until("the refusal", || {
        let s = c.status();
        async move { s.state == "waiting" && s.message.is_some_and(|m| m.contains("refused")) }
    })
    .await;
    assert!(hit_list(eaddr).await.is_empty());
    assert_eq!(relay.held(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_held_while_the_engine_is_down_are_delivered_once_when_it_connects() {
    let (rd, ed) = (TempDir::new("held-relay"), TempDir::new("held-engine"));
    // The engine is down: Ko-fi posts to the relay, which then restarts from its queue file.
    {
        let (relay, raddr) = relay(&rd.0).await;
        assert_eq!(post_kofi(raddr, fixture("donation")).await, 200);
        assert_eq!(post_kofi(raddr, fixture("shop_order")).await, 200);
        assert_eq!(relay.held(), 2);
    }
    let (relay, raddr) = relay(&rd.0).await;
    assert_eq!(relay.held(), 2, "the queue survived the restart");

    let (api, _store, eaddr) = engine_api(&ed.0, true).await;
    let first = client(&api, raddr, ENGINE_TOKEN);
    until("both held events", || async {
        hit_list(eaddr).await.len() == 2
    })
    .await;
    until("the acks", || {
        let n = relay.held();
        async move { n == 0 }
    })
    .await;

    // The engine reconnects (a second client replaces the first): nothing comes twice.
    let second = client(&api, raddr, ENGINE_TOKEN);
    until("the second socket", || {
        let s = second.status();
        async move { s.state == "live" }
    })
    .await;
    assert_eq!(post_kofi(raddr, fixture("subscription")).await, 200);
    until("the new one", || async { hit_list(eaddr).await.len() == 3 }).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let events = hit_list(eaddr).await;
    assert_eq!(
        ids(&events),
        [
            "kofi:00000000-1111-2222-3333-444444444444",
            "kofi:aaaaaaaa-0000-4000-8000-000000000004",
            "kofi:aaaaaaaa-0000-4000-8000-000000000003",
        ]
    );
    let shop = &events[1];
    assert_eq!(shop["kind"], "donation");
    assert_eq!(shop["amount"]["currency"], "GBP");
    assert_eq!(first.status().events + second.status().events, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tip_that_arrives_off_air_waits_for_the_show() {
    let (rd, ed) = (TempDir::new("offair-relay"), TempDir::new("offair-engine"));
    let (relay, raddr) = relay(&rd.0).await;
    let (api, store, eaddr) = engine_api(&ed.0, false).await;
    let c = client(&api, raddr, ENGINE_TOKEN);
    assert_eq!(post_kofi(raddr, fixture("donation")).await, 200);
    until("the tip held for later", || {
        let s = c.status();
        async move { s.later == 1 }
    })
    .await;
    assert_eq!(relay.held(), 1, "not acked while off air");

    store.lock().unwrap().open_session(1).unwrap();
    until("the tip on the hit list", || async {
        hit_list(eaddr).await.len() == 1
    })
    .await;
    until("the ack", || {
        let n = relay.held();
        async move { n == 0 }
    })
    .await;
    let s = c.status();
    assert_eq!((s.events, s.later, s.dropped), (1, 0, 0));
}
