// SPDX-License-Identifier: AGPL-3.0-or-later
//! The YouTube counts reader (#220) against a fake Data API on loopback: a broadcast that goes
//! on air and ends, the quota ledger's cut, YouTube's own `quotaExceeded`, a refused sign-in,
//! and going off air. Nothing here talks to googleapis.com: the reader only gets the fake's URL
//! and a made-up token.

mod common;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::data::DataStore;
use castwright_core::stream_events::keys;
use castwright_engine::youtube::Api;
use castwright_engine::youtube_chat::{Connect, Ledger};
use castwright_engine::youtube_counts::{Config, Reader, Status, keep_viewers_total};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(10);
const BROADCAST: &str = "fake-broadcast";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Video {
    Scheduled,
    Live(u64),
    Hidden,
    Ended,
}

/// What the fake answers, changed by the test as it goes.
struct World {
    video: Video,
    subs: u64,
    /// `subscriptions.list?myRecentSubscribers=true`'s items, newest first.
    subscribers: Vec<Value>,
    /// Answer every request with this status instead: 401, or 403 `quotaExceeded`.
    fail: Option<u16>,
    /// Every request's path and query.
    seen: Vec<String>,
}

impl Default for World {
    fn default() -> Self {
        Self {
            video: Video::Live(123),
            subs: 1230,
            subscribers: Vec::new(),
            fail: None,
            seen: Vec::new(),
        }
    }
}

type Shared = Arc<Mutex<World>>;

/// A stand-in for the Data API: `GET /youtube/v3/{videos,channels}`.
fn fake(world: Shared) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/youtube/v3", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let (head, _) = common::read_request(&mut c);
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
            let (status, body) = {
                let mut w = world.lock().unwrap();
                w.seen.push(target.clone());
                match w.fail {
                    Some(401) => (
                        401,
                        json!({"error": {"code": 401, "message": "Invalid Credentials",
                            "errors": [{"reason": "authError"}]}}),
                    ),
                    Some(403) => (
                        403,
                        json!({"error": {"code": 403, "message": "The request cannot be completed because you have exceeded your quota.",
                            "errors": [{"reason": "quotaExceeded"}]}}),
                    ),
                    _ => match path.as_str() {
                        "/youtube/v3/videos" => {
                            assert!(target.contains("part=liveStreamingDetails"), "{target}");
                            assert!(target.contains(&format!("id={BROADCAST}")), "{target}");
                            let start = "2026-12-06T20:00:00Z";
                            let d = match w.video {
                                Video::Scheduled => json!({"scheduledStartTime": start}),
                                Video::Live(n) => json!({"actualStartTime": start,
                                    "concurrentViewers": n.to_string()}),
                                Video::Hidden => json!({"actualStartTime": start}),
                                Video::Ended => json!({"actualStartTime": start,
                                    "actualEndTime": "2026-12-06T22:00:00Z"}),
                            };
                            (
                                200,
                                json!({"items": [{"id": BROADCAST, "liveStreamingDetails": d}]}),
                            )
                        }
                        "/youtube/v3/channels" => {
                            assert!(target.contains("part=statistics"), "{target}");
                            assert!(target.contains("mine=true"), "{target}");
                            (
                                200,
                                json!({"items": [{"statistics": {
                                    "subscriberCount": w.subs.to_string(),
                                    "hiddenSubscriberCount": false,
                                    "viewCount": "99999"}}]}),
                            )
                        }
                        "/youtube/v3/subscriptions" => {
                            assert!(target.contains("myRecentSubscribers=true"), "{target}");
                            assert!(target.contains("subscriberSnippet"), "{target}");
                            (200, json!({"items": w.subscribers}))
                        }
                        _ => (
                            404,
                            json!({"error": {"code": 404, "message": "no such path"}}),
                        ),
                    },
                }
            };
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

fn quick() -> Config {
    Config {
        viewers_every: Duration::from_millis(200),
        subs_every: Duration::from_secs(60),
        new_subs_every: Duration::from_millis(200),
        quota_wait: Duration::from_millis(200),
        retry: Duration::from_millis(100),
        retry_max: Duration::from_secs(1),
    }
}

struct Rig {
    world: Shared,
    data: Arc<DataStore>,
    ledger: Arc<Ledger>,
    /// Sign-ins made.
    connects: Arc<AtomicU32>,
    reader: Option<Reader>,
}

/// A reader against the fake, with a ledger of `budget` units of which `spent` are used.
fn rig(world: World, budget: u64, spent: u64) -> Rig {
    let world: Shared = Arc::new(Mutex::new(world));
    let base = fake(world.clone());
    let data = Arc::new(DataStore::default());
    keep_viewers_total(&data);
    let ledger = Ledger::open(None, budget);
    ledger.charge(spent);
    let connects = Arc::new(AtomicU32::new(0));
    let (l, n) = (ledger.clone(), connects.clone());
    let connect: Connect = Arc::new(move || {
        n.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(Api::at(&base, "fake-token", Some(l.clone()))))
    });
    let reader = Reader::spawn(
        BROADCAST.into(),
        connect,
        ledger.clone(),
        data.clone(),
        quick(),
    );
    Rig {
        world,
        data,
        ledger,
        connects,
        reader: Some(reader),
    }
}

impl Rig {
    fn wait_for(&self, what: &str, ok: impl Fn(&Status) -> bool) -> Status {
        let t = Instant::now();
        loop {
            let s = self.reader.as_ref().unwrap().status();
            if ok(&s) {
                return s;
            }
            assert!(t.elapsed() < WAIT, "waited for {what}; status: {s:#?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn value(&self, key: &str) -> Option<Value> {
        self.data.get(key).map(|e| e.value)
    }

    /// Waits for `key` to hold `want`: the status changes before the data store is written,
    /// so a value read straight after a status wait can still be the old one.
    fn expect_value(&self, key: &str, want: Option<Value>) {
        let t = Instant::now();
        loop {
            let got = self.value(key);
            if got == want {
                return;
            }
            assert!(t.elapsed() < WAIT, "{key}: {got:?}, waited for {want:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn reads(&self, path: &str) -> usize {
        let p = format!("/youtube/v3/{path}?");
        self.world
            .lock()
            .unwrap()
            .seen
            .iter()
            .filter(|t| t.starts_with(&p))
            .count()
    }

    fn all_reads(&self) -> usize {
        self.world.lock().unwrap().seen.len()
    }
}

#[test]
fn live_then_ended_viewers_go_null_and_the_total_keeps_twitch() {
    let rig = rig(
        World {
            video: Video::Scheduled,
            ..World::default()
        },
        10_000,
        0,
    );
    rig.data
        .set(keys::VIEWERS_TWITCH, json!(40), "twitch")
        .unwrap();

    // Not on air yet: null, never 0.
    rig.wait_for("waiting", |s| s.state == "waiting" && s.subs.is_some());
    rig.expect_value(keys::VIEWERS_YOUTUBE, Some(Value::Null));
    rig.expect_value(keys::VIEWERS_TOTAL, Some(json!(40)));
    rig.expect_value(
        keys::SUBS_YOUTUBE,
        Some(json!({"value": 1230, "rounded": true})),
    );

    // On air.
    rig.world.lock().unwrap().video = Video::Live(123);
    rig.wait_for("live", |s| s.viewers == Some(123));
    rig.expect_value(keys::VIEWERS_YOUTUBE, Some(json!(123)));
    rig.expect_value(keys::VIEWERS_TOTAL, Some(json!(163)));
    assert_eq!(rig.data.get(keys::VIEWERS_YOUTUBE).unwrap().by, "youtube");

    // YouTube hides the count for a while: null, and the total is Twitch's alone.
    rig.world.lock().unwrap().video = Video::Hidden;
    rig.wait_for("hidden", |s| s.state == "live" && s.viewers.is_none());
    rig.expect_value(keys::VIEWERS_TOTAL, Some(json!(40)));
    rig.world.lock().unwrap().video = Video::Live(150);
    rig.wait_for("live again", |s| s.viewers == Some(150));
    rig.expect_value(keys::VIEWERS_TOTAL, Some(json!(190)));

    // The broadcast ends.
    rig.world.lock().unwrap().video = Video::Ended;
    rig.wait_for("ended", |s| s.state == "ended");
    rig.expect_value(keys::VIEWERS_YOUTUBE, Some(Value::Null));
    rig.expect_value(keys::VIEWERS_TOTAL, Some(json!(40)));
    // Subscribers keep their last value.
    rig.expect_value(
        keys::SUBS_YOUTUBE,
        Some(json!({"value": 1230, "rounded": true})),
    );

    // Once ended, it stops asking for viewers.
    let videos = rig.reads("videos");
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(rig.reads("videos"), videos);
    // One subscriber read in all (every 60 s here), and every read went through the ledger.
    assert_eq!(rig.reads("channels"), 1);
    assert_eq!(rig.ledger.used(), rig.all_reads() as u64);
}

#[test]
fn the_quota_cut_stops_every_read() {
    // A 100-unit day with 88 spent: the 90 % cut leaves two reads.
    let rig = rig(World::default(), 100, 88);
    rig.wait_for("paused", |s| s.state == "paused");
    let st = rig.reader.as_ref().unwrap().status_json();
    assert_eq!(st["quota"]["used"], 90);
    assert_eq!(st["quota"]["cut"], true);
    assert_eq!(st["quota"]["warning"], true);
    assert_eq!(rig.all_reads(), 2);
    // The viewers it read are no longer vouched for.
    rig.expect_value(keys::VIEWERS_YOUTUBE, Some(Value::Null));
    rig.expect_value(keys::VIEWERS_TOTAL, Some(Value::Null));

    // Nothing more is asked while the cut holds.
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(rig.all_reads(), 2);
    assert_eq!(rig.ledger.used(), 90);
}

#[test]
fn youtube_saying_the_quota_is_used_up_pauses_and_recovers() {
    let rig = rig(
        World {
            fail: Some(403),
            ..World::default()
        },
        10_000,
        0,
    );
    let s = rig.wait_for("paused", |s| s.state == "paused");
    assert!(s.message.unwrap().contains("quota"));
    rig.expect_value(keys::VIEWERS_YOUTUBE, Some(Value::Null));

    rig.world.lock().unwrap().fail = None;
    rig.wait_for("live", |s| s.state == "live" && s.viewers == Some(123));
}

#[test]
fn a_refused_sign_in_signs_in_again() {
    let rig = rig(
        World {
            fail: Some(401),
            ..World::default()
        },
        10_000,
        0,
    );
    rig.wait_for("signing in again", |s| {
        s.state == "error" && rig.connects.load(Ordering::SeqCst) >= 2
    });
    rig.world.lock().unwrap().fail = None;
    rig.wait_for("live", |s| s.viewers == Some(123));
}

#[test]
fn going_off_air_nulls_viewers_and_stops_reading() {
    let mut rig = rig(World::default(), 10_000, 0);
    rig.data
        .set(keys::VIEWERS_TWITCH, json!(40), "twitch")
        .unwrap();
    rig.wait_for("live", |s| s.viewers == Some(123));
    rig.expect_value(keys::VIEWERS_TOTAL, Some(json!(163)));

    rig.reader.take(); // dropped, as going off air does
    rig.expect_value(keys::VIEWERS_YOUTUBE, Some(Value::Null));
    rig.expect_value(keys::VIEWERS_TOTAL, Some(json!(40)));
    let n = rig.all_reads();
    std::thread::sleep(Duration::from_millis(700));
    // At most one read already in flight when it stopped.
    assert!(rig.all_reads() <= n + 1);
    rig.expect_value(keys::VIEWERS_YOUTUBE, Some(Value::Null));
}

/// #272: a reader that started before anyone signed in waits on its backoff, which is far
/// longer than the test; only the sign-in signal can make it read in time. Then a second
/// sign-in while it reads makes it sign in again at once, though nothing is due.
#[test]
fn a_new_sign_in_reaches_the_reader_without_a_restart() {
    let world: Shared = Arc::new(Mutex::new(World::default()));
    let base = fake(world.clone());
    let data = Arc::new(DataStore::default());
    let ledger = Ledger::open(None, 10_000);
    let signed_in = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let connects = Arc::new(AtomicU32::new(0));
    let (l, s, n) = (ledger.clone(), signed_in.clone(), connects.clone());
    let connect: Connect = Arc::new(move || {
        n.fetch_add(1, Ordering::SeqCst);
        if !s.load(Ordering::SeqCst) {
            return Err("not signed in to YouTube — run `castwright-engine youtube-login`".into());
        }
        Ok(Arc::new(Api::at(&base, "fake-token", Some(l.clone()))))
    });
    let (tx, rx) = tokio::sync::watch::channel(0u64);
    let reader = Reader::spawn_with_sign_ins(
        BROADCAST.into(),
        connect,
        ledger,
        data.clone(),
        Config {
            viewers_every: Duration::from_secs(600),
            subs_every: Duration::from_secs(600),
            new_subs_every: Duration::from_secs(600),
            quota_wait: Duration::from_secs(600),
            retry: Duration::from_secs(600),
            retry_max: Duration::from_secs(600),
        },
        Some(rx),
    );
    let wait_for = |what: &str, ok: &dyn Fn(&Status) -> bool| {
        let t = Instant::now();
        loop {
            let st = reader.status();
            if ok(&st) {
                return st;
            }
            assert!(t.elapsed() < WAIT, "waited for {what}; status: {st:#?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for("the failed sign-in", &|s| s.state == "error");
    assert!(world.lock().unwrap().seen.is_empty());

    // Signed in from the desk.
    signed_in.store(true, Ordering::SeqCst);
    tx.send_modify(|n| *n += 1);
    let st = wait_for("the counts", &|s| {
        s.viewers == Some(123) && s.subs == Some(1230)
    });
    assert_eq!(st.state, "live");
    assert_eq!(
        data.get(keys::VIEWERS_YOUTUBE).map(|e| e.value),
        Some(json!(123))
    );
    let before = connects.load(Ordering::SeqCst);
    let reads = world.lock().unwrap().seen.len();

    // Signed in again (another account, say): sign in and read everything now.
    world.lock().unwrap().subs = 4560;
    tx.send_modify(|n| *n += 1);
    wait_for("the new sign-in's counts", &|s| s.subs == Some(4560));
    assert_eq!(
        connects.load(Ordering::SeqCst),
        before + 1,
        "signed in once more"
    );
    assert!(
        world.lock().unwrap().seen.len() >= reads + 2,
        "read both again"
    );
    reader.stop();
}

/// A subscription item as `subscriptions.list` gives it; the channel is `UC` + `channel`.
fn subscriber(id: &str, channel: &str, name: &str, at: &str) -> Value {
    json!({"id": id, "snippet": {"publishedAt": at},
           "subscriberSnippet": {"title": name, "channelId": format!("UC{channel}")}})
}

/// #546: the first read only notes who's there (apart from anyone who subscribed after the
/// reader started); each later newcomer is one `youtube` `follow` event, oldest first; a
/// channel that unsubscribes and subscribes again (a new subscription id) makes no second
/// alert; and a reader with nowhere to send them never asks.
#[test]
fn new_subscribers_become_follow_events_once() {
    use castwright_core::stream_events::{Kind, Platform, StreamEvent};

    // Without a sink: no subscriptions reads at all.
    let plain = rig(World::default(), 10_000, 0);
    plain.wait_for("the counts", |s| {
        s.viewers == Some(123) && s.subs == Some(1230)
    });
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(plain.reads("subscriptions"), 0);
    drop(plain);

    let future = "2099-01-01T00:00:00Z";
    let world: Shared = Arc::new(Mutex::new(World {
        subscribers: vec![
            subscriber("late", "late", "Joined Just Now", future),
            subscriber("old2", "old2", "Old Fan", "2020-01-02T00:00:00Z"),
            subscriber("old1", "old1", "Older Fan", "2020-01-01T00:00:00Z"),
        ],
        ..World::default()
    }));
    let base = fake(world.clone());
    let data = Arc::new(DataStore::default());
    let ledger = Ledger::open(None, 10_000);
    let l = ledger.clone();
    let connect: Connect =
        Arc::new(move || Ok(Arc::new(Api::at(&base, "fake-token", Some(l.clone())))));
    let got: Arc<Mutex<Vec<StreamEvent>>> = Arc::default();
    let g = got.clone();
    let reader = Reader::spawn_with(
        BROADCAST.into(),
        connect,
        ledger,
        data,
        quick(),
        None,
        Some(Arc::new(move |e: StreamEvent| {
            g.lock().unwrap().push(e);
            Ok(true)
        })),
    );
    let wait = |n: usize| {
        let t = Instant::now();
        while got.lock().unwrap().len() < n {
            assert!(t.elapsed() < WAIT, "{:#?}", reader.status());
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait(1);
    // Two new ones arrive, newest first.
    {
        let mut w = world.lock().unwrap();
        let mut list = vec![
            // Toggled the button: a new subscription id, the same channels.
            subscriber("old1-again", "old1", "Older Fan", "2026-12-15T20:00:09Z"),
            subscriber("n1-again", "n1", "First", "2026-12-15T20:00:08Z"),
            subscriber("n2", "n2", "Second", "2026-12-15T20:00:05Z"),
            subscriber("n1", "n1", "First", "2026-12-15T20:00:00Z"),
        ];
        list.append(&mut w.subscribers);
        w.subscribers = list;
    }
    wait(3);
    std::thread::sleep(Duration::from_millis(600));
    let got = got.lock().unwrap();
    let names: Vec<&str> = got.iter().map(|e| e.user.display.as_str()).collect();
    assert_eq!(
        names,
        ["Joined Just Now", "First", "Second"],
        "once each, in order"
    );
    for e in got.iter() {
        assert_eq!((e.platform, e.kind), (Platform::Youtube, Kind::Follow));
        assert!(!e.test);
        e.validate().unwrap();
    }
    assert_eq!(got[1].platform_id.as_deref(), Some("yt-sub:n1"));
    assert_eq!(got[1].user.id.as_deref(), Some("UCn1"));
    assert_eq!(got[1].at, "2026-12-15T20:00:00Z");
    assert_eq!(reader.status().new_subs, 3);
}
