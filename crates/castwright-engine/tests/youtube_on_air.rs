// SPDX-License-Identifier: AGPL-3.0-or-later
//! Putting a YouTube broadcast on air (#512) against a fake Data API on loopback: video that
//! arrives late, refused transitions and their reasons, a monitor stream, a manual retry, the
//! quota and going off air first. Nothing here talks to googleapis.com.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_engine::youtube::{Api, Broadcast, OnAirEnd, Pace, Progress};
use castwright_engine::youtube_chat::Ledger;
use serde_json::{Value, json};

const BROADCAST: &str = "fake-broadcast";
const STREAM: &str = "fake-stream";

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
        }
    }
}

type Shared = Arc<Mutex<World>>;

fn answer(world: &Shared, method: &str, target: &str) -> (u16, Value) {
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
        ("GET", "/youtube/v3/liveBroadcasts") => {
            assert_eq!(q("id").as_deref(), Some(BROADCAST), "{target}");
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
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let head = String::from_utf8_lossy(&req).to_string();
            let mut first = head.lines().next().unwrap_or_default().split(' ');
            let method = first.next().unwrap_or_default().to_string();
            let target = first.next().unwrap_or_default().to_string();
            let (status, body) = answer(&world, &method, &target);
            let out = body.to_string();
            let _ = write!(
                c,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                out.len()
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
    let r = run(&w, None, false, Duration::from_millis(700), &no_kick());
    let Err(OnAirEnd::Stopped(p)) = r.result else {
        panic!("{:?}", r.result)
    };
    let tries = w.lock().unwrap().transitions.len();
    // 30, 60, 120, 120, … ms apart over 700 ms: several tries, far fewer than the polls.
    assert!((3..=12).contains(&tries), "{tries} tries");
    assert!(r.seen.len() > tries * 2, "{} polls", r.seen.len());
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
