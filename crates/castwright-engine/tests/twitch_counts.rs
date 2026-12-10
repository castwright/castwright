// SPDX-License-Identifier: AGPL-3.0-or-later
//! The Twitch counts reader (#218) against a fake Helix on loopback: live, offline, a follow
//! and a sub between polls, a refused sign-in (401) and a rate limit (429). Nothing here talks
//! to twitch.tv: the reader only gets the fake's URL and a made-up token.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::data::DataStore;
use castwright_core::stream_events::{Kind, Platform, StreamEvent, User, keys};
use castwright_engine::twitch::{HelixError, Reply, helix_get, http_agent};
use castwright_engine::twitch_counts::{Config, Helix, Status, TwitchCounts};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(10);

/// What the fake answers, changed by the test as it goes.
struct World {
    live: Option<u64>,
    subs: u64,
    points: u64,
    followers: u64,
    /// Answer every request with this status instead (401, 429).
    fail: Option<u16>,
    /// `Ratelimit-Reset` seconds from now on a 429; `None` leaves the header out.
    reset_in: Option<u64>,
    /// Every request's path and query.
    seen: Vec<(Instant, String)>,
}

impl Default for World {
    fn default() -> Self {
        Self {
            live: Some(42),
            subs: 7,
            points: 9,
            followers: 100,
            fail: None,
            reset_in: None,
            seen: Vec::new(),
        }
    }
}

type Shared = Arc<Mutex<World>>;

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A stand-in for Helix: `GET /helix/{streams,subscriptions,channels/followers}`.
fn fake(world: Shared) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/helix", l.local_addr().unwrap());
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
            let target = head
                .lines()
                .next()
                .and_then(|l| l.split(' ').nth(1))
                .unwrap_or_default()
                .to_string();
            assert!(
                head.to_lowercase()
                    .contains("authorization: bearer fake-token"),
                "{head}"
            );
            let path = target.split('?').next().unwrap_or_default().to_string();
            let (status, extra, body) = {
                let mut w = world.lock().unwrap();
                w.seen.push((Instant::now(), target.clone()));
                match w.fail {
                    Some(401) => (
                        401,
                        String::new(),
                        json!({"error": "Unauthorized", "status": 401, "message": "Invalid OAuth token"}),
                    ),
                    Some(429) => (
                        429,
                        w.reset_in
                            .map(|s| format!("Ratelimit-Reset: {}\r\n", now_epoch() + s))
                            .unwrap_or_default()
                            + "Ratelimit-Remaining: 0\r\n",
                        json!({"error": "Too Many Requests", "status": 429, "message": ""}),
                    ),
                    _ => {
                        let body = match path.as_str() {
                            "/helix/streams" => match w.live {
                                Some(n) => {
                                    json!({"data": [{"type": "live", "viewer_count": n, "user_id": "1234"}]})
                                }
                                None => json!({"data": []}),
                            },
                            "/helix/subscriptions" => {
                                json!({"data": [], "total": w.subs, "points": w.points})
                            }
                            "/helix/channels/followers" => {
                                json!({"data": [], "total": w.followers})
                            }
                            _ => {
                                json!({"error": "Not Found", "status": 404, "message": "no such path"})
                            }
                        };
                        let code = if body["error"].is_null() { 200 } else { 404 };
                        (code, "Ratelimit-Remaining: 790\r\n".into(), body)
                    }
                }
            };
            let out = body.to_string();
            let _ = write!(
                c,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{out}",
                out.len()
            );
        }
    });
    base
}

struct FakeHelix {
    base: String,
    agent: ureq::Agent,
}

impl Helix for FakeHelix {
    fn ready(&self) -> Result<(), String> {
        Ok(())
    }
    fn broadcaster(&self) -> Result<String, HelixError> {
        Ok("1234".into())
    }
    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Reply, HelixError> {
        helix_get(
            &self.agent,
            &self.base,
            "fake-client",
            "fake-token",
            path,
            query,
        )
    }
}

fn quick() -> Config {
    Config {
        viewers_every: Duration::from_millis(200),
        totals_every: Duration::from_secs(60),
        wait_ready: Duration::from_millis(500),
        backoff: Duration::from_millis(200),
        backoff_max: Duration::from_secs(2),
    }
}

struct Rig {
    world: Shared,
    data: Arc<DataStore>,
    counts: TwitchCounts,
    _task: tokio::task::JoinHandle<()>,
}

fn rig(cfg: Config) -> Rig {
    let world: Shared = Arc::default();
    let base = fake(world.clone());
    let data = Arc::new(DataStore::default());
    let counts = TwitchCounts::new();
    let task = counts.spawn(
        cfg,
        Arc::new(FakeHelix {
            base,
            agent: http_agent(),
        }),
        data.clone(),
        None,
    );
    Rig {
        world,
        data,
        counts,
        _task: task,
    }
}

async fn wait_for(counts: &TwitchCounts, what: &str, ok: impl Fn(&Status) -> bool) -> Status {
    let t = Instant::now();
    loop {
        let s = counts.status();
        if ok(&s) {
            return s;
        }
        assert!(t.elapsed() < WAIT, "waited for {what}; status: {s:#?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn value(data: &DataStore, key: &str) -> Option<Value> {
    data.get(key).map(|e| e.value)
}

fn event(kind: Kind) -> StreamEvent {
    StreamEvent {
        id: 0,
        platform_id: None,
        at: String::new(),
        platform: Platform::Twitch,
        kind,
        user: User::default(),
        amount: None,
        usd_cents: None,
        message: None,
        gifter_total: None,
        gifted: false,
        gift_platform_id: None,
        gift_of: None,
        test: false,
        ack: false,
        hidden: false,
        message_removed: false,
        refund: false,
    }
}

fn reads(world: &Shared, path: &str) -> usize {
    world
        .lock()
        .unwrap()
        .seen
        .iter()
        .filter(|(_, t)| t.starts_with(path))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_then_offline_with_a_follow_and_a_sub_between_polls() {
    let r = rig(quick());
    // Status changes before the data store is written: wait for both.
    let s = wait_for(&r.counts, "live, and in the store", |s| {
        s.state == "live"
            && s.subs.is_some()
            && s.followers.is_some()
            && value(&r.data, keys::VIEWERS_TWITCH).is_some()
            && value(&r.data, keys::SUBS_TWITCH).is_some()
            && value(&r.data, keys::FOLLOWERS_TWITCH).is_some()
    })
    .await;
    assert_eq!(
        (s.viewers, s.subs, s.points, s.followers),
        (Some(42), Some(7), Some(9), Some(100))
    );
    assert_eq!(value(&r.data, keys::VIEWERS_TWITCH), Some(json!(42)));
    assert_eq!(value(&r.data, keys::SUBS_TWITCH), Some(json!(7)));
    assert_eq!(value(&r.data, keys::FOLLOWERS_TWITCH), Some(json!(100)));
    assert_eq!(r.data.get(keys::VIEWERS_TWITCH).unwrap().by, "twitch");
    // The query names the channel.
    assert!(
        r.world
            .lock()
            .unwrap()
            .seen
            .iter()
            .any(|(_, t)| t == "/helix/streams?user_id=1234&type=live"),
        "{:?}",
        r.world.lock().unwrap().seen
    );

    // A follow between polls adds one; no read for it.
    let follower_reads = reads(&r.world, "/helix/channels/followers");
    r.counts.on_event(&event(Kind::Follow));
    wait_for(&r.counts, "a follow", |s| {
        s.followers == Some(101) && value(&r.data, keys::FOLLOWERS_TWITCH) == Some(json!(101))
    })
    .await;
    assert_eq!(value(&r.data, keys::FOLLOWERS_TWITCH), Some(json!(101)));
    assert_eq!(reads(&r.world, "/helix/channels/followers"), follower_reads);

    // A test event changes nothing.
    let mut test = event(Kind::Follow);
    test.test = true;
    r.counts.on_event(&test);

    // A gift reads the subscribers again right away (totals are otherwise 60 s apart here).
    r.world.lock().unwrap().subs = 12;
    r.counts.on_event(&event(Kind::Gift));
    wait_for(&r.counts, "subs read again", |s| {
        s.subs == Some(12) && value(&r.data, keys::SUBS_TWITCH) == Some(json!(12))
    })
    .await;
    assert_eq!(value(&r.data, keys::SUBS_TWITCH), Some(json!(12)));
    assert_eq!(r.counts.status().followers, Some(101));

    // Viewers follow the stream.
    r.world.lock().unwrap().live = Some(57);
    wait_for(&r.counts, "57 viewers", |s| {
        s.viewers == Some(57) && value(&r.data, keys::VIEWERS_TWITCH) == Some(json!(57))
    })
    .await;
    assert_eq!(value(&r.data, keys::VIEWERS_TWITCH), Some(json!(57)));

    // Offline: null, never 0. Subs and followers stay.
    r.world.lock().unwrap().live = None;
    let s = wait_for(&r.counts, "offline", |s| {
        s.state == "offline" && value(&r.data, keys::VIEWERS_TWITCH) == Some(Value::Null)
    })
    .await;
    assert_eq!(s.viewers, None);
    let entry = r
        .data
        .get(keys::VIEWERS_TWITCH)
        .expect("viewers key is set");
    assert_eq!(entry.value, Value::Null);
    assert_eq!(value(&r.data, keys::SUBS_TWITCH), Some(json!(12)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_from_the_start_is_null_not_zero() {
    let world: Shared = Arc::new(Mutex::new(World {
        live: None,
        ..World::default()
    }));
    let base = fake(world.clone());
    let data = Arc::new(DataStore::default());
    let counts = TwitchCounts::new();
    let _task = counts.spawn(
        quick(),
        Arc::new(FakeHelix {
            base,
            agent: http_agent(),
        }),
        data.clone(),
        None,
    );
    let s = wait_for(&counts, "offline", |s| {
        s.state == "offline" && value(&data, keys::VIEWERS_TWITCH) == Some(Value::Null)
    })
    .await;
    assert_eq!(s.viewers, None);
    assert_eq!(value(&data, keys::VIEWERS_TWITCH), Some(Value::Null));
    assert_ne!(value(&data, keys::VIEWERS_TWITCH), Some(json!(0)));
    let json = counts.status_json();
    assert!(json["viewers"].is_null(), "{json}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_sign_in_says_sign_in_again_and_recovers() {
    let r = rig(quick());
    // Live and the subscriber total read too: on a slow runner (Windows, #350) "live" can come
    // before the first subscriber read, and then there's no last value to keep.
    wait_for(&r.counts, "live with subs", |s| {
        s.state == "live" && s.subs == Some(7)
    })
    .await;

    r.world.lock().unwrap().fail = Some(401);
    let s = wait_for(&r.counts, "signed out", |s| {
        s.state == "signed_out" && value(&r.data, keys::VIEWERS_TWITCH) == Some(Value::Null)
    })
    .await;
    let msg = s.message.unwrap();
    assert!(msg.contains("sign in again"), "{msg}");
    assert!(msg.contains("twitch-login"), "{msg}");
    assert!(!msg.contains("fake-token"), "{msg}");
    // The last viewer count can't be vouched for.
    assert_eq!(s.viewers, None);
    assert_eq!(value(&r.data, keys::VIEWERS_TWITCH), Some(Value::Null));
    // Subs and followers keep their last known value.
    assert_eq!(value(&r.data, keys::SUBS_TWITCH), Some(json!(7)));
    let json = r.counts.status_json();
    assert_eq!(json["state"], "signed_out", "{json}");

    // Not hammering a refused token: at most one try per wait_ready (500 ms).
    // Tries allowed scale with the time that really passed: a loaded runner oversleeps.
    let before = r.world.lock().unwrap().seen.len();
    let t0 = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let allowed = 1 + t0.elapsed().as_millis() as usize / 500;
    assert!(
        r.world.lock().unwrap().seen.len() - before <= allowed,
        "{:?}",
        r.world.lock().unwrap().seen
    );

    // Signed in again: everything is read again.
    {
        let mut w = r.world.lock().unwrap();
        w.fail = None;
        w.subs = 8;
    }
    let s = wait_for(&r.counts, "live again", |s| {
        s.state == "live"
            && s.subs == Some(8)
            && value(&r.data, keys::VIEWERS_TWITCH) == Some(json!(42))
    })
    .await;
    assert_eq!(s.viewers, Some(42));
    assert_eq!(s.message, None);
    assert_eq!(value(&r.data, keys::VIEWERS_TWITCH), Some(json!(42)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_limit_backs_off_until_the_bucket_refills() {
    let r = rig(quick());
    wait_for(&r.counts, "live", |s| s.state == "live").await;

    // 429 with Ratelimit-Reset 2 s out (capped by backoff_max, 2 s).
    {
        let mut w = r.world.lock().unwrap();
        w.fail = Some(429);
        w.reset_in = Some(2);
    }
    let s = wait_for(&r.counts, "backing off", |s| s.state == "backing_off").await;
    assert!(s.retry_in_ms.unwrap() >= 1000, "{s:#?}");
    let hit = r.world.lock().unwrap().seen.len();
    // A sub while paused doesn't cut the pause short.
    r.counts.on_event(&event(Kind::Sub));
    // Well inside what's left of the pause, however late the backoff was seen.
    let left = s.retry_in_ms.unwrap();
    tokio::time::sleep(Duration::from_millis(left / 2)).await;
    assert_eq!(
        r.world.lock().unwrap().seen.len(),
        hit,
        "read during the pause: {:?}",
        r.world.lock().unwrap().seen
    );
    r.world.lock().unwrap().fail = None;
    wait_for(&r.counts, "live after the pause", |s| s.state == "live").await;

    // A 429 that doesn't say when: the backoff doubles, and reads stay spaced out.
    {
        let mut w = r.world.lock().unwrap();
        w.fail = Some(429);
        w.reset_in = None;
        w.seen.clear();
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let seen: Vec<Instant> = r
        .world
        .lock()
        .unwrap()
        .seen
        .iter()
        .map(|(t, _)| *t)
        .collect();
    assert!(
        seen.len() <= 4,
        "{} reads in 1.5 s while rate limited",
        seen.len()
    );
    for w in seen.windows(2) {
        assert!(
            w[1] - w[0] >= Duration::from_millis(150),
            "reads {:?} apart while rate limited",
            w[1] - w[0]
        );
    }
    assert_eq!(r.counts.status().state, "backing_off");
    r.world.lock().unwrap().fail = None;
    let s = wait_for(&r.counts, "recovered", |s| s.state == "live").await;
    assert_eq!(s.message, None);
    assert!(s.errors >= 2);
}

/// Helix that isn't signed in until the test says so on its watch (#270).
struct LateHelix {
    inner: FakeHelix,
    signed_in: std::sync::atomic::AtomicBool,
    sign_ins: tokio::sync::watch::Sender<u64>,
}

impl Helix for LateHelix {
    fn ready(&self) -> Result<(), String> {
        if self.signed_in.load(std::sync::atomic::Ordering::SeqCst) {
            Ok(())
        } else {
            Err("not signed in to Twitch".into())
        }
    }
    fn broadcaster(&self) -> Result<String, HelixError> {
        self.inner.broadcaster()
    }
    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Reply, HelixError> {
        self.inner.get(path, query)
    }
    fn sign_ins(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.sign_ins.subscribe())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_sign_in_is_read_at_once() {
    let world: Shared = Arc::default();
    let base = fake(world.clone());
    let data = Arc::new(DataStore::default());
    let counts = TwitchCounts::new();
    let helix = Arc::new(LateHelix {
        inner: FakeHelix {
            base,
            agent: http_agent(),
        },
        signed_in: false.into(),
        sign_ins: tokio::sync::watch::channel(0).0,
    });
    let _task = counts.spawn(
        Config {
            // Far longer than the test: only the sign-in signal can wake it.
            wait_ready: Duration::from_secs(600),
            ..quick()
        },
        helix.clone(),
        data.clone(),
        None,
    );
    wait_for(&counts, "waiting for a sign-in", |s| s.state == "waiting").await;
    assert_eq!(reads(&world, "/helix/streams"), 0);
    helix
        .signed_in
        .store(true, std::sync::atomic::Ordering::SeqCst);
    helix.sign_ins.send_modify(|n| *n += 1);
    wait_for(&counts, "the first read", |_| {
        value(&data, keys::VIEWERS_TWITCH).is_some()
    })
    .await;
}
