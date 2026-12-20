// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stream markers over the API (#687): drop one from the booth or a deck key, or `!clip
//! [note]` in chat from a moderator or VIP. The rules (stream time, the cooldown, who may
//! mark, the file per stream) are in [`castwright_core::markers`].
//!
//! ```text
//! markers.get {stream?}                    GET /markers?stream=<id>
//! ← {"stream": <id> | null, "live": bool, "markers": [<marker>…], "streams": [<id>…]}
//!   Without `stream`: the open stream, else the last one with markers.
//! markers.add {note?, source?: "api" | "deck"}    POST /markers
//! ← {"marker": <marker>}   409 off air; 400 for a note over 140 characters; 404 when the
//!                           engine keeps no stream events
//! event marker: {"marker": <marker>} when it's dropped, and again once Twitch answered
//!
//! <marker> = {"id", "stream", "offset_ms", "at_ms", "by", "source": "api" | "deck" | "chat",
//!             "platform"?: "twitch" | "youtube", "note"?,
//!             "twitch"?: {"state": "created" | "missing_scope" | "not_live" | "not_signed_in"
//!                                  | "off" | "failed", "id"?, "position_s"?, "message"?}}
//! ```
//!
//! Each marker also asks Twitch for a stream marker (`POST /helix/streams/markers`) when the
//! engine has a Twitch sign-in. `markers.add` answers once Twitch has; a sign-in without
//! `channel:manage:broadcast` is `missing_scope` in the marker's `twitch`, never a failed
//! marker. `!clip` gets no reply in chat: the desk hears the `marker` event.
//!
//! `by` is the token's id for an extra token, else the source (`api`, `deck`), and the
//! chatter's display name for `!clip`.

use std::sync::{Arc, Mutex, OnceLock};

use axum::http::StatusCode;
use castwright_core::chat::{ChatMessage, Part};
use castwright_core::markers::{
    self, Marker, MarkerError, MarkersConfig, NewMarker, Source, Store, TwitchResult,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Role;
use crate::{ApiError, AppState, Reply};

/// Asks the platforms for their own markers. The engine implements it over Helix; tests use a
/// fake. Blocks.
pub trait MarkerPlatforms: Send + Sync {
    /// A Twitch stream marker with `note` as its description.
    fn twitch_marker(&self, note: Option<&str>) -> TwitchResult;
}

pub(crate) type SharedMarkers = Arc<Mutex<Store>>;
pub(crate) type SharedMarkerPlatforms = Arc<OnceLock<Arc<dyn MarkerPlatforms>>>;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AddParams {
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub source: Option<Source>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GetParams {
    #[serde(default)]
    pub stream: Option<u64>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn store_error(e: MarkerError) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn marker_json(m: &Marker) -> Value {
    json!({ "marker": m })
}

impl AppState {
    fn marker_store(&self) -> Result<&SharedMarkers, ApiError> {
        self.markers
            .as_ref()
            .ok_or_else(|| ApiError::not_found("markers need stream events, and they're off"))
    }

    /// The open stream: the stream events session's id, its go-live time.
    fn open_stream(&self) -> Option<u64> {
        self.stream_events
            .as_ref()?
            .lock()
            .unwrap()
            .session()
            .map(|s| s.id)
    }

    /// `[markers]` as it stands: the editable config's, else what the engine started with.
    fn markers_config(&self) -> MarkersConfig {
        match &self.editor {
            Some(e) => e.config().markers,
            None => self.markers_config.clone(),
        }
    }

    /// `markers.get` / `GET /markers`.
    pub(crate) fn markers_get(&self, p: GetParams) -> Reply {
        // The stream events first, then the markers: the recap (#688) reads markers while it
        // holds the stream events, so the other order could deadlock.
        let open = self.open_stream();
        let store = self.marker_store()?.lock().unwrap();
        let streams = store.streams();
        let stream = p.stream.or(open).or_else(|| streams.last().copied());
        let list = match stream {
            Some(s) => store.list(s).map_err(store_error)?,
            None => Vec::new(),
        };
        Ok(json!({
            "stream": stream,
            "live": open.is_some(),
            "markers": list,
            "streams": streams,
        }))
    }

    /// Saves a marker on the open stream and announces it. `None` off air.
    fn drop_marker(&self, m: NewMarker) -> Result<Option<Marker>, ApiError> {
        let store = self.marker_store()?;
        let Some(stream) = self.open_stream() else {
            return Ok(None);
        };
        let marker = store
            .lock()
            .unwrap()
            .add(stream, m, now_ms())
            .map_err(store_error)?;
        self.emit("marker", marker_json(&marker));
        Ok(Some(marker))
    }

    /// Asks Twitch for its marker, keeps the answer with ours and announces it. The marker
    /// as it is after, unchanged when the engine has no platforms to ask.
    async fn ask_twitch(&self, marker: Marker) -> Marker {
        let Some(platforms) = self.marker_platforms.get().cloned() else {
            return marker;
        };
        let note = marker.note.clone();
        let answer = tokio::task::spawn_blocking(move || platforms.twitch_marker(note.as_deref()))
            .await
            .unwrap_or_else(|e| {
                TwitchResult::not(
                    markers::TwitchState::Failed,
                    format!("the Twitch call crashed: {e}"),
                )
            });
        let Some(store) = &self.markers else {
            return marker;
        };
        let updated = store
            .lock()
            .unwrap()
            .set_twitch(marker.stream, marker.id, answer);
        match updated {
            Ok(Some(m)) => {
                self.emit("marker", marker_json(&m));
                m
            }
            Ok(None) => marker,
            Err(e) => {
                tracing::warn!("markers: couldn't keep Twitch's answer: {e}");
                marker
            }
        }
    }

    /// `markers.add` / `POST /markers`: drops one now, then waits for Twitch's.
    pub(crate) async fn markers_add(&self, p: AddParams, role: &Role) -> Reply {
        let source = p.source.unwrap_or(Source::Api);
        if source == Source::Chat {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "`chat` markers come from `!clip` in chat: use `api` or `deck`",
            ));
        }
        let note = markers::note(p.note.as_deref())
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e))?;
        let by = role.owner().map_or_else(
            || match source {
                Source::Deck => "deck".to_string(),
                _ => "api".to_string(),
            },
            str::to_string,
        );
        let Some(marker) = self.drop_marker(NewMarker {
            by,
            source,
            platform: None,
            note,
        })?
        else {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "not live: markers belong to a stream",
            ));
        };
        let s = self.clone();
        let marker = tokio::spawn(async move { s.ask_twitch(marker).await })
            .await
            .map_err(|e| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("the marker's Twitch call crashed: {e}"),
                )
            })?;
        Ok(marker_json(&marker))
    }

    /// A chat message: `!clip [note]` from the broadcaster, a moderator or a VIP drops a
    /// marker, at most once per cooldown. Returns the marker when it did; Twitch is asked
    /// in the background.
    pub(crate) fn marker_chat(&self, m: &ChatMessage) -> Option<Marker> {
        let store = self.markers.as_ref()?;
        let text: String = m
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let note = markers::chat_command(&text)?;
        if !markers::may_mark(&m.user.roles) {
            return None;
        }
        let config = self.markers_config();
        if !config.chat_enabled() {
            return None;
        }
        self.open_stream()?;
        if !store
            .lock()
            .unwrap()
            .take_chat_turn(now_ms(), config.cooldown_ms())
        {
            return None;
        }
        let marker = match self.drop_marker(NewMarker {
            by: m.user.display.clone(),
            source: Source::Chat,
            platform: Some(m.platform),
            note,
        }) {
            Ok(m) => m?,
            Err(e) => {
                tracing::warn!("markers: `!clip` not kept: {}", e.message);
                return None;
            }
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let s = self.clone();
            let m = marker.clone();
            rt.spawn(async move {
                s.ask_twitch(m).await;
            });
        }
        Some(marker)
    }
}

/// The HTTP routes, merged into the native router.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{Query, State};
    use axum::routing::get;
    axum::Router::new().route(
        "/markers",
        get(
            |State(s): State<AppState>, Query(p): Query<GetParams>| async move {
                s.markers_get(p).map(Json)
            },
        )
        .post(
            |State(s): State<AppState>,
             ext: axum::http::Extensions,
             body: Option<Json<AddParams>>| async move {
                let p = body.map(|Json(p)| p).unwrap_or_default();
                s.markers_add(p, &Role::of(&ext)).await.map(Json)
            },
        ),
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::http::Request;
    use castwright_core::markers::{MarkersConfig, TwitchState};
    use castwright_core::plugins::{Providers, Registry};
    use castwright_core::stream_events;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;
    use crate::scopes::Scopes;
    use crate::{Api, Controls};

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!(
                "cw-api-markers-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&d);
            Self(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Twitch as the test wants it, and the notes it was asked for.
    #[derive(Default)]
    struct FakeTwitch {
        missing_scope: bool,
        asked: Mutex<Vec<Option<String>>>,
    }

    impl MarkerPlatforms for FakeTwitch {
        fn twitch_marker(&self, note: Option<&str>) -> TwitchResult {
            self.asked.lock().unwrap().push(note.map(str::to_string));
            if self.missing_scope {
                TwitchResult::not(TwitchState::MissingScope, "sign in to Twitch again")
            } else {
                TwitchResult::created("tw-marker", Some(244))
            }
        }
    }

    struct World {
        api: Api,
        events: Arc<Mutex<stream_events::Store>>,
        _dir: Dir,
    }

    fn world(name: &str, config: MarkersConfig, twitch: Option<Arc<FakeTwitch>>) -> World {
        let dir = Dir::new(name);
        let events = Arc::new(Mutex::new(
            stream_events::Store::open(dir.0.join("events")).unwrap(),
        ));
        let markers = Arc::new(Mutex::new(Store::open(dir.0.join("markers")).unwrap()));
        let api = Api::new(
            Arc::new(|| json!({})),
            Controls {
                stream_events: Some(events.clone()),
                markers: Some(markers),
                markers_config: config,
                plugins: Some(Arc::new(Mutex::new(Registry::new(
                    None,
                    Default::default(),
                    Providers::default(),
                )))),
                ..Default::default()
            },
        );
        if let Some(t) = twitch {
            api.set_marker_platforms(t);
        }
        World {
            api,
            events,
            _dir: dir,
        }
    }

    fn go_live(w: &World, at_ms: u64) {
        w.events.lock().unwrap().open_session(at_ms).unwrap();
    }

    async fn rpc(api: &Api, role: &Role, method: &str, params: Value) -> Value {
        api.state
            .handle(
                &json!({"id": 1, "method": method, "params": params}).to_string(),
                true,
                role,
            )
            .await
    }

    fn chat(user: &str, roles: &[&str], platform: &str, text: &str) -> ChatMessage {
        serde_json::from_value(json!({
            "id": format!("m-{user}-{text}"), "at": "2026-12-20T20:00:00Z", "platform": platform,
            "channel": "c",
            "user": {"id": user, "display": user, "roles": roles},
            "parts": [{"type": "text", "text": text}], "kind": "chat"
        }))
        .unwrap()
    }

    fn token(id: &str, scopes: &[&str]) -> Role {
        Role::token(
            crate::tokens::Found {
                id: id.into(),
                hash: "h".into(),
                scopes: Scopes::of(scopes.iter().copied()),
            },
            false,
        )
    }

    #[tokio::test]
    async fn a_deck_marker_keeps_stream_time_and_twitch_s_answer() {
        let twitch = Arc::new(FakeTwitch::default());
        let w = world("deck", MarkersConfig::default(), Some(twitch.clone()));
        let live_at = now_ms() - 65_000;
        go_live(&w, live_at);
        let mut events = w.api.state.events.subscribe();

        let r = rpc(
            &w.api,
            &Role::admin(),
            "markers.add",
            json!({"source": "deck", "note": " smoke "}),
        )
        .await;
        let m = &r["result"]["marker"];
        assert_eq!(m["id"], 1, "{r}");
        assert_eq!(m["stream"], live_at);
        assert_eq!(m["source"], "deck");
        assert_eq!(m["by"], "deck");
        assert_eq!(m["note"], "smoke");
        let offset = m["offset_ms"].as_u64().unwrap();
        assert!((65_000..75_000).contains(&offset), "{offset}");
        assert_eq!(m["at_ms"].as_u64().unwrap() - live_at, offset);
        assert_eq!(m["twitch"]["state"], "created");
        assert_eq!(m["twitch"]["id"], "tw-marker");
        assert_eq!(*twitch.asked.lock().unwrap(), vec![Some("smoke".into())]);

        // Announced when dropped, and again with Twitch's answer.
        let first = events.try_recv().unwrap();
        assert_eq!(first.event, "marker");
        assert!(first.data["marker"].get("twitch").is_none());
        let second = events.try_recv().unwrap();
        assert_eq!(second.data["marker"]["twitch"]["state"], "created");

        // A token's id is who made it.
        let r = rpc(
            &w.api,
            &token("booth", &["markers:write"]),
            "markers.add",
            json!({}),
        )
        .await;
        assert_eq!(r["result"]["marker"]["by"], "booth", "{r}");
        assert_eq!(r["result"]["marker"]["source"], "api");
        assert_eq!(r["result"]["marker"]["id"], 2);

        let got = rpc(&w.api, &Role::admin(), "markers.get", json!({})).await;
        assert_eq!(got["result"]["live"], true);
        assert_eq!(got["result"]["stream"], live_at);
        assert_eq!(got["result"]["markers"].as_array().unwrap().len(), 2);
        assert_eq!(
            got["result"]["markers"][0]["twitch"]["state"], "created",
            "kept with the marker"
        );
    }

    #[tokio::test]
    async fn a_missing_twitch_scope_is_said_not_failed() {
        let twitch = Arc::new(FakeTwitch {
            missing_scope: true,
            ..Default::default()
        });
        let w = world("scope", MarkersConfig::default(), Some(twitch));
        go_live(&w, now_ms());
        let r = rpc(&w.api, &Role::admin(), "markers.add", json!({})).await;
        let m = &r["result"]["marker"];
        assert_eq!(m["id"], 1, "the marker stands: {r}");
        assert_eq!(m["twitch"]["state"], "missing_scope");
        assert!(m["twitch"]["message"].as_str().unwrap().contains("sign in"));
    }

    #[tokio::test]
    async fn off_air_long_notes_and_chat_sources_are_refused() {
        let w = world("refused", MarkersConfig::default(), None);
        let admin = Role::admin();
        let r = rpc(&w.api, &admin, "markers.add", json!({})).await;
        assert_eq!(r["error"]["code"], 409, "{r}");
        go_live(&w, now_ms());
        let r = rpc(
            &w.api,
            &admin,
            "markers.add",
            json!({"note": "x".repeat(141)}),
        )
        .await;
        assert_eq!(r["error"]["code"], 400, "{r}");
        let r = rpc(&w.api, &admin, "markers.add", json!({"source": "chat"})).await;
        assert_eq!(r["error"]["code"], 400, "{r}");
        // Without platforms to ask, a marker is just ours.
        let r = rpc(&w.api, &admin, "markers.add", json!({})).await;
        assert!(r["result"]["marker"].get("twitch").is_none(), "{r}");
    }

    #[tokio::test]
    async fn clip_from_mods_and_vips_on_both_platforms_not_viewers() {
        let twitch = Arc::new(FakeTwitch::default());
        let off = MarkersConfig {
            cooldown_s: Some(0),
            ..Default::default()
        };
        let w = world("perms", off, Some(twitch.clone()));
        let s = &w.api.state;
        // Off air, even a mod's `!clip` is nothing.
        assert!(
            s.marker_chat(&chat("Mod", &["moderator"], "twitch", "!clip"))
                .is_none()
        );
        go_live(&w, now_ms());

        assert!(
            s.marker_chat(&chat("Viewer", &[], "twitch", "!clip"))
                .is_none()
        );
        assert!(
            s.marker_chat(&chat("Sub", &["subscriber"], "twitch", "!clip"))
                .is_none()
        );
        assert!(
            s.marker_chat(&chat("Member", &["member"], "youtube", "!clip"))
                .is_none()
        );
        let m = s
            .marker_chat(&chat("Mod", &["moderator"], "twitch", "!clip cap blew"))
            .unwrap();
        assert_eq!(
            (m.by.as_str(), m.source, m.note.as_deref()),
            ("Mod", Source::Chat, Some("cap blew"))
        );
        assert_eq!(m.platform, Some(castwright_core::chat::Platform::Twitch));
        let v = s
            .marker_chat(&chat("Vip", &["vip"], "twitch", "!CLIP"))
            .unwrap();
        assert_eq!(v.note, None);
        let yt = s
            .marker_chat(&chat("YtMod", &["moderator"], "youtube", "!clip"))
            .unwrap();
        assert_eq!(yt.platform, Some(castwright_core::chat::Platform::Youtube));
        assert!(
            s.marker_chat(&chat("Mod", &["moderator"], "twitch", "!clipboard"))
                .is_none()
        );
        assert_eq!(
            rpc(&w.api, &Role::admin(), "markers.get", json!({})).await["result"]["markers"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    #[tokio::test]
    async fn clip_waits_out_the_cooldown_and_can_be_turned_off() {
        let w = world(
            "cooldown",
            MarkersConfig {
                cooldown_s: Some(60),
                ..Default::default()
            },
            None,
        );
        let s = &w.api.state;
        go_live(&w, now_ms());
        assert!(
            s.marker_chat(&chat("A", &["moderator"], "twitch", "!clip"))
                .is_some()
        );
        assert!(
            s.marker_chat(&chat("B", &["moderator"], "youtube", "!clip same moment"))
                .is_none(),
            "a second mod inside the cooldown"
        );
        // Deck and booth presses don't wait on chat's cooldown.
        let r = rpc(&w.api, &Role::admin(), "markers.add", json!({})).await;
        assert_eq!(r["result"]["marker"]["id"], 2, "{r}");

        let w = world(
            "chat-off",
            MarkersConfig {
                chat: Some(false),
                ..Default::default()
            },
            None,
        );
        go_live(&w, now_ms());
        assert!(
            w.api
                .state
                .marker_chat(&chat("A", &["moderator"], "twitch", "!clip"))
                .is_none()
        );
    }

    #[tokio::test]
    async fn clip_through_chat_publish_reaches_twitch_in_the_background() {
        let twitch = Arc::new(FakeTwitch::default());
        let w = world("publish", MarkersConfig::default(), Some(twitch.clone()));
        go_live(&w, now_ms());
        let dx = token("duplexchat", &["chat:publish"]);
        let mut events = w.api.state.events.subscribe();
        let r = rpc(
            &w.api,
            &dx,
            "chat.publish",
            json!({"event": "chat.message", "data": {
                "id": "x1", "at": "2026-12-20T20:00:00Z", "platform": "twitch", "channel": "c",
                "user": {"id": "7", "display": "ModPerson", "roles": ["moderator"]},
                "parts": [{"type": "text", "text": "!clip the save"}], "kind": "chat"}}),
        )
        .await;
        assert_eq!(r["result"]["accepted"], true, "{r}");
        let mut seen = Vec::new();
        for _ in 0..100 {
            while let Ok(e) = events.try_recv() {
                if e.event == "marker" {
                    seen.push(e.data);
                }
            }
            if seen.len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(seen.len(), 2, "dropped, then Twitch's answer: {seen:?}");
        assert_eq!(seen[0]["marker"]["by"], "ModPerson");
        assert_eq!(seen[1]["marker"]["twitch"]["state"], "created");
        assert_eq!(
            *twitch.asked.lock().unwrap(),
            vec![Some("the save".to_string())]
        );
    }

    #[tokio::test]
    async fn markers_list_per_stream_over_http() {
        let w = world("http", MarkersConfig::default(), None);
        let first = now_ms() - 10_000_000;
        go_live(&w, first);
        rpc(&w.api, &Role::admin(), "markers.add", json!({"note": "a"})).await;
        w.events.lock().unwrap().close_session(first + 1).unwrap();
        go_live(&w, now_ms());
        let second = w.api.state.open_stream().unwrap();
        let app = w.api.router();
        let post = Request::post("/markers")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"source":"deck"}"#))
            .unwrap();
        let r = app.clone().oneshot(post).await.unwrap();
        assert_eq!(r.status(), 200);
        let get = |uri: String| {
            let app = app.clone();
            async move {
                let r = app
                    .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(r.status(), 200);
                let b = axum::body::to_bytes(r.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<Value>(&b).unwrap()
            }
        };
        let now = get("/markers".into()).await;
        assert_eq!(now["stream"], second);
        assert_eq!(now["markers"][0]["source"], "deck");
        assert_eq!(now["streams"], json!([first, second]));
        let old = get(format!("/markers?stream={first}")).await;
        assert_eq!(old["markers"][0]["note"], "a");
        assert_eq!(old["live"], true);
    }
}
