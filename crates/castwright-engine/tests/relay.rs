// SPDX-License-Identifier: AGPL-3.0-or-later
//! Ko-fi (#243), Buy Me a Coffee (#244) and Patreon (#434) through `castwright-relay` into the
//! hit list, with the relay and the engine's API both in this process on loopback. The posts
//! are the payloads in `castwright-relay/tests/fixtures/{kofi,bmac,patreon}.json`; nothing here
//! talks to ko-fi.com, buymeacoffee.com or patreon.com, and every token and secret is made up.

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
const BMAC_SECRET: &str = "made-up-bmac-signing-secret";
const PATREON_SECRET: &str = "made-up-patreon-webhook-secret";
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

fn bmac_fixture(name: &str) -> Value {
    let all: Value = serde_json::from_str(include_str!(
        "../../castwright-relay/tests/fixtures/bmac.json"
    ))
    .unwrap();
    assert!(all[name].is_object(), "no fixture {name}");
    all[name].clone()
}

/// A relay on loopback, serving the queue in `dir`.
async fn relay(dir: &std::path::Path) -> (Relay, SocketAddr) {
    let mut cfg = castwright_relay::Config::new(dir, ENGINE_TOKEN);
    cfg.kofi_token = Some(KOFI_TOKEN.into());
    cfg.bmac_secret = Some(BMAC_SECRET.into());
    cfg.patreon_secret = Some(PATREON_SECRET.into());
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

/// Posts `body` as BMAC does: raw JSON, signed with `secret` in `x-signature-sha256` (no
/// header when `None`). The HTTP status.
async fn post_bmac(addr: SocketAddr, body: Value, secret: Option<&str>) -> u16 {
    let body = serde_json::to_vec(&body).unwrap();
    let sig = secret.map(|s| castwright_relay::bmac::sign(&body, s));
    tokio::task::spawn_blocking(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let mut req = agent
            .post(&format!("http://{addr}/hooks/bmac"))
            .header("Content-Type", "application/json");
        if let Some(sig) = sig {
            req = req.header("x-signature-sha256", &sig);
        }
        req.send(&body[..]).unwrap().status().as_u16()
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
        Arc::new(move |e, alert| {
            delivery(if alert {
                recorder.record_stream_event(e)
            } else {
                recorder.record_stream_event_quietly(e)
            })
        }),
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
    // Each socket counts an event after storing it: wait for the counts too. Delivery is at
    // least once: the two clients keep replacing each other at the relay, and an ack sent on
    // a socket that was just replaced is never read, so the relay sends that event again. The
    // store keeps the repeat as the event it has, and the client counts it under `repeats`:
    // `events` is each tip once, whichever socket brought it.
    until("the counts", || {
        let n = first.status().events + second.status().events;
        async move { n >= 3 }
    })
    .await;
    // Then nothing more turns up.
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
async fn an_event_the_relay_sends_again_is_acked_as_a_repeat_not_a_new_tip() {
    // The relay resends an event whose ack it didn't read. Two relays holding the same tip
    // make that happen on cue: the second sends what the first already delivered.
    let (r1, r2, ed) = (
        TempDir::new("repeat-relay-1"),
        TempDir::new("repeat-relay-2"),
        TempDir::new("repeat-engine"),
    );
    let (relay1, raddr1) = relay(&r1.0).await;
    let (relay2, raddr2) = relay(&r2.0).await;
    assert_eq!(post_kofi(raddr1, fixture("donation")).await, 200);
    assert_eq!(post_kofi(raddr2, fixture("donation")).await, 200);
    let (api, _store, eaddr) = engine_api(&ed.0, true).await;

    let first = client(&api, raddr1, ENGINE_TOKEN);
    until("the first ack", || {
        let n = relay1.held();
        async move { n == 0 }
    })
    .await;
    let s = first.status();
    assert_eq!((s.events, s.repeats), (1, 0));

    let again = client(&api, raddr2, ENGINE_TOKEN);
    until("the repeat's ack", || {
        let n = relay2.held();
        async move { n == 0 }
    })
    .await;
    let s = again.status();
    assert_eq!((s.events, s.repeats, s.dropped), (0, 1, 0));
    assert_eq!(hit_list(eaddr).await.len(), 1);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bmac_webhook_reaches_the_hit_list_through_the_relay() {
    let (rd, ed) = (TempDir::new("bmac-relay"), TempDir::new("bmac-engine"));
    let (relay, raddr) = relay(&rd.0).await;
    let (api, store, eaddr) = engine_api(&ed.0, true).await;
    let c = client(&api, raddr, ENGINE_TOKEN);
    until("the relay socket", || {
        let s = c.status();
        async move { s.state == "live" }
    })
    .await;

    let ok = |name: &'static str| post_bmac(raddr, bmac_fixture(name), Some(BMAC_SECRET));
    assert_eq!(ok("donation").await, 200);
    assert_eq!(ok("private").await, 200);
    assert_eq!(ok("membership").await, 200);
    // BMAC retries a post it didn't hear back about, with a new `event_id` and `attempt`:
    // taken once.
    let mut retry = bmac_fixture("donation");
    retry["event_id"] = 9999.into();
    retry["attempt"] = 2.into();
    assert_eq!(post_bmac(raddr, retry, Some(BMAC_SECRET)).await, 200);
    assert_eq!(ok("refund").await, 200);
    assert_eq!(ok("cancelled").await, 200);
    // An event type the hit list doesn't show is answered, so BMAC keeps the webhook on.
    let mut other = bmac_fixture("donation");
    other["type"] = "extra_purchase.created".into();
    assert_eq!(post_bmac(raddr, other, Some(BMAC_SECRET)).await, 200);

    until("five events on the hit list", || async {
        hit_list(eaddr).await.len() == 5
    })
    .await;
    let events = hit_list(eaddr).await;
    assert_eq!(
        ids(&events),
        [
            "bmac:donation.created:98765",
            "bmac:donation.created:98766",
            "bmac:membership.started:4321",
            "bmac:donation.refunded:98765",
            "bmac:membership.cancelled:4321",
        ]
    );
    let d = &events[0];
    assert_eq!(
        (d["platform"].as_str(), d["kind"].as_str()),
        (Some("external"), Some("donation"))
    );
    assert_eq!(d["user"]["display"], "Alex");
    assert_eq!(d["message"], "Keep up the great work!");
    assert_eq!(d["amount"]["micros"], 15_000_000);
    let p = &events[1];
    assert_eq!(p["user"]["display"], "Anonymous");
    assert_eq!(p["user"]["anonymous"], true);
    assert!(p.get("message").is_none_or(Value::is_null));
    assert_eq!(events[2]["kind"], "member");
    assert_eq!(events[2]["amount"]["tier"], "Gold supporter");
    // The refund and the cancellation are notes: on the list, flagged, never counted.
    for (e, note) in [
        (&events[3], "Refunded"),
        (&events[4], "Membership cancelled"),
    ] {
        assert_eq!(e["refund"], true);
        assert_eq!(e["message"], note);
    }
    {
        let store = store.lock().unwrap();
        let t = &store.session().unwrap().totals;
        assert_eq!(
            t.usd_cents,
            1500 + 1000,
            "the $15 tip and the $10 membership, once each"
        );
        assert_eq!(
            t.counts
                .get(&castwright_core::stream_events::Kind::Donation),
            Some(&2)
        );
        assert_eq!(
            t.counts.get(&castwright_core::stream_events::Kind::Member),
            Some(&1)
        );
    }

    until("the relay to let them go", || {
        let n = relay.held();
        async move { n == 0 }
    })
    .await;
    assert_eq!(c.status().events, 5);
    // The queue file never holds the secret, an e-mail address or a Stripe id.
    let disk = std::fs::read_to_string(rd.0.join("queue.json")).unwrap();
    assert!(!disk.contains(BMAC_SECRET) && !disk.contains("@example.com"));
    assert!(!disk.contains("pi_3Q") && !disk.contains("sub_1X"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bmac_dashboard_test_is_shown_but_not_counted() {
    let (rd, ed) = (
        TempDir::new("bmac-test-relay"),
        TempDir::new("bmac-test-engine"),
    );
    let (_relay, raddr) = relay(&rd.0).await;
    let (api, store, eaddr) = engine_api(&ed.0, true).await;
    let _c = client(&api, raddr, ENGINE_TOKEN);
    assert_eq!(
        post_bmac(raddr, bmac_fixture("test_donation"), Some(BMAC_SECRET)).await,
        200
    );
    until("the test on the hit list", || async {
        hit_list(eaddr).await.len() == 1
    })
    .await;
    let e = &hit_list(eaddr).await[0];
    assert_eq!(e["test"], true);
    assert_eq!(e["user"]["display"], "Test Supporter");
    assert_eq!(store.lock().unwrap().session().unwrap().totals.usd_cents, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_bmac_signature_is_refused() {
    let rd = TempDir::new("bmac-refused");
    let (relay, raddr) = relay(&rd.0).await;
    let body = bmac_fixture("donation");
    assert_eq!(post_bmac(raddr, body.clone(), None).await, 401, "unsigned");
    assert_eq!(
        post_bmac(raddr, body.clone(), Some("guessed-secret")).await,
        401,
        "signed with the wrong secret"
    );
    // Signed, then changed on the way: a bigger tip.
    let raw = serde_json::to_vec(&body).unwrap();
    let sig = castwright_relay::bmac::sign(&raw, BMAC_SECRET);
    let mut forged = body.clone();
    forged["data"]["amount"] = 1500.0.into();
    let status = tokio::task::spawn_blocking(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        agent
            .post(&format!("http://{raddr}/hooks/bmac"))
            .header("Content-Type", "application/json")
            .header("x-signature-sha256", &sig)
            .send(&serde_json::to_vec(&forged).unwrap()[..])
            .unwrap()
            .status()
            .as_u16()
    })
    .await
    .unwrap();
    assert_eq!(status, 401, "tampered");
    assert_eq!(relay.held(), 0, "nothing refused is held");

    // A relay without a BMAC secret doesn't take BMAC at all.
    let rd2 = TempDir::new("bmac-off");
    let mut cfg = castwright_relay::Config::new(&rd2.0, ENGINE_TOKEN);
    cfg.kofi_token = Some(KOFI_TOKEN.into());
    let off = Relay::open(cfg).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = off.router();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert_eq!(post_bmac(addr, body, Some(BMAC_SECRET)).await, 404);
}

fn patreon_fixture(name: &str) -> Value {
    let all: Value = serde_json::from_str(include_str!(
        "../../castwright-relay/tests/fixtures/patreon.json"
    ))
    .unwrap();
    assert!(all[name].is_object(), "no fixture {name}");
    all[name].clone()
}

/// Posts `body` as Patreon does: raw JSON, the trigger in `X-Patreon-Event`, signed with
/// `secret` in `X-Patreon-Signature`. The HTTP status.
async fn post_patreon(addr: SocketAddr, trigger: &str, body: Value, secret: &str) -> u16 {
    let body = serde_json::to_vec(&body).unwrap();
    let sig = castwright_relay::patreon::sign(&body, secret);
    let trigger = trigger.to_string();
    tokio::task::spawn_blocking(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        agent
            .post(&format!("http://{addr}/hooks/patreon"))
            .header("Content-Type", "application/json")
            .header("X-Patreon-Event", &trigger)
            .header("X-Patreon-Signature", &sig)
            .send(&body[..])
            .unwrap()
            .status()
            .as_u16()
    })
    .await
    .unwrap()
}

/// The engine's API with member alerts on and the alert queue paused, so queued alerts can
/// be counted.
async fn engine_api_with_alerts(dir: &std::path::Path) -> (Api, Arc<Mutex<Store>>, SocketAddr) {
    #[derive(serde::Deserialize)]
    struct W {
        alerts: castwright_core::alerts::AlertsConfig,
    }
    let alerts = toml::from_str::<W>("[alerts.kinds.member]\nenabled = true\n")
        .unwrap()
        .alerts;
    let store = Arc::new(Mutex::new(Store::open(dir).unwrap()));
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            token: Some(API_TOKEN.into()),
            stream_events: Some(store.clone()),
            alerts,
            ..Controls::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    alerts_call(addr, Some(json!({"pause": true}))).await;
    (api, store, addr)
}

/// `GET` (or `POST` with a body) `/stream-events/alerts` on the engine's API.
async fn alerts_call(addr: SocketAddr, body: Option<Value>) -> Value {
    tokio::task::spawn_blocking(move || {
        let url = format!("http://{addr}/stream-events/alerts");
        let auth = format!("Bearer {API_TOKEN}");
        let mut r = match body {
            Some(b) => ureq::post(&url)
                .header("Authorization", &auth)
                .send_json(b)
                .unwrap(),
            None => ureq::get(&url)
                .header("Authorization", &auth)
                .call()
                .unwrap(),
        };
        r.body_mut().read_json::<Value>().unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_patron_on_air_alerts_once_and_a_cancellation_is_a_note() {
    let (rd, ed) = (
        TempDir::new("patreon-relay"),
        TempDir::new("patreon-engine"),
    );
    let (relay, raddr) = relay(&rd.0).await;
    let (api, store, eaddr) = engine_api_with_alerts(&ed.0).await;
    store.lock().unwrap().open_session(1).unwrap();
    let c = client(&api, raddr, ENGINE_TOKEN);
    until("the relay socket", || {
        let s = c.status();
        async move { s.state == "live" }
    })
    .await;

    let create = patreon_fixture("pledge_create");
    assert_eq!(
        post_patreon(raddr, "members:pledge:create", create.clone(), "guessed").await,
        401
    );
    assert_eq!(
        post_patreon(
            raddr,
            "members:pledge:create",
            create.clone(),
            PATREON_SECRET
        )
        .await,
        200
    );
    // Patreon's retry, and `members:create` for the same patron: one new patron, one event.
    for trigger in ["members:pledge:create", "members:create"] {
        assert_eq!(
            post_patreon(raddr, trigger, create.clone(), PATREON_SECRET).await,
            200
        );
    }
    until("the pledge on the hit list", || async {
        hit_list(eaddr).await.len() == 1
    })
    .await;
    assert_eq!(
        post_patreon(
            raddr,
            "members:pledge:delete",
            patreon_fixture("pledge_delete"),
            PATREON_SECRET
        )
        .await,
        200
    );
    until("the cancellation", || async {
        hit_list(eaddr).await.len() == 2
    })
    .await;
    until("the relay to let them go", || {
        let n = relay.held();
        async move { n == 0 }
    })
    .await;

    let events = hit_list(eaddr).await;
    assert_eq!(
        ids(&events),
        [
            "patreon:create:0b1a2c3d-1111-4a4a-9b9b-000000000001",
            "patreon:delete:0b1a2c3d-1111-4a4a-9b9b-000000000001",
        ]
    );
    let m = &events[0];
    assert_eq!(
        (m["platform"].as_str(), m["kind"].as_str()),
        (Some("external"), Some("member"))
    );
    assert_eq!(m["user"]["display"], "Pat Ron");
    assert_eq!(m["amount"]["tier"], "Signed builds");
    assert_eq!(events[1]["refund"], true);
    assert_eq!(events[1]["message"], "Pledge cancelled");
    assert_eq!(
        alerts_call(eaddr, None).await["queued"],
        1,
        "the pledge alerts; the cancellation doesn't"
    );
    {
        let store = store.lock().unwrap();
        let t = &store.session().unwrap().totals;
        assert_eq!(t.usd_cents, 500, "the $5 pledge, once");
        assert_eq!(
            t.counts.get(&castwright_core::stream_events::Kind::Member),
            Some(&1)
        );
    }
    let disk = std::fs::read_to_string(rd.0.join("queue.json")).unwrap();
    assert!(!disk.contains(PATREON_SECRET) && !disk.contains("@example.com"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pledge_made_off_air_lands_on_the_hit_list_at_go_live_without_an_alert() {
    let (rd, ed) = (
        TempDir::new("patreon-offair-relay"),
        TempDir::new("patreon-offair-engine"),
    );
    let (relay, raddr) = relay(&rd.0).await;
    let (api, store, eaddr) = engine_api_with_alerts(&ed.0).await;
    let c = client(&api, raddr, ENGINE_TOKEN);
    // 3 a.m.: a new patron, and a Ko-fi subscription for comparison.
    assert_eq!(
        post_patreon(
            raddr,
            "members:pledge:create",
            patreon_fixture("pledge_create"),
            PATREON_SECRET
        )
        .await,
        200
    );
    assert_eq!(post_kofi(raddr, fixture("subscription")).await, 200);
    until("both held for the show", || {
        let s = c.status();
        async move { s.later == 2 }
    })
    .await;
    assert_eq!(relay.held(), 2, "not acked while off air");

    store.lock().unwrap().open_session(1).unwrap();
    until("both on the hit list", || async {
        hit_list(eaddr).await.len() == 2
    })
    .await;
    until("the acks", || {
        let n = relay.held();
        async move { n == 0 }
    })
    .await;
    let events = hit_list(eaddr).await;
    let mut got = ids(&events);
    got.sort();
    assert_eq!(
        got,
        [
            "kofi:aaaaaaaa-0000-4000-8000-000000000003",
            "patreon:create:0b1a2c3d-1111-4a4a-9b9b-000000000001",
        ]
    );
    // The Ko-fi sub alerts at go-live as tips always have; the overnight patron doesn't.
    let st = alerts_call(eaddr, None).await;
    assert_eq!(st["queued"], 1, "{st}");
    let shown = alerts_call(eaddr, Some(json!({"pause": false}))).await;
    let user = shown["current"]["user"].as_str().unwrap_or_default();
    assert_ne!(
        user, "Pat Ron",
        "the overnight patron never alerts: {shown}"
    );
    // Still counted: on the hit list, in the totals.
    assert_eq!(
        store
            .lock()
            .unwrap()
            .session()
            .unwrap()
            .totals
            .counts
            .get(&castwright_core::stream_events::Kind::Member),
        Some(&2)
    );
    assert_eq!(c.status().events, 2);
}

/// `POST /treats/menu` on the engine's API, as the booth's menu editor does.
async fn set_treat_menu(addr: SocketAddr, menu: Value) -> u16 {
    tokio::task::spawn_blocking(move || {
        ureq::post(&format!("http://{addr}/treats/menu"))
            .header("Authorization", &format!("Bearer {API_TOKEN}"))
            .config()
            .http_status_as_error(false)
            .build()
            .send_json(json!({ "menu": menu }))
            .unwrap()
            .status()
            .as_u16()
    })
    .await
    .unwrap()
}

/// The relay's public treat page.
async fn treat_page(addr: SocketAddr) -> String {
    tokio::task::spawn_blocking(move || {
        ureq::get(&format!("http://{addr}/treats"))
            .call()
            .unwrap()
            .body_mut()
            .read_to_string()
            .unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_booths_treat_menu_reaches_the_relays_page() {
    let (rd, ed) = (TempDir::new("treat-relay"), TempDir::new("treat-engine"));
    let (_relay, raddr) = relay(&rd.0).await;
    let menu = castwright_api::treats::TreatMenu::in_memory();
    let mut store = Store::open(&ed.0).unwrap();
    store.open_session(1).unwrap();
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            token: Some(API_TOKEN.into()),
            stream_events: Some(Arc::new(Mutex::new(store))),
            ..Controls::default()
        },
    )
    .with_treat_menu(menu.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let eaddr = listener.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let c = RelayClient::new();
    c.spawn(
        Config {
            url: Some(format!("ws://{raddr}/engine")),
            backoff: Duration::from_millis(50),
            backoff_max: Duration::from_millis(200),
            wait_ready: Duration::from_millis(100),
            quiet: Duration::from_secs(5),
            menu: Some(menu.subscribe()),
            ..Config::default()
        },
        Arc::new(|| Ok(Some(ENGINE_TOKEN.to_string()))),
        Arc::new(|_, _| delivery(Ok(Value::Null))),
    );
    until("the relay socket", || {
        let s = c.status();
        async move { s.state == "live" }
    })
    .await;
    assert!(treat_page(raddr).await.contains("No treats"));
    assert!(c.status().menu.is_empty(), "no menu yet, nothing sent");

    let good = json!({
        "title": "Treats for IamMrCupp",
        "inbox": "treats@example.com",
        "apps": [{"app": "doordash", "gift_card_url": "https://example.com/gift"}],
        "items": [{"id": "iced-latte", "app": "doordash", "restaurant": "Corner Coffee",
                   "name": "Iced latte", "price_cents": 900}]
    });
    assert_eq!(set_treat_menu(eaddr, good).await, 200);
    until("the menu saved at the relay", || {
        let s = c.status();
        async move { s.menu == "saved" }
    })
    .await;
    let page = treat_page(raddr).await;
    assert!(page.contains("Iced latte") && page.contains("treats@example.com"));

    // The engine takes the outline; the relay refuses the rest and keeps the old page.
    let mut bad = json!({"title": "Treats", "inbox": "not-an-address", "apps": [], "items": []});
    assert_eq!(set_treat_menu(eaddr, bad.clone()).await, 200);
    until("the relay's refusal", || {
        let s = c.status();
        async move { s.menu == "refused" }
    })
    .await;
    assert!(c.status().menu_error.unwrap().contains("email"));
    assert!(treat_page(raddr).await.contains("Iced latte"));
    // Not even the outline: refused by the engine, nothing sent.
    bad["items"] = json!("nope");
    assert_eq!(set_treat_menu(eaddr, bad).await, 400);
}
