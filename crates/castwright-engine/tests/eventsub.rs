// SPDX-License-Identifier: AGPL-3.0-or-later
//! The EventSub client (#217) against the Twitch CLI's mock EventSub server
//! (`twitch event websocket start-server`, events from `twitch event trigger`). Nothing here
//! talks to twitch.tv: the client only gets the mock's URLs and a made-up token.
//!
//! The CLI's mock (1.1.24) never sends a `revocation` message (`websocket subscription` only
//! changes what its REST endpoint reports), so revocation runs against a fake socket in the
//! second test, which needs nothing installed. A missed keepalive is tested there too.
//!
//! Needs the `twitch` CLI on PATH. Without it the test says so and passes, unless
//! `CW_REQUIRE_TWITCH_CLI=1` (CI sets it). The CLI routes `trigger` to whichever mock is
//! running, so everything is one test, one mock.

use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use castwright_core::stream_events::{Amount, Kind, StreamEvent};
use castwright_engine::eventsub::{Config, EventSub, Helix, Status};
use serde_json::Value;

static STATUS: std::sync::OnceLock<EventSub> = std::sync::OnceLock::new();

const WAIT: Duration = Duration::from_secs(15);

/// `twitch` with a config of its own: no update check against GitHub (which also panics now
/// and then), and nothing read from or written to the user's CLI config.
fn twitch() -> Command {
    static CONFIG: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        let p =
            std::env::temp_dir().join(format!("castwright-eventsub-{}.env", std::process::id()));
        std::fs::write(&p, "DISABLE_UPDATE_CHECKS=true\n").unwrap();
        p
    });
    let mut c = Command::new("twitch");
    c.arg("--config").arg(config);
    c
}

fn cli_found() -> bool {
    twitch()
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// The mock server, stopped when dropped.
struct Mock {
    child: Child,
    port: u16,
}

impl Drop for Mock {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Mock {
    fn start() -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = twitch()
            .args(["event", "websocket", "start-server", "-S", "-p"])
            .arg(port.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the mock");
        let t = Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(t.elapsed() < WAIT, "the mock never listened");
            std::thread::sleep(Duration::from_millis(100));
        }
        Self { child, port }
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// `twitch event trigger <args> --transport=websocket`.
    fn trigger(&self, args: &[&str]) {
        let out = twitch()
            .args(["event", "trigger"])
            .args(args)
            .arg("--transport=websocket")
            .output()
            .unwrap();
        assert!(out.status.success(), "trigger {args:?}: {out:?}");
    }

    /// `twitch event websocket <args> -p <port>`.
    fn ws(&self, args: &[&str]) {
        let out = twitch()
            .args(["event", "websocket"])
            .args(args)
            .args(["-p", &self.port.to_string()])
            .output()
            .unwrap();
        assert!(out.status.success(), "websocket {args:?}: {out:?}");
    }

    /// The mock's subscriptions.
    fn subscriptions(&self) -> Vec<Value> {
        let mut r = ureq::get(format!("{}/eventsub/subscriptions", self.base()))
            .header("Client-Id", "mock-client")
            .header("Authorization", "Bearer mock-token")
            .call()
            .unwrap();
        let v: Value = r.body_mut().read_json().unwrap();
        v["data"].as_array().cloned().unwrap_or_default()
    }

    fn subscription(&self, ty: &str) -> Value {
        self.subscriptions()
            .into_iter()
            .rev()
            .find(|s| s["type"] == ty && s["status"] == "enabled")
            .unwrap_or_else(|| panic!("no {ty} subscription"))
    }
}

/// The sign-in, pointed at the mock: any client id and token do.
struct MockHelix {
    base: String,
    agent: ureq::Agent,
}

impl Helix for MockHelix {
    fn ready(&self) -> Result<(), String> {
        Ok(())
    }
    fn broadcaster(&self) -> Result<String, String> {
        Ok("1234".into())
    }
    fn subscribe(&self, body: &Value) -> Result<(), String> {
        castwright_engine::twitch::create_subscription(
            &self.agent,
            &self.base,
            "mock-client",
            "mock-token",
            body,
        )
    }
}

fn wait_for(client: &EventSub, what: &str, ok: impl Fn(&Status) -> bool) -> Status {
    let t = Instant::now();
    loop {
        let s = client.status();
        if ok(&s) {
            return s;
        }
        assert!(t.elapsed() < WAIT, "waited for {what}; status: {s:#?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn expect(events: &Receiver<StreamEvent>, kind: Kind) -> StreamEvent {
    let e = events.recv_timeout(WAIT).unwrap_or_else(|_| {
        panic!(
            "no {kind:?} event; status: {:#?}",
            STATUS.get().map(|c| c.status())
        )
    });
    assert_eq!(e.kind, kind, "{e:?}");
    e
}

fn nothing_more(events: &Receiver<StreamEvent>) {
    if let Ok(e) = events.recv_timeout(Duration::from_secs(2)) {
        panic!("didn't expect {e:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eventsub_against_the_twitch_cli_mock() {
    if !cli_found() {
        assert!(
            std::env::var_os("CW_REQUIRE_TWITCH_CLI").is_none(),
            "CW_REQUIRE_TWITCH_CLI is set but the `twitch` CLI isn't on PATH"
        );
        eprintln!("skipped: the `twitch` CLI isn't on PATH");
        return;
    }
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_test_writer()
        .try_init();
    let mock = Mock::start();
    let (tx, events) = channel();
    let tx = std::sync::Mutex::new(tx);
    let client = EventSub::new();
    let _ = STATUS.set(client.clone());
    let sessions = client.sessions();
    client.spawn(
        Config {
            ws_url: format!("ws://127.0.0.1:{}/ws", mock.port),
            backoff: Duration::from_millis(200),
            backoff_max: Duration::from_secs(1),
            welcome_timeout: Duration::from_secs(5),
            ..Config::default()
        },
        Arc::new(MockHelix {
            base: mock.base(),
            agent: castwright_engine::twitch::http_agent(),
        }),
        Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        }),
    );

    // Subscribed inside the 10 s window (-S closes an unused socket with 4003).
    let s = wait_for(&client, "live", |s| s.state == "live");
    // The CLI can't mock these (R19; chat removals and hype train v2 are newer than it, #259);
    // everything else must be accepted. The removals run against the fake socket below.
    let unmockable = [
        "channel.bits.use",
        "channel.hype_train.begin",
        "channel.hype_train.end",
        "channel.chat.clear_user_messages",
        "channel.chat.message_delete",
    ];
    for t in s.failed.keys() {
        assert!(unmockable.contains(t), "the mock refused {t}: {s:#?}");
    }
    assert_eq!(*sessions.borrow(), 1);

    // Every type the mock can send.
    mock.trigger(&["channel.follow"]);
    let e = expect(&events, Kind::Follow);
    assert!(e.platform_id.is_some() && !e.user.display.is_empty());
    // The mock marks some plain subs as gifted (`is_gift: true`); those are counted by the
    // gift, never as a new sub. Trigger until a real one comes.
    let e = {
        let mut sent = 0;
        loop {
            let before = client.status().events;
            mock.trigger(&["channel.subscribe", "--tier", "2000"]);
            sent += 1;
            wait_for(&client, "the sub notification", |s| s.events > before);
            if let Ok(e) = events.recv_timeout(Duration::from_millis(300)) {
                break e;
            }
            assert!(sent < 20, "every sub the mock sent was a gifted one");
        }
    };
    assert_eq!(e.kind, Kind::Sub);
    mock.trigger(&["channel.subscription.message"]);
    assert!(expect(&events, Kind::Resub).message.is_some());
    mock.trigger(&["channel.subscription.gift", "-C", "5"]);
    let e = expect(&events, Kind::Gift);
    assert!(!e.user.anonymous);
    assert!(e.gifter_total.is_some(), "cumulative_total: {e:?}");
    mock.trigger(&["channel.subscription.gift", "-a", "-C", "3"]);
    let e = expect(&events, Kind::Gift);
    assert!(e.user.anonymous && e.user.id.is_none() && e.gifter_total.is_none());
    assert_eq!(
        e.amount,
        Some(Amount::Subs {
            count: 3,
            tier: Some("Tier 1".into())
        })
    );
    mock.trigger(&["channel.raid"]);
    assert!(matches!(
        expect(&events, Kind::Raid).amount,
        Some(Amount::Viewers { .. })
    ));
    mock.trigger(&["channel.channel_points_custom_reward_redemption.add"]);
    expect(&events, Kind::Redemption);
    mock.trigger(&["channel.charity_campaign.donate"]);
    assert!(matches!(
        expect(&events, Kind::Charity).amount,
        Some(Amount::Money { .. })
    ));
    if !s.failed.contains_key("channel.hype_train.begin") {
        mock.trigger(&["channel.hype_train.begin"]);
        expect(&events, Kind::HypeTrain);
    }
    // Not subscribed: bits come from channel.bits.use only, never both.
    mock.trigger(&["channel.cheer"]);
    nothing_more(&events);

    // A drop: back after the backoff, subscribed again, and the gap is announced.
    let session = mock.subscription("channel.raid")["transport"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    mock.ws(&["close", &format!("--session={session}"), "--reason=4006"]);
    let s = wait_for(&client, "the drop", |s| s.restarts == 1);
    assert!(
        s.message.as_deref().unwrap_or_default().contains("4006"),
        "the close code says why: {s:#?}"
    );
    let s = wait_for(&client, "live again", |s| s.state == "live");
    assert!(s.subscribed.contains(&"channel.follow"), "{s:#?}");
    assert_eq!(*sessions.borrow(), 2, "a new socket means a gap");
    mock.trigger(&["channel.follow"]);
    expect(&events, Kind::Follow);

    // session_reconnect (last: the mock takes no other command for a while after it): a new
    // socket, no gap, no new subscriptions.
    mock.ws(&["reconnect"]);
    wait_for(&client, "a reconnect", |s| s.reconnects == 1);
    mock.trigger(&["channel.follow"]);
    expect(&events, Kind::Follow);
    let s = client.status();
    assert_eq!((s.state, s.restarts), ("live", 1), "{s:#?}");
    assert_eq!(*sessions.borrow(), 2, "a reconnect isn't a gap");
}

/// A sign-in that takes every subscription and counts them.
#[derive(Default)]
struct Recorder(std::sync::Mutex<Vec<String>>);

impl Helix for Recorder {
    fn ready(&self) -> Result<(), String> {
        Ok(())
    }
    fn broadcaster(&self) -> Result<String, String> {
        Ok("1234".into())
    }
    fn subscribe(&self, body: &Value) -> Result<(), String> {
        let session = body["transport"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        self.0.lock().unwrap().push(session);
        Ok(())
    }
}

/// A Twitch stand-in: each connection gets a welcome (session `s<n>`, 1 s keepalive), then
/// whatever `script` sends, then silence.
async fn fake_twitch(
    script: impl Fn(u32) -> Vec<Value> + Send + Sync + 'static,
) -> std::net::SocketAddr {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let script = Arc::new(script);
    tokio::spawn(async move {
        let mut n = 0;
        while let Ok((tcp, _)) = listener.accept().await {
            n += 1;
            let script = script.clone();
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let welcome = serde_json::json!({
                    "metadata": {"message_id": format!("w{n}"), "message_type": "session_welcome",
                                 "message_timestamp": "2026-12-06T20:00:00Z"},
                    "payload": {"session": {"id": format!("s{n}"), "status": "connected",
                                            "keepalive_timeout_seconds": 1, "reconnect_url": null}}
                });
                ws.send(Message::text(welcome.to_string())).await.unwrap();
                // Give the client time to subscribe.
                tokio::time::sleep(Duration::from_millis(300)).await;
                for m in script(n) {
                    let _ = ws.send(Message::text(m.to_string())).await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                // Then nothing, not even a keepalive: hold the socket open until the client goes.
                while let Some(Ok(_)) = futures_util::StreamExt::next(&mut ws).await {}
            });
        }
    });
    addr
}

fn keepalive(n: u32) -> Value {
    serde_json::json!({"metadata": {"message_id": format!("k{n}"), "message_type": "session_keepalive",
                                    "message_timestamp": "2026-12-06T20:00:01Z"}, "payload": {}})
}

/// A `channel.chat.clear_user_messages` notification: a moderator banned or timed out `user`.
fn cleared(user: &str) -> Value {
    serde_json::json!({
        "metadata": {"message_id": format!("c-{user}"), "message_type": "notification",
                     "message_timestamp": "2026-12-06T20:00:02Z",
                     "subscription_type": "channel.chat.clear_user_messages",
                     "subscription_version": "1"},
        "payload": {"subscription": {"id": "sub-2", "type": "channel.chat.clear_user_messages"},
                    "event": {"broadcaster_user_id": "1234", "target_user_id": user,
                              "target_user_login": user, "target_user_name": user}}
    })
}

fn revocation(ty: &str, status: &str) -> Value {
    serde_json::json!({
        "metadata": {"message_id": format!("r-{ty}"), "message_type": "revocation",
                     "message_timestamp": "2026-12-06T20:00:02Z",
                     "subscription_type": ty, "subscription_version": "1"},
        "payload": {"subscription": {"id": "sub-1", "status": status, "type": ty, "version": "1",
                                     "cost": 0, "condition": {"broadcaster_user_id": "1234"},
                                     "transport": {"method": "websocket", "session_id": "s1"}}}
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_revocation_and_a_missed_keepalive() {
    // The first socket clears a user's chat, revokes one type, then goes quiet; the second
    // stays fine.
    let addr = fake_twitch(|n| match n {
        1 => vec![
            keepalive(1),
            cleared("7734"),
            revocation("channel.follow", "authorization_revoked"),
        ],
        _ => vec![keepalive(n)],
    })
    .await;
    let helix = Arc::new(Recorder::default());
    let client = EventSub::new();
    let (rtx, removals) = channel();
    let rtx = std::sync::Mutex::new(rtx);
    client.on_removal(Arc::new(move |r| {
        let _ = rtx.lock().unwrap().send(r);
    }));
    let (etx, events) = channel::<StreamEvent>();
    let etx = std::sync::Mutex::new(etx);
    client.spawn(
        Config {
            ws_url: format!("ws://{addr}/ws"),
            backoff: Duration::from_millis(100),
            keepalive_grace: Duration::from_millis(500),
            ..Config::default()
        },
        helix.clone(),
        Arc::new(move |e| {
            let _ = etx.lock().unwrap().send(e);
        }),
    );

    // A moderator's clear reaches the removal sink, not the events.
    let r = removals.recv_timeout(WAIT).expect("the removal");
    assert_eq!(r.user.id.as_deref(), Some("7734"));
    assert_eq!(r.message_id, None);
    assert!(events.try_recv().is_err(), "a removal isn't an event");

    // Revocation: in status with the reason, the rest still live.
    let s = wait_for(&client, "the revocation", |s| {
        s.revoked.contains_key("channel.follow")
    });
    assert_eq!(s.state, "live");
    assert_eq!(s.revoked["channel.follow"], "authorization_revoked");
    assert!(!s.subscribed.contains(&"channel.follow"));
    let m = s.message.unwrap();
    assert!(
        m.contains("channel.follow") && m.contains("twitch-login"),
        "{m}"
    );

    // Silence past keepalive + grace: dropped, then a new socket, subscribed again.
    let s = wait_for(&client, "the drop", |s| s.restarts >= 1);
    assert!(
        s.message
            .as_deref()
            .unwrap_or_default()
            .contains("keepalive"),
        "{s:#?}"
    );
    let s = wait_for(&client, "the second socket", |s| {
        s.state == "live" && s.subscribed.contains(&"channel.follow")
    });
    assert!(s.revoked.is_empty(), "subscribed again: {s:#?}");
    let sessions: Vec<String> = helix.0.lock().unwrap().clone();
    let per = castwright_engine::eventsub::TOPICS.len();
    assert_eq!(sessions.len(), 2 * per, "{sessions:?}");
    assert!(sessions[..per].iter().all(|s| s == "s1"));
    assert!(sessions[per..].iter().all(|s| s == "s2"));
}

/// A sign-in that isn't there until the test signs in, and says so on its watch (#270).
struct LateSignIn {
    signed_in: std::sync::atomic::AtomicBool,
    sign_ins: tokio::sync::watch::Sender<u64>,
    sessions: std::sync::Mutex<Vec<String>>,
}

impl Helix for LateSignIn {
    fn ready(&self) -> Result<(), String> {
        if self.signed_in.load(std::sync::atomic::Ordering::SeqCst) {
            Ok(())
        } else {
            Err("not signed in to Twitch".into())
        }
    }
    fn broadcaster(&self) -> Result<String, String> {
        Ok("1234".into())
    }
    fn subscribe(&self, body: &Value) -> Result<(), String> {
        let s = body["transport"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        self.sessions.lock().unwrap().push(s);
        Ok(())
    }
    fn sign_ins(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.sign_ins.subscribe())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_sign_in_is_picked_up_without_a_restart() {
    let addr = fake_twitch(|n| vec![keepalive(n)]).await;
    let helix = Arc::new(LateSignIn {
        signed_in: false.into(),
        sign_ins: tokio::sync::watch::channel(0).0,
        sessions: Default::default(),
    });
    let client = EventSub::new();
    client.spawn(
        Config {
            ws_url: format!("ws://{addr}/ws"),
            // Far longer than the test: only the sign-in signal can wake it.
            wait_ready: Duration::from_secs(600),
            ..Config::default()
        },
        helix.clone(),
        Arc::new(|_| {}),
    );
    wait_for(&client, "waiting for a sign-in", |s| s.state == "waiting");

    // Signing in wakes the waiting client at once.
    helix
        .signed_in
        .store(true, std::sync::atomic::Ordering::SeqCst);
    helix.sign_ins.send_modify(|n| *n += 1);
    wait_for(&client, "the first socket", |s| {
        s.state == "live" && !s.subscribed.is_empty()
    });
    assert!(helix.sessions.lock().unwrap().iter().all(|s| s == "s1"));

    // Signing in again replaces the running socket with one on the new sign-in.
    helix.sign_ins.send_modify(|n| *n += 1);
    wait_for(&client, "a socket on the new sign-in", |_| {
        helix.sessions.lock().unwrap().iter().any(|s| s == "s2")
    });
}
