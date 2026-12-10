// SPDX-License-Identifier: AGPL-3.0-or-later
//! The StreamElements tips client (#227) against a fake socket.io server on localhost, fed
//! the frames in `fixtures/streamelements.json`. Nothing here talks to streamelements.com, and
//! the tokens are made up. The keyring is an in-memory one; nothing reaches the system's.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_core::stream_events::{Amount, Kind, Platform, Recorded, Store, StreamEvent};
use castwright_engine::secrets::{self, MemoryStore, PLATFORMS_OFF, SignIns};
use castwright_engine::streamelements::{
    Config, KEYRING_ACCOUNT, StreamElements, Token, TokenSource, store_token, stored_token,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

const WAIT: Duration = Duration::from_secs(10);

fn fixture(name: &str) -> String {
    static ALL: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let all = ALL.get_or_init(|| {
        serde_json::from_str(include_str!("fixtures/streamelements.json")).unwrap()
    });
    let frame = &all[name];
    assert!(frame.is_array(), "no fixture {name}");
    format!("42{frame}")
}

/// What the fake does on one connection, after the handshake.
#[derive(Clone)]
enum Step {
    Send(String),
    Sleep(u64),
    /// Drop the socket without a word.
    Close,
    /// Stop pinging and stop answering pings: the server is still there, but dead.
    Silence,
}

use Step::*;

/// A fake `realtime.streamelements.com`.
#[derive(Default)]
struct Seen {
    connections: AtomicUsize,
    /// `(method, token)` of each `authenticate`.
    auths: Mutex<Vec<(String, String)>>,
    /// Pongs the client sent back to the server's pings (Engine.IO 4).
    pongs: AtomicUsize,
    /// Pings the client sent (Engine.IO 3).
    client_pings: AtomicUsize,
}

struct Fake {
    base_url: String,
    seen: Arc<Seen>,
}

/// Serves Engine.IO `eio`; connection `n` runs `scripts[n]` (the last one for later ones). A
/// token of `refused` gets `unauthorized`.
async fn fake(eio: u8, scripts: Vec<Vec<Step>>) -> Fake {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("ws://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Seen::default());
    let s = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let n = s.connections.fetch_add(1, Ordering::SeqCst);
            let script = scripts[n.min(scripts.len() - 1)].clone();
            tokio::spawn(serve(tcp, eio, script, s.clone()));
        }
    });
    Fake { base_url, seen }
}

async fn serve(tcp: tokio::net::TcpStream, eio: u8, script: Vec<Step>, seen: Arc<Seen>) {
    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
        return;
    };
    let text = |s: &str| Message::Text(s.to_string().into());
    let open = r#"0{"sid":"fake","upgrades":[],"pingInterval":150,"pingTimeout":150}"#;
    if ws.send(text(open)).await.is_err() {
        return;
    }
    if eio == 3 {
        // socket.io 2 connects the default namespace itself.
        let _ = ws.send(text("40")).await;
    }
    // The handshake: `40` (v4), then `authenticate`.
    let refused = loop {
        let Some(Ok(Message::Text(t))) = ws.next().await else {
            return;
        };
        if t.as_str() == "40" && eio >= 4 {
            let _ = ws.send(text(r#"40{"sid":"ns"}"#)).await;
        } else if let Some(body) = t.as_str().strip_prefix("42") {
            let v: Value = serde_json::from_str(body).unwrap();
            assert_eq!(v[0], "authenticate");
            let (m, tok) = (
                v[1]["method"].as_str().unwrap(),
                v[1]["token"].as_str().unwrap(),
            );
            seen.auths.lock().unwrap().push((m.into(), tok.into()));
            let refused = tok == "refused";
            let answer = if refused {
                r#"42["unauthorized",{"message":"invalid token"}]"#
            } else {
                r#"42["authenticated",{"clientId":"c1","channelId":"fake-channel","project":"realtime","message":"successfully connected"}]"#
            };
            let _ = ws.send(text(answer)).await;
            break refused;
        } else if t.as_str() == "2" {
            let _ = ws.send(text("3")).await;
        }
    };
    let mut steps = if refused {
        Vec::new().into_iter()
    } else {
        script.into_iter()
    };
    let mut silent = false;
    let mut ping = tokio::time::interval(Duration::from_millis(100));
    let mut step_at = tokio::time::Instant::now();
    loop {
        tokio::select! {
            m = ws.next() => match m {
                Some(Ok(Message::Text(t))) if !silent => match t.as_str() {
                    "2" => {
                        seen.client_pings.fetch_add(1, Ordering::SeqCst);
                        let _ = ws.send(text("3")).await;
                    }
                    "3" => {
                        seen.pongs.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                },
                Some(Ok(_)) => {}
                _ => return,
            },
            _ = ping.tick(), if eio >= 4 && !silent => {
                let _ = ws.send(text("2")).await;
            }
            _ = tokio::time::sleep_until(step_at) => match steps.next() {
                Some(Send(f)) => { let _ = ws.send(text(&f)).await; }
                Some(Sleep(ms)) => step_at = tokio::time::Instant::now() + Duration::from_millis(ms),
                Some(Close) => return,
                Some(Silence) => silent = true,
                None => step_at = tokio::time::Instant::now() + Duration::from_secs(3600),
            },
        }
    }
}

fn config(fake: &Fake, eio: u8) -> Config {
    Config {
        base_url: fake.base_url.clone(),
        eio,
        test_currency: "CAD".into(),
        backoff: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        wait_ready: Duration::from_millis(100),
        handshake_timeout: Duration::from_secs(3),
        ..Config::default()
    }
}

fn token(t: &str) -> TokenSource {
    let t = Token::new(None, t).unwrap();
    Arc::new(move || Ok(Some(t.clone())))
}

type Got = Arc<Mutex<Vec<StreamEvent>>>;

fn start(cfg: Config, tokens: TokenSource) -> (StreamElements, Got) {
    let client = StreamElements::new();
    let got: Got = Arc::default();
    let g = got.clone();
    client.spawn(cfg, tokens, Arc::new(move |e| g.lock().unwrap().push(e)));
    (client, got)
}

async fn until(what: &str, f: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !f() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn money(e: &StreamEvent) -> (u64, &str) {
    match &e.amount {
        Some(Amount::Money { micros, currency }) => (*micros, currency),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tips_and_test_tips_are_kept_and_twitch_copies_are_ignored() {
    let script = [
        "twitch_follow",
        "twitch_sub",
        "twitch_cheer",
        "session_update",
        "tip",
        "tip_again",
        "tip_eur",
        "test_tip",
        "test_follow",
    ]
    .map(|f| Send(fixture(f)))
    .to_vec();
    let fake = fake(4, vec![script]).await;
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJjaGFubmVsIjoiZmFrZSJ9.ZmFrZS1zaWc";
    let (client, got) = start(config(&fake, 4), token(jwt));

    until("four tips", || got.lock().unwrap().len() == 4).await;
    until("the follow test to be ignored too", || {
        client.status().ignored == 4
    })
    .await;
    until("a pong", || fake.seen.pongs.load(Ordering::SeqCst) > 0).await;

    let s = client.status();
    assert_eq!(s.state, "live");
    assert_eq!(s.channel.as_deref(), Some("fake-channel"));
    assert!(s.signed_in);
    assert_eq!((s.tips, s.tests, s.restarts), (3, 1, 0));
    assert_eq!(
        *fake.seen.auths.lock().unwrap(),
        [("jwt".to_string(), jwt.to_string())]
    );
    assert!(
        !client.status_json().to_string().contains("eyJ"),
        "the token never reaches status"
    );

    let got = got.lock().unwrap().clone();
    for e in &got {
        assert_eq!((e.platform, e.kind), (Platform::External, Kind::Donation));
        e.validate().unwrap();
    }
    let tip = &got[0];
    assert_eq!(tip.user.display, "SaraRira");
    assert_eq!(money(tip), (4_100_000, "USD"));
    assert_eq!(tip.usd_cents, Some(410));
    assert_eq!(tip.message.as_deref(), Some("for the coffee fund"));
    assert_eq!(tip.at, "2026-12-07T05:02:43.949Z");
    assert!(!tip.test);
    assert_eq!(money(&got[2]), (20_000_000, "EUR"));
    assert_eq!(got[2].message, None, "an empty message is no message");
    let test = &got[3];
    assert!(test.test);
    assert_eq!(
        money(test),
        (25_000_000, "CAD"),
        "a test tip takes the configured currency"
    );

    // Into a real store: the redelivered tip is dropped, and the test never counts.
    let dir = std::env::temp_dir().join(format!("cw-se-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut store = Store::open(&dir).unwrap();
    store.open_session(1).unwrap();
    let recorded: Vec<bool> = got
        .into_iter()
        .map(|e| matches!(store.record(e).unwrap(), Recorded::New(_)))
        .collect();
    assert_eq!(recorded, [true, false, true, true]);
    let t = &store.session().unwrap().totals;
    assert_eq!(t.counts.get(&Kind::Donation), Some(&2));
    assert_eq!(t.money.get("USD"), Some(&4_100_000));
    assert_eq!(t.money.get("EUR"), Some(&20_000_000));
    assert_eq!(t.money.get("CAD"), None);
    assert_eq!(t.counts.get(&Kind::Follow), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_socket_is_replaced_after_a_backoff() {
    let fake = fake(
        4,
        vec![
            vec![Send(fixture("tip")), Sleep(50), Close],
            vec![Send(fixture("tip_eur"))],
        ],
    )
    .await;
    let (client, got) = start(config(&fake, 4), token("oauth-token"));
    until("both tips", || got.lock().unwrap().len() == 2).await;
    until("live again", || client.status().state == "live").await;
    let s = client.status();
    assert_eq!((s.restarts, s.tips), (1, 2));
    assert_eq!(fake.seen.connections.load(Ordering::SeqCst), 2);
    let auths = fake.seen.auths.lock().unwrap().clone();
    assert_eq!(auths.len(), 2);
    assert!(auths.iter().all(|(m, _)| m == "oauth2"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_io_3_pings_and_a_silent_server_is_replaced() {
    let fake = fake(
        3,
        vec![
            vec![Send(fixture("tip")), Sleep(400), Silence],
            vec![Send(fixture("tip_eur"))],
        ],
    )
    .await;
    let (client, got) = start(config(&fake, 3), token("oauth-token"));
    until("both tips", || got.lock().unwrap().len() == 2).await;
    assert!(fake.seen.client_pings.load(Ordering::SeqCst) >= 1);
    until("live again", || client.status().state == "live").await;
    assert_eq!(client.status().restarts, 1);
    assert_eq!(fake.seen.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_never_answers_leaves_the_client_offline_and_retrying() {
    // A port nobody listens on.
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("ws://{}", free.local_addr().unwrap());
    drop(free);
    let cfg = Config {
        base_url,
        backoff: Duration::from_millis(20),
        backoff_max: Duration::from_millis(40),
        ..Config::default()
    };
    let (client, got) = start(cfg, token("oauth-token"));
    until("two restarts", || client.status().restarts >= 2).await;
    let s = client.status();
    assert!(matches!(s.state, "offline" | "connecting"), "{s:?}");
    assert!(got.lock().unwrap().is_empty());
}

/// The keyring is process-wide: this is the one test here that uses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_token_follows_the_keyring_service_and_a_refused_one_waits_for_a_new_one() {
    let store = Arc::new(MemoryStore::default());
    // The show engine's token, under the default service: a test engine never uses it.
    store.seed(
        "castwright",
        KEYRING_ACCOUNT,
        r#"{"method":"jwt","token":"show-token"}"#,
    );
    secrets::use_store(store.clone());

    // Platforms off: nothing read, nothing written.
    secrets::use_sign_ins(SignIns::from_vars(None, Some("off")).unwrap());
    assert_eq!(stored_token().unwrap_err(), PLATFORMS_OFF);
    let t = Token::new(None, "anything").unwrap();
    assert_eq!(store_token(&t).unwrap_err(), PLATFORMS_OFF);
    assert!(store.log().is_empty(), "{:?}", store.log());

    // Another service: nothing stored there yet, so the client waits.
    secrets::use_sign_ins(SignIns::from_vars(Some("castwright-test"), None).unwrap());
    assert_eq!(stored_token().unwrap(), None);
    let fake = fake(4, vec![vec![Send(fixture("tip"))]]).await;
    let (client, got) = start(config(&fake, 4), Arc::new(stored_token));
    until("waiting", || client.status().state == "waiting").await;
    assert!(!client.status().signed_in);
    assert!(
        client
            .status()
            .message
            .unwrap()
            .contains("streamelements-login")
    );

    // A token SE refuses: tried once, then left alone until a new one is stored.
    store_token(&Token::new(Some("jwt"), "refused").unwrap()).unwrap();
    until("the refusal, and waiting", || {
        let s = client.status();
        s.state == "waiting" && s.message.is_some_and(|m| m.contains("refused"))
    })
    .await;
    // Then left alone: no second try.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(fake.seen.connections.load(Ordering::SeqCst), 1);
    assert_eq!(client.status().state, "waiting");

    store_token(&Token::new(Some("apikey"), "good-token").unwrap()).unwrap();
    until("the tip", || got.lock().unwrap().len() == 1).await;
    assert_eq!(client.status().state, "live");
    assert_eq!(
        *fake.seen.auths.lock().unwrap(),
        [
            ("jwt".to_string(), "refused".to_string()),
            ("apikey".to_string(), "good-token".to_string())
        ]
    );
    // Every keyring access was under the test service; the show's token is untouched.
    assert!(
        store
            .log()
            .iter()
            .all(|(_, service, account)| service == "castwright-test" && account == KEYRING_ACCOUNT),
        "{:?}",
        store.log()
    );
    assert_eq!(
        store.peek("castwright", KEYRING_ACCOUNT).as_deref(),
        Some(r#"{"method":"jwt","token":"show-token"}"#)
    );
}
