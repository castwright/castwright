// SPDX-License-Identifier: AGPL-3.0-or-later
//! Putting a YouTube broadcast on air (#512) against a fake Data API on loopback: video that
//! arrives late, refused transitions and their reasons, a monitor stream, a manual retry, the
//! quota and going off air first. Then finding the broadcast for a key (#517): a scheduled one
//! bound to the key's stream is reused and its own stream is read; one bound to another key
//! is left alone. The latency setting reaches only a broadcast Castwright makes (#536). And the
//! go-live order (#523): a new broadcast is bound before the push
//! starts, so YouTube's auto-start fires. Nothing here talks to googleapis.com.

mod common;

use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::model::YouTubeLatency;
use castwright_engine::youtube::{
    Api, Broadcast, Clock, HeldPush, OnAirEnd, Pace, Progress, Template,
};
use castwright_engine::youtube_chat::Ledger;
use serde_json::{Value, json};

const BROADCAST: &str = "fake-broadcast";
const STREAM: &str = "fake-stream";
const KEY: &str = "fake-key";
const OTHER_STREAM: &str = "other-stream";

/// What the fake answers, changed by the test as it goes.
struct World {
    life_cycle: String,
    stream: String,
    /// The answers to the next transitions: `None` accepts, `Some(reason)` refuses with 403.
    /// Once empty, every transition is accepted.
    answers: VecDeque<Option<&'static str>>,
    /// The stream turns `active` after this many more stream reads.
    active_in: u32,
    /// Answer the next broadcast reads with a 500.
    fail_reads: u32,
    /// Every transition asked for (`live`, `testing`).
    transitions: Vec<String>,
    /// The configuration issues the stream reports.
    issues: Value,
    /// YouTube's auto-start: after this many more broadcast reads the video arrives and the
    /// broadcast is `live` at once, between two stream reads.
    auto_start_in: u32,
    /// What `liveBroadcasts.list?broadcastStatus=…` lists (the ones waiting or on air).
    listed: Vec<Value>,
    /// Every `liveBroadcasts.bind` as (broadcast, stream).
    binds: Vec<(String, String)>,
    /// Broadcasts inserted.
    inserted: u32,
    /// The body of each insert.
    insert_bodies: Vec<Value>,
    /// Broadcasts updated (auto-stop turned off).
    updated: Vec<String>,
    /// Every stream id whose status was read.
    stream_reads: Vec<String>,
    /// YouTube's real auto-start (#523): it fires only on the stream's inactive → active edge
    /// with a broadcast already bound, and while it's on every manual transition is refused
    /// with `invalidTransition`.
    auto_start: bool,
    /// Whether `BROADCAST` is bound to `STREAM`.
    bound: bool,
}

impl World {
    /// The push starts and YouTube receives video.
    fn video_arrives(&mut self) {
        let edge = self.stream != "active";
        self.stream = "active".into();
        if edge && self.auto_start && self.bound && self.life_cycle == "ready" {
            self.life_cycle = "live".into();
        }
    }
}

impl Default for World {
    fn default() -> Self {
        Self {
            life_cycle: "ready".into(),
            stream: "inactive".into(),
            answers: VecDeque::new(),
            active_in: 0,
            fail_reads: 0,
            transitions: Vec::new(),
            issues: json!([]),
            auto_start_in: 0,
            listed: Vec::new(),
            binds: Vec::new(),
            inserted: 0,
            insert_bodies: Vec::new(),
            updated: Vec::new(),
            stream_reads: Vec::new(),
            auto_start: false,
            bound: false,
        }
    }
}

type Shared = Arc<Mutex<World>>;

fn answer(world: &Shared, method: &str, target: &str, body: &str) -> (u16, Value) {
    let path = target.split('?').next().unwrap_or_default();
    let q = |k: &str| {
        target
            .split_once('?')
            .map(|(_, q)| q)
            .unwrap_or_default()
            .split('&')
            .find_map(|kv| kv.strip_prefix(&format!("{k}=")).map(str::to_string))
    };
    let mut w = world.lock().unwrap();
    match (method, path) {
        ("GET", "/youtube/v3/liveBroadcasts") if q("broadcastStatus").is_some() => {
            let want = q("broadcastStatus").unwrap();
            let items: Vec<Value> = w
                .listed
                .iter()
                .filter(|b| {
                    let lc = b["status"]["lifeCycleStatus"].as_str().unwrap_or_default();
                    match want.as_str() {
                        "active" => matches!(lc, "live" | "liveStarting" | "testing"),
                        "upcoming" => matches!(lc, "ready" | "created"),
                        _ => true,
                    }
                })
                .cloned()
                .collect();
            (200, json!({ "items": items }))
        }
        ("GET", "/youtube/v3/liveStreams") if q("mine").is_some() => (
            200,
            json!({"items": [
                {"id": OTHER_STREAM, "cdn": {"ingestionInfo": {"streamName": "other-key"}}},
                {"id": STREAM, "cdn": {"ingestionInfo": {"streamName": KEY}}},
            ]}),
        ),
        ("POST", "/youtube/v3/liveBroadcasts") => {
            w.inserted += 1;
            w.insert_bodies
                .push(serde_json::from_str(body).expect("an insert sends JSON"));
            (
                200,
                json!({"id": BROADCAST, "status": {"lifeCycleStatus": "created"}}),
            )
        }
        ("POST", "/youtube/v3/liveBroadcasts/bind") => {
            let (id, stream) = (q("id").unwrap(), q("streamId").unwrap());
            w.binds.push((id.clone(), stream.clone()));
            w.bound = id == BROADCAST && stream == STREAM;
            (
                200,
                json!({"id": id, "contentDetails": {"boundStreamId": stream}}),
            )
        }
        ("PUT", "/youtube/v3/liveBroadcasts") => {
            w.updated.push(target.to_string());
            (200, json!({}))
        }
        ("GET", "/youtube/v3/liveBroadcasts") => {
            assert_eq!(q("id").as_deref(), Some(BROADCAST), "{target}");
            if w.auto_start_in > 0 {
                w.auto_start_in -= 1;
                if w.auto_start_in == 0 {
                    w.stream = "active".into();
                    w.life_cycle = "live".into();
                }
            }
            if w.fail_reads > 0 {
                w.fail_reads -= 1;
                return (
                    500,
                    json!({"error": {"code": 500, "message": "Backend Error",
                    "errors": [{"reason": "backendError"}]}}),
                );
            }
            (
                200,
                json!({"items": [{"id": BROADCAST, "status": {"lifeCycleStatus": w.life_cycle}}]}),
            )
        }
        ("GET", "/youtube/v3/liveStreams") => {
            w.stream_reads.push(q("id").unwrap_or_default());
            assert_eq!(q("id").as_deref(), Some(STREAM), "{target}");
            if w.active_in > 0 {
                w.active_in -= 1;
                if w.active_in == 0 {
                    w.stream = "active".into();
                }
            }
            let health = if w.stream == "active" {
                "good"
            } else {
                "noData"
            };
            (
                200,
                json!({"items": [{"id": STREAM, "status": {"streamStatus": w.stream,
                    "healthStatus": {"status": health, "configurationIssues": w.issues}}}]}),
            )
        }
        ("POST", "/youtube/v3/liveBroadcasts/transition") => {
            assert_eq!(q("id").as_deref(), Some(BROADCAST), "{target}");
            let to = q("broadcastStatus").unwrap_or_default();
            w.transitions.push(to.clone());
            if w.auto_start {
                return (
                    403,
                    json!({"error": {"code": 403, "message": "Invalid transition",
                        "errors": [{"reason": "invalidTransition"}]}}),
                );
            }
            match w.answers.pop_front().flatten() {
                Some(reason) => (
                    403,
                    json!({"error": {"code": 403, "message": format!("refused: {reason}"),
                        "errors": [{"reason": reason}]}}),
                ),
                None => {
                    w.life_cycle = match to.as_str() {
                        "testing" => "testing",
                        _ => "liveStarting",
                    }
                    .into();
                    (
                        200,
                        json!({"id": BROADCAST, "status": {"lifeCycleStatus": w.life_cycle}}),
                    )
                }
            }
        }
        _ => (
            404,
            json!({"error": {"code": 404, "message": "no such path"}}),
        ),
    }
}

/// A stand-in for the Data API's broadcast and stream calls.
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

fn quick() -> Pace {
    Pace {
        poll: Duration::from_millis(20),
        fast_for: Duration::from_secs(60),
        poll_max: Duration::from_millis(100),
        retry: Duration::from_millis(30),
        retry_max: Duration::from_millis(120),
        tick: Duration::from_millis(5),
    }
}

fn broadcast(monitor: bool) -> Broadcast {
    Broadcast {
        id: BROADCAST.into(),
        title: "TEST STREAM".into(),
        stream_id: STREAM.into(),
        source: "created",
        auto_stop: false,
        monitor,
        privacy: "public".into(),
        latency: "ultraLow".into(),
    }
}

struct Run {
    result: Result<Progress, OnAirEnd>,
    seen: Vec<Progress>,
}

/// Run `bring_on_air` against `world` until it ends or `stop_after` passes.
fn run(
    world: &Shared,
    ledger: Option<Arc<Ledger>>,
    monitor: bool,
    stop_after: Duration,
    kick: &AtomicBool,
) -> Run {
    let api = Api::at(&fake(world.clone()), "fake-token", ledger);
    let until = Instant::now() + stop_after;
    let keep_going = || Instant::now() < until;
    let mut seen = Vec::new();
    let result = api.bring_on_air(&broadcast(monitor), &quick(), &keep_going, kick, &mut |p| {
        seen.push(p.clone())
    });
    Run { result, seen }
}

/// A clock that moves only when the code under test sleeps: each sleep advances it by
/// exactly what was asked, and nothing else does, however slow the runner.
struct StepClock {
    base: Instant,
    gone: Mutex<Duration>,
}

impl Default for StepClock {
    fn default() -> Self {
        Self {
            base: Instant::now(),
            gone: Mutex::new(Duration::ZERO),
        }
    }
}

impl Clock for StepClock {
    fn now(&self) -> Instant {
        self.base + *self.gone.lock().unwrap()
    }
    fn sleep(&self, d: Duration) {
        *self.gone.lock().unwrap() += d;
    }
}

fn world(w: World) -> Shared {
    Arc::new(Mutex::new(w))
}

fn no_kick() -> AtomicBool {
    AtomicBool::new(false)
}

#[test]
fn video_that_arrives_late_still_goes_on_air_and_refusals_say_why() {
    let w = world(World {
        active_in: 5,
        answers: [Some("errorStreamInactive"), None].into(),
        ..Default::default()
    });
    let r = run(&w, None, false, Duration::from_secs(10), &no_kick());
    let p = r.result.expect("on air");
    assert_eq!(p.life_cycle, "liveStarting");
    assert_eq!(p.attempts, 2);
    assert!(p.active_after_s.is_some());
    assert_eq!(
        w.lock().unwrap().transitions,
        ["live", "live"],
        "no monitor stream: straight to live"
    );
    // Nothing was tried before the video arrived; the refusal showed while waiting.
    assert!(r.seen.iter().any(|p| !p.receiving && p.attempts == 0));
    let refused = r
        .seen
        .iter()
        .find_map(|p| p.refused.clone())
        .expect("the refusal was reported");
    assert_eq!(refused.reason, "errorStreamInactive");
}

#[test]
fn a_stream_that_never_goes_active_is_never_transitioned_and_says_so() {
    let w = world(World::default());
    let r = run(&w, None, false, Duration::from_millis(300), &no_kick());
    let Err(OnAirEnd::Stopped(p)) = r.result else {
        panic!("{:?}", r.result)
    };
    assert!(w.lock().unwrap().transitions.is_empty());
    assert!(!p.receiving);
    assert_eq!(p.health.as_deref(), Some("noData"));
    let s = p.summary();
    assert!(
        s.contains("isn't receiving video") && s.contains("inactive"),
        "{s}"
    );
}

#[test]
fn a_refused_transition_keeps_being_retried_with_backoff_until_off_air() {
    let w = world(World {
        stream: "active".into(),
        answers: std::iter::repeat_n(Some("invalidTransition"), 100).collect(),
        issues: json!([{"type": "gopSizeLong", "severity": "error",
            "description": "Keyframe frequency is too long"}]),
        ..Default::default()
    });
    // On a clock only the loop moves, so the schedule is the pace's, not the runner's (#556).
    let clock = StepClock::default();
    let api = Api::at(&fake(w.clone()), "fake-token", None);
    let until = clock.now() + Duration::from_millis(700);
    let mut seen = Vec::new();
    let result = api.bring_on_air_on(
        &clock,
        &broadcast(false),
        &quick(),
        &|| clock.now() < until,
        &no_kick(),
        &mut |p| seen.push(p.clone()),
    );
    let Err(OnAirEnd::Stopped(p)) = result else {
        panic!("{result:?}")
    };
    let tries = w.lock().unwrap().transitions.len();
    // Polls every 20 ms; tries at 0, 40, 100, 220, 340, 460 and 580 ms (30, 60, then 120 ms
    // backoff, each landing on the next poll): seven tries in 35 polls over 700 ms.
    assert_eq!(tries, 7);
    assert_eq!(seen.len(), 35);
    assert!(p.receiving);
    assert_eq!(p.refused.as_ref().unwrap().reason, "invalidTransition");
    assert_eq!(p.issues, ["gopSizeLong: Keyframe frequency is too long"]);
    let s = p.summary();
    assert!(
        s.contains("receiving video but refused") && s.contains("invalidTransition"),
        "{s}"
    );
}

#[test]
fn with_a_monitor_stream_it_goes_through_testing() {
    let w = world(World {
        stream: "active".into(),
        ..Default::default()
    });
    let r = run(&w, None, true, Duration::from_secs(10), &no_kick());
    assert!(r.result.is_ok(), "{:?}", r.result);
    assert_eq!(w.lock().unwrap().transitions, ["testing", "live"]);
}

#[test]
fn a_manual_retry_tries_at_once_even_without_video() {
    let w = world(World {
        answers: [Some("errorStreamInactive")].into(),
        ..Default::default()
    });
    let kick = AtomicBool::new(true);
    let r = run(&w, None, false, Duration::from_millis(300), &kick);
    let Err(OnAirEnd::Stopped(p)) = r.result else {
        panic!("{:?}", r.result)
    };
    assert_eq!(w.lock().unwrap().transitions, ["live"], "one forced try");
    assert_eq!(p.refused.unwrap().reason, "errorStreamInactive");
}

#[test]
fn transitions_hold_off_when_the_quota_is_nearly_spent() {
    let w = world(World {
        stream: "active".into(),
        ..Default::default()
    });
    let ledger = Ledger::open(None, 10_000);
    ledger.charge(9_950);
    let r = run(
        &w,
        Some(ledger),
        false,
        Duration::from_millis(200),
        &no_kick(),
    );
    let Err(OnAirEnd::Stopped(p)) = r.result else {
        panic!("{:?}", r.result)
    };
    assert!(w.lock().unwrap().transitions.is_empty());
    assert!(p.quota_held);
    assert!(p.summary().contains("quota"), "{}", p.summary());
}

#[test]
fn a_failed_status_read_is_not_the_end() {
    let w = world(World {
        stream: "active".into(),
        fail_reads: 3,
        ..Default::default()
    });
    let r = run(&w, None, false, Duration::from_secs(10), &no_kick());
    assert!(r.result.is_ok(), "{:?}", r.result);
    assert!(r.seen.iter().any(|p| p.read_error.is_some()));
}

#[test]
fn an_ended_broadcast_stops_the_loop() {
    let w = world(World {
        life_cycle: "complete".into(),
        ..Default::default()
    });
    let r = run(&w, None, false, Duration::from_secs(10), &no_kick());
    let Err(OnAirEnd::Ended(e)) = r.result else {
        panic!("{:?}", r.result)
    };
    assert!(e.contains("complete"), "{e}");
}

#[test]
fn a_redundant_transition_is_not_a_refusal() {
    let w = world(World {
        stream: "active".into(),
        answers: [Some("redundantTransition")].into(),
        ..Default::default()
    });
    let api = Api::at(&fake(w.clone()), "fake-token", None);
    let w2 = w.clone();
    let mut polls = 0;
    let r = api.bring_on_air(
        &broadcast(false),
        &quick(),
        &|| true,
        &no_kick(),
        &mut |p| {
            polls += 1;
            assert!(polls < 500, "never went on air");
            if p.attempts == 1 {
                assert!(p.refused.is_none(), "not reported as a refusal");
                // YouTube moves it on by itself.
                w2.lock().unwrap().life_cycle = "live".into();
            }
        },
    );
    assert_eq!(r.unwrap().life_cycle, "live");
    assert_eq!(w.lock().unwrap().transitions.len(), 1);
}

/// A broadcast as `liveBroadcasts.list` sends it.
fn listed(id: &str, stream: &str, life_cycle: &str, start: &str) -> Value {
    json!({"id": id, "snippet": {"title": format!("t-{id}"), "scheduledStartTime": start},
           "contentDetails": {"boundStreamId": stream, "enableAutoStop": false,
                              "monitorStream": {"enableMonitorStream": false}},
           "status": {"lifeCycleStatus": life_cycle}})
}

#[test]
fn a_reused_scheduled_broadcast_reads_its_bound_stream_even_when_auto_start_wins() {
    // The 0.1.60 on-air check (#517): a broadcast scheduled the day before, bound to the key,
    // and auto-start put it live between two polls. `/live` said `noData` all stream.
    let w = world(World {
        listed: vec![listed(BROADCAST, STREAM, "ready", "2026-12-14T23:00:00Z")],
        auto_start_in: 3,
        ..Default::default()
    });
    let api = Api::at(&fake(w.clone()), "fake-token", None);
    let b = api.prepare(KEY, &Default::default()).expect("prepared");
    assert_eq!(
        (b.id.as_str(), b.source, b.stream_id.as_str()),
        (BROADCAST, "scheduled", STREAM)
    );
    {
        let w = w.lock().unwrap();
        assert!(w.binds.is_empty() && w.inserted == 0, "reused, not made");
    }
    let r = api.bring_on_air(&b, &quick(), &|| true, &no_kick(), &mut |_| {});
    let p = r.expect("on air");
    assert_eq!(p.life_cycle, "live");
    assert_eq!(p.attempts, 0, "auto-start did it");
    assert!(p.receiving, "{p:?}");
    assert_eq!(p.stream.as_deref(), Some("active"));
    assert_eq!(p.health.as_deref(), Some("good"));
    assert!(p.active_after_s.is_some());
    let w = w.lock().unwrap();
    assert!(
        w.stream_reads.iter().all(|s| s == STREAM),
        "{:?}",
        w.stream_reads
    );
}

#[test]
fn a_broadcast_bound_to_another_key_is_left_alone_and_a_new_one_is_bound() {
    let w = world(World {
        listed: vec![
            listed("theirs", OTHER_STREAM, "ready", "2026-12-14T23:00:00Z"),
            listed("theirs-live", OTHER_STREAM, "live", "2026-12-14T22:00:00Z"),
        ],
        stream: "active".into(),
        ..Default::default()
    });
    let api = Api::at(&fake(w.clone()), "fake-token", None);
    assert_eq!(api.inspect(KEY).unwrap(), None, "nothing on this key");
    let b = api.prepare(KEY, &Default::default()).expect("prepared");
    assert_eq!(
        (b.id.as_str(), b.source, b.stream_id.as_str()),
        (BROADCAST, "created", STREAM)
    );
    {
        let w = w.lock().unwrap();
        assert_eq!(w.inserted, 1);
        assert_eq!(
            w.binds,
            [(BROADCAST.to_string(), STREAM.to_string())],
            "only the new one is bound, to the key's stream"
        );
        assert!(w.updated.is_empty(), "the other key's broadcasts untouched");
    }
    let p = api
        .bring_on_air(&b, &quick(), &|| true, &no_kick(), &mut |_| {})
        .expect("on air");
    assert!(p.receiving);
    assert!(w.lock().unwrap().stream_reads.iter().all(|s| s == STREAM));
}

#[test]
fn a_made_broadcast_gets_the_latency_and_a_scheduled_one_keeps_its_own() {
    for (latency, sent) in [
        (YouTubeLatency::default(), "ultraLow"),
        (YouTubeLatency::Low, "low"),
        (YouTubeLatency::Normal, "normal"),
    ] {
        let w = world(World::default());
        let api = Api::at(&fake(w.clone()), "fake-token", None);
        let t = Template {
            latency,
            ..Default::default()
        };
        let b = api.prepare(KEY, &t).expect("prepared");
        assert_eq!(b.source, "created");
        let w = w.lock().unwrap();
        let d = &w.insert_bodies[0]["contentDetails"];
        assert_eq!(d["latencyPreference"], sent);
        assert_eq!(d["enableDvr"], true, "{sent}");
    }

    // Scheduled in Studio with its own latency: reused as it is, nothing updated.
    let w = world(World {
        listed: vec![listed(BROADCAST, STREAM, "ready", "2026-12-14T23:00:00Z")],
        ..Default::default()
    });
    let api = Api::at(&fake(w.clone()), "fake-token", None);
    let t = Template {
        latency: YouTubeLatency::UltraLow,
        ..Default::default()
    };
    let b = api.prepare(KEY, &t).expect("prepared");
    assert_eq!(b.source, "scheduled");
    let w = w.lock().unwrap();
    assert!(
        w.insert_bodies.is_empty() && w.updated.is_empty(),
        "left alone"
    );
}

#[test]
fn a_new_broadcast_bound_before_the_push_goes_live_by_auto_start() {
    // #523: nothing scheduled on the key, so go-live creates a broadcast. The YouTube push is
    // held until it's bound, then the video arrives and auto-start puts it on air.
    let w = world(World {
        auto_start: true,
        ..Default::default()
    });
    let api = Api::at(&fake(w.clone()), "fake-token", None);
    let w2 = w.clone();
    let push = HeldPush::new(move || w2.lock().unwrap().video_arrives());
    push.release_after(Duration::from_secs(60), || panic!("the bind released it"));
    let b = api.prepare(KEY, &Default::default()).expect("prepared");
    assert_eq!(b.source, "created");
    assert_eq!(
        w.lock().unwrap().stream,
        "inactive",
        "no video before the bind"
    );
    assert!(push.release());
    let p = api
        .bring_on_air(&b, &quick(), &|| true, &no_kick(), &mut |_| {})
        .expect("on air");
    assert_eq!(p.life_cycle, "live");
    assert_eq!(p.attempts, 0, "auto-start did it");
    assert!(p.receiving);
    assert!(w.lock().unwrap().transitions.is_empty());
}

#[test]
fn pushing_before_the_bind_leaves_a_new_broadcast_waiting() {
    // The 12-14 and 12-15 18:50 runs: the video was already arriving when the new broadcast
    // was bound, so auto-start never fired and every transition was refused.
    let w = world(World {
        auto_start: true,
        ..Default::default()
    });
    w.lock().unwrap().video_arrives();
    let api = Api::at(&fake(w.clone()), "fake-token", None);
    let b = api.prepare(KEY, &Default::default()).expect("prepared");
    let until = Instant::now() + Duration::from_millis(300);
    let r = api.bring_on_air(
        &b,
        &quick(),
        &|| Instant::now() < until,
        &no_kick(),
        &mut |_| {},
    );
    let Err(OnAirEnd::Stopped(p)) = r else {
        panic!("{r:?}")
    };
    assert_eq!(p.life_cycle, "ready");
    assert_eq!(p.refused.unwrap().reason, "invalidTransition");
}

#[test]
fn a_held_push_starts_once_and_never_waits_past_its_timeout() {
    use std::sync::atomic::Ordering::SeqCst;
    use std::sync::mpsc;
    let starts = Arc::new(Mutex::new(0));
    let timed_out = Arc::new(AtomicBool::new(false));
    // The wait is one the test ends itself, so which comes first is the test's call, not a
    // race between `release()` and a timer (#556).
    let held_wait = || {
        let (end, ended) = mpsc::channel::<()>();
        (end, move || {
            let _ = ended.recv();
        })
    };

    // Released by the bind before the wait runs out: starts once, and the timeout does nothing.
    let s = starts.clone();
    let push = HeldPush::new(move || *s.lock().unwrap() += 1);
    let t = timed_out.clone();
    let (end, wait) = held_wait();
    let waiter = push.release_when(wait, move || t.store(true, SeqCst));
    assert!(push.release());
    assert!(!push.release(), "already started");
    end.send(()).unwrap();
    waiter.join().unwrap();
    assert_eq!(*starts.lock().unwrap(), 1);
    assert!(!timed_out.load(SeqCst), "the bind released it");

    // A bind that never comes back: the push starts when the wait runs out.
    let s = starts.clone();
    let push = HeldPush::new(move || *s.lock().unwrap() += 1);
    let t = timed_out.clone();
    let (end, wait) = held_wait();
    let waiter = push.release_when(wait, move || t.store(true, SeqCst));
    assert!(push.held(), "nothing starts before the wait ends");
    end.send(()).unwrap();
    waiter.join().unwrap();
    assert!(!push.held());
    assert_eq!(*starts.lock().unwrap(), 2);
    assert!(timed_out.load(SeqCst), "the timeout is reported");
    assert!(!push.release());

    // And `release_after` is that same wait on a timer: it starts the push without help.
    let s = starts.clone();
    let push = HeldPush::new(move || *s.lock().unwrap() += 1);
    push.release_after(Duration::from_millis(1), || {})
        .join()
        .unwrap();
    assert!(!push.held());
    assert_eq!(*starts.lock().unwrap(), 3);
}

/// `liveStarting` isn't where the status stays (#587): reads go on until YouTube says `live`,
/// and stop there.
#[test]
fn live_starting_is_followed_until_live() {
    let w = world(World {
        life_cycle: "liveStarting".into(),
        ..Default::default()
    });
    let api = Api::at(&fake(w.clone()), "fake-token", None);
    let reads = Arc::new(Mutex::new(0u32));
    let (w2, r2) = (w.clone(), reads.clone());
    let mut seen = Vec::new();
    let last = api.follow_to_live(
        BROADCAST,
        &quick(),
        &move || {
            // YouTube flips to live on the third read.
            let mut n = r2.lock().unwrap();
            *n += 1;
            if *n >= 3 {
                w2.lock().unwrap().life_cycle = "live".into();
            }
            true
        },
        &mut |lc| seen.push(lc.to_string()),
    );
    assert_eq!(last.as_deref(), Some("live"));
    assert_eq!(seen.last().map(String::as_str), Some("live"));
    // Stopped once it read `live`: no more polling after that.
    let before = *reads.lock().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(*reads.lock().unwrap(), before);
}

/// Off air while it's still starting: it stops reading at once.
#[test]
fn following_stops_when_the_output_goes_off_air() {
    let w = world(World {
        life_cycle: "liveStarting".into(),
        ..Default::default()
    });
    let api = Api::at(&fake(w.clone()), "fake-token", None);
    let until = Instant::now() + Duration::from_millis(150);
    let start = Instant::now();
    let last = api.follow_to_live(BROADCAST, &quick(), &|| Instant::now() < until, &mut |_| {});
    assert_eq!(last.as_deref(), Some("liveStarting"));
    assert!(start.elapsed() < Duration::from_secs(2));
}
