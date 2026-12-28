// SPDX-License-Identifier: AGPL-3.0-or-later
//! Uploading the local recording after a stream (#858): to YouTube, SoundCloud and
//! Mixcloud. The config, templates and jobs are [`castwright_core::uploads`]; the engine
//! talks to the sites and copies the audio out through an [`Uploader`].
//!
//! ```text
//! uploads.list                     GET  /uploads
//! ← {"jobs": [<job>…] (newest first), "running": <id> | null, "live": bool,
//!    "destinations": [{"id", "site", "enabled", "privacy", "audio_only"}], "problems": […]}
//! uploads.retry {id}               POST /uploads/{id}/retry
//! ← {"job": <job>}                 409 for a job that's done, or whose destination is gone
//!   Re-reads the destination's config: anything changed that shapes the upload starts it fresh.
//! uploads.cancel {id}              POST /uploads/{id}/cancel
//! ← {"job": <job>}                 409 for a job that's done or cancelled; a running job
//!                                  stops first; a failed one is cancelled
//! uploads.queue {stream?, destination?}
//!                                  POST /uploads/queue
//! ← {"queued": [<id>…], "replaced": [<id>…], "skipped": [{"destination", "job", "why"}]}
//!   Queues an ended stream again by hand (the newest recap without `stream`): every enabled
//!   destination, or the one named, enabled or not. A failed or cancelled job of the stream
//!   for a destination is replaced by the new one; one that's queued, running or done is
//!   left, and the destination skipped.
//! event upload: {"job": <job>} when a job is made or changes state;
//!               {"id", "progress": {"sent", "total"}} at most once a second while it uploads;
//!               {"removed": <id>} when a new job replaces it
//!
//! <job> = {"id", "destination": {"id", "site", "enabled", "privacy", "title",
//!          "description", "tags", "audio_only", "trim"}, "stream", "from_ms", "to_ms",
//!          "info": {"title"?, "chapters"?, "tracks"?}, "state": "queued" | "preparing" |
//!          "uploading" | "done" | "failed" | "cancelled", "created_ms", "updated_ms",
//!          "waiting"?: "live" | "recording" | "quota" | "retry", "not_before_ms"?,
//!          "attempts", "error"?, "note"?, "recording"?: {"files", "stretches",
//!          "cut"?: {"in_ms", "out_ms"}},
//!          "meta": {"title", "description", "tags"}, "sections"?, "file"?,
//!          "progress": {"sent", "total"}, "resumable", "uploaded"?: {"id", "url"?}}
//! ```
//!
//! When things happen:
//! - **The end of a stream** (an end that ends the broadcast) queues one job per enabled
//!   `[[upload]]`, with the recap's chapters, the CDJs' tracklist and the stream's title as
//!   it was last read. The templates are filled at once, and again once the recording is
//!   found, so chapters are timed in the uploaded file.
//! - **Trimmed to the stream** unless a destination says `trim = "none"`: the recording's
//!   files are cut to go-live → end without re-encoding (video from the keyframe at or before
//!   go-live), and chapters are timed from where the cut file starts. A recording without its
//!   sidecar timing goes up whole, and the job's `note` says so.
//! - **Never while live.** Going live stops a running upload at once (between chunks, or
//!   mid-request: the file reader gives up) and puts it back in line; the next end of a
//!   stream, or going off air, starts the queue again. A job also waits while a recording
//!   that started before its stream ended is still running: its files aren't whole yet.
//! - **One job at a time**, oldest first, on a background worker. A job finds its recording
//!   files ([`castwright_core::clips::recordings`]), makes the file that goes up when it
//!   must (the audio copied out to M4A, or several hour files joined, without re-encoding;
//!   shared by the stream's jobs that need the same, removed when none does), then uploads.
//! - **Failures**: a passing one (network, 5xx, rate limit) is tried again with a growing
//!   wait, [`MAX_ATTEMPTS`] times; YouTube's quota waits an hour and tries again; anything
//!   else (not signed in, refused) fails at once. `uploads.retry` puts a failed or cancelled
//!   job back in line with the destination's config as it is now, so a config fix reaches it;
//!   `uploads.queue` replaces it with a new job; `uploads.cancel` sets it aside. A YouTube
//!   upload carries on where YouTube says it got to, across restarts, unless a retry changed
//!   what goes up; SoundCloud and Mixcloud have no resumable upload, so they start again.
//! - The queue is on disk (the engine's state folder), so a restart keeps it; a job that was
//!   running goes back in line. Ended jobs are forgotten after 30 days.
//!
//! Reading needs `events:read`; retrying, cancelling and queueing need `admin`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use castwright_core::chat::Platform;
use castwright_core::clips::{Probe, RenderJob, Renderer, Window, recordings};
use castwright_core::uploads::{
    Control, Cut, Destination, Job, KEEP_ENDED_MS, MAX_ATTEMPTS, Queue, Recording, State,
    StreamInfo, Trim, UNTIMED_NOTE, UploadError, Uploaded, destinations, render, stream_info,
    timed,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::stream_events::now_ms;
use crate::{ApiError, AppState, Reply};

/// Talks to the sites and makes the files that go up. The engine's uses GStreamer and the
/// sites' APIs; tests use a fake.
pub trait Uploader: Send + Sync {
    /// The recording outputs' folders.
    fn recording_dirs(&self) -> Vec<PathBuf>;
    /// Where the queue is kept.
    fn queue_file(&self) -> PathBuf;
    /// Where made files (audio copied out, joined hours) go while they're needed.
    fn media_dir(&self) -> PathBuf;
    /// A recording file's length. Blocks.
    fn probe_ms(&self, path: &Path) -> Result<u64, String>;
    /// Joins `files` end to end into `out` without re-encoding: the audio track alone (M4A)
    /// with `audio_only`, else video and audio (Matroska); only `cut`'s part of them with
    /// one. Returns where in the joined files `out` starts (0 without a cut; with one, at or
    /// before its in point: video starts at a keyframe). Blocks; gives up once `stop` says.
    fn prepare(
        &self,
        files: &[PathBuf],
        out: &Path,
        audio_only: bool,
        cut: Option<Cut>,
        stop: &dyn Fn() -> bool,
    ) -> Result<u64, String>;
    /// Uploads `file` as `job` says. Blocks.
    fn upload(&self, job: &Job, file: &Path, ctl: &dyn Control) -> Result<Uploaded, UploadError>;
}

pub(crate) type SharedUploader = Arc<OnceLock<Arc<dyn Uploader>>>;

/// The queue and the worker that runs it.
#[derive(Default)]
pub(crate) struct Run {
    /// Opened when the engine hands over its uploader.
    queue: Mutex<Option<Queue>>,
    /// Whether the worker is running.
    worker: Mutex<bool>,
    /// The job it's on.
    running: Mutex<Option<u64>>,
    /// Set by going live: the running job stops at once.
    stop: AtomicBool,
    /// A running job a person cancelled.
    cancel: Mutex<Option<u64>>,
    /// When progress was last told and saved.
    told: Mutex<Option<(Instant, Instant)>>,
}

pub(crate) type UploadsRun = Arc<Run>;

/// How often progress goes out as an event, and to disk.
const TELL_EVERY: Duration = Duration::from_secs(1);
const SAVE_EVERY: Duration = Duration::from_secs(30);
/// How long YouTube's quota is waited out before trying again.
const QUOTA_WAIT_MS: u64 = 60 * 60 * 1000;
/// The first wait after a passing failure; it doubles each time.
const RETRY_FIRST_MS: u64 = 60 * 1000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdParams {
    pub id: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueueParams {
    #[serde(default)]
    pub stream: Option<u64>,
    #[serde(default)]
    pub destination: Option<String>,
}

fn conflict(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, message)
}

fn not_set_up() -> ApiError {
    ApiError::not_found("no uploads: this engine can't upload recordings")
}

/// Only reads lengths: what [`recordings`] needs of a renderer.
struct Lengths<'a>(&'a dyn Uploader);

impl Renderer for Lengths<'_> {
    fn probe(&self, path: &Path) -> Result<Probe, String> {
        Ok(Probe {
            duration_ms: self.0.probe_ms(path)?,
            width: 0,
            height: 0,
        })
    }

    fn render(&self, _: &RenderJob, _: &dyn Fn() -> bool) -> Result<(), String> {
        Err("uploads don't render".into())
    }
}

/// What [`AppState::queue_stream`] did.
struct Queued {
    queued: Vec<u64>,
    replaced: Vec<u64>,
    skipped: Vec<Value>,
}

/// What a job's run came to.
enum Outcome {
    Done(Uploaded),
    Failed(UploadError),
}

impl AppState {
    fn uploader(&self) -> Result<Arc<dyn Uploader>, ApiError> {
        self.uploader.get().cloned().ok_or_else(not_set_up)
    }

    /// `[[upload]]` as the config stands, and its problems.
    fn upload_destinations(&self) -> (Vec<Destination>, Vec<String>) {
        match &self.editor {
            Some(e) => destinations(&e.config().extra),
            None => (Vec::new(), Vec::new()),
        }
    }

    fn uploads_live(&self) -> bool {
        self.live.as_ref().is_some_and(|l| l.live_since().is_some())
    }

    /// When the running recording started, ms since the Unix epoch.
    fn recording_since_ms(&self) -> Option<u64> {
        let t = self.live.as_ref()?.recording_since()?;
        Some(
            t.duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
        )
    }

    /// Runs `f` on the queue, if it's open.
    fn with_queue<T>(&self, f: impl FnOnce(&mut Queue) -> T) -> Result<T, ApiError> {
        let mut q = self.uploads.queue.lock().unwrap();
        q.as_mut().map(f).ok_or_else(not_set_up)
    }

    fn save_queue(q: &Queue) {
        if let Err(e) = q.save() {
            tracing::warn!("uploads: queue not saved to {}: {e}", q.path().display());
        }
    }

    fn tell_job(&self, j: &Job) {
        self.emit("upload", json!({ "job": j.view() }));
    }

    /// Opens the queue once the engine hands over its uploader, and starts on it.
    pub(crate) fn uploads_open(&self, up: &dyn Uploader) {
        let path = up.queue_file();
        let bad = path.with_extension("bad");
        let had_bad = bad.exists();
        let mut q = Queue::open(&path);
        if !had_bad && bad.exists() {
            tracing::warn!("uploads: {} was unreadable; set aside", path.display());
        }
        q.prune(now_ms().saturating_sub(KEEP_ENDED_MS));
        *self.uploads.queue.lock().unwrap() = Some(q);
        self.kick_uploads();
    }

    /// `uploads.list` / `GET /uploads`.
    pub(crate) fn uploads_list(&self) -> Reply {
        let jobs: Vec<Value> =
            self.with_queue(|q| q.jobs().iter().rev().map(Job::view).collect())?;
        let (dests, problems) = self.upload_destinations();
        Ok(json!({
            "jobs": jobs,
            "running": *self.uploads.running.lock().unwrap(),
            "live": self.uploads_live(),
            "destinations": dests.iter().map(|d| json!({
                "id": d.id,
                "site": d.site,
                "enabled": d.enabled,
                "privacy": d.privacy,
                "audio_only": d.audio_only,
            })).collect::<Vec<_>>(),
            "problems": problems,
        }))
    }

    /// `uploads.retry` / `POST /uploads/{id}/retry`: a failed or cancelled job goes back in
    /// line, its tries counted from zero, with its destination as the config has it now. When
    /// anything that shapes the upload changed (privacy, templates, tags, trim), it starts
    /// fresh: the recording is found and cut again and a YouTube session is dropped, because
    /// the session was opened with the old text. Unchanged, a YouTube upload carries on. A
    /// queued one starts now if it can.
    pub(crate) fn uploads_retry(&self, p: IdParams) -> Reply {
        let (dests, _) = self.upload_destinations();
        let (job, old) = self.with_queue(|q| {
            let j = q
                .get_mut(p.id)
                .ok_or_else(|| ApiError::not_found(format!("no upload {}", p.id)))?;
            let mut old = None;
            match j.state {
                State::Done => return Err(conflict(format!("upload {} is done", p.id))),
                State::Preparing | State::Uploading => return Ok((j.clone(), None)),
                State::Queued | State::Failed | State::Cancelled => {
                    let id = &j.destination.id;
                    let d = dests.iter().find(|d| &d.id == id).ok_or_else(|| {
                        conflict(format!(
                            "the config has no [[upload]] `{id}` now (or it has a problem: \
                             see uploads.list): nothing to retry with"
                        ))
                    })?;
                    if d.same_upload(&j.destination) {
                        j.destination = d.clone();
                    } else {
                        old = Some(j.clone());
                        j.restart(d);
                    }
                    j.state = State::Queued;
                    j.attempts = 0;
                    j.error = None;
                    j.waiting = None;
                    j.not_before_ms = None;
                    j.updated_ms = now_ms();
                }
            }
            let j = j.clone();
            Self::save_queue(q);
            Ok((j, old))
        })??;
        // A made file only the old settings needed goes.
        if let Some(old) = old
            && old.media_name() != job.media_name()
        {
            self.drop_media(&old);
        }
        self.tell_job(&job);
        self.kick_uploads();
        Ok(json!({ "job": job.view() }))
    }

    /// `uploads.cancel` / `POST /uploads/{id}/cancel`. A running job is stopped; the worker
    /// marks it cancelled as it stops. A failed one is cancelled too, so it's off the list of
    /// things to fix; a done or cancelled one can't be.
    pub(crate) fn uploads_cancel(&self, p: IdParams) -> Reply {
        let job = self.with_queue(|q| {
            let j = q
                .get_mut(p.id)
                .ok_or_else(|| ApiError::not_found(format!("no upload {}", p.id)))?;
            if matches!(j.state, State::Done | State::Cancelled) {
                return Err(conflict(format!(
                    "upload {} has ended: it's {}",
                    p.id,
                    format!("{:?}", j.state).to_lowercase()
                )));
            }
            if matches!(j.state, State::Queued | State::Failed) {
                j.state = State::Cancelled;
                j.waiting = None;
                j.updated_ms = now_ms();
                let j = j.clone();
                Self::save_queue(q);
                return Ok((j, false));
            }
            Ok((j.clone(), true))
        })??;
        let (job, running) = job;
        if running {
            *self.uploads.cancel.lock().unwrap() = Some(p.id);
        } else {
            self.drop_media(&job);
            self.tell_job(&job);
        }
        Ok(json!({ "job": job.view() }))
    }

    /// What a stream gives its uploads, and its window: from its saved recap when there is
    /// one, else from its session's start to now.
    fn upload_stream_info(&self, stream: u64) -> (StreamInfo, (u64, u64)) {
        let title = self.bench.titles.lock().unwrap().get(Platform::Twitch);
        let tracks = self.dj_tracklist(stream);
        let recap = self
            .recaps
            .as_ref()
            .and_then(|r| r.lock().unwrap().load(stream));
        match recap {
            Some(r) => (
                stream_info(title, r.started_ms, &r.chapters, &tracks),
                (r.started_ms, r.ended_ms.unwrap_or_else(now_ms)),
            ),
            None => (stream_info(title, stream, &[], &tracks), (stream, now_ms())),
        }
    }

    /// Queues `stream` for `dests`, in place of a failed or cancelled job for the same
    /// destination. Returns the new jobs, the jobs they replaced, and why others weren't made.
    fn queue_stream(&self, stream: u64, dests: &[Destination]) -> Result<Queued, ApiError> {
        let (info, window) = self.upload_stream_info(stream);
        let now = now_ms();
        let (made, replaced, skipped) = self.with_queue(|q| {
            let mut made = Vec::new();
            let mut replaced = Vec::new();
            let mut skipped = Vec::new();
            for d in dests {
                match q.add(d, stream, window, info.clone(), now) {
                    Ok(a) => {
                        made.push(q.get(a.id).cloned().unwrap());
                        replaced.extend(a.replaced);
                    }
                    Err(j) => skipped.push(json!({
                        "destination": d.id,
                        "job": j.id,
                        "why": match j.state {
                            State::Done => "this stream is already up there".to_string(),
                            s => format!(
                                "this stream already has an upload there that's {}: cancel it first",
                                format!("{s:?}").to_lowercase()
                            ),
                        },
                    })),
                }
            }
            if !made.is_empty() {
                Self::save_queue(q);
            }
            (made, replaced, skipped)
        })?;
        for j in &replaced {
            self.emit("upload", json!({ "removed": j.id }));
            self.drop_media(j);
        }
        for j in &made {
            self.tell_job(j);
        }
        Ok(Queued {
            queued: made.iter().map(|j| j.id).collect(),
            replaced: replaced.iter().map(|j| j.id).collect(),
            skipped,
        })
    }

    /// A stream ended (its broadcast too): one job per enabled destination, then the queue
    /// runs unless something holds it.
    pub(crate) fn uploads_after_stream(&self, stream: u64) {
        if self.uploader.get().is_none() {
            return;
        }
        let (dests, problems) = self.upload_destinations();
        for p in problems {
            tracing::warn!("uploads: {p}");
        }
        let dests: Vec<Destination> = dests.into_iter().filter(|d| d.enabled).collect();
        if !dests.is_empty() {
            match self.queue_stream(stream, &dests) {
                Ok(q) if !q.queued.is_empty() => {
                    tracing::info!(
                        "uploads: stream {stream}: queued {} upload(s)",
                        q.queued.len()
                    );
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("uploads: stream {stream} not queued: {}", e.message),
            }
        }
        self.kick_uploads();
    }

    /// `uploads.queue` / `POST /uploads/queue`.
    pub(crate) fn uploads_queue(&self, p: QueueParams) -> Reply {
        self.uploader()?;
        let stream = match p.stream {
            Some(s) => s,
            None => self
                .recaps
                .as_ref()
                .and_then(|r| {
                    r.lock()
                        .unwrap()
                        .list()
                        .into_iter()
                        .filter(|r| !r.live)
                        .map(|r| r.session)
                        .max()
                })
                .ok_or_else(|| ApiError::not_found("no ended stream to upload"))?,
        };
        if self.open_session_id() == Some(stream) {
            return Err(conflict(format!(
                "stream {stream} hasn't ended: it's queued when it does"
            )));
        }
        let (dests, _) = self.upload_destinations();
        let dests: Vec<Destination> = match &p.destination {
            Some(id) => vec![
                dests
                    .into_iter()
                    .find(|d| &d.id == id)
                    .ok_or_else(|| ApiError::not_found(format!("no [[upload]] `{id}`")))?,
            ],
            None => dests.into_iter().filter(|d| d.enabled).collect(),
        };
        if dests.is_empty() {
            return Err(ApiError::not_found(
                "no enabled [[upload]] destination in the config",
            ));
        }
        let q = self.queue_stream(stream, &dests)?;
        self.kick_uploads();
        Ok(json!({ "queued": q.queued, "replaced": q.replaced, "skipped": q.skipped }))
    }

    /// Going live: the running upload stops at once and goes back in line.
    pub(crate) fn uploads_going_live(&self) {
        self.uploads.stop.store(true, Ordering::SeqCst);
    }

    /// Prunes old jobs, and starts the worker if there's work it may do now: retries whose
    /// wait is over, jobs a recording held.
    pub(crate) fn uploads_tick(&self) {
        let pruned = self
            .with_queue(|q| {
                let n = q.prune(now_ms().saturating_sub(KEEP_ENDED_MS));
                if n > 0 {
                    Self::save_queue(q);
                }
                n
            })
            .unwrap_or(0);
        if pruned > 0 {
            tracing::info!("uploads: forgot {pruned} old upload(s)");
        }
        self.kick_uploads();
    }

    /// Whether `j` must wait for a recording that's still running: one that started before
    /// its stream ended may hold its files.
    fn held_by_recording(&self, j: &Job) -> bool {
        self.recording_since_ms().is_some_and(|t| t <= j.to_ms)
    }

    /// Starts the worker unless it runs, the stream is live, or the engine can't upload.
    pub(crate) fn kick_uploads(&self) {
        if self.uploads_live() {
            return;
        }
        let Ok(up) = self.uploader() else { return };
        {
            let mut w = self.uploads.worker.lock().unwrap();
            if *w {
                return;
            }
            *w = true;
            self.uploads.stop.store(false, Ordering::SeqCst);
        }
        let s = self.clone();
        let job = move || {
            s.uploads_work(up.as_ref());
            *s.uploads.worker.lock().unwrap() = false;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn_blocking(job);
            }
            Err(_) => {
                std::thread::spawn(job);
            }
        }
    }

    fn uploads_should_stop(&self) -> bool {
        self.uploads.stop.load(Ordering::SeqCst) || self.uploads_live()
    }

    /// The worker: one job at a time, oldest first, until none may run.
    fn uploads_work(&self, up: &dyn Uploader) {
        loop {
            if self.uploads_should_stop() {
                break;
            }
            let next = self
                .with_queue(|q| q.next(now_ms(), |j| self.held_by_recording(j)))
                .ok()
                .flatten();
            let Some(id) = next else { break };
            *self.uploads.running.lock().unwrap() = Some(id);
            *self.uploads.cancel.lock().unwrap() = None;
            let outcome = self.run_job(up, id);
            *self.uploads.running.lock().unwrap() = None;
            self.settle(id, outcome);
        }
        // Say why what's left is waiting.
        let live = self.uploads_live();
        let changed: Vec<Job> = self
            .with_queue(|q| {
                let ids: Vec<u64> = q
                    .jobs()
                    .iter()
                    .filter(|j| j.state == State::Queued)
                    .map(|j| j.id)
                    .collect();
                let mut changed = Vec::new();
                for id in ids {
                    let held = q.get(id).is_some_and(|j| self.held_by_recording(j));
                    let j = q.get_mut(id).unwrap();
                    let why = if live {
                        Some("live".to_string())
                    } else if held {
                        Some("recording".to_string())
                    } else {
                        j.waiting.clone().filter(|w| w == "quota" || w == "retry")
                    };
                    if j.waiting != why {
                        j.waiting = why;
                        changed.push(j.clone());
                    }
                }
                if !changed.is_empty() {
                    Self::save_queue(q);
                }
                changed
            })
            .unwrap_or_default();
        for j in &changed {
            self.tell_job(j);
        }
    }

    /// Changes job `id` under the queue's lock and saves; tells everyone unless `quiet`.
    fn update_job(&self, id: u64, quiet: bool, f: impl FnOnce(&mut Job)) -> Option<Job> {
        let j = self
            .with_queue(|q| {
                let j = q.get_mut(id)?;
                f(j);
                j.updated_ms = now_ms();
                let j = j.clone();
                Self::save_queue(q);
                Some(j)
            })
            .ok()
            .flatten()?;
        if !quiet {
            self.tell_job(&j);
        }
        Some(j)
    }

    fn job_stopped(&self, id: u64) -> bool {
        self.uploads_should_stop() || *self.uploads.cancel.lock().unwrap() == Some(id)
    }

    /// Finds the recording, makes the file and uploads it.
    fn run_job(&self, up: &dyn Uploader, id: u64) -> Outcome {
        let Some(mut job) = self.update_job(id, false, |j| {
            j.state = State::Preparing;
            j.waiting = None;
            j.error = None;
        }) else {
            return Outcome::Failed(UploadError::Fatal("the job went away".into()));
        };
        let stop = || self.job_stopped(id);
        if job.recording.is_none() {
            let segments = recordings(
                &up.recording_dirs(),
                Window {
                    from_ms: job.from_ms,
                    to_ms: job.to_ms,
                },
                &Lengths(up),
            );
            let Some(rec) = Recording::covering(&segments, job.from_ms, job.to_ms) else {
                return Outcome::Failed(UploadError::Fatal(
                    "no recording holds this stream: was a recording output running?".into(),
                ));
            };
            // Only the stream goes up, when the recording's timing says exactly where it is.
            let (rec, note) = match job.destination.trim {
                Trim::Stream if timed(&rec.files) => (rec.trimmed(job.from_ms, job.to_ms), None),
                Trim::Stream => (rec, Some(UNTIMED_NOTE.to_string())),
                Trim::None => (rec, None),
            };
            if note.is_some() {
                tracing::warn!(id, "uploads: {UNTIMED_NOTE}");
            }
            let r = render(&job.destination, &job.info, Some(&rec), job.from_ms);
            match self.update_job(id, true, |j| {
                j.recording = Some(rec);
                j.note = note;
                j.meta = r.meta;
                j.sections = r.sections;
            }) {
                Some(j) => job = j,
                None => return Outcome::Failed(UploadError::Fatal("the job went away".into())),
            }
        }
        let rec = job.recording.clone().unwrap_or_else(|| Recording {
            files: Vec::new(),
            stretches: Vec::new(),
            cut: None,
        });
        let file = if job.needs_media() {
            let dir = up.media_dir();
            let out = dir.join(job.media_name());
            let start_file = start_file(&out);
            // Where a cut file starts, when it was made already (by this stream's other job,
            // or before going live stopped this one).
            let made = out.is_file() && (rec.cut.is_none() || read_start(&start_file).is_some());
            let start = if made {
                rec.cut.and(read_start(&start_file))
            } else {
                if let Err(e) = std::fs::create_dir_all(&dir) {
                    return Outcome::Failed(UploadError::Fatal(format!("{}: {e}", dir.display())));
                }
                let part = out.with_extension("part");
                let start = match up.prepare(
                    &rec.files,
                    &part,
                    job.destination.audio_only,
                    rec.cut,
                    &stop,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = std::fs::remove_file(&part);
                        if stop() {
                            return Outcome::Failed(UploadError::Stopped);
                        }
                        return Outcome::Failed(UploadError::Fatal(format!(
                            "couldn't make the file to upload: {e}"
                        )));
                    }
                };
                if rec.cut.is_some()
                    && let Err(e) = std::fs::write(&start_file, start.to_string())
                {
                    let _ = std::fs::remove_file(&part);
                    return Outcome::Failed(UploadError::Fatal(format!(
                        "{}: {e}",
                        start_file.display()
                    )));
                }
                if let Err(e) = std::fs::rename(&part, &out) {
                    return Outcome::Failed(UploadError::Fatal(format!("{}: {e}", out.display())));
                }
                rec.cut.map(|_| start)
            };
            // The file starts where it was cut (a keyframe for video): chapters are timed
            // from there.
            if let Some(start) = start
                && rec.cut.is_some_and(|c| c.in_ms != start)
            {
                let rec = rec.clone().starting_at(start);
                let r = render(&job.destination, &job.info, Some(&rec), job.from_ms);
                if self
                    .update_job(id, true, |j| {
                        j.recording = Some(rec);
                        j.meta = r.meta;
                        j.sections = r.sections;
                    })
                    .is_none()
                {
                    return Outcome::Failed(UploadError::Fatal("the job went away".into()));
                }
            }
            out
        } else {
            match rec.files.first() {
                Some(f) => f.clone(),
                None => {
                    return Outcome::Failed(UploadError::Fatal(
                        "the recording has no files".into(),
                    ));
                }
            }
        };
        let total = std::fs::metadata(&file).map_or(0, |m| m.len());
        let Some(job) = self.update_job(id, false, |j| {
            j.state = State::Uploading;
            j.file = Some(file.clone());
            j.progress.total = total;
        }) else {
            return Outcome::Failed(UploadError::Fatal("the job went away".into()));
        };
        let ctl = JobControl { s: self, id };
        match up.upload(&job, &file, &ctl) {
            Ok(u) => Outcome::Done(u),
            Err(e) => Outcome::Failed(e),
        }
    }

    /// Removes the made file `j` went up from, unless another job still needs it.
    fn drop_media(&self, j: &Job) {
        let Ok(up) = self.uploader() else { return };
        let name = j.media_name();
        let needed = self
            .with_queue(|q| q.media_needed(&name, j.id))
            .unwrap_or(true);
        if !needed {
            let out = up.media_dir().join(&name);
            let _ = std::fs::remove_file(start_file(&out));
            let _ = std::fs::remove_file(out);
        }
    }

    /// Records how a run ended.
    fn settle(&self, id: u64, outcome: Outcome) {
        let cancelled = self.uploads.cancel.lock().unwrap().take() == Some(id);
        let now = now_ms();
        let j = self.update_job(id, false, |j| match outcome {
            Outcome::Done(u) => {
                j.state = State::Done;
                j.uploaded = Some(u);
                j.resume = None;
                j.error = None;
                j.progress.sent = j.progress.total;
            }
            Outcome::Failed(_) if cancelled => {
                j.state = State::Cancelled;
                j.waiting = None;
            }
            Outcome::Failed(UploadError::Stopped) => {
                j.state = State::Queued;
                j.waiting = Some("live".into());
            }
            Outcome::Failed(UploadError::Quota(m)) => {
                j.state = State::Queued;
                j.waiting = Some("quota".into());
                j.error = Some(m);
                j.not_before_ms = Some(now + QUOTA_WAIT_MS);
            }
            Outcome::Failed(UploadError::Retry { message, after }) => {
                j.attempts += 1;
                j.error = Some(message);
                if j.attempts >= MAX_ATTEMPTS {
                    j.state = State::Failed;
                    j.waiting = None;
                } else {
                    let wait =
                        after.map_or(RETRY_FIRST_MS << (j.attempts - 1), |d| d.as_millis() as u64);
                    j.state = State::Queued;
                    j.waiting = Some("retry".into());
                    j.not_before_ms = Some(now + wait);
                }
            }
            Outcome::Failed(UploadError::Fatal(m)) => {
                j.state = State::Failed;
                j.waiting = None;
                j.error = Some(m);
            }
        });
        if let Some(j) = j {
            match j.state {
                State::Done => {
                    tracing::info!(id, site = j.destination.site.name(), "uploads: done");
                    self.drop_media(&j);
                }
                State::Cancelled => self.drop_media(&j),
                State::Failed => tracing::warn!(
                    id,
                    site = j.destination.site.name(),
                    "uploads: failed: {}",
                    j.error.as_deref().unwrap_or_default()
                ),
                _ => {}
            }
        }
    }
}

/// Where a made, cut file says it starts in the recording: `<file>.start`, in ms.
fn start_file(out: &Path) -> PathBuf {
    let mut name = out.file_name().unwrap_or_default().to_os_string();
    name.push(".start");
    out.with_file_name(name)
}

fn read_start(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// What the uploader reports through, for one job.
struct JobControl<'a> {
    s: &'a AppState,
    id: u64,
}

impl Control for JobControl<'_> {
    fn stopped(&self) -> bool {
        self.s.job_stopped(self.id)
    }

    fn progress(&self, sent: u64, total: u64) {
        let now = Instant::now();
        let (tell, save) = {
            let mut t = self.s.uploads.told.lock().unwrap();
            let (told, saved) = t.unwrap_or((now - TELL_EVERY, now));
            let tell = now.duration_since(told) >= TELL_EVERY || sent >= total;
            let save = now.duration_since(saved) >= SAVE_EVERY;
            *t = Some((
                if tell { now } else { told },
                if save { now } else { saved },
            ));
            (tell, save)
        };
        let _ = self.s.with_queue(|q| {
            if let Some(j) = q.get_mut(self.id) {
                j.progress.sent = sent;
                j.progress.total = total;
            }
            if save {
                AppState::save_queue(q);
            }
        });
        if tell {
            self.s.emit(
                "upload",
                json!({ "id": self.id, "progress": { "sent": sent, "total": total } }),
            );
        }
    }

    fn resume_at(&self, uri: Option<&str>) {
        let _ = self.s.with_queue(|q| {
            if let Some(j) = q.get_mut(self.id) {
                j.resume = uri.map(str::to_owned);
            }
            AppState::save_queue(q);
        });
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{Path, State};
    use axum::routing::{get, post};

    axum::Router::new()
        .route(
            "/uploads",
            get(|State(s): State<AppState>| async move { s.uploads_list().map(Json) }),
        )
        .route(
            "/uploads/queue",
            post(
                |State(s): State<AppState>, raw: axum::body::Bytes| async move {
                    let p: QueueParams = if raw.iter().all(u8::is_ascii_whitespace) {
                        QueueParams::default()
                    } else {
                        serde_json::from_slice(&raw)
                            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?
                    };
                    s.uploads_queue(p).map(Json)
                },
            ),
        )
        .route(
            "/uploads/{id}/retry",
            post(
                |State(s): State<AppState>, Path(id): Path<u64>| async move {
                    s.uploads_retry(IdParams { id }).map(Json)
                },
            ),
        )
        .route(
            "/uploads/{id}/cancel",
            post(
                |State(s): State<AppState>, Path(id): Path<u64>| async move {
                    s.uploads_cancel(IdParams { id }).map(Json)
                },
            ),
        )
}

#[cfg(test)]
mod tests;
