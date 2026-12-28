// SPDX-License-Identifier: AGPL-3.0-or-later
//! Radio outputs over the API (#857): audio-only streams to Icecast and SHOUTcast, each
//! started and stopped on its own, Go Live or not. The engine runs them
//! (`castwright_engine::radio`); the config is `[[radio]]` ([`castwright_core::radio`]).
//!
//! ```text
//! GET  /radio                          {"radios": [<status>, …]}                 state:read
//! GET  /radio/{id}                     <status>                                  state:read
//! POST /radio/{id}/start               <status> (connecting happens after)       live:control
//! POST /radio/{id}/stop                <status>                                  live:control
//! POST /radio/{id}/metadata {"song"}   <status>, once the server took it         live:control
//! GET  /radio/{id}/listeners           {"id", "listeners"}, read from the server now   state:read
//! event radio: <status>, on every change of state, listeners or Now Playing      state:read
//!
//! <status> = {"id", "name", "protocol", "server", "host", "port", "mount", "tls", "codec",
//!             "bitrate_kbps", "with_go_live",
//!             "state": "disconnected"|"connecting"|"live"|"reconnecting"|"error",
//!             "error", "retries", "listeners", "bytes_sent", "uptime_s", "now_playing",
//!             "now_playing_from": "cdj"|"manual", "started_by": "api"|"live"|null}
//! ```
//!
//! An unknown id is a 404; a server that refuses a metadata update or can't be read is a 409.
//!
//! **WebSocket methods**, each the route beside it with the same scope and answer:
//!
//! ```text
//! radio.list                        GET  /radio                state:read
//! radio.get        {"id"}           GET  /radio/{id}           state:read
//! radio.start      {"id"}           POST /radio/{id}/start     live:control
//! radio.stop       {"id"}           POST /radio/{id}/stop      live:control
//! radio.metadata   {"id", "song"}   POST /radio/{id}/metadata  live:control
//! radio.listeners  {"id"}           GET  /radio/{id}/listeners state:read
//! ```
//!
//! **obs-websocket:** `CallVendorRequest` with `vendorName` `obs-radio-output` answers the
//! [obs-radio-output] plugin's requests, so tools that drive it work against Castwright too.
//! The plugin has one output and Castwright any number, so each request takes an optional
//! `id` (Castwright's own addition); without it, the first `[[radio]]` in the config.
//!
//! ```text
//! radio.status                     → {"outputActive", "state", "host", "port", "mount",
//!                                     "codec", "bitrate", "tls", "protocol", "source", "id"}
//! radio.start                      → {"ok"}            (connecting happens after; poll status)
//! radio.stop                       → {"ok": true}
//! radio.pushMetadata {"title"}     → {"ok"} [+ "error"]
//! radio.getListeners               → {"listeners", "valid"}  (the last poll, -1 unknown)
//! ```
//!
//! As in the plugin, `state` says `connected` for Castwright's `live`; `outputActive` is
//! connecting, live or reconnecting, and `source` is `"active"` then, else `"config"`. A
//! failure is `ok: false` with an `error`, inside a successful request, the way the plugin
//! answers. `radio.applyConfig` isn't offered: Castwright's radios are set in the config.
//!
//! [obs-radio-output]: https://github.com/Tech-Noid-Systems/obs-radio-output

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::Value;

use crate::obs::{ObsReply, status as obs_status};
use crate::{ApiError, AppState, Reply};

/// The obs-radio-output plugin's obs-websocket vendor name.
pub const OBS_VENDOR: &str = "obs-radio-output";

/// The longest Now Playing line taken.
pub const MAX_SONG: usize = 512;

/// Why a radio call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RadioError {
    /// No such radio output.
    NotFound(String),
    /// The server or the output said no.
    Failed(String),
}

impl From<RadioError> for ApiError {
    fn from(e: RadioError) -> Self {
        match e {
            RadioError::NotFound(m) => ApiError::not_found(m),
            RadioError::Failed(m) => ApiError::new(StatusCode::CONFLICT, m),
        }
    }
}

/// Told an output's status whenever it changes.
pub type Notify = Arc<dyn Fn(Value) + Send + Sync>;

/// What the engine offers. `push_metadata` and `listeners` block on the server; the routes
/// run them off the async threads.
pub trait Radio: Send + Sync {
    fn list(&self) -> Vec<Value>;
    fn status(&self, id: &str) -> Result<Value, RadioError>;
    fn start(&self, id: &str) -> Result<Value, RadioError>;
    fn stop(&self, id: &str) -> Result<Value, RadioError>;
    fn push_metadata(&self, id: &str, song: &str) -> Result<Value, RadioError>;
    fn listeners(&self, id: &str) -> Result<Value, RadioError>;
    /// Call `notify` with an output's status whenever it changes.
    fn watch(&self, notify: Notify) {
        let _ = notify;
    }
    /// The CDJs' track changed (#685): `Artist - Title`, or `None` when nothing known is
    /// playing. Outputs that follow the CDJs push it as Now Playing. Must not block.
    fn dj_track(&self, line: Option<&str>) {
        let _ = line;
    }
    /// Whether an output that follows the CDJs (`now_playing = "cdj"`) is connecting, live or
    /// reconnecting: then the DJ listener runs for it, stream or no stream. Must not block.
    fn follows_cdj(&self) -> bool {
        false
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MetadataParams {
    song: String,
}

/// `radio.get` and friends over the WebSocket.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RadioId {
    id: String,
}

/// `radio.metadata` over the WebSocket.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RadioSong {
    id: String,
    song: String,
}

impl AppState {
    fn radio(&self) -> Result<Arc<dyn Radio>, ApiError> {
        self.radio
            .get()
            .cloned()
            .ok_or_else(|| ApiError::not_found("this engine has no radio outputs"))
    }

    async fn radio_call(
        &self,
        f: impl FnOnce(&dyn Radio) -> Result<Value, RadioError> + Send + 'static,
    ) -> Reply {
        let r = self.radio()?;
        tokio::task::spawn_blocking(move || f(r.as_ref()).map_err(ApiError::from))
            .await
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    }
}

fn song(p: MetadataParams) -> Result<String, ApiError> {
    let song = p.song.trim().to_string();
    check_song(&song)?;
    Ok(song)
}

fn check_song(song: &str) -> Result<(), ApiError> {
    if song.chars().count() > MAX_SONG {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("`song` is at most {MAX_SONG} characters"),
        ));
    }
    if song.contains(['\r', '\n']) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "`song` is one line"));
    }
    Ok(())
}

impl AppState {
    /// The WebSocket's `radio.*` methods, for [`crate::ws`]'s dispatch.
    pub(crate) async fn radio_ws(&self, method: &str, p: Value) -> Reply {
        let params = crate::ws::params::<RadioId>;
        match method {
            "radio.list" => {
                self.radio_call(|r| Ok(serde_json::json!({ "radios": r.list() })))
                    .await
            }
            "radio.get" => {
                let RadioId { id } = params(p)?;
                self.radio_call(move |r| r.status(&id)).await
            }
            "radio.start" => {
                let RadioId { id } = params(p)?;
                self.radio_call(move |r| r.start(&id)).await
            }
            "radio.stop" => {
                let RadioId { id } = params(p)?;
                self.radio_call(move |r| r.stop(&id)).await
            }
            "radio.metadata" => {
                let RadioSong { id, song: s } = crate::ws::params(p)?;
                let s = song(MetadataParams { song: s })?;
                self.radio_call(move |r| r.push_metadata(&id, &s)).await
            }
            "radio.listeners" => {
                let RadioId { id } = params(p)?;
                self.radio_call(move |r| r.listeners(&id)).await
            }
            other => Err(ApiError::not_found(format!("no method `{other}`"))),
        }
    }

    /// obs-websocket's `CallVendorRequest` (see the module docs). Only the obs-radio-output
    /// vendor is here, and only on an engine with radio outputs.
    pub(crate) async fn obs_vendor(&self, data: &Value) -> ObsReply {
        let text = |name: &str| match data.get(name) {
            Some(Value::String(s)) => Ok(s.clone()),
            Some(_) => Err((
                obs_status::INVALID_REQUEST_FIELD_TYPE,
                format!("The field `{name}` must be a string."),
            )),
            None => Err((
                obs_status::MISSING_REQUEST_FIELD,
                format!("Your request is missing the `{name}` field."),
            )),
        };
        let vendor = text("vendorName")?;
        let kind = text("requestType")?;
        let empty = serde_json::json!({});
        let request = match data.get("requestData") {
            None | Some(Value::Null) => &empty,
            Some(v @ Value::Object(_)) => v,
            Some(_) => {
                return Err((
                    obs_status::INVALID_REQUEST_FIELD_TYPE,
                    "The field `requestData` must be an object.".into(),
                ));
            }
        };
        let radio = match self.radio.get() {
            Some(r) if vendor == OBS_VENDOR => r.clone(),
            _ => {
                return Err((
                    obs_status::RESOURCE_NOT_FOUND,
                    "No vendor was found by that name.".into(),
                ));
            }
        };
        let request = request.clone();
        let kind_for = kind.clone();
        let response = tokio::task::spawn_blocking(move || {
            radio_vendor_request(radio.as_ref(), &kind_for, &request)
        })
        .await
        .map_err(|e| (obs_status::REQUEST_PROCESSING_FAILED, e.to_string()))??;
        Ok(Some(serde_json::json!({
            "vendorName": vendor,
            "requestType": kind,
            "responseData": response,
        })))
    }
}

/// One obs-radio-output vendor request against `radio`: its `responseData`. Blocking (a stop
/// waits for the output's thread).
pub(crate) fn radio_vendor_request(
    radio: &dyn Radio,
    kind: &str,
    request: &Value,
) -> Result<Value, (u16, String)> {
    use serde_json::json;
    let failed = |e: String| json!({ "ok": false, "error": e });
    // Which radio: `id` if given, else the first in the config.
    let pick = || -> Result<String, String> {
        match request.get("id") {
            Some(Value::String(id)) => Ok(id.clone()),
            Some(_) => Err("the field `id` must be a string".into()),
            None => radio
                .list()
                .first()
                .and_then(|s| s["id"].as_str().map(str::to_string))
                .ok_or_else(|| "no radio outputs in the config".into()),
        }
    };
    let message = |e: RadioError| match e {
        RadioError::NotFound(m) | RadioError::Failed(m) => m,
    };
    Ok(match kind {
        "radio.status" => {
            let s = match pick().and_then(|id| radio.status(&id).map_err(message)) {
                Ok(s) => s,
                Err(e) => {
                    return Ok(
                        json!({ "outputActive": false, "state": "disconnected", "source": "config", "error": e }),
                    );
                }
            };
            obs_radio_status(&s)
        }
        "radio.start" => match pick().and_then(|id| radio.start(&id).map_err(message)) {
            Ok(_) => json!({ "ok": true }),
            Err(e) => failed(e),
        },
        "radio.stop" => match pick().and_then(|id| radio.stop(&id).map_err(message)) {
            Ok(_) => json!({ "ok": true }),
            Err(e) => failed(e),
        },
        "radio.pushMetadata" => {
            let title = request
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if title.is_empty() {
                return Ok(failed("missing required string field 'title'".into()));
            }
            if let Err(e) = check_song(title) {
                return Ok(failed(e.message));
            }
            match pick().and_then(|id| radio.push_metadata(&id, title).map_err(message)) {
                Ok(_) => json!({ "ok": true }),
                Err(e) => failed(e),
            }
        }
        "radio.getListeners" => {
            // The last poll's count, as the plugin answers: no wait on the server.
            let n = pick()
                .and_then(|id| radio.status(&id).map_err(message))
                .ok()
                .and_then(|s| s["listeners"].as_i64())
                .unwrap_or(-1);
            json!({ "listeners": n, "valid": n >= 0 })
        }
        "radio.applyConfig" => {
            return Err((
                obs_status::RESOURCE_NOT_FOUND,
                "Castwright doesn't take `radio.applyConfig`: its radios are `[[radio]]` in the config.".into(),
            ));
        }
        _ => {
            return Err((
                obs_status::RESOURCE_NOT_FOUND,
                "No request was found by that name.".into(),
            ));
        }
    })
}

/// A Castwright radio status as the plugin's `radio.status` answer.
fn obs_radio_status(s: &Value) -> Value {
    let state = match s["state"].as_str().unwrap_or("disconnected") {
        "live" => "connected",
        other => other,
    };
    let active = matches!(state, "connecting" | "connected" | "reconnecting");
    serde_json::json!({
        "outputActive": active,
        "state": state,
        "host": s["host"].as_str().unwrap_or_default(),
        "port": s["port"].as_u64().unwrap_or(0),
        "mount": s["mount"].as_str().unwrap_or_default(),
        "codec": s["codec"].as_str().unwrap_or("unknown"),
        "bitrate": s["bitrate_kbps"].as_u64().unwrap_or(0),
        "tls": s["tls"].as_bool().unwrap_or(false),
        "protocol": s["protocol"].as_str().unwrap_or("unknown"),
        "source": if active { "active" } else { "config" },
        "id": s["id"],
    })
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/radio",
            get(|State(s): State<AppState>| async move {
                s.radio_call(|r| Ok(serde_json::json!({ "radios": r.list() })))
                    .await
                    .map(Json)
            }),
        )
        .route(
            "/radio/{id}",
            get(
                |State(s): State<AppState>, Path(id): Path<String>| async move {
                    s.radio_call(move |r| r.status(&id)).await.map(Json)
                },
            ),
        )
        .route(
            "/radio/{id}/start",
            post(
                |State(s): State<AppState>, Path(id): Path<String>| async move {
                    s.radio_call(move |r| r.start(&id)).await.map(Json)
                },
            ),
        )
        .route(
            "/radio/{id}/stop",
            post(
                |State(s): State<AppState>, Path(id): Path<String>| async move {
                    s.radio_call(move |r| r.stop(&id)).await.map(Json)
                },
            ),
        )
        .route(
            "/radio/{id}/metadata",
            post(
                |State(s): State<AppState>,
                 Path(id): Path<String>,
                 Json(p): Json<MetadataParams>| async move {
                    let song = song(p)?;
                    s.radio_call(move |r| r.push_metadata(&id, &song))
                        .await
                        .map(Json)
                },
            ),
        )
        .route(
            "/radio/{id}/listeners",
            get(
                |State(s): State<AppState>, Path(id): Path<String>| async move {
                    s.radio_call(move |r| r.listeners(&id)).await.map(Json)
                },
            ),
        )
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;
    use crate::{Api, Controls};

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<String>>,
    }

    impl Radio for Fake {
        fn list(&self) -> Vec<Value> {
            vec![json!({"id": "night", "state": "disconnected"})]
        }
        fn status(&self, id: &str) -> Result<Value, RadioError> {
            if id == "night" {
                Ok(json!({"id": id, "state": "disconnected"}))
            } else {
                Err(RadioError::NotFound(format!("no radio output `{id}`")))
            }
        }
        fn start(&self, id: &str) -> Result<Value, RadioError> {
            self.calls.lock().unwrap().push(format!("start {id}"));
            self.status(id)
        }
        fn stop(&self, id: &str) -> Result<Value, RadioError> {
            self.calls.lock().unwrap().push(format!("stop {id}"));
            self.status(id)
        }
        fn push_metadata(&self, id: &str, song: &str) -> Result<Value, RadioError> {
            self.calls.lock().unwrap().push(format!("song {id} {song}"));
            if song == "refuse" {
                return Err(RadioError::Failed("the server refused".into()));
            }
            Ok(json!({"id": id, "now_playing": song}))
        }
        fn listeners(&self, id: &str) -> Result<Value, RadioError> {
            Ok(json!({"id": id, "listeners": 3}))
        }
    }

    async fn call(api: &Api, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let res = api.router().oneshot(req).await.unwrap();
        let code = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn the_routes_reach_the_engine_and_say_what_went_wrong() {
        let api = Api::new(Arc::new(|| json!({"units": {}})), Controls::default());
        let (code, _) = call(&api, "GET", "/radio", None).await;
        assert_eq!(code, StatusCode::NOT_FOUND, "no radios on this engine yet");

        let fake = Arc::new(Fake::default());
        api.set_radio(fake.clone());
        let (code, v) = call(&api, "GET", "/radio", None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["radios"][0]["id"], "night");
        assert_eq!(
            call(&api, "GET", "/radio/night", None).await.0,
            StatusCode::OK
        );
        assert_eq!(
            call(&api, "GET", "/radio/day", None).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(&api, "POST", "/radio/night/start", None).await.0,
            StatusCode::OK
        );
        assert_eq!(
            call(&api, "POST", "/radio/night/stop", None).await.0,
            StatusCode::OK
        );
        let (code, v) = call(
            &api,
            "POST",
            "/radio/night/metadata",
            Some(json!({"song": " Artist – Title "})),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["now_playing"], "Artist – Title");
        let (code, v) = call(
            &api,
            "POST",
            "/radio/night/metadata",
            Some(json!({"song": "refuse"})),
        )
        .await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(v["error"], "the server refused");
        let (code, _) = call(
            &api,
            "POST",
            "/radio/night/metadata",
            Some(json!({"song": "a\r\nb"})),
        )
        .await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        let (code, v) = call(&api, "GET", "/radio/night/listeners", None).await;
        assert_eq!((code, v["listeners"].as_u64()), (StatusCode::OK, Some(3)));
        assert_eq!(
            *fake.calls.lock().unwrap(),
            [
                "start night",
                "stop night",
                "song night Artist – Title",
                "song night refuse"
            ]
        );
    }

    #[tokio::test]
    async fn a_status_change_goes_out_as_a_radio_event() {
        struct Watched(Mutex<Option<Notify>>);
        impl Radio for Watched {
            fn list(&self) -> Vec<Value> {
                vec![]
            }
            fn status(&self, _: &str) -> Result<Value, RadioError> {
                Err(RadioError::NotFound("none".into()))
            }
            fn start(&self, id: &str) -> Result<Value, RadioError> {
                self.status(id)
            }
            fn stop(&self, id: &str) -> Result<Value, RadioError> {
                self.status(id)
            }
            fn push_metadata(&self, id: &str, _: &str) -> Result<Value, RadioError> {
                self.status(id)
            }
            fn listeners(&self, id: &str) -> Result<Value, RadioError> {
                self.status(id)
            }
            fn watch(&self, notify: Notify) {
                *self.0.lock().unwrap() = Some(notify);
            }
        }
        let api = Api::new(Arc::new(|| json!({"units": {}})), Controls::default());
        let mut events = api.state.events.subscribe();
        let w = Arc::new(Watched(Mutex::new(None)));
        api.set_radio(w.clone());
        let notify = w.0.lock().unwrap().clone().expect("the API watches");
        notify(json!({"id": "night", "state": "live"}));
        let e = events.recv().await.unwrap();
        assert_eq!(e.event, "radio");
        assert_eq!(e.data["state"], "live");
    }

    /// Two radios with whole statuses, as the engine gives them.
    #[derive(Default)]
    struct Two {
        calls: Mutex<Vec<String>>,
    }

    impl Two {
        fn one(id: &str, state: &str, listeners: Option<u64>) -> Value {
            json!({
                "id": id, "name": id, "protocol": "icecast", "host": "radio.example.net",
                "port": 8443, "mount": format!("/{id}"), "server": "x", "tls": true,
                "codec": "opus", "bitrate_kbps": 96, "state": state, "listeners": listeners,
            })
        }
    }

    impl Radio for Two {
        fn list(&self) -> Vec<Value> {
            vec![
                Self::one("night", "live", Some(7)),
                Self::one("day", "disconnected", None),
            ]
        }
        fn status(&self, id: &str) -> Result<Value, RadioError> {
            self.list()
                .into_iter()
                .find(|s| s["id"] == id)
                .ok_or_else(|| RadioError::NotFound(format!("no radio output `{id}`")))
        }
        fn start(&self, id: &str) -> Result<Value, RadioError> {
            self.calls.lock().unwrap().push(format!("start {id}"));
            self.status(id)
        }
        fn stop(&self, id: &str) -> Result<Value, RadioError> {
            self.calls.lock().unwrap().push(format!("stop {id}"));
            self.status(id)
        }
        fn push_metadata(&self, id: &str, song: &str) -> Result<Value, RadioError> {
            self.calls.lock().unwrap().push(format!("song {id} {song}"));
            if song == "refuse" {
                return Err(RadioError::Failed("the server refused".into()));
            }
            self.status(id)
        }
        fn listeners(&self, id: &str) -> Result<Value, RadioError> {
            self.calls.lock().unwrap().push(format!("listeners {id}"));
            Ok(json!({"id": id, "listeners": 7}))
        }
    }

    #[test]
    fn vendor_requests_map_to_the_first_radio_or_the_id_given() {
        let r = Two::default();
        let ask = |kind: &str, data: Value| radio_vendor_request(&r, kind, &data);

        let s = ask("radio.status", json!({})).unwrap();
        assert_eq!(
            s,
            json!({
                "outputActive": true, "state": "connected", "host": "radio.example.net",
                "port": 8443, "mount": "/night", "codec": "opus", "bitrate": 96, "tls": true,
                "protocol": "icecast", "source": "active", "id": "night",
            })
        );
        let s = ask("radio.status", json!({"id": "day"})).unwrap();
        assert_eq!(
            (&s["outputActive"], &s["state"], &s["source"], &s["mount"]),
            (
                &json!(false),
                &json!("disconnected"),
                &json!("config"),
                &json!("/day")
            )
        );

        assert_eq!(ask("radio.start", json!({})).unwrap(), json!({"ok": true}));
        assert_eq!(
            ask("radio.stop", json!({"id": "day"})).unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            ask("radio.pushMetadata", json!({"title": " Artist - Title "})).unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            ask("radio.pushMetadata", json!({})).unwrap(),
            json!({"ok": false, "error": "missing required string field 'title'"})
        );
        assert_eq!(
            ask("radio.pushMetadata", json!({"title": "refuse"})).unwrap(),
            json!({"ok": false, "error": "the server refused"})
        );
        assert_eq!(
            ask("radio.pushMetadata", json!({"title": "a\nb"})).unwrap()["ok"],
            false
        );
        assert_eq!(
            ask("radio.getListeners", json!({})).unwrap(),
            json!({"listeners": 7, "valid": true})
        );
        assert_eq!(
            ask("radio.getListeners", json!({"id": "day"})).unwrap(),
            json!({"listeners": -1, "valid": false})
        );
        let e = ask("radio.start", json!({"id": "nope"})).unwrap();
        assert_eq!(e, json!({"ok": false, "error": "no radio output `nope`"}));
        assert_eq!(ask("radio.applyConfig", json!({})).unwrap_err().0, 600);
        assert_eq!(ask("radio.rewind", json!({})).unwrap_err().0, 600);
        assert_eq!(
            *r.calls.lock().unwrap(),
            [
                "start night",
                "stop day",
                "song night Artist - Title",
                "song night refuse",
                "start nope"
            ],
            "getListeners reads the last poll, never the server"
        );
    }

    #[test]
    fn with_no_radios_configured_the_plugin_requests_say_so() {
        struct None_;
        impl Radio for None_ {
            fn list(&self) -> Vec<Value> {
                vec![]
            }
            fn status(&self, id: &str) -> Result<Value, RadioError> {
                Err(RadioError::NotFound(format!("no radio output `{id}`")))
            }
            fn start(&self, id: &str) -> Result<Value, RadioError> {
                self.status(id)
            }
            fn stop(&self, id: &str) -> Result<Value, RadioError> {
                self.status(id)
            }
            fn push_metadata(&self, id: &str, _: &str) -> Result<Value, RadioError> {
                self.status(id)
            }
            fn listeners(&self, id: &str) -> Result<Value, RadioError> {
                self.status(id)
            }
        }
        let start = radio_vendor_request(&None_, "radio.start", &json!({})).unwrap();
        assert_eq!(
            start,
            json!({"ok": false, "error": "no radio outputs in the config"})
        );
        let s = radio_vendor_request(&None_, "radio.status", &json!({})).unwrap();
        assert_eq!(
            (&s["outputActive"], &s["state"]),
            (&json!(false), &json!("disconnected"))
        );
    }

    async fn rpc(api: &Api, role: &crate::auth::Role, method: &str, params: Value) -> Value {
        api.state
            .handle(
                &json!({"id": 1, "method": method, "params": params}).to_string(),
                true,
                role,
            )
            .await
    }

    fn token(scopes: &[&str]) -> crate::auth::Role {
        crate::auth::Role::token(
            crate::tokens::Found {
                id: "deck".into(),
                hash: "h".into(),
                scopes: crate::scopes::Scopes::of(scopes.iter().copied()),
            },
            false,
        )
    }

    #[tokio::test]
    async fn the_websocket_methods_mirror_the_routes_and_their_scopes() {
        let api = Api::new(Arc::new(|| json!({"units": {}})), Controls::default());
        let fake = Arc::new(Two::default());
        api.set_radio(fake.clone());
        let reader = token(&["state:read"]);
        let control = token(&["state:read", "live:control"]);

        let v = rpc(&api, &reader, "radio.list", json!({})).await;
        assert_eq!(v["result"]["radios"][1]["id"], "day", "{v}");
        let v = rpc(&api, &reader, "radio.get", json!({"id": "night"})).await;
        assert_eq!(v["result"]["state"], "live");
        let v = rpc(&api, &reader, "radio.get", json!({"id": "nope"})).await;
        assert_eq!(v["error"]["code"], 404);
        let v = rpc(&api, &reader, "radio.listeners", json!({"id": "night"})).await;
        assert_eq!(v["result"]["listeners"], 7);

        // Starting, stopping and Now Playing need live:control, as the routes do.
        for (m, p) in [
            ("radio.start", json!({"id": "night"})),
            ("radio.stop", json!({"id": "night"})),
            ("radio.metadata", json!({"id": "night", "song": "x"})),
        ] {
            let v = rpc(&api, &reader, m, p.clone()).await;
            assert_eq!(v["error"]["code"], 403, "{m}: {v}");
            let v = rpc(&api, &control, m, p).await;
            assert!(v["result"].is_object(), "{m}: {v}");
        }
        let v = rpc(
            &api,
            &control,
            "radio.metadata",
            json!({"id": "night", "song": "refuse"}),
        )
        .await;
        assert_eq!(v["error"]["code"], 409);
        let v = rpc(
            &api,
            &control,
            "radio.metadata",
            json!({"id": "night", "song": "a\r\nb"}),
        )
        .await;
        assert_eq!(v["error"]["code"], 400);
        let v = rpc(&api, &control, "radio.start", json!({})).await;
        assert_eq!(v["error"]["code"], 400, "an id is required: {v}");
        assert_eq!(
            *fake.calls.lock().unwrap(),
            [
                "listeners night",
                "start night",
                "stop night",
                "song night x",
                "song night refuse"
            ]
        );
    }
}
