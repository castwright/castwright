// SPDX-License-Identifier: AGPL-3.0-or-later
//! The Streamlabs tips client (#433) against a fake socket.io server on localhost, fed the
//! frames in `fixtures/streamlabs.json`. Nothing here talks to streamlabs.com, and the tokens
//! are made up. The keyring is an in-memory one; nothing reaches the system's.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_core::stream_events::{Amount, Kind, Platform, Recorded, Store, StreamEvent};
use castwright_engine::secrets::{self, MemoryStore, PLATFORMS_OFF, SignIns};
use castwright_engine::streamlabs::{
    Config, KEYRING_ACCOUNT, Streamlabs, Token, TokenSource, store_token, stored_token,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

const WAIT: Duration = Duration::from_secs(10);

fn fixture(name: &str) -> String {
    static ALL: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let all =
        ALL.get_or_init(|| serde_json::from_str(include_str!("fixtures/streamlabs.json")).unwrap());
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

/// A fake `sockets.streamlabs.com`.
#[derive(Default)]
struct Seen {
    connections: AtomicUsize,
    /// The `token` query of each connection.
    tokens: Mutex<Vec<String>>,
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
/// token of `refused` gets socket.io's connect error, as Streamlabs sends it.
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

/// The `token` query value, decoded.
fn token_of(query: &str) -> String {
    let raw = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("token="))
        .unwrap_or("");
    let mut out = Vec::new();
    let b = raw.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            out.push(u8::from_str_radix(&raw[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

async fn serve(tcp: tokio::net::TcpStream, eio: u8, script: Vec<Step>, seen: Arc<Seen>) {
    let query = Arc::new(Mutex::new(String::new()));
    let q = query.clone();
    let callback = move |req: &Request, resp: Response| {
        assert_eq!(req.uri().path(), "/socket.io/");
        *q.lock().unwrap() = req.uri().query().unwrap_or("").to_string();
        Ok(resp)
    };
    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(tcp, callback).await else {
        return;
    };
    let query = query.lock().unwrap().clone();
    assert!(query.contains(&format!("EIO={eio}")), "{query}");
    let token = token_of(&query);
    seen.tokens.lock().unwrap().push(token.clone());
    let refused = token == "refused";

    let text = |s: &str| Message::Text(s.to_string().into());
    let open = r#"0{"sid":"fake","upgrades":[],"pingInterval":150,"pingTimeout":150,"maxPayload":1000000}"#;
    if ws.send(text(open)).await.is_err() {
        return;
    }
    // The namespace: socket.io 2 connects it (or refuses) itself; 4 waits for the client's `40`.
    let connect = match (refused, eio) {
        (true, 3) => r#"44"Authentication error""#,
        (true, _) => r#"44{"message":"Authentication error"}"#,
        (false, 3) => "40",
        (false, _) => r#"40{"sid":"ns"}"#,
    };
    if eio >= 4 {
        loop {
            let Some(Ok(Message::Text(t))) = ws.next().await else {
                return;
            };
            if t.as_str() == "40" {
                break;
            }
        }
    }
    let _ = ws.send(text(connect)).await;
    let mut steps = if refused {
        // Streamlabs leaves a refused socket open; the client is the one to go.
        vec![Sleep(3_600_000)].into_iter()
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
    let t = Token::new(t).unwrap();
    Arc::new(move || Ok(Some(t.clone())))
}

type Got = Arc<Mutex<Vec<StreamEvent>>>;

fn start(cfg: Config, tokens: TokenSource) -> (Streamlabs, Got) {
    let client = Streamlabs::new();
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
async fn donations_and_test_donations_are_kept_and_relayed_events_are_ignored() {
    let script = [
        "twitch_follow",
        "twitch_sub",
        "twitch_bits",
        "youtube_superchat",
        "streamlabels",
        "donation",
        "alert_playing",
        "donation_again",
        "donation_eur",
        "test_donation",
    ]
    .map(|f| Send(fixture(f)))
    .to_vec();
    let fake = fake(4, vec![script]).await;
    // A socket token is a JWT; `+` and `/` would need encoding in the query.
    let secret = "eyJ0eXAiOiJKV1QifQ.eyJ0b2tlbiI6ImZha2UifQ.c2ln+/=";
    let (client, got) = start(config(&fake, 4), token(secret));

    until("four donations", || got.lock().unwrap().len() == 4).await;
    until("six ignored", || client.status().ignored == 6).await;
    until("a pong", || fake.seen.pongs.load(Ordering::SeqCst) > 0).await;

    let s = client.status();
    assert_eq!(s.state, "live");
    assert!(s.signed_in);
    assert_eq!((s.tips, s.tests, s.restarts), (3, 1, 0));
    assert_eq!(*fake.seen.tokens.lock().unwrap(), [secret.to_string()]);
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
    assert_eq!(tip.platform_id.as_deref(), Some("sl:96164121"));
    assert_eq!(tip.at, "2025-12-11T12:02:43Z");
    assert!(!tip.test);
    assert_eq!(money(&got[2]), (20_000_000, "EUR"));
    assert_eq!(got[2].message, None, "an empty message is no message");
    let test = &got[3];
    assert!(test.test);
    assert_eq!(test.user.display, "Tester");
    assert_eq!(
        money(test),
        (25_000_000, "CAD"),
        "a test donation without a currency takes the configured one"
    );

    // Into a real store: the redelivered donation is dropped, and the test never counts.
    let dir = std::env::temp_dir().join(format!("cw-sl-store-{}", std::process::id()));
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
    assert_eq!(t.counts.get(&Kind::Sub), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_socket_is_replaced_after_a_backoff() {
    let fake = fake(
        4,
        vec![
            vec![Send(fixture("donation")), Sleep(50), Close],
            vec![Send(fixture("donation_eur"))],
        ],
    )
    .await;
    let (client, got) = start(config(&fake, 4), token("socket-token"));
    until("both donations", || got.lock().unwrap().len() == 2).await;
    until("live again", || client.status().state == "live").await;
    let s = client.status();
    assert_eq!((s.restarts, s.tips), (1, 2));
    assert_eq!(fake.seen.connections.load(Ordering::SeqCst), 2);
    assert_eq!(
        *fake.seen.tokens.lock().unwrap(),
        ["socket-token", "socket-token"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_io_3_pings_and_a_silent_server_is_replaced() {
    let fake = fake(
        3,
        vec![
            vec![Send(fixture("donation")), Sleep(400), Silence],
            vec![Send(fixture("donation_eur"))],
        ],
    )
    .await;
    let (client, got) = start(config(&fake, 3), token("socket-token"));
    until("both donations", || got.lock().unwrap().len() == 2).await;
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
    let (client, got) = start(cfg, token("not-in-any-message"));
    until("two restarts", || client.status().restarts >= 2).await;
    let s = client.status();
    assert!(matches!(s.state, "offline" | "connecting"), "{s:?}");
    assert!(
        !client
            .status_json()
            .to_string()
            .contains("not-in-any-message"),
        "the token in the URL never reaches status"
    );
    assert!(got.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_token_on_engine_io_3_waits_too() {
    let fake = fake(3, vec![vec![Send(fixture("donation"))]]).await;
    let (client, got) = start(config(&fake, 3), token("refused"));
    until("the refusal", || {
        let s = client.status();
        s.state == "waiting"
            && s.message
                .is_some_and(|m| m.contains("Authentication error"))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(fake.seen.connections.load(Ordering::SeqCst), 1);
    assert!(got.lock().unwrap().is_empty());
}

/// The keyring is process-wide: this is the one test here that uses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_token_follows_the_keyring_service_and_a_refused_one_waits_for_a_new_one() {
    let store = Arc::new(MemoryStore::default());
    // The show engine's token, under the default service: a test engine never uses it.
    store.seed("castwright", KEYRING_ACCOUNT, "show-token");
    secrets::use_store(store.clone());

    // Platforms off: nothing read, nothing written.
    secrets::use_sign_ins(SignIns::from_vars(None, Some("off")).unwrap());
    assert_eq!(stored_token().unwrap_err(), PLATFORMS_OFF);
    assert_eq!(
        store_token(&Token::new("anything").unwrap()).unwrap_err(),
        PLATFORMS_OFF
    );
    assert!(store.log().is_empty(), "{:?}", store.log());

    // Another service: nothing stored there yet, so the client waits.
    secrets::use_sign_ins(SignIns::from_vars(Some("castwright-test"), None).unwrap());
    assert_eq!(stored_token().unwrap(), None);
    let fake = fake(4, vec![vec![Send(fixture("donation"))]]).await;
    let (client, got) = start(config(&fake, 4), Arc::new(stored_token));
    until("waiting", || client.status().state == "waiting").await;
    assert!(!client.status().signed_in);
    assert!(
        client
            .status()
            .message
            .unwrap()
            .contains("streamlabs-login")
    );

    // A token Streamlabs refuses: tried once, then left alone until a new one is stored.
    store_token(&Token::new("refused").unwrap()).unwrap();
    until("the refusal, and waiting", || {
        let s = client.status();
        s.state == "waiting" && s.message.is_some_and(|m| m.contains("refused"))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(fake.seen.connections.load(Ordering::SeqCst), 1);
    assert_eq!(client.status().state, "waiting");

    store_token(&Token::new("good-token").unwrap()).unwrap();
    until("the donation", || got.lock().unwrap().len() == 1).await;
    assert_eq!(client.status().state, "live");
    assert_eq!(*fake.seen.tokens.lock().unwrap(), ["refused", "good-token"]);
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
        Some("show-token")
    );
}
