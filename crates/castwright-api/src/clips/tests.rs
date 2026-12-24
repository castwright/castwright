// SPDX-License-Identifier: AGPL-3.0-or-later
//! Clips over the API (#687), against a fake cutter and fixture recordings.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use castwright_core::clips::{Probe, RenderJob, Sidecar};
use castwright_core::markers::{NewMarker, Source, Store};
use castwright_core::stream_events;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::auth::Role;
use crate::{Api, Controls};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!(
            "cw-api-clips-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const HOUR: u64 = 3_600_000;
const REC: &str = "castwright-20261220-190000-000.mkv";

/// Every recording file is an hour at 1920×1080; a render writes 1000 bytes counting up.
struct FakeCutter {
    rec_dir: PathBuf,
    files: BTreeMap<String, u64>,
    jobs: Mutex<Vec<RenderJob>>,
    /// The render with this number (from 0) writes half a file, says it's started and
    /// waits for `stop`, as a long encode would.
    block_on: Mutex<Option<usize>>,
    started: Mutex<Option<usize>>,
    renders: Mutex<usize>,
}

impl Renderer for FakeCutter {
    fn probe(&self, path: &Path) -> Result<Probe, String> {
        let name = path.file_name().unwrap().to_str().unwrap();
        let duration_ms = *self.files.get(name).ok_or("not a recording")?;
        Ok(Probe {
            duration_ms,
            width: 1920,
            height: 1080,
        })
    }

    fn render(&self, job: &RenderJob, stop: &dyn Fn() -> bool) -> Result<(), String> {
        let n = {
            let mut r = self.renders.lock().unwrap();
            *r += 1;
            *r - 1
        };
        if *self.block_on.lock().unwrap() == Some(n) {
            std::fs::write(&job.out, b"half").map_err(|e| e.to_string())?;
            *self.started.lock().unwrap() = Some(n);
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while !stop() {
                assert!(std::time::Instant::now() < until, "never told to stop");
                std::thread::sleep(Duration::from_millis(5));
            }
            return Err("stopped".into());
        }
        let bytes: Vec<u8> = (0..1000u32).map(|i| (i % 256) as u8).collect();
        std::fs::write(&job.out, bytes).map_err(|e| e.to_string())?;
        self.jobs.lock().unwrap().push(job.clone());
        Ok(())
    }
}

impl ClipCutter for FakeCutter {
    fn recording_dirs(&self) -> Vec<PathBuf> {
        vec![self.rec_dir.clone()]
    }

    fn canvas(&self) -> (u32, u32) {
        (1920, 1080)
    }
}

struct FakeLive(Mutex<bool>);

impl crate::Live for FakeLive {
    fn live_since(&self) -> Option<std::time::SystemTime> {
        self.0
            .lock()
            .unwrap()
            .then_some(std::time::SystemTime::UNIX_EPOCH)
    }

    fn set_live(&self, live: bool, _end_broadcast: bool) -> Result<(), String> {
        *self.0.lock().unwrap() = live;
        Ok(())
    }
}

struct World {
    api: Api,
    events: Arc<Mutex<stream_events::Store>>,
    markers: Arc<Mutex<Store>>,
    cutter: Arc<FakeCutter>,
    live: Arc<FakeLive>,
    dir: Dir,
}

/// A recording that started at `rec_start` (an hour long), stream events and markers.
fn world(name: &str, config: ClipsConfig, rec_start: u64) -> World {
    let dir = Dir::new(name);
    let rec_dir = dir.0.join("rec");
    std::fs::create_dir_all(&rec_dir).unwrap();
    std::fs::write(rec_dir.join(REC), b"").unwrap();
    std::fs::write(
        rec_dir.join("castwright-20261220-190000.json"),
        serde_json::to_vec(&Sidecar {
            started_ms: rec_start,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    let events = Arc::new(Mutex::new(
        stream_events::Store::open(dir.0.join("events")).unwrap(),
    ));
    let markers = Arc::new(Mutex::new(
        Store::open(dir.0.join("events/markers")).unwrap(),
    ));
    let live = Arc::new(FakeLive(Mutex::new(false)));
    let api = Api::new(
        Arc::new(|| json!({})),
        Controls {
            stream_events: Some(events.clone()),
            markers: Some(markers.clone()),
            clips_config: config,
            live: Some(live.clone()),
            ..Default::default()
        },
    );
    let cutter = Arc::new(FakeCutter {
        rec_dir,
        files: [(REC.to_string(), HOUR)].into(),
        jobs: Mutex::default(),
        block_on: Mutex::default(),
        started: Mutex::default(),
        renders: Mutex::default(),
    });
    api.set_clip_cutter(cutter.clone());
    World {
        api,
        events,
        markers,
        cutter,
        live,
        dir,
    }
}

fn mark(w: &World, stream: u64, at_ms: u64, note: Option<&str>) {
    w.markers
        .lock()
        .unwrap()
        .add(
            stream,
            NewMarker {
                by: "deck".into(),
                source: Source::Deck,
                platform: None,
                note: note.map(str::to_string),
            },
            at_ms,
        )
        .unwrap();
}

async fn rpc(api: &Api, method: &str, params: Value) -> Value {
    api.state
        .handle(
            &json!({"id": 1, "method": method, "params": params}).to_string(),
            true,
            &Role::admin(),
        )
        .await
}

/// Waits for the cut's `done` event, and returns it.
async fn done(rx: &mut tokio::sync::broadcast::Receiver<crate::Event>) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let e = rx.recv().await.unwrap();
            if e.event == "clips" && e.data["done"] == true {
                return e.data;
            }
        }
    })
    .await
    .expect("the cut finished")
}

#[test]
fn byte_ranges_are_read_like_browsers_send_them() {
    assert_eq!(byte_range(None, 100), ByteRange::Whole);
    assert_eq!(byte_range(Some("bytes=0-"), 100), ByteRange::Part(0, 99));
    assert_eq!(
        byte_range(Some("bytes=10-19"), 100),
        ByteRange::Part(10, 19)
    );
    assert_eq!(
        byte_range(Some("bytes=90-500"), 100),
        ByteRange::Part(90, 99)
    );
    assert_eq!(byte_range(Some("bytes=-10"), 100), ByteRange::Part(90, 99));
    assert_eq!(
        byte_range(Some("bytes=100-"), 100),
        ByteRange::Unsatisfiable
    );
    assert_eq!(
        byte_range(Some("bytes=20-10"), 100),
        ByteRange::Unsatisfiable
    );
    assert_eq!(byte_range(Some("bytes=x-"), 100), ByteRange::Unsatisfiable);
    assert_eq!(byte_range(Some("bytes=0-1,5-6"), 100), ByteRange::Whole);
    assert_eq!(byte_range(Some("items=0-1"), 100), ByteRange::Whole);
    // A big file comes a chunk at a time.
    assert_eq!(
        byte_range(Some("bytes=0-"), 10 * CHUNK),
        ByteRange::Part(0, CHUNK - 1)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_is_cut_on_demand_listed_and_decided() {
    let live_at = 1_700_000_000_000;
    let config: ClipsConfig = toml::from_str(
        "before_s = 20\nafter_s = 10\n[[vertical]]\nregions = [{ x = 0, y = 0, w = 1080, h = 1080 }]",
    )
    .unwrap();
    let w = world("demand", config, live_at);
    mark(&w, live_at, live_at + 60_000, Some("first smoke"));
    mark(&w, live_at, live_at + 120_000, None);
    let mut rx = w.api.state.events.subscribe();

    let r = rpc(&w.api, "clips.cut", json!({})).await;
    assert_eq!(
        r["result"],
        json!({"cutting": live_at, "markers": 2}),
        "{r}"
    );
    let d = done(&mut rx).await;
    assert_eq!(d["count"], 2, "{d}");
    assert_eq!(
        w.cutter.jobs.lock().unwrap().len(),
        4,
        "two clips, two verticals"
    );

    let l = rpc(&w.api, "clips.list", json!({})).await;
    let l = &l["result"];
    assert_eq!(l["stream"], live_at);
    assert_eq!(l["streams"], json!([live_at]));
    assert_eq!(l["cutting"], Value::Null);
    assert_eq!(l["live"], false);
    let c = &l["clips"][0];
    assert_eq!(c["marker"], 1);
    assert_eq!(c["note"], "first smoke");
    assert_eq!(c["duration_ms"], 30_000);
    assert_eq!(c["marker_in_ms"], 20_000);
    assert_eq!(c["file"], "marker-1.mp4");
    assert_eq!(c["vertical"], "marker-1-vertical.mp4");
    // Next to the clips, in `clips/` of the recording folder.
    assert!(
        w.dir
            .0
            .join(format!("rec/clips/{live_at}/clips.json"))
            .is_file()
    );

    // A trim, then a drop; a bad trim says why.
    let t = rpc(
        &w.api,
        "clips.decide",
        json!({"stream": live_at, "marker": 1, "action": "trim", "in_ms": 5000, "out_ms": 25000}),
    )
    .await;
    assert_eq!(t["result"]["clip"]["decision"]["action"], "trim", "{t}");
    assert_eq!(t["result"]["clip"]["decision"]["in_ms"], 5000);
    let bad = rpc(
        &w.api,
        "clips.decide",
        json!({"stream": live_at, "marker": 2, "action": "trim", "in_ms": 0, "out_ms": 99000}),
    )
    .await;
    assert_eq!(bad["error"]["code"], 400, "{bad}");
    let none = rpc(
        &w.api,
        "clips.decide",
        json!({"stream": live_at, "marker": 9, "action": "keep"}),
    )
    .await;
    assert_eq!(none["error"]["code"], 404, "{none}");
    rpc(
        &w.api,
        "clips.decide",
        json!({"stream": live_at, "marker": 2, "action": "drop"}),
    )
    .await;
    // One event per decision (the trim's render adds its own as it goes).
    let decided: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|e| e.event == "clips")
        .filter(|e| {
            let c = &e.data["clip"];
            (c["decision"]["action"] == "trim" && c["render"]["state"] == "queued")
                || c["decision"]["action"] == "drop"
        })
        .collect();
    assert_eq!(decided.len(), 2, "one event per decision");

    // Cutting one marker again keeps its decision.
    rpc(&w.api, "clips.cut", json!({"marker": 1})).await;
    done(&mut rx).await;
    let l = rpc(&w.api, "clips.list", json!({"stream": live_at})).await;
    assert_eq!(l["result"]["clips"][0]["decision"]["action"], "trim");
    assert_eq!(l["result"]["clips"][1]["decision"]["action"], "drop");
    let missing = rpc(&w.api, "clips.cut", json!({"marker": 7})).await;
    assert_eq!(missing["error"]["code"], 404, "{missing}");
}

#[tokio::test(flavor = "multi_thread")]
async fn clips_are_cut_when_a_stream_ends_and_never_while_live() {
    let live_at = crate::stream_events::now_ms() - 600_000;
    let config = ClipsConfig {
        auto_delay_s: Some(0),
        ..Default::default()
    };
    let w = world("auto", config, live_at);
    w.events.lock().unwrap().open_session(live_at).unwrap();
    mark(&w, live_at, live_at + 300_000, None);
    *w.live.0.lock().unwrap() = true;
    let r = rpc(&w.api, "clips.cut", json!({})).await;
    assert_eq!(r["error"]["code"], 409, "{r}");

    // The stream ends: off air, broadcast ended.
    *w.live.0.lock().unwrap() = false;
    let mut rx = w.api.state.events.subscribe();
    w.api.state.stream_live_changed(false, true);
    let d = done(&mut rx).await;
    assert_eq!(d["stream"], live_at);
    assert_eq!(d["count"], 1);
    let l = rpc(&w.api, "clips.list", json!({})).await;
    assert_eq!(l["result"]["clips"][0]["file"], "marker-1.mp4");
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_off_leaves_the_end_of_a_stream_alone() {
    let live_at = crate::stream_events::now_ms() - 600_000;
    let config = ClipsConfig {
        auto: Some(false),
        ..Default::default()
    };
    let w = world("auto-off", config, live_at);
    w.events.lock().unwrap().open_session(live_at).unwrap();
    mark(&w, live_at, live_at + 300_000, None);
    w.api.state.stream_live_changed(false, true);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(w.cutter.jobs.lock().unwrap().is_empty());
    assert_eq!(*w.api.state.clips_run.busy.lock().unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn clip_files_are_served_whole_or_by_range_and_nothing_else() {
    let live_at = 1_700_000_000_000;
    let w = world("http", ClipsConfig::default(), live_at);
    mark(&w, live_at, live_at + 60_000, None);
    let mut rx = w.api.state.events.subscribe();
    let app = w.api.router();
    let post = Request::post("/clips/cut").body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(post).await.unwrap().status(), 200);
    done(&mut rx).await;

    let get = |uri: String, range: Option<&'static str>| {
        let app = app.clone();
        async move {
            let mut r = Request::get(uri);
            if let Some(range) = range {
                r = r.header("range", range);
            }
            let res = app.oneshot(r.body(Body::empty()).unwrap()).await.unwrap();
            let status = res.status();
            let headers = res.headers().clone();
            let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, headers, body)
        }
    };
    let url = format!("/clips/{live_at}/marker-1.mp4");
    let (s, h, b) = get(url.clone(), None).await;
    assert_eq!(s, 200);
    assert_eq!(h["content-type"], "video/mp4");
    assert_eq!(h["accept-ranges"], "bytes");
    assert_eq!(b.len(), 1000);
    let (s, h, b) = get(url.clone(), Some("bytes=10-19")).await;
    assert_eq!(s, 206);
    assert_eq!(h["content-range"], "bytes 10-19/1000");
    assert_eq!(&b[..], &(10u8..20).collect::<Vec<_>>()[..]);
    let (s, h, _) = get(url.clone(), Some("bytes=5000-")).await;
    assert_eq!(s, 416);
    assert_eq!(h["content-range"], "bytes */1000");
    // Only files the index names.
    let (s, _, _) = get(format!("/clips/{live_at}/clips.json"), None).await;
    assert_eq!(s, 404);
    let (s, _, _) = get(format!("/clips/{live_at}/..%2F..%2Fsecret"), None).await;
    assert_eq!(s, 404);

    let (s, _, b) = get(format!("/clips?stream={live_at}"), None).await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["clips"][0]["marker"], 1);
}

#[tokio::test]
async fn without_a_cutter_there_are_no_clips() {
    let api = Api::new(Arc::new(|| json!({})), Controls::default());
    let r = rpc(&api, "clips.list", json!({})).await;
    assert_eq!(r["error"]["code"], 404, "{r}");
}

fn three_marks(w: &World, stream: u64) {
    for i in 1..=3 {
        mark(w, stream, stream + i * 60_000, None);
    }
}

/// Waits until the fake's blocking render has started.
async fn render_started(w: &World) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while w.cutter.started.lock().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the blocking render started");
}

/// The running cut was paused: one clip finished, the second's `.part` gone, nothing busy.
async fn assert_paused(
    w: &World,
    rx: &mut tokio::sync::broadcast::Receiver<crate::Event>,
    stream: u64,
) {
    let d = done(rx).await;
    assert_eq!(d["stream"], stream, "{d}");
    assert_eq!(d["paused"], true, "{d}");
    assert_eq!(d["reason"], "live", "{d}");
    assert_eq!(d["count"], 1, "{d}");
    let store = w.api.state.clip_store().unwrap();
    let clips = store.list(stream);
    assert_eq!(clips.len(), 1, "only the finished clip is in the index");
    assert_eq!(clips[0].marker, 1);
    let parts: Vec<_> = std::fs::read_dir(store.stream_dir(stream))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".part"))
        .collect();
    assert!(parts.is_empty(), "{parts:?}");
    assert!(!store.stream_dir(stream).join("marker-2.mp4").exists());
    assert_eq!(*w.api.state.clips_run.busy.lock().unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn going_live_stops_a_running_cut_mid_clip() {
    let live_at = 1_700_000_000_000;
    let w = world("stop-live", ClipsConfig::default(), live_at);
    three_marks(&w, live_at);
    *w.cutter.block_on.lock().unwrap() = Some(1);
    let mut rx = w.api.state.events.subscribe();
    rpc(&w.api, "clips.cut", json!({})).await;
    render_started(&w).await;
    // The next stream starts: the API hears it before the engine says it's live.
    w.api.state.stream_live_changed(true, false);
    assert_paused(&w, &mut rx, live_at).await;
    assert_eq!(
        w.cutter.jobs.lock().unwrap().len(),
        1,
        "nothing after the stop"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_engine_turning_live_stops_a_running_cut_too() {
    let live_at = 1_700_000_000_000;
    let w = world("stop-is-live", ClipsConfig::default(), live_at);
    three_marks(&w, live_at);
    *w.cutter.block_on.lock().unwrap() = Some(1);
    let mut rx = w.api.state.events.subscribe();
    rpc(&w.api, "clips.cut", json!({})).await;
    render_started(&w).await;
    // A reconnect that went straight to live, with no go-live through the API.
    *w.live.0.lock().unwrap() = true;
    assert_paused(&w, &mut rx, live_at).await;

    // Off air again: cutting again picks up, and re-cutting keeps the finished clip's
    // decision.
    *w.live.0.lock().unwrap() = false;
    rpc(
        &w.api,
        "clips.decide",
        json!({"stream": live_at, "marker": 1, "action": "keep"}),
    )
    .await;
    rpc(&w.api, "clips.cut", json!({})).await;
    let d = done(&mut rx).await;
    assert_eq!(d["count"], 3, "{d}");
    let l = rpc(&w.api, "clips.list", json!({})).await;
    assert_eq!(l["result"]["clips"].as_array().unwrap().len(), 3);
    assert_eq!(l["result"]["clips"][0]["decision"]["action"], "keep");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_inside_the_delay_skips_the_cut_and_the_next_end_catches_up() {
    let now = crate::stream_events::now_ms();
    // The recording runs from half an hour ago, through both streams.
    let config = ClipsConfig {
        auto_delay_s: Some(1),
        ..Default::default()
    };
    let w = world("delay", config, now - 1_800_000);
    let first = now - 1_200_000;
    w.events.lock().unwrap().open_session(first).unwrap();
    three_marks(&w, first);
    let mut rx = w.api.state.events.subscribe();
    w.api.state.stream_live_changed(false, true);
    // A quick restart: live again well inside the second.
    tokio::time::sleep(Duration::from_millis(200)).await;
    w.api.state.stream_live_changed(true, false);
    *w.live.0.lock().unwrap() = true;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(w.cutter.jobs.lock().unwrap().is_empty(), "skipped");
    assert_eq!(*w.api.state.clips_run.busy.lock().unwrap(), None);

    // The second stream ends for real: after the delay, both streams' clips are cut.
    let second = w.events.lock().unwrap().session().unwrap().id;
    mark(&w, second, second + 100, Some("restart"));
    *w.live.0.lock().unwrap() = false;
    w.api.state.stream_live_changed(false, true);
    let a = done(&mut rx).await;
    let b = done(&mut rx).await;
    assert_eq!(
        (a["stream"].as_u64(), a["count"].as_u64()),
        (Some(first), Some(3)),
        "{a}"
    );
    assert_eq!(
        (b["stream"].as_u64(), b["count"].as_u64()),
        (Some(second), Some(1)),
        "{b}"
    );
    let store = w.api.state.clip_store().unwrap();
    assert_eq!(store.list(first).len(), 3);
    assert_eq!(store.list(second).len(), 1);
}

/// Waits for a `clips` event that `f` picks, and returns its data.
async fn event_where(
    rx: &mut tokio::sync::broadcast::Receiver<crate::Event>,
    f: impl Fn(&Value) -> bool,
) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let e = rx.recv().await.unwrap();
            if e.event == "clips" && f(&e.data) {
                return e.data;
            }
        }
    })
    .await
    .expect("the event came")
}

fn render_state(d: &Value, state: &str) -> bool {
    d["clip"]["render"]["state"] == state
}

/// A cut of one marker a minute in, 20 s before and 10 s after, with a vertical layout.
async fn cut_one_with_vertical(name: &str) -> (World, u64) {
    let live_at = 1_700_000_000_000;
    let config: ClipsConfig = toml::from_str(
        "before_s = 20\nafter_s = 10\nauto_delay_s = 0\n[[vertical]]\nregions = [{ x = 0, y = 0, w = 1080, h = 1080 }]",
    )
    .unwrap();
    let w = world(name, config, live_at);
    mark(&w, live_at, live_at + 60_000, None);
    let mut rx = w.api.state.events.subscribe();
    rpc(&w.api, "clips.cut", json!({})).await;
    done(&mut rx).await;
    w.cutter.jobs.lock().unwrap().clear();
    (w, live_at)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trim_renders_into_its_own_files_in_the_background() {
    let (w, live_at) = cut_one_with_vertical("trim").await;
    let mut rx = w.api.state.events.subscribe();
    let t = rpc(
        &w.api,
        "clips.decide",
        json!({"stream": live_at, "marker": 1, "action": "trim", "in_ms": 5000, "out_ms": 25000}),
    )
    .await;
    assert_eq!(t["result"]["clip"]["render"]["state"], "queued", "{t}");
    event_where(&mut rx, |d| render_state(d, "rendering")).await;
    let p = event_where(&mut rx, |d| d["progress"].is_u64()).await;
    assert_eq!(
        (p["stream"].as_u64(), p["marker"].as_u64()),
        (Some(live_at), Some(1))
    );
    let ready = event_where(&mut rx, |d| render_state(d, "ready")).await;
    let r = &ready["clip"]["render"];
    assert_eq!(r["file"], "marker-1-trim.mp4", "{ready}");
    assert_eq!(r["vertical"], "marker-1-vertical-trim.mp4");
    assert_eq!(r["from"], "recording");
    assert_eq!(
        (r["in_ms"].as_u64(), r["out_ms"].as_u64()),
        (Some(5000), Some(25000))
    );

    // Cut again from the recording: the clip starts 40 s into the file (the recording
    // started at go-live), so the trim is 45..65 s of it, landscape and vertical.
    let jobs = w.cutter.jobs.lock().unwrap().clone();
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    for j in &jobs {
        assert_eq!(j.pieces.len(), 1, "{j:?}");
        let p = &j.pieces[0];
        assert!(p.source.ends_with(REC), "{j:?}");
        assert_eq!((p.in_ms, p.out_ms), (45_000, 65_000));
    }
    assert!(jobs[1].vertical.is_some());

    let l = rpc(&w.api, "clips.list", json!({})).await;
    assert_eq!(l["result"]["clips"][0]["render"]["state"], "ready");
    assert_eq!(l["result"]["rendering"], Value::Null);
    // The trimmed file is served like the clip.
    let res = w
        .api
        .router()
        .oneshot(
            Request::get(format!("/clips/{live_at}/marker-1-trim.mp4"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), 200);

    // Drop takes the trimmed files away again.
    rpc(
        &w.api,
        "clips.decide",
        json!({"stream": live_at, "marker": 1, "action": "drop"}),
    )
    .await;
    let dir = w.api.state.clip_store().unwrap().stream_dir(live_at);
    assert!(!dir.join("marker-1-trim.mp4").exists());
    assert!(!dir.join("marker-1-vertical-trim.mp4").exists());
    assert!(dir.join("marker-1.mp4").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trim_waits_out_the_stream_and_going_live_stops_its_render() {
    let (w, live_at) = cut_one_with_vertical("trim-live").await;
    // Live: the trim is saved and queued, nothing renders.
    *w.live.0.lock().unwrap() = true;
    let t = rpc(
        &w.api,
        "clips.decide",
        json!({"stream": live_at, "marker": 1, "action": "trim", "in_ms": 5000, "out_ms": 25000}),
    )
    .await;
    assert_eq!(t["result"]["clip"]["render"]["state"], "queued", "{t}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(w.cutter.jobs.lock().unwrap().is_empty());
    let l = rpc(&w.api, "clips.list", json!({})).await;
    assert_eq!(l["result"]["clips"][0]["render"]["state"], "queued");

    // The stream ends: the trim renders after the delay (nothing's missing to cut). Its
    // vertical render (the fourth since the start) blocks until it's told to stop.
    *w.cutter.block_on.lock().unwrap() = Some(3);
    w.events
        .lock()
        .unwrap()
        .open_session(crate::stream_events::now_ms())
        .unwrap();
    *w.live.0.lock().unwrap() = false;
    let mut rx = w.api.state.events.subscribe();
    w.api.state.stream_live_changed(false, true);
    event_where(&mut rx, |d| render_state(d, "rendering")).await;
    render_started(&w).await;
    let l = rpc(&w.api, "clips.list", json!({})).await;
    assert_eq!(l["result"]["rendering"]["marker"], 1, "{l}");

    // Live again mid-render: it stops, queued for after this stream, the old files alone.
    w.api.state.stream_live_changed(true, false);
    let p = event_where(&mut rx, |d| d["paused"] == true).await;
    assert_eq!(
        (p["marker"].as_u64(), p["reason"].as_str()),
        (Some(1), Some("live"))
    );
    let store = w.api.state.clip_store().unwrap();
    let c = &store.list(live_at)[0];
    assert_eq!(
        c.render.as_ref().unwrap().state,
        castwright_core::clips::RenderState::Queued
    );
    let parts: Vec<_> = std::fs::read_dir(store.stream_dir(live_at))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".part"))
        .collect();
    assert!(parts.is_empty(), "{parts:?}");
    assert!(!store.stream_dir(live_at).join("marker-1-trim.mp4").exists());
    // The worker is gone; a decision now doesn't start it while live.
    tokio::time::timeout(Duration::from_secs(5), async {
        while w.api.state.clips_run.worker.lock().unwrap().running {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the worker stopped");

    // Off air for good: the next end renders it.
    *w.live.0.lock().unwrap() = false;
    w.api.state.stream_live_changed(false, true);
    let ready = event_where(&mut rx, |d| render_state(d, "ready")).await;
    assert_eq!(ready["clip"]["render"]["file"], "marker-1-trim.mp4");
    assert!(
        store
            .stream_dir(live_at)
            .join("marker-1-trim.mp4")
            .is_file()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn with_auto_off_a_trim_saved_while_live_still_renders_after_the_stream() {
    let live_at = 1_700_000_000_000;
    let config = ClipsConfig {
        auto: Some(false),
        auto_delay_s: Some(0),
        ..Default::default()
    };
    let w = world("trim-auto-off", config, live_at);
    mark(&w, live_at, live_at + 60_000, None);
    mark(&w, live_at, live_at + 120_000, None);
    let mut rx = w.api.state.events.subscribe();
    rpc(&w.api, "clips.cut", json!({"marker": 1})).await;
    done(&mut rx).await;
    *w.live.0.lock().unwrap() = true;
    rpc(
        &w.api,
        "clips.decide",
        json!({"stream": live_at, "marker": 1, "action": "trim", "in_ms": 1000, "out_ms": 9000}),
    )
    .await;
    w.events
        .lock()
        .unwrap()
        .open_session(crate::stream_events::now_ms())
        .unwrap();
    *w.live.0.lock().unwrap() = false;
    w.api.state.stream_live_changed(false, true);
    let ready = event_where(&mut rx, |d| render_state(d, "ready")).await;
    assert_eq!(ready["clip"]["render"]["file"], "marker-1-trim.mp4");
    // Auto is off: marker 2 still has no clip.
    let l = rpc(&w.api, "clips.list", json!({})).await;
    assert_eq!(l["result"]["clips"].as_array().unwrap().len(), 1);
}
