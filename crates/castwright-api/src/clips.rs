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
//!              {"stream", "done": true, "count", "error"?} when a cut ends
//!
//! <clip> = {"marker", "at_ms", "offset_ms", "by", "note"?, "scene"?,
//!           "covers"?: {"from_ms", "to_ms"}, "marker_in_ms"?, "duration_ms", "clamped"?,
//!           "file"?, "vertical"?, "error"?,
//!           "decision"?: {"action", "in_ms"?, "out_ms"?, "at_ms"}, "cut_ms"}
//! ```
//!
//! When things happen:
//! - **The end of a stream** (an end that ends the broadcast) cuts its markers' clips in the
//!   background, unless `[clips] auto = false`. The recording stopped with the stream, so
//!   its file is whole by then.
//! - **`clips.cut`** cuts again on demand, a whole stream or one marker, keeping the review
//!   decisions. It's refused while live: the cut encodes, and the stream's encode comes first.
//! - **Nothing uploads.** `clips.decide` saves keep, trim (new in/out points, from the clip's
//!   start) or drop in the stream's `clips.json`, next to the files. The files stay as cut.
//!
//! Clips live in `[clips] dir`, else `clips/` in the first recording output's folder, one
//! folder per stream. Reading needs `events:read` (the overlay token has it, for the review
//! page); cutting and deciding need `admin`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use castwright_core::clips::{
    Action, Clip, ClipStore, ClipsConfig, CutInputs, Renderer, cut_stream, decide,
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
pub(crate) type ClipsBusy = Arc<Mutex<Option<u64>>>;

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
            "cutting": *self.clips_busy.lock().unwrap(),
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
        self.start_cut(stream, p.marker)?;
        Ok(json!({ "cutting": stream, "markers": count }))
    }

    /// Cuts `stream`'s clips (only `marker`'s, if given) on a blocking thread. One at a time.
    fn start_cut(&self, stream: u64, marker: Option<u64>) -> Result<(), ApiError> {
        let cutter = self.clip_cutter()?;
        let store = self.clip_store()?;
        {
            let mut busy = self.clips_busy.lock().unwrap();
            if let Some(s) = *busy {
                return Err(conflict(format!("stream {s}'s clips are being cut")));
            }
            *busy = Some(stream);
        }
        let s = self.clone();
        let job = move || {
            let result = s.cut_now(stream, marker, cutter.as_ref(), &store);
            *s.clips_busy.lock().unwrap() = None;
            let mut done = json!({ "stream": stream, "done": true });
            match result {
                Ok(n) => done["count"] = json!(n),
                Err(e) => {
                    tracing::warn!("clips: stream {stream}: {e}");
                    done["error"] = json!(e);
                }
            }
            s.emit("clips", done);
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

    /// The cut itself. Takes the markers' and the recaps' locks one after the other, never
    /// together, and holds neither while rendering.
    fn cut_now(
        &self,
        stream: u64,
        marker: Option<u64>,
        cutter: &dyn ClipCutter,
        store: &ClipStore,
    ) -> Result<usize, String> {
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
            only: marker,
            now_ms: now_ms(),
        };
        let mut n = 0;
        cut_stream(&inputs, cutter, &mut |c: &Clip| {
            n += 1;
            self.emit("clips", json!({ "stream": stream, "clip": c }));
        })
        .map_err(|e| e.to_string())?;
        Ok(n)
    }

    /// A stream ended (its broadcast too): cut its clips, unless `[clips] auto` is off, the
    /// engine can't, or it has no markers.
    pub(crate) fn clips_after_stream(&self, stream: u64) {
        if !self.clips_config().auto_enabled() || self.clip_cutter.get().is_none() {
            return;
        }
        let has_markers = self
            .markers
            .as_ref()
            .is_some_and(|m| m.lock().unwrap().list(stream).is_ok_and(|l| !l.is_empty()));
        if !has_markers {
            return;
        }
        if let Err(e) = self.start_cut(stream, None) {
            tracing::warn!("clips: not cut after the stream: {}", e.message);
        }
    }

    /// `clips.decide` / `POST /clips/decide`.
    pub(crate) fn clips_decide(&self, p: DecideParams) -> Reply {
        let store = self.clip_store()?;
        if *self.clips_busy.lock().unwrap() == Some(p.stream) {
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
