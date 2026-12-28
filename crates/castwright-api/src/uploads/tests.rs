// SPDX-License-Identifier: AGPL-3.0-or-later
//! The upload queue over the API (#858), against a fake uploader and fixture recordings.

use std::collections::BTreeMap;
use std::sync::Mutex;

use castwright_core::clips::Sidecar;
use castwright_core::stream_events;
use serde_json::json;

use super::*;
use crate::auth::Role;
use crate::{Api, Controls};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!(
            "cw-api-uploads-{name}-{}-{:?}",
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
const REC: &str = "castwright-20261220-190000";

/// What a fake upload does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Behaviour {
    /// Sends the file in ten steps, then it's up.
    Upload,
    /// Sends half, says where to resume, and waits to be stopped.
    Block,
    Fail(&'static str),
    /// Opens a YouTube session, then fails for good.
    FailAfterSession,
    Passing,
}

/// What one `prepare` was asked: the files, audio alone, the cut.
type Prepared = (Vec<PathBuf>, bool, Option<Cut>);

struct FakeUploader {
    dir: PathBuf,
    rec_dir: PathBuf,
    files: BTreeMap<String, u64>,
    behaviour: Mutex<Behaviour>,
    /// (job id, file, resume URI it was handed) per upload call.
    calls: Mutex<Vec<(u64, PathBuf, Option<String>)>>,
    prepared: Mutex<Vec<Prepared>>,
    /// How far before a cut's in point a made video starts: the keyframe.
    keyframe_early_ms: u64,
    blocked: Mutex<bool>,
}

impl Uploader for FakeUploader {
    fn recording_dirs(&self) -> Vec<PathBuf> {
        vec![self.rec_dir.clone()]
    }

    fn queue_file(&self) -> PathBuf {
        self.dir.join("state/uploads.json")
    }

    fn media_dir(&self) -> PathBuf {
        self.rec_dir.join("uploads")
    }

    fn probe_ms(&self, path: &Path) -> Result<u64, String> {
        let name = path.file_name().unwrap().to_str().unwrap();
        self.files
            .get(name)
            .copied()
            .ok_or("not a recording".into())
    }

    fn prepare(
        &self,
        files: &[PathBuf],
        out: &Path,
        audio_only: bool,
        cut: Option<Cut>,
        _stop: &dyn Fn() -> bool,
    ) -> Result<u64, String> {
        self.prepared
            .lock()
            .unwrap()
            .push((files.to_vec(), audio_only, cut));
        std::fs::write(out, vec![7u8; 1000]).map_err(|e| e.to_string())?;
        Ok(match cut {
            None => 0,
            Some(c) if audio_only => c.in_ms,
            Some(c) => c.in_ms.saturating_sub(self.keyframe_early_ms),
        })
    }

    fn upload(&self, job: &Job, file: &Path, ctl: &dyn Control) -> Result<Uploaded, UploadError> {
        self.calls
            .lock()
            .unwrap()
            .push((job.id, file.to_path_buf(), job.resume.clone()));
        let total = std::fs::metadata(file).map_or(0, |m| m.len());
        match *self.behaviour.lock().unwrap() {
            Behaviour::Upload => {
                for i in 1..=10 {
                    ctl.progress(total * i / 10, total);
                }
                Ok(Uploaded {
                    id: format!("up-{}", job.id),
                    url: Some(format!("https://example.invalid/{}", job.id)),
                })
            }
            Behaviour::Block => {
                ctl.progress(total / 2, total);
                ctl.resume_at(Some("https://upload.invalid/session/1"));
                *self.blocked.lock().unwrap() = true;
                let until = Instant::now() + Duration::from_secs(10);
                while !ctl.stopped() {
                    assert!(Instant::now() < until, "never told to stop");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(UploadError::Stopped)
            }
            Behaviour::Fail(m) => Err(UploadError::Fatal(m.into())),
            Behaviour::FailAfterSession => {
                ctl.resume_at(Some("https://upload.invalid/session/2"));
                Err(UploadError::Fatal("YouTube refused it".into()))
            }
            Behaviour::Passing => Err(UploadError::Retry {
                message: "HTTP 503".into(),
                after: None,
            }),
        }
    }
}

struct FakeLive {
    live: Mutex<bool>,
    recording: Mutex<Option<std::time::SystemTime>>,
}

impl crate::Live for FakeLive {
    fn live_since(&self) -> Option<std::time::SystemTime> {
        self.live
            .lock()
            .unwrap()
            .then_some(std::time::SystemTime::UNIX_EPOCH)
    }

    fn set_live(&self, live: bool, _end_broadcast: bool) -> Result<(), String> {
        *self.live.lock().unwrap() = live;
        Ok(())
    }

    fn recording_since(&self) -> Option<std::time::SystemTime> {
        *self.recording.lock().unwrap()
    }
}

struct FakeEditor(Mutex<String>);

impl crate::Editor for FakeEditor {
    fn state(&self) -> crate::EditState {
        crate::EditState {
            seq: 0,
            can_undo: false,
            can_redo: false,
        }
    }
    fn config(&self) -> castwright_core::Config {
        let toml = self.0.lock().unwrap().clone();
        castwright_core::Config::from_toml(&format!("schema_version = 1\n{toml}\n")).unwrap()
    }
    fn apply(&self, _: castwright_core::edit::Op) -> Result<castwright_core::edit::Change, String> {
        Err("read-only".into())
    }
    fn undo(&self) -> Result<castwright_core::edit::Change, String> {
        Err("read-only".into())
    }
    fn redo(&self) -> Result<castwright_core::edit::Change, String> {
        Err("read-only".into())
    }
}

const CONFIG: &str = r#"
[[upload]]
id = "yt"
site = "youtube"
title = "{title} {date}"
description = "{chapters}"

[[upload]]
id = "sc"
site = "soundcloud"

[[upload]]
id = "mc"
site = "mixcloud"
enabled = false
"#;

struct World {
    api: Api,
    events: Arc<Mutex<stream_events::Store>>,
    up: Arc<FakeUploader>,
    live: Arc<FakeLive>,
    editor: Arc<FakeEditor>,
    dir: Dir,
}

/// Two hour-long recording files whose recording started at `rec_start`.
fn world_in(dir: Dir, rec_start: u64) -> World {
    let rec_dir = dir.0.join("rec");
    std::fs::create_dir_all(&rec_dir).unwrap();
    for n in ["000", "001"] {
        let path = rec_dir.join(format!("{REC}-{n}.mkv"));
        std::fs::write(&path, vec![1u8; 500]).unwrap();
        // Last written when the recording stopped, after the stream.
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(7200))
            .unwrap();
    }
    std::fs::write(
        rec_dir.join(format!("{REC}.json")),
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
    let live = Arc::new(FakeLive {
        live: Mutex::new(false),
        recording: Mutex::new(None),
    });
    let editor = Arc::new(FakeEditor(Mutex::new(CONFIG.into())));
    let api = Api::new(
        Arc::new(|| json!({})),
        Controls {
            stream_events: Some(events.clone()),
            live: Some(live.clone()),
            editor: Some(editor.clone()),
            ..Default::default()
        },
    );
    let up = Arc::new(FakeUploader {
        dir: dir.0.clone(),
        rec_dir,
        files: [
            (format!("{REC}-000.mkv"), HOUR),
            (format!("{REC}-001.mkv"), HOUR),
        ]
        .into(),
        behaviour: Mutex::new(Behaviour::Upload),
        calls: Mutex::default(),
        prepared: Mutex::default(),
        keyframe_early_ms: 1500,
        blocked: Mutex::default(),
    });
    World {
        api,
        events,
        up,
        live,
        editor,
        dir,
    }
}

fn world(name: &str) -> World {
    // The recording's first hour ends just after now; [`stream`] moves it into the stream.
    world_in(Dir::new(name), now_ms().saturating_sub(HOUR) + 50)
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

/// Waits until `check` holds for the job list.
async fn until(api: &Api, what: &str, check: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let jobs = api.state.uploads_list().unwrap()["jobs"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if check(&jobs) {
            return jobs;
        }
        assert!(Instant::now() < deadline, "never: {what}; jobs: {jobs:#?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn state_of(jobs: &[Value], dest: &str) -> String {
    jobs.iter()
        .find(|j| j["destination"]["id"] == dest)
        .map(|j| j["state"].as_str().unwrap().to_string())
        .unwrap_or_default()
}

/// Goes live and ends the stream through the stream events, like `live.set` does. The
/// recording's first hour ends 75 ms into the stream, so the stream is in both hour files
/// however busy the machine is.
fn stream(w: &World) -> u64 {
    w.api.state.stream_live_changed(true, false);
    let id = w.events.lock().unwrap().session().unwrap().id;
    let sidecar = w.up.rec_dir.join(format!("{REC}.json"));
    if sidecar.exists() {
        let s = Sidecar {
            started_ms: now_ms() + 75 - HOUR,
            ..Default::default()
        };
        std::fs::write(&sidecar, serde_json::to_vec(&s).unwrap()).unwrap();
    }
    std::thread::sleep(Duration::from_millis(150));
    w.api.state.stream_live_changed(false, true);
    id
}

#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_a_stream_queues_and_uploads_each_enabled_destination() {
    let w = world("end");
    w.api.set_uploader(w.up.clone());
    let mut rx = w.api.state.events.subscribe();
    let stream = stream(&w);
    // Done, and the last progress in: both are written under the queue's lock, but the
    // test mustn't rely on which lands first.
    let jobs = until(&w.api, "both done", |j| {
        j.len() == 2
            && state_of(j, "yt") == "done"
            && state_of(j, "sc") == "done"
            && j.iter()
                .all(|j| j["progress"]["sent"] == j["progress"]["total"])
    })
    .await;
    // The disabled Mixcloud destination wasn't queued.
    assert!(jobs.iter().all(|j| j["destination"]["id"] != "mc"));
    let yt = jobs
        .iter()
        .find(|j| j["destination"]["id"] == "yt")
        .unwrap();
    assert_eq!(yt["stream"], stream);
    assert_eq!(yt["uploaded"]["id"], format!("up-{}", yt["id"]));
    // No title was read; the date is the recording's, from its name.
    assert_eq!(yt["meta"]["title"], "Stream 2026-12-20");
    let sc = jobs
        .iter()
        .find(|j| j["destination"]["id"] == "sc")
        .unwrap();
    assert_eq!(sc["meta"]["title"], "Stream (2026-12-20)");
    assert_eq!(yt["recording"]["files"].as_array().unwrap().len(), 2);
    assert_eq!(yt["progress"]["sent"], yt["progress"]["total"]);
    assert!(yt.get("resume").is_none());
    // YouTube's two hour files were joined; SoundCloud got the audio alone.
    let prepared = w.up.prepared.lock().unwrap().clone();
    assert_eq!(prepared.len(), 2, "{prepared:?}");
    assert!(prepared.iter().any(|(f, audio, _)| *audio && f.len() == 2));
    assert!(prepared.iter().any(|(f, audio, _)| !*audio && f.len() == 2));
    // Made files go once nothing needs them.
    media_gone(&w).await;
    // Events said so as it went.
    let mut saw_progress = false;
    let mut saw_done = false;
    while let Ok(e) = rx.try_recv() {
        if e.event == "upload" {
            saw_progress |= e.data.get("progress").is_some();
            saw_done |= e.data["job"]["state"] == "done";
        }
    }
    assert!(saw_progress && saw_done);
    // Queueing the same stream again is skipped: it went up once per destination.
    let again = rpc(&w.api, "uploads.queue", json!({"stream": stream})).await;
    assert_eq!(again["result"]["queued"], json!([]), "{again}");
    assert_eq!(again["result"]["skipped"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn going_live_stops_an_upload_and_off_air_carries_on() {
    let w = world("live");
    *w.up.behaviour.lock().unwrap() = Behaviour::Block;
    w.api.set_uploader(w.up.clone());
    stream(&w);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !*w.up.blocked.lock().unwrap() {
        assert!(Instant::now() < deadline, "the upload never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Go live: it stops at once and goes back in line.
    *w.live.live.lock().unwrap() = true;
    w.api.state.stream_live_changed(true, false);
    let jobs = until(&w.api, "back in line", |j| {
        j.iter()
            .any(|j| j["state"] == "queued" && j["waiting"] == "live")
    })
    .await;
    assert!(jobs.iter().any(|j| j["resumable"] == true));
    // Nothing starts while live, however often it's poked.
    let calls = w.up.calls.lock().unwrap().len();
    w.api.uploads_tick();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(w.up.calls.lock().unwrap().len(), calls);
    // Off air (the broadcast ended): the queue runs again, and the YouTube job is handed
    // where to resume.
    *w.up.behaviour.lock().unwrap() = Behaviour::Upload;
    *w.live.live.lock().unwrap() = false;
    w.api.state.stream_live_changed(false, true);
    until(&w.api, "all done", |j| {
        !j.is_empty() && j.iter().all(|j| j["state"] == "done")
    })
    .await;
    let calls = w.up.calls.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|(_, _, r)| r.as_deref() == Some("https://upload.invalid/session/1")),
        "{calls:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_keeps_the_queue_and_resumes_where_it_was() {
    let dir = Dir::new("restart");
    let rec_start = now_ms().saturating_sub(HOUR);
    let path = {
        let w = world_in(dir, rec_start);
        *w.up.behaviour.lock().unwrap() = Behaviour::Block;
        w.api.set_uploader(w.up.clone());
        stream(&w);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !*w.up.blocked.lock().unwrap() {
            assert!(Instant::now() < deadline, "the upload never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The engine stops mid-upload: what's on disk is what a crash leaves.
        let saved = std::fs::read(w.up.queue_file()).unwrap();
        let path = w.dir.0.clone();
        w.api.state.uploads_going_live();
        until(&w.api, "stopped", |j| {
            j.iter().all(|j| j["state"] != "uploading")
        })
        .await;
        std::fs::write(w.up.queue_file(), saved).unwrap();
        // Keep the folder for the second engine.
        std::mem::forget(w.dir);
        path
    };
    let w = world_in(Dir(path), rec_start);
    let q = Queue::open(w.up.queue_file());
    assert!(q.jobs().iter().any(|j| j.resume.is_some()));
    assert!(q.jobs().iter().all(|j| j.state == State::Queued));
    w.api.set_uploader(w.up.clone());
    until(&w.api, "all done after the restart", |j| {
        j.len() == 2 && j.iter().all(|j| j["state"] == "done")
    })
    .await;
    let calls = w.up.calls.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|(_, _, r)| r.as_deref() == Some("https://upload.invalid/session/1")),
        "{calls:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_recording_holds_the_jobs_of_its_stream() {
    let w = world("recording");
    // A recording started before the stream and still running.
    *w.live.recording.lock().unwrap() =
        Some(std::time::SystemTime::now() - Duration::from_secs(60));
    w.api.set_uploader(w.up.clone());
    stream(&w);
    until(&w.api, "held", |j| {
        j.len() == 2 && j.iter().all(|j| j["waiting"] == "recording")
    })
    .await;
    assert!(w.up.calls.lock().unwrap().is_empty());
    *w.live.recording.lock().unwrap() = None;
    w.api.uploads_tick();
    until(&w.api, "done", |j| j.iter().all(|j| j["state"] == "done")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_retry_and_cancel_through_the_routes() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let w = world("routes");
    *w.up.behaviour.lock().unwrap() = Behaviour::Fail("not signed in to SoundCloud");
    w.api.set_uploader(w.up.clone());
    stream(&w);
    let jobs = until(&w.api, "failed", |j| {
        j.len() == 2 && j.iter().all(|j| j["state"] == "failed")
    })
    .await;
    assert_eq!(jobs[0]["error"], "not signed in to SoundCloud");
    let id = jobs[0]["id"].as_u64().unwrap();
    let other = jobs[1]["id"].as_u64().unwrap();
    // Retry over HTTP: it goes back in line and up.
    *w.up.behaviour.lock().unwrap() = Behaviour::Upload;
    let r = w
        .api
        .router()
        .oneshot(
            Request::post(format!("/uploads/{id}/retry"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    until(&w.api, "retried", |j| {
        j.iter().any(|j| j["id"] == id && j["state"] == "done")
    })
    .await;
    // A done job can't be retried or cancelled; a failed one can be cancelled, and then
    // retried, but not cancelled twice.
    let again = rpc(&w.api, "uploads.retry", json!({ "id": id })).await;
    assert_eq!(again["error"]["code"], 409, "{again}");
    let done = rpc(&w.api, "uploads.cancel", json!({ "id": id })).await;
    assert_eq!(done["error"]["code"], 409, "{done}");
    let c = rpc(&w.api, "uploads.cancel", json!({ "id": other })).await;
    assert_eq!(c["result"]["job"]["state"], "cancelled", "{c}");
    let c = rpc(&w.api, "uploads.cancel", json!({ "id": other })).await;
    assert_eq!(c["error"]["code"], 409, "{c}");
    let r = rpc(&w.api, "uploads.retry", json!({ "id": other })).await;
    assert!(r["result"]["job"].is_object(), "{r}");
    until(&w.api, "other done", |j| {
        j.iter().all(|j| j["state"] == "done")
    })
    .await;
    let missing = rpc(&w.api, "uploads.retry", json!({ "id": 999 })).await;
    assert_eq!(missing["error"]["code"], 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_passing_failure_waits_then_gives_up_after_its_tries() {
    let w = world("passing");
    *w.up.behaviour.lock().unwrap() = Behaviour::Passing;
    w.api.set_uploader(w.up.clone());
    stream(&w);
    let jobs = until(&w.api, "waiting to retry", |j| {
        j.len() == 2 && j.iter().all(|j| j["waiting"] == "retry")
    })
    .await;
    assert!(
        jobs.iter()
            .all(|j| j["attempts"] == 1 && j["not_before_ms"].is_u64())
    );
    // Run the clock forward: each try waits longer, and the last leaves it failed.
    for _ in 1..MAX_ATTEMPTS {
        w.api
            .state
            .with_queue(|q| {
                let ids: Vec<u64> = q.jobs().iter().map(|j| j.id).collect();
                for id in ids {
                    q.get_mut(id).unwrap().not_before_ms = Some(0);
                }
            })
            .unwrap();
        let before = w.up.calls.lock().unwrap().len();
        w.api.uploads_tick();
        let deadline = Instant::now() + Duration::from_secs(10);
        while w.up.calls.lock().unwrap().len() < before + 2
            || *w.api.state.uploads.worker.lock().unwrap()
        {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    until(&w.api, "failed", |j| {
        j.iter().all(|j| j["state"] == "failed")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn queueing_by_hand_needs_an_ended_stream_and_a_destination() {
    let w = world("byhand");
    w.api.set_uploader(w.up.clone());
    let r = rpc(&w.api, "uploads.queue", json!({})).await;
    assert_eq!(r["error"]["code"], 404, "{r}");
    // A stream with no recording found fails clearly.
    for n in ["000", "001"] {
        std::fs::remove_file(w.up.rec_dir.join(format!("{REC}-{n}.mkv"))).unwrap();
    }
    let r = rpc(
        &w.api,
        "uploads.queue",
        json!({"stream": 5, "destination": "mc"}),
    )
    .await;
    assert_eq!(r["result"]["queued"].as_array().unwrap().len(), 1, "{r}");
    let jobs = until(&w.api, "failed", |j| {
        j.iter().all(|j| j["state"] == "failed")
    })
    .await;
    assert!(
        jobs[0]["error"]
            .as_str()
            .unwrap()
            .contains("no recording holds this stream"),
        "{jobs:?}"
    );
    let r = rpc(
        &w.api,
        "uploads.queue",
        json!({"stream": 5, "destination": "nope"}),
    )
    .await;
    assert_eq!(r["error"]["code"], 404);
}

/// Waits until the made files are gone: they go just after a job says it's done.
async fn media_gone(w: &World) {
    let media = w.up.rec_dir.join("uploads");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left: Vec<_> = std::fs::read_dir(&media)
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        if left.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "made files left: {left:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn job_of(jobs: &[Value], dest: &str) -> Value {
    jobs.iter()
        .find(|j| j["destination"]["id"] == dest)
        .cloned()
        .unwrap_or_default()
}

/// Ends a stream while the engine still counts as live, so its jobs wait: the test can change
/// them before they run.
fn stream_held(w: &World) -> u64 {
    *w.live.live.lock().unwrap() = true;
    let s = stream(w);
    let deadline = Instant::now() + Duration::from_secs(10);
    while w.api.state.with_queue(|q| q.jobs().len()).unwrap() < 2 {
        assert!(Instant::now() < deadline, "never queued");
        std::thread::sleep(Duration::from_millis(5));
    }
    s
}

fn off_air(w: &World) {
    *w.live.live.lock().unwrap() = false;
    w.api.uploads_tick();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_is_trimmed_to_the_stream_and_its_chapters_follow_the_cut() {
    let w = world("trim");
    w.api.set_uploader(w.up.clone());
    stream_held(&w);
    // A minute-long stream with a chapter 20 s in, on a recording that began an hour before.
    let from = w
        .api
        .state
        .with_queue(|q| {
            let ids: Vec<u64> = q.jobs().iter().map(|j| j.id).collect();
            let mut from = 0;
            for id in ids {
                let j = q.get_mut(id).unwrap();
                j.to_ms = j.from_ms + 60_000;
                j.info.chapters = vec![castwright_core::uploads::Mark {
                    at_ms: j.from_ms + 20_000,
                    title: "Bench".into(),
                }];
                from = j.from_ms;
            }
            from
        })
        .unwrap();
    off_air(&w);
    let jobs = until(&w.api, "both done", |j| {
        j.len() == 2 && j.iter().all(|j| j["state"] == "done")
    })
    .await;
    let prepared = w.up.prepared.lock().unwrap().clone();
    // Both cut from the same two files at go-live's place in them.
    let in_ms = prepared[0].2.unwrap().in_ms;
    for (files, _, cut) in &prepared {
        assert_eq!(files.len(), 2);
        let c = cut.expect("cut to the stream");
        assert_eq!((c.in_ms, c.out_ms), (in_ms, in_ms + 60_000));
    }
    let yt = job_of(&jobs, "yt");
    let sc = job_of(&jobs, "sc");
    // The video starts at its keyframe, 1.5 s early; the audio exactly.
    assert_eq!(yt["recording"]["cut"]["in_ms"], in_ms - 1500);
    assert_eq!(sc["recording"]["cut"]["in_ms"], in_ms);
    // So the chapter is 21 s into the video and 20 s into the audio.
    assert_eq!(yt["meta"]["description"], "0:00 Start\n0:21 Bench");
    assert_eq!(
        sc["sections"],
        json!([
            {"kind": "chapter", "start_secs": 0, "title": "Start"},
            {"kind": "chapter", "start_secs": 20, "title": "Bench"},
        ])
    );
    assert!(yt.get("note").is_none());
    assert!(from > 0);
    // Their made files, and where those start, are gone once both are up.
    media_gone(&w).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn trim_none_and_a_recording_without_timing_upload_whole_files() {
    let w = world("whole");
    *w.editor.0.lock().unwrap() = CONFIG.replace(
        "id = \"sc\"\nsite = \"soundcloud\"",
        "id = \"sc\"\nsite = \"soundcloud\"\ntrim = \"none\"",
    );
    w.api.set_uploader(w.up.clone());
    stream(&w);
    let jobs = until(&w.api, "both done", |j| {
        j.len() == 2 && j.iter().all(|j| j["state"] == "done")
    })
    .await;
    let prepared = w.up.prepared.lock().unwrap().clone();
    assert!(
        prepared
            .iter()
            .any(|(_, audio, cut)| *audio && cut.is_none())
    );
    assert!(
        prepared
            .iter()
            .any(|(_, audio, cut)| !*audio && cut.is_some())
    );
    assert!(job_of(&jobs, "sc")["recording"].get("cut").is_none());
    assert!(job_of(&jobs, "sc").get("note").is_none(), "asked for");

    // No sidecar: the files can't be placed exactly, so they go up whole, and the job says so.
    let w = world("untimed");
    std::fs::remove_file(w.up.rec_dir.join(format!("{REC}.json"))).unwrap();
    // Placed by when each file was last written instead, as a recording without its
    // sidecar is: the first hour ended just after now.
    let first_end = std::time::SystemTime::now() + Duration::from_millis(50);
    for (n, end) in [
        ("000", first_end),
        ("001", first_end + Duration::from_secs(3600)),
    ] {
        std::fs::File::options()
            .write(true)
            .open(w.up.rec_dir.join(format!("{REC}-{n}.mkv")))
            .unwrap()
            .set_modified(end)
            .unwrap();
    }
    w.api.set_uploader(w.up.clone());
    stream(&w);
    let jobs = until(&w.api, "both done", |j| {
        j.len() == 2 && j.iter().all(|j| j["state"] == "done")
    })
    .await;
    assert!(
        w.up.prepared
            .lock()
            .unwrap()
            .iter()
            .all(|(_, _, c)| c.is_none())
    );
    for j in &jobs {
        assert!(j["recording"].get("cut").is_none());
        assert!(j["note"].as_str().unwrap().contains("went up whole"), "{j}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn queueing_again_replaces_a_failed_or_cancelled_job_but_not_a_running_one() {
    let w = world("replace");
    *w.up.behaviour.lock().unwrap() = Behaviour::Fail("not signed in");
    w.api.set_uploader(w.up.clone());
    let s = stream(&w);
    let jobs = until(&w.api, "failed", |j| {
        j.len() == 2 && j.iter().all(|j| j["state"] == "failed")
    })
    .await;
    let old_yt = job_of(&jobs, "yt")["id"].as_u64().unwrap();
    let old_sc = job_of(&jobs, "sc")["id"].as_u64().unwrap();
    // SoundCloud's is cancelled; both are replaced, and the new ones run.
    rpc(&w.api, "uploads.cancel", json!({ "id": old_sc })).await;
    let mut rx = w.api.state.events.subscribe();
    *w.up.behaviour.lock().unwrap() = Behaviour::Block;
    let r = rpc(&w.api, "uploads.queue", json!({ "stream": s })).await;
    let mut replaced: Vec<u64> = serde_json::from_value(r["result"]["replaced"].clone()).unwrap();
    replaced.sort();
    assert_eq!(replaced, [old_yt, old_sc], "{r}");
    assert_eq!(r["result"]["queued"].as_array().unwrap().len(), 2);
    let mut removed = Vec::new();
    while let Ok(e) = rx.try_recv() {
        if let Some(id) = e.data.get("removed") {
            removed.push(id.as_u64().unwrap());
        }
    }
    removed.sort();
    assert_eq!(removed, [old_yt, old_sc]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !*w.up.blocked.lock().unwrap() {
        assert!(Instant::now() < deadline, "the upload never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // While one runs (and the other waits its turn), queueing again changes nothing.
    let r = rpc(&w.api, "uploads.queue", json!({ "stream": s })).await;
    assert_eq!(r["result"]["queued"], json!([]), "{r}");
    let skipped = r["result"]["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 2);
    assert!(
        skipped
            .iter()
            .all(|k| k["why"].as_str().unwrap().contains("cancel it first")),
        "{r}"
    );
    let jobs = w.api.state.uploads_list().unwrap()["jobs"].clone();
    assert_eq!(jobs.as_array().unwrap().len(), 2);
    // And once they're up, never again. (The fake holds its behaviour while it blocks.)
    w.api.state.uploads_going_live();
    let deadline = Instant::now() + Duration::from_secs(10);
    while *w.api.state.uploads.worker.lock().unwrap() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    *w.up.behaviour.lock().unwrap() = Behaviour::Upload;
    let deadline = Instant::now() + Duration::from_secs(10);
    while *w.api.state.uploads.worker.lock().unwrap() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    w.api.uploads_tick();
    until(&w.api, "done", |j| {
        j.len() == 2 && j.iter().all(|j| j["state"] == "done")
    })
    .await;
    let r = rpc(&w.api, "uploads.queue", json!({ "stream": s })).await;
    assert_eq!(r["result"]["queued"], json!([]), "{r}");
    assert!(
        r["result"]["skipped"][0]["why"]
            .as_str()
            .unwrap()
            .contains("already up")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_takes_the_config_as_it_is_now() {
    let w = world("retrycfg");
    *w.up.behaviour.lock().unwrap() = Behaviour::FailAfterSession;
    w.api.set_uploader(w.up.clone());
    stream(&w);
    let jobs = until(&w.api, "failed", |j| {
        j.len() == 2 && j.iter().all(|j| j["state"] == "failed")
    })
    .await;
    let yt = job_of(&jobs, "yt");
    let id = yt["id"].as_u64().unwrap();
    assert_eq!(yt["resumable"], true);
    let calls = |w: &World| {
        w.up.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(j, ..)| *j == id)
            .map(|(_, _, r)| r.clone())
            .collect::<Vec<_>>()
    };
    // Nothing changed: the YouTube session carries on, and the made file is reused.
    let made = w.up.prepared.lock().unwrap().len();
    let r = rpc(&w.api, "uploads.retry", json!({ "id": id })).await;
    assert_eq!(r["result"]["job"]["resumable"], true, "{r}");
    until(&w.api, "failed again", |j| {
        j.iter()
            .any(|j| j["id"] == id && j["state"] == "failed" && j["attempts"] == 0)
            && calls(&w).len() == 2
    })
    .await;
    assert_eq!(
        calls(&w)[1].as_deref(),
        Some("https://upload.invalid/session/2")
    );
    assert_eq!(w.up.prepared.lock().unwrap().len(), made);
    // Only `enabled` changed: still the same upload.
    *w.editor.0.lock().unwrap() = CONFIG.replace(
        "id = \"yt\"\nsite = \"youtube\"",
        "id = \"yt\"\nsite = \"youtube\"\nenabled = false",
    );
    let r = rpc(&w.api, "uploads.retry", json!({ "id": id })).await;
    assert_eq!(r["result"]["job"]["resumable"], true, "{r}");
    assert_eq!(r["result"]["job"]["destination"]["enabled"], false);
    until(&w.api, "failed a third time", |_| calls(&w).len() == 3).await;
    until(&w.api, "settled", |j| {
        j.iter().any(|j| j["id"] == id && j["state"] == "failed")
    })
    .await;
    // The privacy, title and trim were fixed: it starts fresh with them.
    *w.editor.0.lock().unwrap() = CONFIG.replace(
        "id = \"yt\"\nsite = \"youtube\"\ntitle = \"{title} {date}\"",
        "id = \"yt\"\nsite = \"youtube\"\ntitle = \"Fixed {date}\"\nprivacy = \"unlisted\"\ntrim = \"none\"",
    );
    *w.up.behaviour.lock().unwrap() = Behaviour::Upload;
    let r = rpc(&w.api, "uploads.retry", json!({ "id": id })).await;
    let j = &r["result"]["job"];
    assert_eq!(j["resumable"], false, "{r}");
    assert_eq!(j["destination"]["privacy"], "unlisted");
    assert_eq!(j["destination"]["trim"], "none");
    assert!(j.get("recording").is_none());
    let jobs = until(&w.api, "done", |j| {
        j.iter().any(|j| j["id"] == id && j["state"] == "done")
    })
    .await;
    let yt = job_of(&jobs, "yt");
    assert_eq!(calls(&w).last().unwrap(), &None, "a fresh session");
    assert_eq!(yt["meta"]["title"], "Fixed 2026-12-20");
    assert!(yt["recording"].get("cut").is_none(), "{yt}");
    // Two whole hour files, joined fresh.
    let prepared = w.up.prepared.lock().unwrap().clone();
    assert!(
        matches!(prepared.last(), Some((f, false, None)) if f.len() == 2),
        "{prepared:?}"
    );
    // A destination that's gone from the config can't be retried.
    *w.editor.0.lock().unwrap() = String::new();
    let sc = job_of(&jobs, "sc")["id"].as_u64().unwrap();
    let r = rpc(&w.api, "uploads.retry", json!({ "id": sc })).await;
    assert_eq!(r["error"]["code"], 409, "{r}");
}
