// SPDX-License-Identifier: AGPL-3.0-or-later
//! Clips around stream markers over the API (#687). What gets cut, from where, and how the
//! vertical crop fits is in [`castwright_core::clips`]; the engine renders through a
//! [`ClipCutter`].
//!
//! ```text
//! clips.list {stream?}                         GET  /clips?stream=<id>
//! ← {"stream": <id> | null, "streams": [<id>…], "clips": [<clip>…], "cutting": <id> | null,
//!    "live": bool}
//!   Without `stream`: the newest stream with clips.
//! clips.cut {stream?, marker?}                 POST /clips/cut
//! ← {"cutting": <id>, "markers": n}   409 while live or while another cut runs; 404 for a
//!                                      stream without markers
//!   Without `stream`: the newest stream with markers. Without `marker`: all of them.
//! clips.decide {stream, marker, action: "keep" | "trim" | "drop", in_ms?, out_ms?}
//!                                              POST /clips/decide
//! ← {"clip": <clip>}                  400 for a trim that doesn't fit the clip
//! GET /clips/<stream>/<file>          the clip file (video/mp4), with byte ranges
//! event clips: {"stream", "clip"} as each clip is cut or decided, then
//!              {"stream", "done": true, "count", "error"?} when a stream's cut ends, with
//!              "paused": true, "reason": "live" when going live stopped it
//!
//! <clip> = {"marker", "at_ms", "offset_ms", "by", "note"?, "scene"?,
//!           "covers"?: {"from_ms", "to_ms"}, "marker_in_ms"?, "duration_ms", "clamped"?,
//!           "file"?, "vertical"?, "error"?,
//!           "decision"?: {"action", "in_ms"?, "out_ms"?, "at_ms"}, "cut_ms"}
//! ```
//!
//! When things happen:
//! - **The end of a stream** (an end that ends the broadcast) waits `[clips] auto_delay_s`
//!   (default 120), then cuts every marker still without a clip, in the background, unless
//!   `[clips] auto = false`. Going live inside the wait skips it; the next end catches up.
//! - **Going live stops a running cut at once**, between clips or mid-render: the clip it was
//!   on is dropped (its `.part` files removed), the finished ones stay in the index. Going
//!   live through the API stops it, and so does the engine reporting live by itself.
//! - **`clips.cut`** cuts again on demand, a whole stream or one marker, keeping the review
//!   decisions. It's refused while live: the cut encodes, and the stream's encode comes first.
//! - **Nothing uploads.** `clips.decide` saves keep, trim (new in/out points, from the clip's
//!   start) or drop in the stream's `clips.json`, next to the files. The files stay as cut.
//!
//! Clips live in `[clips] dir`, else `clips/` in the first recording output's folder, one
//! folder per stream. Reading needs `events:read` (the overlay token has it, for the review
//! page); cutting and deciding need `admin`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use castwright_core::clips::{
    Action, Clip, ClipStore, ClipsConfig, CutInputs, Renderer, Which, cut_stream, decide,
};
use serde::Deserialize;
use serde_json::json;

use crate::stream_events::now_ms;
use crate::{ApiError, AppState, Reply};

/// Cuts clips: the engine's is GStreamer over the recording outputs; tests use a fake.
pub trait ClipCutter: Renderer + Send + Sync {
    /// The recording outputs' folders, as the running config has them.
    fn recording_dirs(&self) -> Vec<PathBuf>;
    /// The canvas size `[[clips.vertical]]` regions are given in.
    fn canvas(&self) -> (u32, u32);
}

pub(crate) type SharedClipCutter = Arc<OnceLock<Arc<dyn ClipCutter>>>;

/// The cut in progress, and what stops it.
#[derive(Default)]
pub(crate) struct Run {
    /// The stream being cut right now, if any: one cut at a time.
    busy: Mutex<Option<u64>>,
    /// Set when the stream goes live: the running cut stops at once.
    stop: AtomicBool,
    /// Bumped on every go-live, so a cut waiting out `auto_delay_s` knows to skip.
    went_live: AtomicU64,
}

pub(crate) type ClipsRun = Arc<Run>;

/// The most a clip file response carries at once; a browser asks for the rest by range.
const CHUNK: u64 = 256 * 1024;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListParams {
    #[serde(default)]
    pub stream: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CutParams {
    #[serde(default)]
    pub stream: Option<u64>,
    #[serde(default)]
    pub marker: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecideParams {
    pub stream: u64,
    pub marker: u64,
    pub action: Action,
    #[serde(default)]
    pub in_ms: Option<u64>,
    #[serde(default)]
    pub out_ms: Option<u64>,
}

fn bad(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

fn conflict(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, message)
}

impl AppState {
    fn clip_cutter(&self) -> Result<Arc<dyn ClipCutter>, ApiError> {
        self.clip_cutter
            .get()
            .cloned()
            .ok_or_else(|| ApiError::not_found("no clips: this engine has no media to cut"))
    }

    /// `[clips]` as it stands: the editable config's, else what the engine started with.
    fn clips_config(&self) -> ClipsConfig {
        match &self.editor {
            Some(e) => e.config().clips,
            None => self.clips_config.clone(),
        }
    }

    /// Where clips go: `[clips] dir`, else `clips/` in the first recording folder.
    fn clip_store(&self) -> Result<ClipStore, ApiError> {
        if let Some(dir) = self.clips_config().dir {
            return Ok(ClipStore::new(dir));
        }
        let dirs = self.clip_cutter()?.recording_dirs();
        let first = dirs.first().ok_or_else(|| {
            ApiError::not_found("no clips: there's no recording output, and [clips] has no dir")
        })?;
        Ok(ClipStore::new(first.join("clips")))
    }

    fn is_live(&self) -> bool {
        self.live.as_ref().is_some_and(|l| l.live_since().is_some())
    }

    /// `clips.list` / `GET /clips`.
    pub(crate) fn clips_list(&self, p: ListParams) -> Reply {
        let store = self.clip_store()?;
        let streams = store.streams();
        let stream = p.stream.or_else(|| streams.last().copied());
        let clips = stream.map(|s| store.list(s)).unwrap_or_default();
        Ok(json!({
            "stream": stream,
            "streams": streams,
            "clips": clips,
            "cutting": *self.clips_run.busy.lock().unwrap(),
            "live": self.is_live(),
        }))
    }

    /// `clips.cut` / `POST /clips/cut`: starts a cut in the background and answers at once.
    pub(crate) fn clips_cut(&self, p: CutParams) -> Reply {
        if self.is_live() {
            return Err(conflict(
                "live: clips are cut after the stream, so the stream's encode has the machine",
            ));
        }
        self.clip_cutter()?;
        let markers = self
            .markers
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no markers: stream events are off"))?;
        let (stream, count) = {
            let m = markers.lock().unwrap();
            let stream = p
                .stream
                .or_else(|| m.streams().last().copied())
                .ok_or_else(|| ApiError::not_found("no stream has markers yet"))?;
            let list = m
                .list(stream)
                .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let count = list
                .iter()
                .filter(|x| p.marker.is_none_or(|id| x.id == id))
                .count();
            (stream, count)
        };
        if count == 0 {
            return Err(ApiError::not_found(match p.marker {
                Some(id) => format!("stream {stream} has no marker {id}"),
                None => format!("stream {stream} has no markers"),
            }));
        }
        let which = p.marker.map_or(Which::All, Which::One);
        self.start_cut(vec![(stream, which)])?;
        Ok(json!({ "cutting": stream, "markers": count }))
    }

    /// Whether a running cut must stop: the stream went (or is) live.
    fn clips_should_stop(&self) -> bool {
        self.clips_run.stop.load(Ordering::SeqCst) || self.is_live()
    }

    /// Going live: a running cut stops at once, and a cut waiting after the last stream's
    /// end is skipped.
    pub(crate) fn clips_going_live(&self) {
        self.clips_run.went_live.fetch_add(1, Ordering::SeqCst);
        self.clips_run.stop.store(true, Ordering::SeqCst);
    }

    /// Cuts each `(stream, which)` in turn on a blocking thread. One cut at a time; refused
    /// while live.
    fn start_cut(&self, jobs: Vec<(u64, Which)>) -> Result<(), ApiError> {
        let Some(&(first, _)) = jobs.first() else {
            return Ok(());
        };
        let cutter = self.clip_cutter()?;
        let store = self.clip_store()?;
        {
            let mut busy = self.clips_run.busy.lock().unwrap();
            if let Some(s) = *busy {
                return Err(conflict(format!("stream {s}'s clips are being cut")));
            }
            if self.is_live() {
                return Err(conflict(
                    "live: clips are cut after the stream, so the stream's encode has the machine",
                ));
            }
            *busy = Some(first);
            self.clips_run.stop.store(false, Ordering::SeqCst);
        }
        let s = self.clone();
        let job = move || {
            for (stream, which) in jobs {
                *s.clips_run.busy.lock().unwrap() = Some(stream);
                let result = s.cut_now(stream, which, cutter.as_ref(), &store);
                let mut done = json!({ "stream": stream, "done": true });
                let mut paused = false;
                match result {
                    Ok((n, stopped)) => {
                        done["count"] = json!(n);
                        if stopped {
                            paused = true;
                            tracing::info!(
                                "clips: stream {stream}: paused for the stream after {n} clip(s); \
                                 the rest are cut after the next stream ends"
                            );
                            done["paused"] = json!(true);
                            done["reason"] = json!("live");
                        }
                    }
                    Err(e) => {
                        tracing::warn!("clips: stream {stream}: {e}");
                        done["error"] = json!(e);
                    }
                }
                s.emit("clips", done);
                if paused {
                    break;
                }
            }
            *s.clips_run.busy.lock().unwrap() = None;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn_blocking(job);
            }
            Err(_) => {
                std::thread::spawn(job);
            }
        }
        Ok(())
    }

    /// The cut itself: how many clips it cut, and whether going live stopped it. Takes the
    /// markers' and the recaps' locks one after the other, never together, and holds neither
    /// while rendering.
    fn cut_now(
        &self,
        stream: u64,
        which: Which,
        cutter: &dyn ClipCutter,
        store: &ClipStore,
    ) -> Result<(usize, bool), String> {
        let markers = match &self.markers {
            Some(m) => m.lock().unwrap().list(stream).map_err(|e| e.to_string())?,
            None => Vec::new(),
        };
        let marks = self
            .recaps
            .as_ref()
            .map(|r| r.lock().unwrap().timeline(stream).marks)
            .unwrap_or_default();
        let config = self.clips_config();
        let dirs = cutter.recording_dirs();
        let inputs = CutInputs {
            stream,
            markers: &markers,
            marks: &marks,
            config: &config,
            canvas: cutter.canvas(),
            recording_dirs: &dirs,
            store,
            which,
            now_ms: now_ms(),
        };
        let out = cut_stream(
            &inputs,
            cutter,
            &|| self.clips_should_stop(),
            &mut |c: &Clip| {
                self.emit("clips", json!({ "stream": stream, "clip": c }));
            },
        )
        .map_err(|e| e.to_string())?;
        Ok((out.cut, out.stopped))
    }

    /// Streams with markers that have no clip yet, oldest first.
    fn streams_missing_clips(&self, store: &ClipStore) -> Vec<u64> {
        let Some(markers) = &self.markers else {
            return Vec::new();
        };
        let m = markers.lock().unwrap();
        m.streams()
            .into_iter()
            .filter(|&s| {
                let have = store.list(s);
                m.list(s)
                    .unwrap_or_default()
                    .iter()
                    .any(|x| !have.iter().any(|c| c.marker == x.id))
            })
            .collect()
    }

    /// A stream ended (its broadcast too): once `[clips] auto_delay_s` has passed with no
    /// go-live, cut every marker still without a clip, this stream's and any an earlier stop
    /// or skip left. Nothing when `[clips] auto` is off or the engine can't cut.
    pub(crate) fn clips_after_stream(&self, stream: u64) {
        let config = self.clips_config();
        if !config.auto_enabled() || self.clip_cutter.get().is_none() {
            return;
        }
        let went_live = self.clips_run.went_live.load(Ordering::SeqCst);
        let s = self.clone();
        let later = move || {
            if s.clips_run.went_live.load(Ordering::SeqCst) != went_live || s.is_live() {
                tracing::info!(
                    "clips: stream {stream}: live again within auto_delay_s; cut after the next end"
                );
                return;
            }
            let Ok(store) = s.clip_store() else { return };
            let jobs: Vec<(u64, Which)> = s
                .streams_missing_clips(&store)
                .into_iter()
                .map(|id| (id, Which::Missing))
                .collect();
            if let Err(e) = s.start_cut(jobs) {
                tracing::warn!("clips: not cut after the stream: {}", e.message);
            }
        };
        let delay = config.auto_delay();
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn(async move {
                    tokio::time::sleep(delay).await;
                    later();
                });
            }
            Err(_) => {
                std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    later();
                });
            }
        }
    }

    /// `clips.decide` / `POST /clips/decide`.
    pub(crate) fn clips_decide(&self, p: DecideParams) -> Reply {
        let store = self.clip_store()?;
        if *self.clips_run.busy.lock().unwrap() == Some(p.stream) {
            return Err(conflict(
                "this stream's clips are being cut; decide once they're done",
            ));
        }
        let mut clips = store.list(p.stream);
        let clip = clips
            .iter_mut()
            .find(|c| c.marker == p.marker)
            .ok_or_else(|| {
                ApiError::not_found(format!(
                    "stream {} has no clip for marker {}",
                    p.stream, p.marker
                ))
            })?;
        clip.decision = Some(decide(clip, p.action, p.in_ms, p.out_ms, now_ms()).map_err(bad)?);
        let clip = clip.clone();
        store
            .save(p.stream, &clips)
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        self.emit("clips", json!({ "stream": p.stream, "clip": clip }));
        Ok(json!({ "clip": clip }))
    }

    /// `GET /clips/<stream>/<file>`: a clip file the stream's index names.
    async fn clip_file(
        &self,
        stream: u64,
        file: &str,
        headers: &HeaderMap,
    ) -> Result<Response, ApiError> {
        let store = self.clip_store()?;
        let path = store
            .file(stream, file)
            .ok_or_else(|| ApiError::not_found(format!("stream {stream} has no clip `{file}`")))?;
        let range = headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        tokio::task::spawn_blocking(move || serve_file(&path, range.as_deref()))
            .await
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    }
}

/// What a `Range` header asks of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRange {
    /// No range (or one this doesn't read, like a list): the whole file.
    Whole,
    /// An inclusive range, at most [`CHUNK`] long.
    Part(u64, u64),
    /// Past the end, or backwards.
    Unsatisfiable,
}

/// `bytes=<start>-<end>`, `bytes=<start>-` or `bytes=-<suffix>` of a `len`-byte file.
pub fn byte_range(header: Option<&str>, len: u64) -> ByteRange {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
        return ByteRange::Whole;
    };
    // One range only; a list falls back to the whole file.
    if spec.contains(',') {
        return ByteRange::Whole;
    }
    let Some((a, b)) = spec.split_once('-') else {
        return ByteRange::Whole;
    };
    let last = len.saturating_sub(1);
    let (start, end) = match (a.trim(), b.trim()) {
        ("", "") => return ByteRange::Whole,
        ("", n) => match n.parse::<u64>() {
            Ok(n) if n > 0 && len > 0 => (len.saturating_sub(n), last),
            _ => return ByteRange::Unsatisfiable,
        },
        (s, e) => {
            let Ok(s) = s.parse::<u64>() else {
                return ByteRange::Unsatisfiable;
            };
            let e = if e.is_empty() {
                Ok(last)
            } else {
                e.parse::<u64>().map(|e| e.min(last))
            };
            match e {
                Ok(e) if s < len && e >= s => (s, e),
                _ => return ByteRange::Unsatisfiable,
            }
        }
    };
    ByteRange::Part(start, end.min(start + CHUNK - 1))
}

fn read_at(path: &Path, start: u64, len: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity(len as usize);
    f.take(len).read_to_end(&mut buf)?;
    Ok(buf)
}

/// A clip file, or the range of it asked for. The whole file is streamed a chunk at a time.
fn serve_file(path: &Path, range: Option<&str>) -> Result<Response, ApiError> {
    let internal =
        |e: std::io::Error| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let len = std::fs::metadata(path).map_err(internal)?.len();
    let common = [
        (header::CONTENT_TYPE, "video/mp4".to_string()),
        (header::ACCEPT_RANGES, "bytes".to_string()),
        (header::CACHE_CONTROL, "no-cache".to_string()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
    ];
    match byte_range(range, len) {
        ByteRange::Unsatisfiable => Ok((
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{len}"))],
        )
            .into_response()),
        ByteRange::Part(start, end) => {
            let body = read_at(path, start, end - start + 1).map_err(internal)?;
            Ok((
                StatusCode::PARTIAL_CONTENT,
                common,
                [(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))],
                body,
            )
                .into_response())
        }
        ByteRange::Whole => {
            let path = path.to_path_buf();
            let stream = futures_util::stream::unfold(0u64, move |at| {
                let path = path.clone();
                async move {
                    if at >= len {
                        return None;
                    }
                    let n = CHUNK.min(len - at);
                    let chunk = tokio::task::spawn_blocking(move || read_at(&path, at, n))
                        .await
                        .map_err(std::io::Error::other)
                        .and_then(|r| r);
                    Some((chunk, at + n))
                }
            });
            Ok((
                StatusCode::OK,
                common,
                [(header::CONTENT_LENGTH, len.to_string())],
                axum::body::Body::from_stream(stream),
            )
                .into_response())
        }
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{Path, Query, State};
    use axum::routing::{get, post};

    /// The body (none is `{}`), read as `T`.
    fn body<T: serde::de::DeserializeOwned + Default>(raw: &[u8]) -> Result<T, ApiError> {
        if raw.iter().all(u8::is_ascii_whitespace) {
            return Ok(T::default());
        }
        serde_json::from_slice(raw).map_err(|e| bad(e.to_string()))
    }

    axum::Router::new()
        .route(
            "/clips",
            get(
                |State(s): State<AppState>, Query(p): Query<ListParams>| async move {
                    s.clips_list(p).map(Json)
                },
            ),
        )
        .route(
            "/clips/cut",
            post(
                |State(s): State<AppState>, raw: axum::body::Bytes| async move {
                    s.clips_cut(body(&raw)?).map(Json)
                },
            ),
        )
        .route(
            "/clips/decide",
            post(
                |State(s): State<AppState>, Json(p): Json<DecideParams>| async move {
                    s.clips_decide(p).map(Json)
                },
            ),
        )
        .route(
            "/clips/{stream}/{file}",
            get(
                |State(s): State<AppState>,
                 Path((stream, file)): Path<(u64, String)>,
                 headers: HeaderMap| async move {
                    s.clip_file(stream, &file, &headers).await
                },
            ),
        )
}

#[cfg(test)]
mod tests;
