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
    fake_twitch_when(|_| true, script).await
}

/// [`fake_twitch`], holding each socket's script until `ready(n)` (polled, up to [`WAIT`]):
/// say, until the client has subscribed on session `s<n>`, so a revocation can't beat the
/// subscription it revokes on a slow runner.
async fn fake_twitch_when(
    ready: impl Fn(u32) -> bool + Send + Sync + 'static,
    script: impl Fn(u32) -> Vec<Value> + Send + Sync + 'static,
) -> std::net::SocketAddr {
    let ready = Arc::new(ready);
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
            let ready = ready.clone();
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let welcome = serde_json::json!({
                    "metadata": {"message_id": format!("w{n}"), "message_type": "session_welcome",
                                 "message_timestamp": "2026-12-06T20:00:00Z"},
                    "payload": {"session": {"id": format!("s{n}"), "status": "connected",
                                            "keepalive_timeout_seconds": 1, "reconnect_url": null}}
                });
                ws.send(Message::text(welcome.to_string())).await.unwrap();
                // Give the client time to subscribe: at least 300 ms, and until it's ready.
                tokio::time::sleep(Duration::from_millis(300)).await;
                let t = Instant::now();
                while !ready(n) && t.elapsed() < WAIT {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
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
    let helix = Arc::new(Recorder::default());
    let subscribed = helix.clone();
    let per = castwright_engine::eventsub::TOPICS.len();
    let addr = fake_twitch_when(
        move |n| {
            let s = format!("s{n}");
            subscribed
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|x| **x == s)
                .count()
                >= per
        },
        |n| match n {
            1 => vec![
                keepalive(1),
                cleared("7734"),
                revocation("channel.follow", "authorization_revoked"),
            ],
            _ => vec![keepalive(n)],
        },
    )
    .await;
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
            // Long enough that the drop's message is still showing when it's polled, even on
            // a slow runner (#350): the new socket clears it.
            backoff: Duration::from_millis(1000),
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
    wait_for(&client, "the drop, for the missed keepalive", |s| {
        s.restarts >= 1
            && s.message
                .as_deref()
                .is_some_and(|m| m.contains("keepalive"))
    });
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

/// A `channel.raid` notification.
fn raid(id: &str, from: (&str, &str), to: (&str, &str)) -> Value {
    serde_json::json!({
        "metadata": {"message_id": id, "message_type": "notification",
                     "message_timestamp": "2026-12-06T20:00:02Z",
                     "subscription_type": "channel.raid", "subscription_version": "1"},
        "payload": {"subscription": {"id": "sub-3", "type": "channel.raid"},
                    "event": {"from_broadcaster_user_id": from.0, "from_broadcaster_user_login": from.1,
                              "from_broadcaster_user_name": from.1, "to_broadcaster_user_id": to.0,
                              "to_broadcaster_user_login": to.1, "to_broadcaster_user_name": to.1,
                              "viewers": 9}}
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_raid_out_is_told_apart_from_a_raid_in() {
    // Recorder's broadcaster is 1234.
    let addr = fake_twitch(|_| {
        vec![
            raid("out", ("1234", "me"), ("77", "pal")),
            raid("in", ("88", "friend"), ("1234", "me")),
        ]
    })
    .await;
    let client = EventSub::new();
    let (otx, outs) = channel();
    let otx = std::sync::Mutex::new(otx);
    client.on_raid_out(Arc::new(move |login| {
        let _ = otx.lock().unwrap().send(login.to_string());
    }));
    let (etx, events) = channel::<StreamEvent>();
    let etx = std::sync::Mutex::new(etx);
    client.spawn(
        Config {
            ws_url: format!("ws://{addr}/ws"),
            ..Config::default()
        },
        Arc::new(Recorder::default()),
        Arc::new(move |e| {
            let _ = etx.lock().unwrap().send(e);
        }),
    );
    let e = events.recv_timeout(WAIT).expect("the raid in");
    assert_eq!(e.kind, Kind::Raid);
    assert_eq!(e.user.login.as_deref(), Some("friend"), "never our own");
    assert_eq!(outs.try_iter().collect::<Vec<_>>(), ["pal"]);
    let s = client.status();
    assert_eq!(
        s.subscribed
            .iter()
            .filter(|t| **t == "channel.raid")
            .count(),
        1,
        "listed once: {s:#?}"
    );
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

/// A sign-in whose channel already has two goals on Twitch (#279).
struct GoalsHelix;

impl Helix for GoalsHelix {
    fn ready(&self) -> Result<(), String> {
        Ok(())
    }
    fn broadcaster(&self) -> Result<String, String> {
        Ok("1234".into())
    }
    fn subscribe(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn goals(&self, broadcaster: &str) -> Result<Vec<Value>, String> {
        assert_eq!(broadcaster, "1234");
        // Get Creator Goals rows.
        Ok(vec![
            serde_json::json!({"id": "seeded", "broadcaster_id": "1234", "type": "follow",
                               "description": "Follower goal", "current_amount": 40,
                               "target_amount": 100, "created_at": "2026-12-01T00:00:00Z"}),
            serde_json::json!({"id": "gone", "broadcaster_id": "1234", "type": "new_bit",
                               "description": "Bits", "current_amount": 0,
                               "target_amount": 500, "created_at": "2026-12-01T00:00:00Z"}),
        ])
    }
}

/// A `channel.goal.*` notification.
fn goal(ty: &str, n: u32, id: &str, current: u64) -> Value {
    serde_json::json!({
        "metadata": {"message_id": format!("g{n}"), "message_type": "notification",
                     "message_timestamp": "2026-12-06T20:00:02Z",
                     "subscription_type": ty, "subscription_version": "1"},
        "payload": {"subscription": {"id": "sub-g", "type": ty},
                    "event": {"id": id, "broadcaster_user_id": "1234",
                              "type": "new_subscription", "description": "Sub goal",
                              "current_amount": current, "target_amount": 10,
                              "started_at": "2026-12-06T20:00:00Z"}}
    })
}

/// `GET <path>` on the API with a token: the status and the JSON body.
fn get(addr: std::net::SocketAddr, path: &str, token: &str) -> (u16, Value) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let mut r = agent
        .get(format!("http://{addr}{path}"))
        .header("Authorization", format!("Bearer {token}"))
        .call()
        .unwrap();
    let code = r.status().as_u16();
    let body = r.body_mut().read_to_string().unwrap_or_default();
    (code, serde_json::from_str(&body).unwrap_or(Value::Null))
}

fn goals_get(addr: std::net::SocketAddr) -> Vec<Value> {
    let (code, v) = get(addr, "/goals", "full");
    assert_eq!(code, 200, "{v}");
    v["goals"].as_array().cloned().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn twitch_goals_reach_goals_get_and_the_goal_bar() {
    use castwright_core::goals::{Goals, Rates};
    use castwright_core::stream_events::Store;
    use std::sync::Mutex;

    // After the Helix seed, the socket begins a goal, moves it twice, then ends a seeded one.
    let addr = fake_twitch(|n| match n {
        1 => vec![
            goal("channel.goal.begin", 1, "live-one", 0),
            goal("channel.goal.progress", 2, "live-one", 4),
            goal("channel.goal.progress", 3, "live-one", 7),
            goal("channel.goal.end", 4, "gone", 0),
        ],
        _ => vec![keepalive(n)],
    })
    .await;

    let dir = std::env::temp_dir().join(format!("cw-eventsub-goals-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let api = castwright_api::Api::new(
        Arc::new(|| serde_json::json!({"units": {}})),
        castwright_api::Controls {
            token: Some("full".into()),
            overlay_token: Some("overlay".into()),
            stream_events: Some(Arc::new(Mutex::new(
                Store::open(dir.join("events")).unwrap(),
            ))),
            goals: Some(Arc::new(Mutex::new(Goals::in_memory(Rates::default())))),
            ..castwright_api::Controls::default()
        },
    );
    // One of Castwright's own goals, which stays as it is.
    let mine: castwright_core::goals::GoalSpec = serde_json::from_value(
        serde_json::json!({"id": "mine", "preset": "followers", "target": 5}),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = listener.local_addr().unwrap();
    let router = api.router();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (code, v) = tokio::task::spawn_blocking(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let mut r = agent
            .post(format!("http://{http}/goals"))
            .header("Authorization", "Bearer full")
            .send_json(&mine)
            .unwrap();
        (r.status().as_u16(), r.body_mut().read_to_string().unwrap())
    })
    .await
    .unwrap();
    assert_eq!(code, 200, "{v}");

    // An overlay listening for `goals` events.
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{http}/ws?token=overlay"))
        .await
        .unwrap();

    let client = EventSub::new();
    let sink = api.clone();
    client.on_goals(Arc::new(move |u| sink.platform_goals(u)));
    client.spawn(
        Config {
            ws_url: format!("ws://{addr}/ws"),
            ..Config::default()
        },
        Arc::new(GoalsHelix),
        Arc::new(|_| {}),
    );
    let s = wait_for(&client, "live", |s| s.state == "live");
    for t in [
        "channel.goal.begin",
        "channel.goal.progress",
        "channel.goal.end",
    ] {
        assert!(s.subscribed.contains(&t), "{t}: {s:#?}");
    }

    // Each step reaches overlays as a `goals` event: the live goal at 0, 4 and 7, then the
    // ended one gone.
    let mut seen = Vec::new();
    let last = tokio::time::timeout(WAIT, async {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message;
        loop {
            let Some(Ok(Message::Text(t))) = ws.next().await else {
                panic!("the API socket closed")
            };
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["event"] != "goals" {
                continue;
            }
            let goals = v["data"]["goals"].as_array().cloned().unwrap_or_default();
            if let Some(g) = goals.iter().find(|g| g["id"] == "twitch-live-one") {
                let p = g["progress"].as_u64().unwrap();
                if seen.last() != Some(&p) {
                    seen.push(p);
                }
            }
            if !goals.iter().any(|g| g["id"] == "twitch-gone") && !seen.is_empty() {
                break goals;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("goals events: {seen:?}"));
    assert_eq!(seen, [0, 4, 7]);
    let ids: Vec<&str> = last.iter().map(|g| g["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["mine", "twitch-seeded", "twitch-live-one"]);

    // goals.get says the same: Castwright's own goal first and untouched, then Twitch's as
    // Twitch reports them.
    let goals = tokio::task::spawn_blocking(move || goals_get(http))
        .await
        .unwrap();
    assert_eq!(goals, last);
    assert_eq!(
        goals[1],
        serde_json::json!({"id": "twitch-seeded", "source": "twitch", "type": "follow",
                           "label": "Follower goal", "unit": "follows", "progress": 40,
                           "target": 100})
    );
    assert_eq!(
        (&goals[2]["type"], &goals[2]["unit"], &goals[2]["target"]),
        (&"new_subscription".into(), &"points".into(), &10.into())
    );
    assert_eq!(
        goals[0]["preset"], "followers",
        "Castwright's own: {:?}",
        goals[0]
    );
    assert_eq!(goals[0]["target"], 5);
    assert!(goals[0].get("source").is_none());

    // The goal bar takes a Twitch goal's id.
    let (code, _) = tokio::task::spawn_blocking(move || {
        get(
            http,
            "/overlays/goal?token=overlay&id=twitch-live-one",
            "overlay",
        )
    })
    .await
    .unwrap();
    assert_eq!(code, 200);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sign-in that takes every subscription and keeps its body.
#[derive(Default)]
struct Bodies(std::sync::Mutex<Vec<Value>>);

impl Helix for Bodies {
    fn ready(&self) -> Result<(), String> {
        Ok(())
    }
    fn broadcaster(&self) -> Result<String, String> {
        Ok("1337".into())
    }
    fn subscribe(&self, body: &Value) -> Result<(), String> {
        self.0.lock().unwrap().push(body.clone());
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ad_break_reaches_its_sink() {
    // Twitch's own example event (EventSub reference, `channel.ad_break.begin`).
    let addr = fake_twitch(|_| {
        vec![serde_json::json!({
            "metadata": {"message_id": "ad-1", "message_type": "notification",
                         "message_timestamp": "2026-12-28T20:00:00Z",
                         "subscription_type": "channel.ad_break.begin",
                         "subscription_version": "1"},
            "payload": {
                "subscription": {"id": "f1c2a387-161a-49f9-a165-0f21d7a4e1c4",
                                 "type": "channel.ad_break.begin", "version": "1",
                                 "status": "enabled", "cost": 0,
                                 "condition": {"broadcaster_user_id": "1337"},
                                 "transport": {"method": "websocket", "session_id": "s1"},
                                 "created_at": "2019-11-16T10:11:12.634234626Z"},
                "event": {"duration_seconds": 60,
                          "started_at": "2019-11-16T10:11:12.634234626Z",
                          "is_automatic": false,
                          "broadcaster_user_id": "1337", "broadcaster_user_login": "cool_user",
                          "broadcaster_user_name": "Cool_User",
                          "requester_user_id": "1337", "requester_user_login": "cool_user",
                          "requester_user_name": "Cool_User"}}
        })]
    })
    .await;
    let helix = Arc::new(Bodies::default());
    let client = EventSub::new();
    let (tx, breaks) = channel();
    let tx = std::sync::Mutex::new(tx);
    client.on_ad_breaks(Arc::new(move |b| {
        let _ = tx.lock().unwrap().send(b);
    }));
    client.spawn(
        Config {
            ws_url: format!("ws://{addr}/ws"),
            ..Config::default()
        },
        helix.clone(),
        Arc::new(|_| {}),
    );
    let b = breaks.recv_timeout(WAIT).expect("the break");
    assert_eq!(b.duration_s, 60);
    assert!(!b.automatic);
    assert_eq!(b.started_at_ms, Some(1_573_899_072_000));
    let sub = helix
        .0
        .lock()
        .unwrap()
        .iter()
        .find(|s| s["type"] == "channel.ad_break.begin")
        .cloned()
        .expect("subscribed");
    assert_eq!(sub["version"], "1");
    assert_eq!(
        sub["condition"],
        serde_json::json!({"broadcaster_user_id": "1337"})
    );
}
