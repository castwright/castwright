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
//! problem, unless `force`), `live.preflight`, `record.pause` and `record.resume` (pause the
//! running recording and resume it, #71; `live.get` says `recording_paused`, and while recording `recording_ms` and `recording_paused_ms`), `stream-info.get`
//! {ask_youtube?}, `stream-info.set` {twitch?: {title?, category?, tags?, language?}, youtube?:
//! {title?, description?, privacy?, tags?}, ask_youtube?} (off air, YouTube is asked only with
//! `ask_youtube`, which needs the API token, #940), `audio.get` (strips and mix buses), `audio.set` {source, volume?, mute?, offset_ms?, sends?: {bus: "pre"|"post"|null},
//! ducking?: {triggers, enabled?, amount_db?, threshold_db?, attack_ms?, hold_ms?, release_ms?}|null,
//! filters?: [{type, …}], filters_off?: [{type, …}]}, `audio.filters` (audio filter kinds and
//! their settings),
//! `audio.duck` {source, enabled?} (flips it when `enabled` is left out),
//! `audio.monitor.set` {device?, volume?, mute?} and `audio.monitor.mode` {source, mode:
//! "off"|"monitor-only"|"monitor-and-output"} (the headphones, #480), `audio.devices`
//! (what a `pipewire-audio` source can capture: System audio, inputs, outputs),
//! `audio.program.set` {gain_db?, loudness?, target_lufs?, max_boost_db?, gate_lufs?, speed_s?,
//! limiter?: bool|null, ceiling_dbtp?} (Program's master section, #609; `audio.get` has it
//! under `program` with its loudness), `audio.guest.set` {volume?, mute?} (the guest send,
//! #484; `audio.get` has it under `guest`, and a strip joins or leaves it by `sends.guest`),
//! `audio.bus.set` {bus, volume?, mute?} (a `[[bus]]`'s master level and mute, booth#143),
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
//! `polls.get`, `polls.start` {question, options, duration_s} and `polls.end` {id?} (one
//! poll on Twitch and YouTube at once; see [`crate::polls`]).
//! `markers.get` {stream?} and `markers.add` {note?, source?} (stream markers for clips and
//! VOD chapters; see [`crate::markers`]).
//! `ads.get` and `ads.snooze` (Twitch ad breaks: the break running, the next one, snoozing
//! it; see [`crate::ads`]).
//! `clips.list` {stream?}, `clips.cut` {stream?, marker?} and `clips.decide` {stream, marker,
//! action, in_ms?, out_ms?} (clips around the markers, cut after the stream; see
//! [`crate::clips`]).
//! `uploads.list`, `uploads.retry` {id}, `uploads.cancel` {id} and `uploads.queue` {stream?,
//! destination?} (the recording uploaded to YouTube, SoundCloud and Mixcloud after a stream;
//! see [`crate::uploads`]).
//! `credits.get` (this stream's credits, grouped by kind, names only) and `credits.roll`
//! {action?: roll | stop} (the cue that starts or stops every credits page; see
//! [`crate::credits`]); `credits.rested` {at_ms} (a credits page: the roll cued at `at_ms`
//! came to rest).
//! `end-stream.get`, `end-stream.start`, `end-stream.skip`, `end-stream.cancel`,
//! `end-stream.raid` {target} and `end-stream.raid-skip` (the End stream sequence: outro,
//! credits, raid, stop; see [`crate::end_stream`]).
//! `recaps.list`, `recaps.get` {session}, `recaps.edit` {session, youtube?, twitch?, discord?,
//! clear?} and `recaps.post` {session, video_id?} (post-stream recaps and VOD chapters; only
//! `recaps.post` writes to YouTube; see [`crate::recap`]).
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
//! `audio.strip` (whoever made the change, HTTP or WebSocket, or the engine when a strip's
//! `battery`, `input`, `lost` or `muted_talking` changes), `audio.alert` ({source, name,
//! alert: battery-low | input-lost | input-back | muted-talking | muted-talking-over, level,
//! message, battery?, reason?}: a mic to deal with, #611; talking into a muted mic, #874),
//! `audio.program` (after
//! `audio.program.set`), `status` every second
//! (units, destination health, stats), `stats` every second and after a reset (the Stats
//! dock's numbers, [`crate::stats`]), `audio.meters` ten times a second ({source: peak dBFS,
//! "@mix": {program?, buses, monitor?, guest?, ducked_db, gate_open}}: see `docs/audio.md`),
//! `audio.bus` (a `[[bus]]` after `audio.bus.set`), `audio.monitor` and `audio.guest` (after
//! theirs),
//! `stream.event` (each new stream event), `stream.ack` ({id, ack}), `stream.removed`
//! ({hidden: [id…], messages: [id…]}: a moderator's removal; drop those events, or their text),
//! `stream.linked` ({gift, recipients: [id…]}: gifted subs that came before their gift)
//! and `stream.totals` (the totals and leaderboards after a change, at most four a second),
//! `stream.alerts` ({paused, queued, current}: the alert queue after any change),
//! `themes.changed` ({id}, a theme installed) and `themes.active` ({id}, the active theme
//! changed or was reinstalled), `accounts` ({platform, state, message}: a sign-in's progress), `goals` (every goal and its
//! progress, after a change) and `goals.test` ({event, add: {goal id: n}}: what a test event
//! would have added), `poll` ({poll}: the poll after any change, [`crate::polls`]),
//! `credits` ({action: roll | stop, at_ms}: the credits cue), `end_stream` (the End stream
//! sequence after every change, [`crate::end_stream`]), `recap` (a recap's listing,
//! when it's saved, edited or posted), `marker` ({marker}: dropped, and again once Twitch
//! answered), `ads` (the ad state after any change, [`crate::ads`]),
//! `import.obs.applied` ({name, mode, seq, scenes, sources, renamed}:
//! an OBS import went in, beside its `scene.edited`), `overlay-token.rotated` (`{}`: the
//! overlay token changed; fetch it again).
//!
//! `tokens.list` and `tokens.revoke` {id} (extra tokens; making one is HTTP only, see
//! [`crate::tokens`]). Event `tokens` (the list, after a change).
//!
//! `plugins.list` and `plugins.rescan` (the plugins found, their states and what a running
//! one offers; a rescan reads the plugins folder again first), `plugins.enable` {id,
//! scopes?}, `plugins.disable` {id}, `plugins.grant` {id, scopes}, `plugins.restart` {id}
//! and `plugins.log` {id, lines?}; see [`crate::plugins`]. Event `plugin.state` ({id,
//! state, reason?, since}: a plugin's state changed).
//!
//! `stream-events.actions` (the `[[alerts.actions]]` event rules, whether each can fire, and
//! the running plugins' actions) and `stream-events.actions.test` {kind, …, rule?} (a fake
//! event through the rules alone, waiting for each plugin's answer); see
//! [`crate::event_actions`].
//!
//! `plugins.invoke` {plugin, action, params?} and `plugins.actions` (`actions:invoke`):
//! call a running plugin's action and wait up to 5 s for its answer; the plugin's socket
//! hears `plugin.action` {call_id, action, params, timeout_ms} and answers with
//! `plugin.action.result` {call_id, result | error}. See [`crate::actions`]. A caller's
//! socket waits for the answer before it reads its next call.
//!
//! `plugin.hello` {id, version, api, base_url?, provides?}: a plugin's first call
//! ([`crate::plugin_links`]). A plugin token gets no `hello` snapshot, and a 403 for anything
//! else until one of its connections has said hello. A refused hello closes the socket. The
//! hello'd connection hears `plugin.shutdown` {reason, grace_ms} before the engine stops it.
//!
//! `chat.publish` {event, data} (a provider plugin publishes a `chat.*` event) and
//! `chat.get` {limit?} (the last messages, oldest first). Events `chat.message`,
//! `chat.delete`, `chat.delete-user`, `chat.clear`. See [`crate::chat`].
//!
//! `stream-events.publish` (an event from a plugin) and `stream-events.remove` (its
//! moderator's removal); see [`crate::stream_events`]. `providers.get` and `providers.set`
//! {slot: value…} (who provides chat, events and counts per platform; see
//! [`crate::providers`]). Events `providers` (every slot, after a change) and, to a plugin's
//! own connections, `plugin.providers` ({providing}: its slots changed).
//!
//! **Scopes** ([`crate::scopes`], #233): each method needs its scope, and a connection hears
//! only the events its token's scopes cover; the API token (`admin`) has them all. With
//! anything less, `hello` has `version`, plus `stream_events`, `goals`, `polls` and
//! `predictions` (the reply `predictions.get` would give; `null` when predictions aren't set
//! up) with `events:read`, plus the state (`catalog`, `profiles`, `stream_type`, `program`, `live`,
//! `audio`, `status`) with `state:read`; `status`, `stats` and `audio.meters` come only with
//! `state:read`, as do `stream-type`, `record`, `profile.*` and `themes.changed`;
//! `scene.edited` needs `scenes:edit`; `data.changed` only for keys it may read (on air, or its own).
//!
//! **The overlay token** ([`crate::auth`]) is `events:read` + `data:read`: it may call
//! `stream-events.get`, `goals.get`, `polls.get`, `predictions.get`, `credits.get`,
//! `recaps.list`, `recaps.get`, `data.get`, `data.watch` (on-air keys only), `bench.job` and
//! `dj.get`, and it hears only `stream.*`, `goals*`, `poll`, `prediction`, `credits` and
//! `recap` events, on-air `data.changed`, `bench.job`, `dj.track`
//! and `themes.active` (fetch `/themes/active.css` again). Viewers' message text is left out
//! for any token but the API token unless it connected with `messages=1`. Rotating the
//! overlay token closes every overlay connection; revoking or replacing an extra token closes
//! its connections.

use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;

use crate::auth::{Role, Who};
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
pub(crate) struct IdParams {
    pub(crate) id: String,
}

/// `{"source": …, <the change's fields>}`: the source, and the rest as a change that refuses
/// fields it doesn't know. `#[serde(flatten)]` can't refuse them, so a nested or misspelled
/// change used to be dropped without a word (#635).
fn source_and<T: serde::de::DeserializeOwned>(
    p: serde_json::Value,
) -> Result<(String, T), ApiError> {
    named_and("source", p)
}

/// As [`source_and`], for whatever names the thing changed: `bus` for `audio.bus.set`.
fn named_and<T: serde::de::DeserializeOwned>(
    key: &str,
    p: serde_json::Value,
) -> Result<(String, T), ApiError> {
    let bad = |e: String| ApiError::new(StatusCode::BAD_REQUEST, e);
    let mut map = match p {
        serde_json::Value::Object(m) => m,
        serde_json::Value::Null => Default::default(),
        _ => return Err(bad("params must be an object".into())),
    };
    let name = match map.remove(key) {
        Some(serde_json::Value::String(s)) => s,
        Some(_) => return Err(bad(format!("{key} must be a string"))),
        None => return Err(bad(format!("missing field `{key}`"))),
    };
    let change =
        serde_json::from_value(serde_json::Value::Object(map)).map_err(|e| bad(e.to_string()))?;
    Ok((name, change))
}

pub(crate) fn params<T: serde::de::DeserializeOwned>(p: serde_json::Value) -> Result<T, ApiError> {
    let p = if p.is_null() {
        serde_json::json!({})
    } else {
        p
    };
    serde_json::from_value(p).map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))
}

impl AppState {
    /// `local`: the client is on loopback (see [`crate::shm`]).
    async fn dispatch(
        &self,
        method: &str,
        p: serde_json::Value,
        local: bool,
        role: &Role,
    ) -> Reply {
        if !role.is_admin() {
            let need = crate::scopes::method(method);
            if !need.is_some_and(|n| role.allow(n)) {
                return Err(role.refusal(&format!("`{method}`"), need));
            }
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
            "live.youtube-retry" => self.retry_youtube().await,
            "record.pause" => self.pause_recording(true).await,
            "record.resume" => self.pause_recording(false).await,
            "stream-info.get" => {
                let ask = params::<crate::StreamInfoAsk>(p)?.ask_youtube;
                self.get_stream_info(ask, role).await
            }
            "stream-info.set" => self.set_stream_info(params(p)?, role).await,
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
            "edit.apply" => self.edit_scenes(params(p)?).await,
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
            "data.set" => self.set_data_as(params(p)?, role),
            "audio.get" => self.get_audio(),
            "audio.devices" => self.get_audio_devices(),
            "audio.filters" => Ok(crate::audio_filter_kinds()),
            "audio.set" => {
                let (source, change): (_, StripChange) = source_and(p)?;
                self.set_strip(&source, change)
            }
            "audio.monitor.set" => self.set_monitor(params(p)?),
            "audio.program.set" => self.set_program_audio(params(p)?),
            "audio.guest.set" => self.set_guest(params(p)?),
            "audio.bus.set" => {
                let (bus, change): (_, crate::BusChange) = named_and("bus", p)?;
                self.set_bus(&bus, change)
            }
            "audio.monitor.mode" => {
                let (source, change): (_, crate::MonitorModeChange) = source_and(p)?;
                self.set_monitor_mode(&source, change)
            }
            "audio.duck" => {
                let (source, change): (_, crate::DuckChange) = source_and(p)?;
                self.duck_strip(&source, change)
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
            "stream-events.actions" => self.event_actions_list(),
            "stream-events.actions.set" => self.event_actions_set(params(p)?).await,
            "stream-events.actions.test" => self.event_actions_test(params(p)?).await,
            "goals.get" => self.goals_get(),
            "polls.get" => self.polls_get(),
            "bench.job" => self.bench_job(),
            "dj.get" => self.dj_get(),
            "predictions.get" => self.predictions_get(),
            "predictions.open" => self.predictions_open(params(p)?),
            "predictions.close" => self.predictions_close(),
            "predictions.resolve" => self.predictions_resolve(params(p)?, role),
            "predictions.cancel" => self.predictions_cancel(role),
            "points.get" => self.points_get(params(p)?),
            "points.balances" => self.points_balances(params(p)?),
            "points.leaderboard" => self.points_leaderboard(params(p)?),
            "points.spend" => self.points_spend(params(p)?, role),
            "points.award" => self.points_award(params(p)?, role),
            "points.ledger" => self.points_ledger(params(p)?),
            "points.rollback" => self.points_rollback(params(p)?, role),
            "points.export" => self.points_export(),
            "points.import" => self.points_import(params(p)?, role),
            "points.links" => self.points_links(),
            "points.link" => self.points_link(params(p)?, role),
            "points.unlink" => self.points_unlink(params(p)?, role),
            "polls.start" => self.polls_start(params(p)?).await,
            "polls.end" => self.polls_end(params(p)?).await,
            "markers.get" => self.markers_get(params(p)?),
            "markers.add" => self.markers_add(params(p)?, role).await,
            "ads.get" => self.ads_get(),
            "ads.snooze" => self.ads_snooze().await,
            "clips.list" => self.clips_list(params(p)?),
            "clips.cut" => self.clips_cut(params(p)?),
            "clips.decide" => self.clips_decide(params(p)?),
            "uploads.list" => self.uploads_list(),
            "uploads.retry" => self.uploads_retry(params(p)?),
            "uploads.cancel" => self.uploads_cancel(params(p)?),
            "uploads.queue" => self.uploads_queue(params(p)?),
            "import.obs.collections" => self.import_obs_collections().await,
            "import.obs.preview" => self.import_obs_preview(params(p)?).await,
            "import.obs.apply" => self.import_obs_apply(params(p)?).await,
            "scene.still" => self.scene_still_json(params(p)?).await,
            "goals.set" => self.goals_set(params(p)?),
            "goals.reset" => self.goals_reset(&params::<crate::goals::GoalId>(p)?.id),
            "goals.delete" => self.goals_delete(&params::<crate::goals::GoalId>(p)?.id),
            "credits.get" => self.credits_get(),
            "credits.roll" => self.credits_roll(params(p)?),
            "credits.rested" => self.credits_rested(params(p)?),
            "end-stream.get" => self.end_stream_get(),
            "end-stream.start" => self.end_stream_start(),
            "end-stream.skip" => self.end_stream_skip(),
            "end-stream.cancel" => self.end_stream_cancel(),
            "end-stream.raid" => self.end_stream_raid(params(p)?),
            "end-stream.raid-skip" => self.end_stream_raid_skip(),
            "recaps.list" => self.recaps_list(),
            "recaps.get" => self.recaps_get(params(p)?),
            "recaps.edit" => self.recaps_edit(params(p)?),
            "recaps.post" => self.recaps_post(params(p)?).await,
            "treats.menu.get" => self.treats_menu_get(),
            "treats.menu.set" => self.treats_menu_set(params(p)?),
            "treats.queue.get" => self.treats_queue_get(),
            "treats.queue.add" => self.treats_queue_add(params(p)?),
            "treats.queue.mark" => self.treats_queue_mark(params(p)?),
            "treats.queue.swap" => self.treats_queue_swap(params(p)?),
            "treats.queue.remove" => self.treats_queue_remove(params(p)?),
            "treats.queue.threshold" => self.treats_queue_threshold(params(p)?),
            "treats.queue.food-run" => self.treats_queue_food_run(params(p)?),
            "tokens.list" => self.tokens_list(),
            "tokens.revoke" => {
                let IdParams { id } = params(p)?;
                self.tokens_revoke(&id)
            }
            "plugins.list" => self.plugins_list(),
            "plugins.rescan" => self.plugins_rescan().await,
            "plugins.enable" => self.plugins_enable(params(p)?).await,
            "plugins.disable" => {
                let IdParams { id } = params(p)?;
                self.plugins_disable(&id).await
            }
            "plugins.restart" => {
                let IdParams { id } = params(p)?;
                self.plugins_restart(&id).await
            }
            "plugins.grant" => self.plugins_grant(params(p)?).await,
            "plugins.log" => self.plugins_log(params(p)?).await,
            "plugins.invoke" => self.plugins_invoke(params(p)?).await,
            "plugins.actions" => self.plugins_actions(),
            "plugin.action.result" => self.plugin_action_result(p, role),
            "chat.publish" => self.chat_publish(p, role),
            "chat.get" => self.chat_get(params(p)?),
            "stream-events.publish" => self.stream_publish(p, role),
            "stream-events.remove" => self.stream_remove(p, role),
            "providers.get" => self.providers_get(),
            "providers.set" => self.providers_set(params(p)?),
            "radio.list" => self.radio_ws(method, p).await,
            "radio.get" => self.radio_ws(method, p).await,
            "radio.start" => self.radio_ws(method, p).await,
            "radio.stop" => self.radio_ws(method, p).await,
            "radio.metadata" => self.radio_ws(method, p).await,
            "radio.listeners" => self.radio_ws(method, p).await,
            other => Err(ApiError::not_found(format!("no method `{other}`"))),
        }
    }

    /// One text frame in, one reply out.
    pub(crate) async fn handle(&self, text: &str, local: bool, role: &Role) -> serde_json::Value {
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
    let mut error = serde_json::json!({ "code": e.code.as_u16(), "message": e.message });
    if let Some(data) = e.data {
        error["data"] = data;
    }
    serde_json::json!({ "id": id, "error": error })
}

/// A `plugin.hello` call's id and params, if that's what `text` is.
fn plugin_hello_call(text: &str) -> Option<(serde_json::Value, serde_json::Value)> {
    let call: Call = serde_json::from_str(text).ok()?;
    (call.method == "plugin.hello").then_some((call.id, call.params))
}

/// Whether `text` is a call that waits on someone else (a plugin's action), and so runs
/// beside the socket instead of holding it: the connection keeps hearing events and
/// answering pings, and its other calls answer meanwhile.
fn slow_call(text: &str) -> bool {
    serde_json::from_str::<Call>(text).is_ok_and(|c| {
        // Polls wait on Twitch and YouTube (#443), a marker and a snooze on Twitch (#687,
        // #870).
        matches!(
            c.method.as_str(),
            "plugins.invoke"
                | "polls.start"
                | "polls.end"
                | "stream-events.actions.test"
                | "markers.add"
                | "ads.snooze"
                // A radio's server may be slow to answer (#857).
                | "radio.metadata"
                | "radio.listeners"
        )
    })
}

/// A call's id, for refusing it without reading the rest.
fn call_id(text: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.get("id").cloned())
        .unwrap_or_default()
}

/// The hello'd plugin socket's link to the supervisor: its plugin, its number, and what the
/// supervisor asks of it.
type Link = (
    String,
    u64,
    tokio::sync::mpsc::UnboundedReceiver<crate::plugin_links::LinkCmd>,
);

/// The supervisor's next request for this socket; never, when it isn't a plugin's.
async fn next_cmd(link: &mut Option<Link>) -> Option<crate::plugin_links::LinkCmd> {
    match link {
        Some((_, _, rx)) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn event(name: &str, data: serde_json::Value) -> Message {
    Message::text(serde_json::json!({ "event": name, "data": data }).to_string())
}

/// The `hello` a connection gets.
fn hello(s: &AppState, role: &Role) -> Message {
    if role.is_admin() {
        event("hello", s.snapshot())
    } else {
        event("hello", s.snapshot_for(role))
    }
}

/// Whether a connection with `role` hears `e`, and what it hears.
pub(crate) fn for_role(e: &crate::Event, role: &Role) -> Option<serde_json::Value> {
    // A plugin's own slots, to that plugin's connections only.
    if e.event == "plugin.providers" {
        let id = e.data["id"].as_str()?;
        return role
            .owner()
            .is_some_and(|o| castwright_core::plugins::same_plugin(o, id))
            .then(|| serde_json::json!({ "providing": e.data["providing"] }));
    }
    if role.is_admin() {
        return Some(e.data.clone());
    }
    if !role.allow(crate::scopes::event(e.event)?) {
        return None;
    }
    match e.event {
        "stream.event" => {
            let ev = serde_json::from_value(e.data.clone()).ok()?;
            Some(crate::stream_events::event_json(&ev, role))
        }
        "stream.alerts" => Some(crate::alerts::state_for(&e.data, role)),
        "data.changed" => {
            let key = e.data["key"].as_str().unwrap_or_default();
            let on_air = e.data["on_air"].as_bool() == Some(true);
            role.may_read_key(key, on_air).then(|| e.data.clone())
        }
        _ => Some(e.data.clone()),
    }
}

async fn session(mut socket: WebSocket, s: AppState, local: bool, role: Role) {
    let mut events = s.events.subscribe();
    let mut watch: Vec<String> = Vec::new();
    let overlay = role.is_overlay();
    let token = match &role.who {
        Who::Token { id, hash } => Some((id.clone(), hash.clone())),
        _ => None,
    };
    let state = role.allow(crate::scopes::STATE_READ);
    let mut rotated = s.overlay_token.watch();
    let mut tokens_changed = s.tokens.watch();
    // A plugin's token (#235): no snapshot; it says `plugin.hello` first.
    let plugin = s.plugin_of(&role);
    let mut link: Option<Link> = None;
    // Answers to slow calls, from their own tasks.
    let (slow_tx, mut slow_rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    if plugin.is_none() && socket.send(hello(&s, &role)).await.is_err() {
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
                Some(Ok(Message::Text(t))) if plugin_hello_call(&t).is_some() => {
                    let (id, p) = plugin_hello_call(&t).unwrap_or_default();
                    if link.is_some() {
                        let e = ApiError::new(StatusCode::CONFLICT, "this connection already said hello");
                        Message::text(error_json(id, e).to_string())
                    } else {
                        match s.plugin_hello(&role, p) {
                            Ok(a) => {
                                link = Some((a.id, a.conn, a.rx));
                                Message::text(serde_json::json!({ "id": id, "result": a.answer }).to_string())
                            }
                            // A refused hello hangs up.
                            Err(e) => {
                                let _ = socket.send(Message::text(error_json(id, e).to_string())).await;
                                let _ = socket.send(Message::Close(None)).await;
                                break;
                            }
                        }
                    }
                }
                Some(Ok(Message::Text(t)))
                    if link.is_none()
                        && plugin.as_deref().is_some_and(|p| s.links.connected(p).is_none()) =>
                {
                    let e = ApiError::new(StatusCode::FORBIDDEN, "send `plugin.hello` first");
                    Message::text(error_json(call_id(&t), e).to_string())
                }
                Some(Ok(Message::Text(t))) => match watch_call(&t) {
                    // Which data keys this connection hears about is its own business.
                    Some((id, _)) if !role.allow(crate::scopes::DATA_READ) => {
                        let e = role.refusal("`data.watch`", Some(crate::scopes::DATA_READ));
                        Message::text(error_json(id, e).to_string())
                    }
                    Some((id, keys)) => {
                        let reply = s.get_data_as(&keys, &role);
                        watch = keys;
                        Message::text(match reply {
                            Ok(result) => serde_json::json!({ "id": id, "result": result }),
                            Err(e) => error_json(id, e),
                        }.to_string())
                    }
                    None if slow_call(&t) => {
                        let (s, role, tx) = (s.clone(), role.clone(), slow_tx.clone());
                        tokio::spawn(async move {
                            let _ = tx.send(s.handle(&t, local, &role).await);
                        });
                        continue;
                    }
                    None => Message::text(s.handle(&t, local, &role).await.to_string()),
                },
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => continue,
            },
            ev = events.recv() => match ev {
                Ok(e) => {
                    let Some(data) = for_role(&e, &role) else { continue };
                    if e.event == "data.changed" {
                        let key = data["key"].as_str().unwrap_or_default();
                        if !watch.iter().any(|p| castwright_core::data::matches(p, key)) {
                            continue;
                        }
                    }
                    event(e.event, data)
                }
                // Too slow to keep up: start it over from a fresh snapshot. A plugin reads
                // what it needs again itself.
                Err(RecvError::Lagged(_)) if plugin.is_some() => continue,
                Err(RecvError::Lagged(_)) => hello(&s, &role),
                Err(RecvError::Closed) => break,
            },
            // The token this connection came in with is no longer good: hang up.
            _ = rotated.changed(), if overlay => {
                let _ = socket.send(Message::Close(None)).await;
                break;
            }
            // This extra token was revoked or replaced: hang up.
            _ = tokens_changed.changed(), if token.is_some() => {
                let gone = token.as_ref().is_some_and(|(id, hash)| !s.tokens.current(id, hash));
                if gone {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
                continue;
            }
            Some(reply) = slow_rx.recv() => Message::text(reply.to_string()),
            cmd = next_cmd(&mut link), if link.is_some() => match cmd {
                Some(crate::plugin_links::LinkCmd::Shutdown { reason, grace }) => event(
                    "plugin.shutdown",
                    serde_json::json!({ "reason": reason.as_str(), "grace_ms": grace.as_millis() as u64 }),
                ),
                Some(crate::plugin_links::LinkCmd::Action { call_id, action, params, timeout, trigger }) => {
                    let mut data = serde_json::json!({
                        "call_id": call_id,
                        "action": action,
                        "params": params,
                        "timeout_ms": timeout.as_millis() as u64,
                    });
                    // Additive (#683): only a rule-fired call says what fired it.
                    if let Some(t) = trigger {
                        data["trigger"] = t;
                    }
                    event("plugin.action", data)
                }
                Some(crate::plugin_links::LinkCmd::Close) | None => {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            },
            _ = status.tick(), if state => event("status", s.status()),
            _ = stats.tick(), if state => event("stats", s.stats()),
            _ = meters.tick(), if state && s.audio.is_some() => match s.meters() {
                Some(m) => event("audio.meters", m),
                None => continue,
            },
        };
        if socket.send(out).await.is_err() {
            break;
        }
    }
    if let Some((id, conn, _)) = link {
        s.links.detach(&id, conn);
        tracing::info!(plugin = %id, conn, "plugin connection closed");
    }
}
