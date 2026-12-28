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
//! <status> = {"id", "name", "protocol", "server", "tls", "codec", "bitrate_kbps",
//!             "with_go_live", "state": "disconnected"|"connecting"|"live"|"reconnecting"|"error",
//!             "error", "retries", "listeners", "bytes_sent", "uptime_s", "now_playing",
//!             "started_by": "api"|"live"|null}
//! ```
//!
//! An unknown id is a 404; a server that refuses a metadata update or can't be read is a 409.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::Value;

use crate::{ApiError, AppState, Reply};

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
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MetadataParams {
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
    if song.chars().count() > MAX_SONG {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("`song` is at most {MAX_SONG} characters"),
        ));
    }
    if song.contains(['\r', '\n']) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "`song` is one line"));
    }
    Ok(song)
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
}
