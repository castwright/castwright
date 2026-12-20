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

    fn render(&self, job: &RenderJob) -> Result<(), String> {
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
    let decided: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|e| e.event == "clips")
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
    let w = world("auto", ClipsConfig::default(), live_at);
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
    assert_eq!(*w.api.state.clips_busy.lock().unwrap(), None);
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
