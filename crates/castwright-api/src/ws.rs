// SPDX-License-Identifier: AGPL-3.0-or-later
//! The WebSocket API at `/ws`: JSON text frames, one request → one response, plus events.
//!
//! ```text
//! → {"id": 1, "method": "program.switch", "params": {"scene": "overhead", "transition": "fade"}}
//! ← {"id": 1, "result": {"scene": "overhead"}}
//! ← {"id": 2, "error": {"code": 404, "message": "no scene `nope`"}}
//! ← {"event": "program.scene", "data": {"scene": "overhead"}}
//! ```
//!
//! Methods: `status.get`, `stats.get`, `stats.reset` (zero this session's counters; see
//! [`crate::stats`]), `catalog.get`, `program.get`, `program.switch` {scene, transition?, duration_ms?},
//! `live.get`, `live.set` {live, end_broadcast?, force?} (refused while preflight finds a fatal
//! problem, unless `force`), `live.preflight`, `stream-info.get`, `stream-info.set`
//! {twitch?: {title?, category?, tags?, language?}, youtube?: {title?, description?, privacy?,
//! tags?}}, `audio.get`, `audio.set` {source, volume?, mute?, offset_ms?}, `audio.devices`
//! (what a `pipewire-audio` source can capture: System audio, inputs, outputs),
//! `data.get` {keys?}, `data.set` {key, value}, `data.watch` {keys} (this connection then gets
//! `data.changed` for those keys; patterns like `psu.*` work, and `[]` stops it),
//! `program.shm` {width?, height?, fps?} and `program.shm.release` (the program in shared
//! memory, loopback clients only: see [`crate::shm`]),
//! `stream-events.get` {since?, kinds?, limit?} (this stream's events, oldest first, with its
//! totals and the stream and all-time gifter leaderboards), `stream-events.ack` {id, ack}
//! (tick one off the hit list) and `stream-events.test` {kind, platform?, user?, amount?,
//! message?} (a fake event for trying overlays, never counted). See [`crate::stream_events`].
//! `stream-events.alerts` {pause?, skip?} (pause or resume the alert queue, skip the alert on
//! screen; no params reads its state) and `stream-events.replay` {id} (that event's alert
//! again, never counted). See [`crate::alerts`].
//! `themes.list`, `themes.get` {id}, `themes.check` {id, text | package}, `themes.install`
//! {id, text | package, replace?} (`package`: a `.cwtheme` zip, base64), `themes.active` (the active theme's id) and `themes.use` {id} (make it active:
//! the look overlays wear, served at `/themes/active.css`).
//! `accounts.sign-in` {platform} and `accounts.cancel` {platform} (a device-code sign-in run
//! by the engine; see [`crate::accounts`]).
//! `goals.get`, `goals.set` {id?, preset, target, window?, label?, weights?, tier_points?},
//! `goals.reset` {id} and `goals.delete` {id} (progress bars over the stream events; see
//! [`crate::goals`]).
//! `credits.get` (this stream's credits, grouped by kind, names only) and `credits.roll`
//! {action?: roll | stop} (the cue that starts or stops every credits page; see
//! [`crate::credits`]).
//! `import.obs.collections` (OBS's scene collections on the engine's machine),
//! `import.obs.preview` {collection | path} (what an import would make, both modes) and
//! `import.obs.apply` {collection | path, mode: replace | merge} (one undoable edit; see
//! [`crate::import_obs`]).
//! `scene.still` {scene, width?, format?, quality?} (a small still of any scene, on program or
//! not, base64; see [`crate::scene_still`]).
//! Errors carry the HTTP status the same call would get over HTTP.
//!
//! Events: `hello` (a full snapshot, first thing after connecting, with this stream's totals
//! and last 50 events under `stream_events`), `program.scene`, `live`,
//! `preflight` (each go-live's checks), `stream-info` (after a change, what the platforms say),
//! `audio.strip` (whoever made the change, HTTP or WebSocket), `status` every second
//! (units, destination health, stats), `stats` every second and after a reset (the Stats
//! dock's numbers, [`crate::stats`]), `audio.meters` ten times a second ({source: peak dBFS}),
//! `stream.event` (each new stream event), `stream.ack` ({id, ack}), `stream.removed`
//! ({hidden: [id…], messages: [id…]}: a moderator's removal; drop those events, or their text),
//! `stream.linked` ({gift, recipients: [id…]}: gifted subs that came before their gift)
//! and `stream.totals` (the totals and leaderboards after a change, at most four a second),
//! `stream.alerts` ({paused, queued, current}: the alert queue after any change),
//! `themes.changed` ({id}, a theme installed) and `themes.active` ({id}, the active theme
//! changed or was reinstalled), `accounts` ({platform, state, message}: a sign-in's progress), `goals` (every goal and its
//! progress, after a change) and `goals.test` ({event, add: {goal id: n}}: what a test event
//! would have added), `credits` ({action: roll | stop, at_ms}: the credits cue),
//! `import.obs.applied` ({name, mode, seq, scenes, sources, renamed}:
//! an OBS import went in, beside its `scene.edited`), `overlay-token.rotated` (`{}`: the
//! overlay token changed; fetch it again).
//!
//! **With the overlay token** ([`crate::auth`]) a connection is read-only: its `hello` has only
//! `version`, `stream_events` and `goals`, it may call `stream-events.get`, `goals.get`,
//! `credits.get`, `data.get` and `data.watch` (on-air keys only), and it hears only
//! `stream.*`, `goals*` and `credits` events, on-air `data.changed` and
//! `themes.active` (fetch `/themes/active.css` again). Viewers'
//! message text is left out unless it connected with `messages=1`. Rotating the overlay token
//! closes every overlay connection.

use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;

use crate::auth::Role;
use crate::{ApiError, AppState, LiveRequest, Reply, StripChange};

const STATUS_EVERY: Duration = Duration::from_secs(1);
const METERS_EVERY: Duration = Duration::from_millis(100);

pub(crate) async fn upgrade(
    State(s): State<AppState>,
    ext: axum::http::Extensions,
    ws: WebSocketUpgrade,
) -> Response {
    let local = crate::shm::local(&ext);
    let role = Role::of(&ext);
    ws.on_upgrade(move |socket| session(socket, s, local, role))
}

#[derive(Deserialize)]
struct Call {
    #[serde(default)]
    id: serde_json::Value,
    method: String,
    #[serde(default)]
    params: serde_json::Value,
}

#[derive(Deserialize)]
struct KeysParams {
    #[serde(default)]
    keys: Vec<String>,
}

#[derive(Deserialize)]
struct StripParams {
    source: String,
    #[serde(flatten)]
    change: StripChange,
}

#[derive(Deserialize)]
pub(crate) struct IdParams {
    pub(crate) id: String,
}

fn params<T: serde::de::DeserializeOwned>(p: serde_json::Value) -> Result<T, ApiError> {
    let p = if p.is_null() {
        serde_json::json!({})
    } else {
        p
    };
    serde_json::from_value(p).map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))
}

/// What an overlay connection may call.
const OVERLAY_METHODS: &[&str] = &[
    "stream-events.get",
    "data.get",
    "data.watch",
    "goals.get",
    "credits.get",
];

impl AppState {
    /// `local`: the client is on loopback (see [`crate::shm`]).
    async fn dispatch(&self, method: &str, p: serde_json::Value, local: bool, role: Role) -> Reply {
        if role.is_overlay() && !OVERLAY_METHODS.contains(&method) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                format!("the overlay token can't call `{method}`"),
            ));
        }
        match method {
            "status.get" => Ok(self.status()),
            "stats.get" => Ok(self.stats()),
            "stats.reset" => Ok(self.stats_reset()),
            "filters.list" => Ok(crate::filter_kinds()),
            "catalog.get" => Ok(serde_json::to_value(self.get_catalog()).unwrap_or_default()),
            "program.get" => self.get_program(),
            "program.switch" => self.switch(params(p)?),
            "live.get" => self.get_live(),
            "live.set" => {
                let r = params::<LiveRequest>(p)?;
                self.set_live(r.live, r.end_broadcast, r.force).await
            }
            "live.preflight" => self.preflight().await,
            "stream-info.get" => self.get_stream_info().await,
            "stream-info.set" => self.set_stream_info(params(p)?).await,
            "accounts.sign-in" => {
                let crate::accounts::PlatformParams { platform } = params(p)?;
                self.account_sign_in(platform).await
            }
            "accounts.cancel" => {
                let crate::accounts::PlatformParams { platform } = params(p)?;
                self.account_cancel(platform).await
            }
            "edit.get" => self.get_edit(),
            "edit.config" => self.get_edit_config(),
            "edit.apply" => self.edit(crate::Edit::Apply(Box::new(params(p)?))).await,
            "edit.undo" => self.edit(crate::Edit::Undo).await,
            "edit.redo" => self.edit(crate::Edit::Redo).await,
            "profiles.get" => self.get_profiles(),
            "stream-type.get" => self.get_stream_type(),
            "stream-type.set" => self.set_stream_type(params(p)?),
            "profiles.switch" => self.switch_profile(params(p)?).await,
            "profiles.layout.get" => {
                let crate::LayoutParams { profile, .. } = params(p)?;
                self.get_layout(&profile)
            }
            "profiles.layout.set" => {
                let crate::LayoutParams { profile, layout } = params(p)?;
                self.set_layout(&profile, layout)
            }
            "data.get" => {
                let KeysParams { keys } = params(p)?;
                self.get_data_as(&keys, role)
            }
            "data.set" => self.set_data(params(p)?),
            "audio.get" => self.get_audio(),
            "audio.devices" => self.get_audio_devices(),
            "audio.set" => {
                let StripParams { source, change } = params(p)?;
                self.set_strip(&source, change)
            }
            "themes.list" => Ok(self.themes()),
            "themes.get" => {
                let IdParams { id } = params(p)?;
                self.theme_get(&id)
            }
            "themes.check" => self.theme_check(&params(p)?),
            "themes.install" => self.theme_install(&params(p)?),
            "themes.active" => self.theme_active(),
            "themes.use" => {
                let IdParams { id } = params(p)?;
                self.theme_use(&id)
            }
            "program.shm" => self.shm_lease(local, params(p)?),
            "program.shm.release" => self.shm_release(local),
            "stream-events.get" => self.stream_events(params(p)?, role),
            "stream-events.ack" => self.stream_ack(params(p)?),
            "stream-events.test" => self.stream_test(params(p)?),
            "stream-events.alerts" => self.alerts_control(params(p)?),
            "stream-events.replay" => self.alerts_replay(params(p)?),
            "goals.get" => self.goals_get(),
            "import.obs.collections" => self.import_obs_collections().await,
            "import.obs.preview" => self.import_obs_preview(params(p)?).await,
            "import.obs.apply" => self.import_obs_apply(params(p)?).await,
            "scene.still" => self.scene_still_json(params(p)?).await,
            "goals.set" => self.goals_set(params(p)?),
            "goals.reset" => self.goals_reset(&params::<crate::goals::GoalId>(p)?.id),
            "goals.delete" => self.goals_delete(&params::<crate::goals::GoalId>(p)?.id),
            "credits.get" => self.credits_get(),
            "credits.roll" => self.credits_roll(params(p)?),
            other => Err(ApiError::not_found(format!("no method `{other}`"))),
        }
    }

    /// One text frame in, one reply out.
    pub(crate) async fn handle(&self, text: &str, local: bool, role: Role) -> serde_json::Value {
        let call: Call = match serde_json::from_str(text) {
            Ok(c) => c,
            Err(e) => {
                return error_json(
                    serde_json::Value::Null,
                    ApiError::new(StatusCode::BAD_REQUEST, e.to_string()),
                );
            }
        };
        match self.dispatch(&call.method, call.params, local, role).await {
            Ok(result) => serde_json::json!({ "id": call.id, "result": result }),
            Err(e) => error_json(call.id, e),
        }
    }
}

/// A `data.watch` call's id and keys, if that's what `text` is.
fn watch_call(text: &str) -> Option<(serde_json::Value, Vec<String>)> {
    let call: Call = serde_json::from_str(text).ok()?;
    if call.method != "data.watch" {
        return None;
    }
    let KeysParams { keys } = params(call.params).ok()?;
    Some((call.id, keys))
}

fn error_json(id: serde_json::Value, e: ApiError) -> serde_json::Value {
    serde_json::json!({ "id": id, "error": { "code": e.code.as_u16(), "message": e.message } })
}

fn event(name: &str, data: serde_json::Value) -> Message {
    Message::text(serde_json::json!({ "event": name, "data": data }).to_string())
}

/// The `hello` a connection gets.
fn hello(s: &AppState, role: Role) -> Message {
    if role.is_overlay() {
        event("hello", s.overlay_snapshot(role))
    } else {
        event("hello", s.snapshot())
    }
}

/// Whether a connection with `role` hears `e`, and what it hears.
fn for_role(e: &crate::Event, role: Role) -> Option<serde_json::Value> {
    match role {
        Role::Full => Some(e.data.clone()),
        Role::Overlay { .. } if e.event == "stream.event" => {
            let ev = serde_json::from_value(e.data.clone()).ok()?;
            Some(crate::stream_events::event_json(&ev, role))
        }
        Role::Overlay { .. } if e.event == "stream.alerts" => {
            Some(crate::alerts::state_for(&e.data, role))
        }
        Role::Overlay { .. } if e.event.starts_with("stream.") => Some(e.data.clone()),
        Role::Overlay { .. }
            if e.event == "goals" || e.event == "goals.test" || e.event == "credits" =>
        {
            Some(e.data.clone())
        }
        // Only the id: the overlay fetches `/themes/active.css` again.
        Role::Overlay { .. } if e.event == "themes.active" => Some(e.data.clone()),
        Role::Overlay { .. } if e.event == "data.changed" => {
            (e.data["on_air"].as_bool() == Some(true)).then(|| e.data.clone())
        }
        Role::Overlay { .. } => None,
    }
}

async fn session(mut socket: WebSocket, s: AppState, local: bool, role: Role) {
    let mut events = s.events.subscribe();
    let mut watch: Vec<String> = Vec::new();
    let overlay = role.is_overlay();
    let mut rotated = s.overlay_token.watch();
    if socket.send(hello(&s, role)).await.is_err() {
        return;
    }
    let mut status = tokio::time::interval(STATUS_EVERY);
    let mut stats = tokio::time::interval(STATUS_EVERY);
    let mut meters = tokio::time::interval(METERS_EVERY);
    for t in [&mut status, &mut stats, &mut meters] {
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    }
    loop {
        let out = tokio::select! {
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(t))) => match watch_call(&t) {
                    // Which data keys this connection hears about is its own business.
                    Some((id, keys)) => {
                        let reply = s.get_data_as(&keys, role);
                        watch = keys;
                        Message::text(match reply {
                            Ok(result) => serde_json::json!({ "id": id, "result": result }),
                            Err(e) => error_json(id, e),
                        }.to_string())
                    }
                    None => Message::text(s.handle(&t, local, role).await.to_string()),
                },
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => continue,
            },
            ev = events.recv() => match ev {
                Ok(e) => {
                    let Some(data) = for_role(&e, role) else { continue };
                    if e.event == "data.changed" {
                        let key = data["key"].as_str().unwrap_or_default();
                        if !watch.iter().any(|p| castwright_core::data::matches(p, key)) {
                            continue;
                        }
                    }
                    event(e.event, data)
                }
                // Too slow to keep up: start it over from a fresh snapshot.
                Err(RecvError::Lagged(_)) => hello(&s, role),
                Err(RecvError::Closed) => break,
            },
            // The token this connection came in with is no longer good: hang up.
            _ = rotated.changed(), if overlay => {
                let _ = socket.send(Message::Close(None)).await;
                break;
            }
            _ = status.tick(), if !overlay => event("status", s.status()),
            _ = stats.tick(), if !overlay => event("stats", s.stats()),
            _ = meters.tick(), if !overlay && s.audio.is_some() => match s.meters() {
                Some(m) => event("audio.meters", m),
                None => continue,
            },
        };
        if socket.send(out).await.is_err() {
            break;
        }
    }
}
