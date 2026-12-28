// SPDX-License-Identifier: AGPL-3.0-or-later
//! A subset of obs-websocket v5, so tools built for OBS (benchhud's tools dock, Stream Deck,
//! Touch Portal, Streamer.bot) can drive Castwright. JSON only (`obswebsocket.json`, or no
//! subprotocol); msgpack isn't offered.
//!
//! Scenes and inputs go by their Castwright **names**, the way OBS tools expect; the scene's
//! id doubles as its UUID. Requests:
//!
//! - General: `GetVersion`, `GetStats`
//! - Scenes: `GetSceneList`, `GetCurrentProgramScene`, `SetCurrentProgramScene`
//! - Stream (Castwright's go-live: every enabled output): `GetStreamStatus`, `StartStream`,
//!   `StopStream`, `ToggleStream`
//! - Inputs: `GetInputMute`, `SetInputMute`, `ToggleInputMute`
//! - Outputs: `GetOutputList` (every enabled stream and recording output, and whether it's
//!   running)
//! - Recording (every enabled recording output, on air or off): `GetRecordStatus`,
//!   `StartRecord`, `StopRecord`, `ToggleRecord`, `PauseRecord`, `ResumeRecord`,
//!   `ToggleRecordPause`. With nothing recording, the pause requests answer 501
//!   (OutputNotRunning); pausing a paused recording 502 (OutputPaused), resuming one that
//!   isn't 503 (OutputNotPaused), as OBS does.
//! - Sources: `GetSourceScreenshot` (PNG or JPEG) of a video source, or of the program scene
//! - Scene items: `GetSceneItemList`, `GetSceneItemId`, `GetSceneItemEnabled`,
//!   `SetSceneItemEnabled`. Item ids count up from 1 at the bottom of the scene.
//!
//! - Vendors: `CallVendorRequest` for the obs-radio-output plugin's `radio.*` requests
//!   (`obs-radio-output`), on an engine with radio outputs ([`crate::radio`], #857)
//!
//! Anything else answers status 204 (unknown request type), as OBS does for requests it
//! doesn't have. Events: `CurrentProgramSceneChanged` (Scenes), `StreamStateChanged`
//! (Outputs), `RecordStateChanged` (Outputs), `InputMuteStateChanged` (Inputs),
//! `SceneItemEnableStateChanged` (SceneItems) — whichever protocol made the change.

use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast::error::RecvError;

use crate::{
    ApiError, AppState, PROGRAM, SceneItemInfo, ScreenshotError, Shot, ShotFormat, StripChange,
    SwitchRequest,
};

/// The obs-websocket version whose protocol this follows.
const OBS_WEBSOCKET_VERSION: &str = "5.5.0";
const RPC_VERSION: u64 = 1;

mod op {
    pub const HELLO: u64 = 0;
    pub const IDENTIFY: u64 = 1;
    pub const IDENTIFIED: u64 = 2;
    pub const REIDENTIFY: u64 = 3;
    pub const EVENT: u64 = 5;
    pub const REQUEST: u64 = 6;
    pub const RESPONSE: u64 = 7;
    pub const BATCH: u64 = 8;
    pub const BATCH_RESPONSE: u64 = 9;
}

/// WebSocket close codes from the spec.
mod close {
    pub const MESSAGE_DECODE_ERROR: u16 = 4002;
    pub const UNKNOWN_OP_CODE: u16 = 4006;
    pub const NOT_IDENTIFIED: u16 = 4007;
    pub const ALREADY_IDENTIFIED: u16 = 4008;
    pub const AUTHENTICATION_FAILED: u16 = 4009;
    pub const UNSUPPORTED_RPC_VERSION: u16 = 4010;
}

/// Request status codes from the spec.
pub(crate) mod status {
    pub const SUCCESS: u16 = 100;
    pub const UNKNOWN_REQUEST_TYPE: u16 = 204;
    pub const MISSING_REQUEST_FIELD: u16 = 300;
    pub const INVALID_REQUEST_FIELD: u16 = 400;
    pub const INVALID_REQUEST_FIELD_TYPE: u16 = 401;
    pub const REQUEST_FIELD_OUT_OF_RANGE: u16 = 402;
    pub const OUTPUT_RUNNING: u16 = 500;
    pub const OUTPUT_NOT_RUNNING: u16 = 501;
    pub const OUTPUT_PAUSED: u16 = 502;
    pub const OUTPUT_NOT_PAUSED: u16 = 503;
    pub const RESOURCE_NOT_FOUND: u16 = 600;
    pub const REQUEST_PROCESSING_FAILED: u16 = 702;
}

/// Event subscription bits.
pub(crate) mod intent {
    pub const FILTERS: u32 = 1 << 1;
    pub const SCENES: u32 = 1 << 2;
    pub const INPUTS: u32 = 1 << 3;
    pub const OUTPUTS: u32 = 1 << 6;
    pub const SCENE_ITEMS: u32 = 1 << 7;
    /// Every non-high-volume category, OBS's default when a client doesn't say.
    pub const ALL: u32 = (1 << 11) - 1;
}

const REQUESTS: &[&str] = &[
    "GetVersion",
    "GetStats",
    "GetSceneList",
    "GetCurrentProgramScene",
    "SetCurrentProgramScene",
    "GetStreamStatus",
    "StartStream",
    "StopStream",
    "ToggleStream",
    "GetInputMute",
    "SetInputMute",
    "ToggleInputMute",
    "GetOutputList",
    "GetRecordStatus",
    "StartRecord",
    "StopRecord",
    "ToggleRecord",
    "PauseRecord",
    "ResumeRecord",
    "ToggleRecordPause",
    "GetSourceScreenshot",
    "GetSceneItemList",
    "GetSceneItemId",
    "GetSceneItemEnabled",
    "SetSceneItemEnabled",
    "GetSceneItemTransform",
    "SetSceneItemTransform",
    "GetSceneItemIndex",
    "SetSceneItemIndex",
    "CreateSceneItem",
    "RemoveSceneItem",
    "DuplicateSceneItem",
    "CreateScene",
    "RemoveScene",
    "SetSceneName",
    "GetSourceFilterList",
    "GetSourceFilter",
    "SetSourceFilterSettings",
    "SetSourceFilterEnabled",
    "GetInputSettings",
    "SetInputSettings",
    "CallVendorRequest",
];

#[derive(Clone)]
struct ObsState {
    api: AppState,
    password: Option<Arc<str>>,
}

pub(crate) fn router(api: AppState, password: Option<String>) -> Router {
    Router::new().route("/", get(upgrade)).with_state(ObsState {
        api,
        password: password.filter(|p| !p.is_empty()).map(Arc::from),
    })
}

async fn upgrade(State(s): State<ObsState>, ws: WebSocketUpgrade) -> Response {
    ws.protocols(["obswebsocket.json"])
        .on_upgrade(move |socket| session(socket, s))
}

/// The spec's challenge–response: base64(sha256(base64(sha256(password + salt)) + challenge)).
pub fn auth_response(password: &str, salt: &str, challenge: &str) -> String {
    let secret = B64.encode(Sha256::digest(format!("{password}{salt}")));
    B64.encode(Sha256::digest(format!("{secret}{challenge}")))
}

fn random_b64() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut bytes);
    }
    B64.encode(bytes)
}

fn msg(op: u64, d: Value) -> Message {
    Message::text(json!({ "op": op, "d": d }).to_string())
}

async fn close_with(socket: &mut WebSocket, code: u16, reason: &str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

async fn session(mut socket: WebSocket, s: ObsState) {
    let mut events = s.api.events.subscribe();
    let auth = s
        .password
        .as_ref()
        .map(|p| (p.clone(), random_b64(), random_b64()));
    let mut hello = json!({
        "obsWebSocketVersion": OBS_WEBSOCKET_VERSION,
        "rpcVersion": RPC_VERSION,
    });
    if let Some((_, salt, challenge)) = &auth {
        hello["authentication"] = json!({ "challenge": challenge, "salt": salt });
    }
    if socket.send(msg(op::HELLO, hello)).await.is_err() {
        return;
    }

    let mut subscriptions: Option<u32> = None; // Some once identified
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                let text = match incoming {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                    Some(Ok(_)) => continue,
                };
                let Ok(m) = serde_json::from_str::<Value>(&text) else {
                    return close_with(&mut socket, close::MESSAGE_DECODE_ERROR, "not JSON").await;
                };
                let (Some(code), d) = (m["op"].as_u64(), m["d"].clone()) else {
                    return close_with(&mut socket, close::MESSAGE_DECODE_ERROR, "no op").await;
                };
                let reply = match code {
                    op::IDENTIFY => {
                        if subscriptions.is_some() {
                            return close_with(&mut socket, close::ALREADY_IDENTIFIED, "already identified").await;
                        }
                        if d["rpcVersion"].as_u64() != Some(RPC_VERSION) {
                            return close_with(&mut socket, close::UNSUPPORTED_RPC_VERSION, "rpcVersion 1 only").await;
                        }
                        if let Some((password, salt, challenge)) = &auth {
                            let given = d["authentication"].as_str().unwrap_or_default();
                            let want = auth_response(password, salt, challenge);
                            if !crate::auth::same(given, &want) {
                                return close_with(&mut socket, close::AUTHENTICATION_FAILED, "authentication failed").await;
                            }
                        }
                        subscriptions = Some(subs(&d));
                        msg(op::IDENTIFIED, json!({ "negotiatedRpcVersion": RPC_VERSION }))
                    }
                    _ if subscriptions.is_none() => {
                        return close_with(&mut socket, close::NOT_IDENTIFIED, "identify first").await;
                    }
                    op::REIDENTIFY => {
                        subscriptions = Some(subs(&d));
                        msg(op::IDENTIFIED, json!({ "negotiatedRpcVersion": RPC_VERSION }))
                    }
                    op::REQUEST => msg(op::RESPONSE, s.api.obs_request(&d).await),
                    op::BATCH => msg(op::BATCH_RESPONSE, s.api.obs_batch(&d).await),
                    _ => return close_with(&mut socket, close::UNKNOWN_OP_CODE, "unknown op").await,
                };
                if socket.send(reply).await.is_err() {
                    return;
                }
            }
            ev = events.recv() => {
                let e = match ev {
                    Ok(e) => e,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return,
                };
                let Some(mask) = subscriptions else { continue };
                for (kind, bit, data) in s.api.obs_events(e.event, &e.data) {
                    if mask & bit != 0
                        && socket
                            .send(msg(op::EVENT, json!({ "eventType": kind, "eventIntent": bit, "eventData": data })))
                            .await
                            .is_err()
                    {
                        return;
                    }
                }
            }
        }
    }
}

fn subs(d: &Value) -> u32 {
    d["eventSubscriptions"]
        .as_u64()
        .map_or(intent::ALL, |b| b as u32)
}

pub(crate) type ObsReply = Result<Option<Value>, (u16, String)>;

fn field<'a>(data: &'a Value, name: &str) -> Result<&'a Value, (u16, String)> {
    match data.get(name) {
        Some(v) if !v.is_null() => Ok(v),
        _ => Err((
            status::MISSING_REQUEST_FIELD,
            format!("Your request is missing the `{name}` field."),
        )),
    }
}

fn str_field<'a>(data: &'a Value, name: &str) -> Result<&'a str, (u16, String)> {
    field(data, name)?.as_str().ok_or_else(|| {
        (
            status::INVALID_REQUEST_FIELD_TYPE,
            format!("The field `{name}` must be a string."),
        )
    })
}

fn bool_field(data: &Value, name: &str) -> Result<bool, (u16, String)> {
    field(data, name)?.as_bool().ok_or_else(|| {
        (
            status::INVALID_REQUEST_FIELD_TYPE,
            format!("The field `{name}` must be a boolean."),
        )
    })
}

fn not_found(e: ApiError) -> (u16, String) {
    (status::RESOURCE_NOT_FOUND, e.message)
}

impl AppState {
    fn scene_name(&self, id: &str) -> String {
        if let Some(e) = &self.editor
            && let Some(s) = e.config().scenes.iter().find(|s| s.id.as_str() == id)
        {
            return s.name.clone();
        }
        self.live_catalog()
            .scenes
            .iter()
            .find(|s| s.id == id)
            .map_or_else(|| id.to_string(), |s| s.name.clone())
    }

    /// A scene by name (what OBS tools send) or by id (what `sceneUuid` carries).
    fn scene_id(&self, name: Option<&str>, uuid: Option<&str>) -> Option<String> {
        if let Some(n) = name
            && let Some(e) = &self.editor
            && let Some(s) = e.config().scenes.iter().find(|s| s.name == n)
        {
            return Some(s.id.to_string());
        }
        if let Some(n) = name
            && let Some(s) = self.live_catalog().scenes.into_iter().find(|s| s.name == n)
        {
            return Some(s.id);
        }
        name.or(uuid).map(str::to_string)
    }

    fn input_name(&self, source: &str) -> String {
        if let Some(e) = &self.editor
            && let Some(s) = e.config().sources.iter().find(|s| s.id.as_str() == source)
        {
            return s.name.clone();
        }
        self.live_catalog()
            .units
            .iter()
            .find(|u| u.id == source && u.role == "source")
            .map_or_else(|| source.to_string(), |u| u.name.clone())
    }

    /// An input by name or id; must be an audio strip.
    fn input_source(&self, data: &Value) -> Result<String, (u16, String)> {
        let name = data.get("inputName").and_then(Value::as_str);
        let uuid = data.get("inputUuid").and_then(Value::as_str);
        if name.is_none() && uuid.is_none() {
            return Err((
                status::MISSING_REQUEST_FIELD,
                "Your request is missing the `inputName` field.".into(),
            ));
        }
        let strips = self.get_audio().map_err(not_found)?;
        let ids: Vec<String> = strips["strips"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["source"].as_str().map(String::from))
            .collect();
        ids.into_iter()
            .find(|id| {
                Some(self.input_name(id).as_str()) == name || Some(id.as_str()) == uuid.or(name)
            })
            .ok_or_else(|| {
                (
                    status::RESOURCE_NOT_FOUND,
                    format!(
                        "No audio input named `{}`.",
                        name.or(uuid).unwrap_or_default()
                    ),
                )
            })
    }

    fn input_muted(&self, source: &str) -> Result<bool, (u16, String)> {
        let strips = self.get_audio().map_err(not_found)?;
        Ok(strips["strips"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["source"] == source)
            .and_then(|s| s["mute"].as_bool())
            .unwrap_or(false))
    }

    fn program_scene(&self) -> Result<String, (u16, String)> {
        Ok(self.get_program().map_err(not_found)?["scene"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    fn stream_status(&self) -> Value {
        let since = self
            .live
            .as_ref()
            .and_then(|l| l.live_since())
            .and_then(|t| t.elapsed().ok());
        let ms = since.map_or(0, |d| d.as_millis() as u64);
        let units = self.status();
        // The busiest destination stands for the stream, as OBS has one.
        let stats = self.stats_whole_run();
        let streams: Vec<&Value> = stats["outputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| o["kind"] == "stream")
            .collect();
        let most = |k: &str| {
            streams
                .iter()
                .filter_map(|o| o[k].as_f64())
                .fold(0.0, f64::max)
        };
        let congestion = (most("backlog_ms") / 2000.0).clamp(0.0, 1.0);
        let dropped = most("frames_dropped") as u64;
        json!({
            "outputActive": since.is_some(),
            "outputReconnecting": self.live_catalog().units.iter().filter(|u| u.role == "output").any(|u| {
                matches!(units["units"][&u.id]["state"].as_str(), Some("offline" | "stalled"))
            }),
            "outputTimecode": format!("{:02}:{:02}:{:02}.{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000),
            "outputDuration": ms,
            "outputCongestion": congestion,
            "outputBytes": most("bytes") as u64,
            "outputSkippedFrames": dropped,
            "outputTotalFrames": most("frames_sent") as u64 + dropped,
        })
    }

    async fn set_stream(&self, live: bool) -> ObsReply {
        let on = self.stream_status()["outputActive"].as_bool() == Some(true);
        match (live, on) {
            (true, true) => Err((status::OUTPUT_RUNNING, "The stream is already live.".into())),
            (false, false) => Err((status::OUTPUT_NOT_RUNNING, "The stream isn't live.".into())),
            _ => self
                .set_live(live, true, false)
                .await
                .map(|_| None)
                .map_err(|e| (status::REQUEST_PROCESSING_FAILED, e.message)),
        }
    }

    /// Every enabled output, streaming or recording, as OBS lists its outputs. Active means
    /// the engine is running it: streams while live, recordings while recording.
    fn output_list(&self) -> Value {
        let units = self.status();
        let outputs: Vec<Value> = self
            .live_catalog()
            .units
            .iter()
            .filter(|u| matches!(u.role, "output" | "recording"))
            .map(|u| {
                let state = units["units"][&u.id]["state"].as_str();
                let recording = u.role == "recording";
                json!({
                    "outputName": u.name,
                    "outputKind": if recording { "ffmpeg_muxer" } else { "rtmp_output" },
                    "outputWidth": 0,
                    "outputHeight": 0,
                    "outputActive": state.is_some_and(|s| s != "stopped"),
                    "outputFlags": {
                        "OBS_OUTPUT_AUDIO": true,
                        "OBS_OUTPUT_VIDEO": true,
                        "OBS_OUTPUT_ENCODED": true,
                        "OBS_OUTPUT_MULTI_TRACK": false,
                        "OBS_OUTPUT_SERVICE": !recording,
                    },
                })
            })
            .collect();
        json!({ "outputs": outputs })
    }

    /// The recording's state. Its duration is what the files hold: time paused doesn't count.
    fn record_status(&self) -> Value {
        let live = self.live.as_deref();
        let time = live.and_then(crate::recording_time);
        let paused = time.is_some() && live.is_some_and(|l| l.recording_paused());
        let ms = time.map_or(0, |t| t.recorded.as_millis() as u64);
        json!({
            "outputActive": time.is_some(),
            "outputPaused": paused,
            "outputTimecode": format!("{:02}:{:02}:{:02}.{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000),
            "outputDuration": ms,
            "outputBytes": self.stats_whole_run()["outputs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|o| o["kind"] == "recording")
                .filter_map(|o| o["bytes"].as_f64())
                .sum::<f64>() as u64,
        })
    }

    /// Start or stop recording; the reply carries the newest recording file.
    async fn set_record(&self, on: bool) -> Result<Value, (u16, String)> {
        let active = self.record_status()["outputActive"].as_bool() == Some(true);
        match (on, active) {
            (true, true) => Err((status::OUTPUT_RUNNING, "Already recording.".into())),
            (false, false) => Err((status::OUTPUT_NOT_RUNNING, "Not recording.".into())),
            _ => self
                .set_recording(on)
                .await
                .map_err(|e| (status::REQUEST_PROCESSING_FAILED, e.message)),
        }
    }

    /// Pause (`Some(true)`), resume (`Some(false)`) or toggle (`None`) the recording; says
    /// whether it's paused now. Refused as OBS refuses: not recording, already paused, not
    /// paused.
    async fn pause_record(&self, want: Option<bool>) -> Result<bool, (u16, String)> {
        let status = self.record_status();
        if status["outputActive"].as_bool() != Some(true) {
            return Err((status::OUTPUT_NOT_RUNNING, "Not recording.".into()));
        }
        let paused = status["outputPaused"].as_bool() == Some(true);
        let want = match (want, paused) {
            (Some(true), true) => {
                return Err((
                    status::OUTPUT_PAUSED,
                    "The recording is already paused.".into(),
                ));
            }
            (Some(false), false) => {
                return Err((
                    status::OUTPUT_NOT_PAUSED,
                    "The recording isn't paused.".into(),
                ));
            }
            (Some(w), _) => w,
            (None, p) => !p,
        };
        self.pause_recording(want)
            .await
            .map(|_| want)
            .map_err(|e| (status::REQUEST_PROCESSING_FAILED, e.message))
    }

    /// A source or scene by name or UUID, as a screenshot target: a video source's id, or
    /// [`PROGRAM`] for the scene on program. Other scenes aren't rendered, so they can't be.
    /// Names come from what's running now, so scenes and sources added, renamed or removed
    /// through `/edit` count without a restart (#872).
    fn screenshot_target(&self, data: &Value) -> Result<String, (u16, String)> {
        let name = data.get("sourceName").and_then(Value::as_str);
        let uuid = data.get("sourceUuid").and_then(Value::as_str);
        let Some(wanted) = name.or(uuid) else {
            return Err((
                status::MISSING_REQUEST_FIELD,
                "Your request is missing the `sourceName` field.".into(),
            ));
        };
        let catalog = self.live_catalog();
        if let Some(scene) = catalog
            .scenes
            .iter()
            .find(|s| Some(s.name.as_str()) == name || Some(s.id.as_str()) == uuid.or(name))
        {
            return if self.program_scene()? == scene.id {
                Ok(PROGRAM.into())
            } else {
                Err((
                    status::REQUEST_PROCESSING_FAILED,
                    format!(
                        "Scene `{}` isn't on program. Castwright renders only the program scene.",
                        scene.name
                    ),
                ))
            };
        }
        catalog
            .units
            .into_iter()
            .find(|u| {
                u.role == "source"
                    && (Some(u.name.as_str()) == name || Some(u.id.as_str()) == uuid.or(name))
            })
            .map(|u| u.id)
            .ok_or_else(|| {
                (
                    status::RESOURCE_NOT_FOUND,
                    format!("No source named `{wanted}`."),
                )
            })
    }

    async fn source_screenshot(&self, data: &Value) -> ObsReply {
        let Some(shots) = self.screenshots.clone() else {
            return Err((
                status::REQUEST_PROCESSING_FAILED,
                "Screenshots aren't available.".into(),
            ));
        };
        let source = self.screenshot_target(data)?;
        let format = match data.get("imageFormat") {
            None => {
                return Err((
                    status::MISSING_REQUEST_FIELD,
                    "Your request is missing the `imageFormat` field.".into(),
                ));
            }
            Some(v) => match v.as_str().map(str::to_ascii_lowercase).as_deref() {
                Some("png") => ShotFormat::Png,
                Some("jpg" | "jpeg") => ShotFormat::Jpeg,
                Some(other) => {
                    return Err((
                        status::INVALID_REQUEST_FIELD,
                        format!("Image format `{other}` isn't supported: use png or jpg."),
                    ));
                }
                None => {
                    return Err((
                        status::INVALID_REQUEST_FIELD_TYPE,
                        "The field `imageFormat` must be a string.".into(),
                    ));
                }
            },
        };
        let size = |f: &str| -> Result<Option<u32>, (u16, String)> {
            match data.get(f) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => match v.as_f64() {
                    Some(n) if (8.0..=4096.0).contains(&n) => Ok(Some(n as u32)),
                    Some(_) => Err((
                        status::REQUEST_FIELD_OUT_OF_RANGE,
                        format!("The field `{f}` must be between 8 and 4096."),
                    )),
                    None => Err((
                        status::INVALID_REQUEST_FIELD_TYPE,
                        format!("The field `{f}` must be a number."),
                    )),
                },
            }
        };
        let quality = match data.get("imageCompressionQuality").and_then(Value::as_f64) {
            None => None,
            Some(-1.0) => None,
            Some(q) if (0.0..=100.0).contains(&q) => Some(q as u8),
            Some(_) => {
                return Err((
                    status::REQUEST_FIELD_OUT_OF_RANGE,
                    "The field `imageCompressionQuality` must be between -1 and 100.".into(),
                ));
            }
        };
        let shot = Shot {
            format,
            width: size("imageWidth")?,
            height: size("imageHeight")?,
            quality,
        };
        let image = tokio::task::spawn_blocking(move || shots.screenshot(&source, shot))
            .await
            .map_err(|e| (status::REQUEST_PROCESSING_FAILED, e.to_string()))?
            .map_err(|e| match e {
                ScreenshotError::NoSuchSource => (
                    status::RESOURCE_NOT_FOUND,
                    "That source has no video.".to_string(),
                ),
                ScreenshotError::Failed(why) => (status::REQUEST_PROCESSING_FAILED, why),
            })?;
        let mime = match format {
            ShotFormat::Png => "image/png",
            ShotFormat::Jpeg => "image/jpeg",
        };
        Ok(Some(json!({
            "imageData": format!("data:{mime};base64,{}", B64.encode(image)),
        })))
    }

    /// The scene a scene-item request names (`sceneName` or `sceneUuid`), and its items.
    fn item_scene(&self, data: &Value) -> Result<(String, Vec<SceneItemInfo>), (u16, String)> {
        let name = data.get("sceneName").and_then(Value::as_str);
        let uuid = data.get("sceneUuid").and_then(Value::as_str);
        let Some(id) = self.scene_id(name, uuid) else {
            return Err((
                status::MISSING_REQUEST_FIELD,
                "Your request is missing the `sceneName` field.".into(),
            ));
        };
        let items = self.scene_items(&id).map_err(not_found)?;
        Ok((id, items))
    }

    /// The `sceneItemId` a request names, checked against the scene's items.
    fn item_id(&self, data: &Value, items: &[SceneItemInfo]) -> Result<u32, (u16, String)> {
        let id = match data.get("sceneItemId") {
            None => {
                return Err((
                    status::MISSING_REQUEST_FIELD,
                    "Your request is missing the `sceneItemId` field.".into(),
                ));
            }
            Some(v) => v.as_u64().ok_or((
                status::INVALID_REQUEST_FIELD_TYPE,
                "The field `sceneItemId` must be a whole number.".to_string(),
            ))?,
        };
        items
            .iter()
            .find(|i| u64::from(i.id) == id)
            .map(|i| i.id)
            .ok_or_else(|| {
                (
                    status::RESOURCE_NOT_FOUND,
                    format!("No scene item with id {id} in that scene."),
                )
            })
    }

    async fn obs_dispatch(&self, kind: &str, data: &Value) -> ObsReply {
        match kind {
            "GetVersion" => Ok(Some(json!({
                "obsVersion": format!("castwright-{}", castwright_core::VERSION),
                "obsWebSocketVersion": OBS_WEBSOCKET_VERSION,
                "rpcVersion": RPC_VERSION,
                "availableRequests": REQUESTS,
                "supportedImageFormats": ["png", "jpg", "jpeg"],
                "platform": std::env::consts::OS,
                "platformDescription": format!("Castwright {}", castwright_core::VERSION),
            }))),
            "GetStats" => {
                let st = self.stats_whole_run();
                let f = |v: &Value| v.as_f64().unwrap_or(0.0);
                let n = |v: &Value| v.as_f64().unwrap_or(0.0) as u64;
                let encoders = st["encoders"].as_array().cloned().unwrap_or_default();
                let sum = |k: &str| encoders.iter().map(|e| n(&e[k])).sum::<u64>();
                Ok(Some(json!({
                    "cpuUsage": f(&st["engine"]["cpu_percent"]),
                    "memoryUsage": f(&st["engine"]["memory_mib"]),
                    "availableDiskSpace": f(&st["engine"]["disk_free_mib"]),
                    "activeFps": f(&st["engine"]["fps"]),
                    "averageFrameRenderTime": f(&st["render"]["render_ms"]),
                    "renderSkippedFrames": n(&st["render"]["frames_missed"]),
                    "renderTotalFrames": n(&st["render"]["frames_rendered"]) + n(&st["render"]["frames_missed"]),
                    "outputSkippedFrames": sum("frames_skipped"),
                    "outputTotalFrames": sum("frames_in"),
                    "webSocketSessionIncomingMessages": 0,
                    "webSocketSessionOutgoingMessages": 0,
                })))
            }
            "GetSceneList" => {
                let p = self.get_program().map_err(not_found)?;
                let current = p["scene"].as_str().unwrap_or_default();
                // OBS lists scenes bottom-first: the top of its Scenes dock is the last entry.
                let ids: Vec<&str> = p["scenes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .rev()
                    .collect();
                let scenes: Vec<Value> = ids
                    .iter()
                    .enumerate()
                    .map(|(i, id)| json!({ "sceneIndex": i, "sceneName": self.scene_name(id), "sceneUuid": id }))
                    .collect();
                Ok(Some(json!({
                    "currentProgramSceneName": self.scene_name(current),
                    "currentProgramSceneUuid": current,
                    "currentPreviewSceneName": null,
                    "currentPreviewSceneUuid": null,
                    "scenes": scenes,
                })))
            }
            "GetCurrentProgramScene" => {
                let id = self.program_scene()?;
                let name = self.scene_name(&id);
                Ok(Some(json!({
                    "sceneName": name, "sceneUuid": id,
                    "currentProgramSceneName": name, "currentProgramSceneUuid": id,
                })))
            }
            "SetCurrentProgramScene" => {
                let name = data.get("sceneName").and_then(Value::as_str);
                let uuid = data.get("sceneUuid").and_then(Value::as_str);
                let Some(id) = self.scene_id(name, uuid) else {
                    return Err((
                        status::MISSING_REQUEST_FIELD,
                        "Your request is missing the `sceneName` field.".into(),
                    ));
                };
                self.switch(SwitchRequest {
                    scene: id,
                    transition: None,
                    duration_ms: 0,
                })
                .map(|_| None)
                .map_err(not_found)
            }
            "GetStreamStatus" => Ok(Some(self.stream_status())),
            "StartStream" => self.set_stream(true).await,
            "StopStream" => self.set_stream(false).await,
            "ToggleStream" => {
                let on = self.stream_status()["outputActive"].as_bool() == Some(true);
                self.set_stream(!on).await?;
                Ok(Some(json!({ "outputActive": !on })))
            }
            "GetInputMute" => {
                let source = self.input_source(data)?;
                Ok(Some(json!({ "inputMuted": self.input_muted(&source)? })))
            }
            "SetInputMute" | "ToggleInputMute" => {
                let source = self.input_source(data)?;
                let mute = if kind == "SetInputMute" {
                    bool_field(data, "inputMuted")?
                } else {
                    !self.input_muted(&source)?
                };
                self.set_strip(
                    &source,
                    StripChange {
                        mute: Some(mute),
                        ..Default::default()
                    },
                )
                .map_err(not_found)?;
                Ok((kind == "ToggleInputMute").then(|| json!({ "inputMuted": mute })))
            }
            "GetOutputList" => Ok(Some(self.output_list())),
            "GetRecordStatus" => Ok(Some(self.record_status())),
            "StartRecord" => self.set_record(true).await.map(|_| None),
            "StopRecord" => {
                let r = self.set_record(false).await?;
                Ok(Some(json!({ "outputPath": r["path"] })))
            }
            "ToggleRecord" => {
                let on = self.record_status()["outputActive"].as_bool() != Some(true);
                self.set_record(on).await?;
                Ok(Some(json!({ "outputActive": on })))
            }
            "PauseRecord" => self.pause_record(Some(true)).await.map(|_| None),
            "ResumeRecord" => self.pause_record(Some(false)).await.map(|_| None),
            "ToggleRecordPause" => {
                let paused = self.pause_record(None).await?;
                Ok(Some(json!({ "outputPaused": paused })))
            }
            "GetSourceScreenshot" => self.source_screenshot(data).await,
            "CallVendorRequest" => self.obs_vendor(data).await,
            "GetSceneItemList" => {
                let (_, items) = self.item_scene(data)?;
                let list: Vec<Value> = items
                    .iter()
                    .enumerate()
                    .map(|(i, it)| {
                        json!({
                            "sceneItemId": it.id,
                            "sceneItemIndex": i,
                            "sourceName": it.name,
                            "sourceUuid": it.source,
                            "sourceType": if it.is_scene { "OBS_SOURCE_TYPE_SCENE" } else { "OBS_SOURCE_TYPE_INPUT" },
                            "inputKind": null,
                            "isGroup": if it.is_scene { json!(false) } else { Value::Null },
                            "sceneItemEnabled": it.enabled,
                            "sceneItemLocked": false,
                            "sceneItemBlendMode": "OBS_BLEND_NORMAL",
                            "sceneItemTransform": {},
                        })
                    })
                    .collect();
                Ok(Some(json!({ "sceneItems": list })))
            }
            "GetSceneItemId" => {
                let (_, items) = self.item_scene(data)?;
                let Some(source) = data.get("sourceName").and_then(Value::as_str) else {
                    return Err((
                        status::MISSING_REQUEST_FIELD,
                        "Your request is missing the `sourceName` field.".into(),
                    ));
                };
                let offset = data
                    .get("searchOffset")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let matches: Vec<u32> = items
                    .iter()
                    .filter(|i| i.name == source || i.source == source)
                    .map(|i| i.id)
                    .collect();
                let found = match offset {
                    -1 => matches.last().copied(),
                    n if n >= 0 => matches.get(n as usize).copied(),
                    _ => {
                        return Err((
                            status::REQUEST_FIELD_OUT_OF_RANGE,
                            "The field `searchOffset` must be -1 or more.".into(),
                        ));
                    }
                };
                let id = found.ok_or_else(|| {
                    (
                        status::RESOURCE_NOT_FOUND,
                        format!("No scene item for source `{source}` in that scene."),
                    )
                })?;
                Ok(Some(json!({ "sceneItemId": id })))
            }
            "GetSceneItemEnabled" => {
                let (_, items) = self.item_scene(data)?;
                let id = self.item_id(data, &items)?;
                let enabled = items.iter().any(|i| i.id == id && i.enabled);
                Ok(Some(json!({ "sceneItemEnabled": enabled })))
            }
            "SetSceneItemEnabled" => {
                let (scene, items) = self.item_scene(data)?;
                let id = self.item_id(data, &items)?;
                let enabled = bool_field(data, "sceneItemEnabled")?;
                self.set_scene_item(&scene, id, enabled)
                    .map_err(|e| (status::REQUEST_PROCESSING_FAILED, e.message))?;
                Ok(None)
            }
            _ => match self.obs_edit(kind, data).await {
                Some(reply) => reply,
                None => Err((
                    status::UNKNOWN_REQUEST_TYPE,
                    format!("Castwright doesn't support `{kind}` yet."),
                )),
            },
        }
    }

    /// One Request's data in, one RequestResponse's data out.
    async fn obs_request(&self, d: &Value) -> Value {
        let id = d["requestId"].clone();
        let kind = str_field(d, "requestType").unwrap_or_default().to_string();
        let empty = json!({});
        let data = d.get("requestData").unwrap_or(&empty);
        let mut out = json!({ "requestType": kind, "requestId": id });
        match self.obs_dispatch(&kind, data).await {
            Ok(body) => {
                out["requestStatus"] = json!({ "result": true, "code": status::SUCCESS });
                if let Some(b) = body {
                    out["responseData"] = b;
                }
            }
            Err((code, comment)) => {
                out["requestStatus"] = json!({ "result": false, "code": code, "comment": comment });
            }
        }
        out
    }

    /// A RequestBatch, run in order; `haltOnFailure` stops at the first failure.
    async fn obs_batch(&self, d: &Value) -> Value {
        let halt = d["haltOnFailure"].as_bool().unwrap_or(false);
        let mut results = Vec::new();
        for r in d["requests"].as_array().into_iter().flatten() {
            let res = self.obs_request(r).await;
            let failed = res["requestStatus"]["result"] != true;
            results.push(res);
            if halt && failed {
                break;
            }
        }
        json!({ "requestId": d["requestId"], "results": results })
    }

    /// A Castwright event as obs-websocket events: (type, intent bit, data).
    fn obs_events(&self, event: &str, data: &Value) -> Vec<(&'static str, u32, Value)> {
        if event == "scene.edited" {
            return self.obs_edit_events(data);
        }
        if let Some(e) = Self::obs_filter_event(event, data) {
            return vec![e];
        }
        self.obs_event(event, data).into_iter().collect()
    }

    /// A Castwright event as an obs-websocket event: (type, intent bit, data).
    fn obs_event(&self, event: &str, data: &Value) -> Option<(&'static str, u32, Value)> {
        match event {
            "program.scene" => {
                let id = data["scene"].as_str()?;
                Some((
                    "CurrentProgramSceneChanged",
                    intent::SCENES,
                    json!({ "sceneName": self.scene_name(id), "sceneUuid": id }),
                ))
            }
            "live" => {
                let on = data["live"].as_bool()?;
                Some((
                    "StreamStateChanged",
                    intent::OUTPUTS,
                    json!({
                        "outputActive": on,
                        "outputState": if on { "OBS_WEBSOCKET_OUTPUT_STARTED" } else { "OBS_WEBSOCKET_OUTPUT_STOPPED" },
                    }),
                ))
            }
            "record" => {
                let on = data["recording"].as_bool()?;
                let state = match data["state"].as_str() {
                    Some("paused") => "OBS_WEBSOCKET_OUTPUT_PAUSED",
                    Some("resumed") => "OBS_WEBSOCKET_OUTPUT_RESUMED",
                    _ if on => "OBS_WEBSOCKET_OUTPUT_STARTED",
                    _ => "OBS_WEBSOCKET_OUTPUT_STOPPED",
                };
                Some((
                    "RecordStateChanged",
                    intent::OUTPUTS,
                    json!({
                        "outputActive": on,
                        "outputState": state,
                        "outputPath": if on { Value::Null } else { data["path"].clone() },
                    }),
                ))
            }
            "scene.item" => {
                let id = data["scene"].as_str()?;
                Some((
                    "SceneItemEnableStateChanged",
                    intent::SCENE_ITEMS,
                    json!({
                        "sceneName": self.scene_name(id),
                        "sceneUuid": id,
                        "sceneItemId": data["item"],
                        "sceneItemEnabled": data["enabled"],
                    }),
                ))
            }
            "audio.strip" => {
                let id = data["source"].as_str()?;
                Some((
                    "InputMuteStateChanged",
                    intent::INPUTS,
                    json!({ "inputName": self.input_name(id), "inputUuid": id, "inputMuted": data["mute"] }),
                ))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::auth_response;

    #[test]
    fn auth_matches_the_spec_and_benchhud() {
        // Computed with benchhud's protocol.auth_response("supersecretpassword", salt, challenge).
        assert_eq!(
            auth_response(
                "supersecretpassword",
                "lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI=",
                "+IxH4CnCiqpX1rM9scsNynZzbOe4KhDeYcTNS3PDaeY="
            ),
            "1Ct943GAT+6YQUUX47Ia/ncufilbe6+oD6lY+5kaCu4="
        );
    }
}
