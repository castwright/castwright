// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bench streams over the API (#686): the repair job on the bench, and `!volts`, `!amps`,
//! `!temp` in chat. The rules (the four statuses, the title gate, which readings, cooldowns)
//! are in [`castwright_core::bench`].
//!
//! ```text
//! bench.job                    GET /bench/job
//! ← {"job": <job> | null}      data:read (the overlay token may read it)
//! event bench.job: {"job": <job> | null} whenever the card changes
//!
//! <job> = {"id"?, "device", "board_id"?, "fault"?,
//!          "status": "diagnosing" | "waiting_on_parts" | "fixed" | "dead" | null,
//!          "status_raw"?, "status_label"?}
//! ```
//!
//! The card is built from **on-air** `job.*` keys only, so it can't show what the whitelist
//! keeps off stream. Set the bench's fault with `POST /data {"key": "job.fault", "value":
//! "No power after a drop"}` (the API token); the status comes from benchhud, or the same way
//! (`job.status` = `fixed`, `dead`…).
//!
//! Chat: every `chat.message` goes through [`AppState::bench_chat`]. A meter command is
//! answered on the platform it came from, through that platform's chat provider, only while
//! the stream's title there has `[bench] title_keyword`. The title is the one the platforms
//! last gave (`stream-info.get` / `.set`), read again on air when it's over five minutes old:
//! each read spends YouTube quota, so off air chat never causes one.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use castwright_core::bench::{BenchConfig, Job, Meters, Quiet, Reply as Said};
use castwright_core::chat::{ChatMessage, Platform};
use castwright_core::data::DataStore;
use serde_json::{Value, json};

use crate::{AppState, Reply};

/// How long a title read from the platforms counts as current.
const TITLE_FRESH: Duration = Duration::from_secs(300);

/// The stream's titles, as the platforms last gave them.
#[derive(Debug, Default)]
pub(crate) struct Titles {
    twitch: Option<String>,
    youtube: Option<String>,
    at: Option<Instant>,
}

impl Titles {
    /// Takes the titles from a `stream-info.get`/`.set` answer. A platform that answered with
    /// an error or an empty title, or wasn't there, has no title.
    pub(crate) fn note(&mut self, info: &Value) {
        let title = |p: &str| {
            info.get(p)
                .and_then(|v| v.get("title"))
                .and_then(Value::as_str)
                // Off air, YouTube's is empty until one's been set for the next go-live.
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        self.twitch = title("twitch");
        self.youtube = title("youtube");
        self.at = Some(Instant::now());
    }

    fn fresh(&self) -> bool {
        self.at.is_some_and(|at| at.elapsed() < TITLE_FRESH)
    }

    /// `platform`'s title; the other platform's when that one can't be read (a stream is
    /// one show on both).
    pub(crate) fn get(&self, platform: Platform) -> Option<String> {
        let (mine, other) = match platform {
            Platform::Twitch => (&self.twitch, &self.youtube),
            Platform::Youtube => (&self.youtube, &self.twitch),
        };
        mine.clone().or_else(|| other.clone())
    }
}

/// What bench streams keep in the API's state.
#[derive(Default)]
pub(crate) struct Bench {
    pub config: BenchConfig,
    pub meters: Mutex<Meters>,
    pub titles: Mutex<Titles>,
}

pub(crate) type SharedBench = Arc<Bench>;

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The job card from `data`'s on-air keys.
pub(crate) fn job(data: &DataStore) -> Option<Job> {
    Job::from_on_air(|k| data.on_air(k))
}

pub(crate) fn job_json(job: &Option<Job>) -> Value {
    json!({ "job": job })
}

/// Sends `bench.job` each time the card changes. Holds the store weakly: the store holds this.
pub(crate) fn watch_job(data: &Arc<DataStore>, tx: tokio::sync::broadcast::Sender<crate::Event>) {
    let weak: Weak<DataStore> = Arc::downgrade(data);
    let last = Mutex::new(job(data));
    data.subscribe(move |key, _| {
        if !key.starts_with("job.") {
            return;
        }
        let Some(data) = weak.upgrade() else {
            return;
        };
        let now = job(&data);
        let mut last = last.lock().unwrap();
        if *last == now {
            return;
        }
        *last = now.clone();
        let _ = tx.send(crate::Event {
            event: "bench.job",
            data: job_json(&now),
        });
    });
}

impl AppState {
    /// `bench.job` / `GET /bench/job`.
    pub(crate) fn bench_job(&self) -> Reply {
        let job = self.data.as_deref().and_then(job);
        Ok(job_json(&job))
    }

    /// Notes the titles from a `stream-info` answer, for the meter commands' gate.
    pub(crate) fn note_titles(&self, info: &Value) {
        self.bench.titles.lock().unwrap().note(info);
    }

    /// The stream's title on `platform`: the last one read if it's fresh or the stream is off
    /// air, else asked again.
    pub(crate) async fn bench_title(&self, platform: Platform) -> Option<String> {
        {
            let t = self.bench.titles.lock().unwrap();
            let off_air = self.live.as_ref().is_some_and(|l| l.live_since().is_none());
            if t.fresh() || off_air {
                return t.get(platform);
            }
        }
        let i = self.stream_info.clone()?;
        let info = tokio::task::spawn_blocking(move || i.get()).await.ok()?;
        let mut t = self.bench.titles.lock().unwrap();
        t.note(&info);
        t.get(platform)
    }

    /// A chat message a chat plugin published: a meter command gets its answer, in the
    /// background (the title may need reading first).
    pub(crate) fn bench_chat(&self, m: &ChatMessage) {
        let text = castwright_core::bench::message_text(m);
        if castwright_core::bench::MeterCommand::parse(&text).is_none() || !self.bench.config.meters
        {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (s, m) = (self.clone(), m.clone());
        rt.spawn(async move {
            match s.bench_command(&m).await {
                Ok(r) => s.bench_say(r),
                Err(q) => tracing::debug!(?q, "bench: a meter command went unanswered"),
            }
        });
    }

    /// Answers a meter command, or says why not.
    pub(crate) async fn bench_command(&self, m: &ChatMessage) -> Result<Said, Quiet> {
        let Some(data) = self.data.clone() else {
            return Err(Quiet::Off);
        };
        let title = self.bench_title(m.platform).await;
        let values = data.all().into_iter().map(|(k, e)| (k, e.value)).collect();
        self.bench.meters.lock().unwrap().on_chat(
            &self.bench.config,
            m,
            title.as_deref(),
            data.whitelist(),
            &values,
            now_ms(),
        )
    }

    fn bench_say(&self, r: Said) {
        #[cfg(test)]
        self.bench_said.lock().unwrap().push(r.clone());
        self.send_chat(r.platform, r.text);
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::State;
    use axum::routing::get;
    axum::Router::new().route(
        "/bench/job",
        get(|State(s): State<AppState>| async move { s.bench_job().map(Json) }),
    )
}

#[cfg(test)]
mod tests;
