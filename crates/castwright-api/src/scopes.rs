// SPDX-License-Identifier: AGPL-3.0-or-later
//! Scopes (#233, Phase 2e #231 §3): what a token may do. Every HTTP route and WebSocket
//! method needs exactly one scope, from the tables below. A token carries a set of scopes;
//! anything outside it is a 403. `admin` holds them all.
//!
//! | Scope | Allows |
//! |---|---|
//! | `state:read` | status, stats, program, live, radio outputs, stream info, audio, profiles, stream type, catalog, themes, the preview, scene stills, auto switching, camera controls, stream markers and Twitch ad breaks: read only |
//! | `data:read` | read data keys: on-air keys, and the token's own `plugin.<id>.*`; the bench's job card (#686); what the CDJs play (#685) |
//! | `data:write:own` | write keys under `plugin.<id>.*` only, where `<id>` is the token's id |
//! | `chat:publish` / `chat:read` | publish to (as the selected chat provider) / read the chat stream (#237) |
//! | `chat:feed:youtube` | hear the engine's own YouTube chat feed: `chat.youtube.*` events (#529) |
//! | `events:publish:<platform>` | publish and remove stream events for that platform; Twitch and YouTube also need the events slot (#238) |
//! | `events:read` | read stream events, goals, polls, predictions, credits, recaps, clips and their files, the upload queue, the points leaderboard; overlay pages and the active theme's stylesheet; a credits page's `credits.rested` |
//! | `points:read` / `points:spend` | read viewers' points balances / spend from them (#684) |
//! | `points:award` | award viewers new points, within `[points]` `award_max` and `award_per_hour` |
//! | `actions:provide` / `actions:invoke` | offer actions and answer `plugin.action` / call any running plugin's actions, list them (#236) |
//! | `sources:provide` / `docks:provide` | offer browser sources / desk docks (#239; no routes yet) |
//! | `scenes:switch` | `program.switch`, `stream-type.set` |
//! | `scenes:edit` | the scene editor: `edit.*`; setting camera controls |
//! | `live:control` | `live.set`, `live.preflight`, `ads.snooze` (#870); starting and stopping radio outputs and setting their Now Playing (#857); End stream: `end-stream.*` and its `end_stream` event |
//! | `record:control` | `POST /record`; pausing and resuming it: `record.pause`, `record.resume` |
//! | `markers:write` | `markers.add`: drop a stream marker (#687) |
//! | `predictions:run` | open, lock, resolve and cancel the bench's "Will it live?" prediction (#686), so a deck key can run one |
//! | `stream-info:write` | `stream-info.set` |
//! | `audio:write` | `audio.set`, `audio.program.set`, `audio.guest.set`, `audio.bus.set` |
//! | `audio:monitor` | `audio.monitor.set`, `audio.monitor.mode`: the headphones' device, level and which strips are in them |
//! | `audio:duck` | `audio.duck`: a strip's ducking on or off, so a deck key can flip it |
//! | `themes:write` | `themes.check`, `themes.install`, `themes.use` |
//! | `admin` | everything, including what no other scope reaches: tokens, sign-ins, the alert queue's controls, goals, polls, recap drafts and posting them, cutting clips and the review's decisions, retrying, cancelling and queueing uploads, the treat menu and queue, imports, profiles, shared memory, auto-switch calibration |
//!
//! Two markers sit in the tables beside the scopes: [`OPEN`] (no token at all, see
//! [`crate::auth`]) and [`ANY`] (any good token; `/ws`, whose methods are checked one by one).
//!
//! The API token is `admin`. The overlay token is `events:read` + `data:read`. Extra tokens
//! ([`crate::tokens`]) carry what they were made with, never `admin`.

use std::collections::BTreeSet;
use std::sync::Arc;

/// No token needed.
pub const OPEN: &str = "open";
/// Any good token.
pub const ANY: &str = "token";
/// `events:publish:<platform>`, for the platform in the call: a route or method with it
/// lets in a token with any `events:publish:*`, and the handler checks the platform
/// (`stream-events.publish`, `stream-events.remove`, `POST /stream-events`).
pub const PER_PLATFORM: &str = "events:publish:<platform>";

pub const ADMIN: &str = "admin";
pub(crate) const STATE_READ: &str = "state:read";
pub(crate) const DATA_READ: &str = "data:read";
pub(crate) const DATA_WRITE_OWN: &str = "data:write:own";
pub(crate) const EVENTS_READ: &str = "events:read";
pub(crate) const CHAT_PUBLISH: &str = "chat:publish";
pub(crate) const CHAT_READ: &str = "chat:read";
pub(crate) const CHAT_FEED_YOUTUBE: &str = "chat:feed:youtube";
const SCENES_SWITCH: &str = "scenes:switch";
const SCENES_EDIT: &str = "scenes:edit";
const LIVE: &str = "live:control";
const RECORD: &str = "record:control";
const MARKERS_WRITE: &str = "markers:write";
const PREDICTIONS_RUN: &str = "predictions:run";
const STREAM_INFO_WRITE: &str = "stream-info:write";
const AUDIO_WRITE: &str = "audio:write";
const AUDIO_DUCK: &str = "audio:duck";
const AUDIO_MONITOR: &str = "audio:monitor";
const THEMES_WRITE: &str = "themes:write";
const ACTIONS_PROVIDE: &str = "actions:provide";
const ACTIONS_INVOKE: &str = "actions:invoke";
const POINTS_READ: &str = "points:read";
const POINTS_SPEND: &str = "points:spend";
const POINTS_AWARD: &str = "points:award";

/// Every scope a token can carry, except `events:publish:<platform>`, which takes a platform.
pub const SCOPES: &[&str] = &[
    STATE_READ,
    DATA_READ,
    DATA_WRITE_OWN,
    CHAT_PUBLISH,
    CHAT_READ,
    CHAT_FEED_YOUTUBE,
    EVENTS_READ,
    ACTIONS_PROVIDE,
    ACTIONS_INVOKE,
    POINTS_READ,
    POINTS_SPEND,
    POINTS_AWARD,
    "sources:provide",
    "docks:provide",
    SCENES_SWITCH,
    SCENES_EDIT,
    LIVE,
    RECORD,
    MARKERS_WRITE,
    PREDICTIONS_RUN,
    STREAM_INFO_WRITE,
    AUDIO_WRITE,
    AUDIO_DUCK,
    AUDIO_MONITOR,
    THEMES_WRITE,
    ADMIN,
];

const EVENTS_PUBLISH: &str = "events:publish:";

/// Whether `s` is a scope a token may carry.
pub fn valid(s: &str) -> bool {
    SCOPES.contains(&s)
        || s.strip_prefix(EVENTS_PUBLISH).is_some_and(|p| {
            !p.is_empty()
                && p.len() <= 32
                && p.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// The HTTP routes: (method, path as the router has it, scope). `HEAD` counts as `GET`.
pub const ROUTES: &[(&str, &str, &str)] = &[
    ("GET", "/", OPEN),
    ("GET", "/health", OPEN),
    ("GET", "/filters", STATE_READ),
    ("GET", "/status", STATE_READ),
    ("GET", "/stats", STATE_READ),
    ("POST", "/stats/reset", ADMIN),
    ("GET", "/program", STATE_READ),
    ("POST", "/program/scene", SCENES_SWITCH),
    ("GET", "/audio", STATE_READ),
    ("GET", "/audio/filters", STATE_READ),
    ("GET", "/audio/devices", STATE_READ),
    ("POST", "/audio/{source}", AUDIO_WRITE),
    ("POST", "/audio/{source}/ducking", AUDIO_DUCK),
    ("POST", "/audio/{source}/monitor", AUDIO_MONITOR),
    ("POST", "/monitor", AUDIO_MONITOR),
    ("POST", "/program/audio", AUDIO_WRITE),
    ("POST", "/guest", AUDIO_WRITE),
    ("POST", "/buses/{bus}", AUDIO_WRITE),
    ("GET", "/live", STATE_READ),
    ("POST", "/live", LIVE),
    ("GET", "/live/preflight", LIVE),
    ("POST", "/live/youtube/retry", LIVE),
    ("GET", "/stream-info", STATE_READ),
    ("POST", "/stream-info", STREAM_INFO_WRITE),
    ("POST", "/record", RECORD),
    ("POST", "/record/pause", RECORD),
    ("POST", "/record/resume", RECORD),
    ("GET", "/radio", STATE_READ),
    ("GET", "/radio/{id}", STATE_READ),
    ("POST", "/radio/{id}/start", LIVE),
    ("POST", "/radio/{id}/stop", LIVE),
    ("POST", "/radio/{id}/metadata", LIVE),
    ("GET", "/radio/{id}/listeners", STATE_READ),
    ("GET", "/edit", SCENES_EDIT),
    ("POST", "/edit", SCENES_EDIT),
    ("GET", "/edit/config", SCENES_EDIT),
    ("POST", "/edit/undo", SCENES_EDIT),
    ("POST", "/edit/redo", SCENES_EDIT),
    ("GET", "/data", DATA_READ),
    ("POST", "/data", DATA_WRITE_OWN),
    ("GET", "/data/{key}", DATA_READ),
    ("GET", "/bench/job", DATA_READ),
    ("GET", "/dj", DATA_READ),
    ("GET", "/stream-events", EVENTS_READ),
    ("POST", "/stream-events", PER_PLATFORM),
    ("GET", "/stream-events/totals", EVENTS_READ),
    ("GET", "/stream-events/alerts", STATE_READ),
    ("POST", "/stream-events/alerts", ADMIN),
    ("POST", "/stream-events/replay", ADMIN),
    ("GET", "/stream-events/actions", ADMIN),
    ("PUT", "/stream-events/actions", ADMIN),
    ("POST", "/stream-events/actions/test", ADMIN),
    ("GET", "/profiles", STATE_READ),
    ("POST", "/profiles/switch", ADMIN),
    ("GET", "/profiles/{profile}/layout", STATE_READ),
    ("PUT", "/profiles/{profile}/layout", ADMIN),
    ("GET", "/stream-type", STATE_READ),
    ("POST", "/stream-type", SCENES_SWITCH),
    ("GET", "/themes", STATE_READ),
    ("POST", "/themes/check", THEMES_WRITE),
    ("POST", "/themes/install", THEMES_WRITE),
    ("GET", "/themes/{id}/{folder}/{file}", OPEN),
    ("GET", "/themes/active", STATE_READ),
    ("POST", "/themes/active", THEMES_WRITE),
    ("GET", "/themes/active.css", EVENTS_READ),
    ("GET", "/themes/{file}", STATE_READ),
    ("GET", "/preview", STATE_READ),
    ("POST", "/program/shm", ADMIN),
    ("DELETE", "/program/shm", ADMIN),
    ("GET", "/ws", ANY),
    ("POST", "/accounts/{platform}/sign-in", ADMIN),
    ("POST", "/accounts/{platform}/cancel", ADMIN),
    ("GET", "/overlays", EVENTS_READ),
    ("GET", "/overlays/{name}", EVENTS_READ),
    ("GET", "/overlays/assets/{file}", OPEN),
    ("GET", "/overlays/logos/{n}", EVENTS_READ),
    ("GET", "/overlays/sounds/{kind}", EVENTS_READ),
    ("GET", "/overlay-token", ADMIN),
    ("POST", "/overlay-token/rotate", ADMIN),
    ("GET", "/goals", EVENTS_READ),
    ("POST", "/goals", ADMIN),
    ("POST", "/goals/{id}/reset", ADMIN),
    ("DELETE", "/goals/{id}", ADMIN),
    ("GET", "/points/balances", POINTS_READ),
    ("GET", "/points/balances/{platform}/{user_id}", POINTS_READ),
    ("GET", "/points/leaderboard", EVENTS_READ),
    ("POST", "/points/spend", POINTS_SPEND),
    ("POST", "/points/award", POINTS_AWARD),
    ("GET", "/points/ledger", ADMIN),
    ("POST", "/points/rollback", ADMIN),
    ("GET", "/points/export", ADMIN),
    ("POST", "/points/import", ADMIN),
    ("GET", "/points/links", ADMIN),
    ("POST", "/points/link", ADMIN),
    ("POST", "/points/unlink", ADMIN),
    ("GET", "/polls", EVENTS_READ),
    ("POST", "/polls", ADMIN),
    ("POST", "/polls/end", ADMIN),
    ("GET", "/predictions", EVENTS_READ),
    ("POST", "/predictions", PREDICTIONS_RUN),
    ("POST", "/predictions/close", PREDICTIONS_RUN),
    ("POST", "/predictions/resolve", PREDICTIONS_RUN),
    ("POST", "/predictions/cancel", PREDICTIONS_RUN),
    ("GET", "/markers", STATE_READ),
    ("POST", "/markers", MARKERS_WRITE),
    ("GET", "/ads", STATE_READ),
    ("POST", "/ads/snooze", LIVE),
    ("GET", "/clips", EVENTS_READ),
    ("POST", "/clips/cut", ADMIN),
    ("POST", "/clips/decide", ADMIN),
    ("GET", "/clips/{stream}/{file}", EVENTS_READ),
    ("GET", "/uploads", EVENTS_READ),
    ("POST", "/uploads/queue", ADMIN),
    ("POST", "/uploads/{id}/retry", ADMIN),
    ("POST", "/uploads/{id}/cancel", ADMIN),
    ("GET", "/credits", EVENTS_READ),
    ("POST", "/credits/roll", ADMIN),
    ("GET", "/end-stream", LIVE),
    ("POST", "/end-stream", LIVE),
    ("POST", "/end-stream/skip", LIVE),
    ("POST", "/end-stream/cancel", LIVE),
    ("POST", "/end-stream/raid", LIVE),
    ("POST", "/end-stream/raid/skip", LIVE),
    ("GET", "/recaps", EVENTS_READ),
    ("GET", "/recaps/{session}", EVENTS_READ),
    ("POST", "/recaps/{session}", ADMIN),
    ("POST", "/recaps/{session}/post", ADMIN),
    ("GET", "/treats/menu", ADMIN),
    ("POST", "/treats/menu", ADMIN),
    ("GET", "/treats/queue", ADMIN),
    ("POST", "/treats/queue", ADMIN),
    ("POST", "/treats/queue/mark", ADMIN),
    ("POST", "/treats/queue/swap", ADMIN),
    ("POST", "/treats/queue/threshold", ADMIN),
    ("POST", "/treats/queue/food-run", ADMIN),
    ("DELETE", "/treats/queue/{id}", ADMIN),
    ("GET", "/import/obs/collections", ADMIN),
    ("POST", "/import/obs/preview", ADMIN),
    ("POST", "/import/obs/apply", ADMIN),
    ("GET", "/scenes/{id}/still", STATE_READ),
    ("GET", "/tokens", ADMIN),
    ("POST", "/tokens", ADMIN),
    ("DELETE", "/tokens/{id}", ADMIN),
    ("GET", "/plugins", ADMIN),
    ("POST", "/plugins/rescan", ADMIN),
    ("POST", "/plugins/{id}/enable", ADMIN),
    ("POST", "/plugins/{id}/disable", ADMIN),
    ("POST", "/plugins/{id}/restart", ADMIN),
    ("POST", "/plugins/{id}/grant", ADMIN),
    ("GET", "/plugins/{id}/log", ADMIN),
    ("GET", "/actions", ACTIONS_INVOKE),
    ("POST", "/plugins/{id}/actions/{action}", ACTIONS_INVOKE),
    ("GET", "/chat", CHAT_READ),
    ("GET", "/providers", ADMIN),
    ("POST", "/providers", ADMIN),
    ("GET", "/auto-switch", STATE_READ),
    ("GET", "/auto-switch/kinds", STATE_READ),
    ("POST", "/auto-switch/calibrate", ADMIN),
    ("POST", "/auto-switch/forget", ADMIN),
    ("GET", "/sources/{id}/controls", STATE_READ),
    ("POST", "/sources/{id}/controls", SCENES_EDIT),
];

/// The WebSocket methods at `/ws`: (method, scope).
pub const METHODS: &[(&str, &str)] = &[
    ("status.get", STATE_READ),
    ("stats.get", STATE_READ),
    ("stats.reset", ADMIN),
    ("filters.list", STATE_READ),
    ("catalog.get", STATE_READ),
    ("program.get", STATE_READ),
    ("program.switch", SCENES_SWITCH),
    ("live.get", STATE_READ),
    ("live.set", LIVE),
    ("live.preflight", LIVE),
    ("live.youtube-retry", LIVE),
    ("record.pause", RECORD),
    ("record.resume", RECORD),
    ("stream-info.get", STATE_READ),
    ("stream-info.set", STREAM_INFO_WRITE),
    ("accounts.sign-in", ADMIN),
    ("accounts.cancel", ADMIN),
    ("edit.get", SCENES_EDIT),
    ("edit.config", SCENES_EDIT),
    ("edit.apply", SCENES_EDIT),
    ("edit.undo", SCENES_EDIT),
    ("edit.redo", SCENES_EDIT),
    ("profiles.get", STATE_READ),
    ("stream-type.get", STATE_READ),
    ("stream-type.set", SCENES_SWITCH),
    ("profiles.switch", ADMIN),
    ("profiles.layout.get", STATE_READ),
    ("profiles.layout.set", ADMIN),
    ("data.get", DATA_READ),
    ("data.set", DATA_WRITE_OWN),
    ("data.watch", DATA_READ),
    ("bench.job", DATA_READ),
    ("dj.get", DATA_READ),
    ("audio.get", STATE_READ),
    ("audio.devices", STATE_READ),
    ("audio.filters", STATE_READ),
    ("audio.set", AUDIO_WRITE),
    ("audio.program.set", AUDIO_WRITE),
    ("audio.guest.set", AUDIO_WRITE),
    ("audio.bus.set", AUDIO_WRITE),
    ("audio.duck", AUDIO_DUCK),
    ("audio.monitor.set", AUDIO_MONITOR),
    ("audio.monitor.mode", AUDIO_MONITOR),
    ("themes.list", STATE_READ),
    ("themes.get", STATE_READ),
    ("themes.check", THEMES_WRITE),
    ("themes.install", THEMES_WRITE),
    ("themes.active", STATE_READ),
    ("themes.use", THEMES_WRITE),
    ("program.shm", ADMIN),
    ("program.shm.release", ADMIN),
    ("stream-events.get", EVENTS_READ),
    ("stream-events.ack", ADMIN),
    ("stream-events.test", ADMIN),
    ("stream-events.alerts", ADMIN),
    ("stream-events.replay", ADMIN),
    ("stream-events.actions", ADMIN),
    ("stream-events.actions.set", ADMIN),
    ("stream-events.actions.test", ADMIN),
    ("goals.get", EVENTS_READ),
    ("goals.set", ADMIN),
    ("goals.reset", ADMIN),
    ("goals.delete", ADMIN),
    ("points.get", POINTS_READ),
    ("points.balances", POINTS_READ),
    ("points.leaderboard", EVENTS_READ),
    ("points.spend", POINTS_SPEND),
    ("points.award", POINTS_AWARD),
    ("points.ledger", ADMIN),
    ("points.rollback", ADMIN),
    ("points.export", ADMIN),
    ("points.import", ADMIN),
    ("points.links", ADMIN),
    ("points.link", ADMIN),
    ("points.unlink", ADMIN),
    ("polls.get", EVENTS_READ),
    ("polls.start", ADMIN),
    ("polls.end", ADMIN),
    ("predictions.get", EVENTS_READ),
    ("predictions.open", PREDICTIONS_RUN),
    ("predictions.close", PREDICTIONS_RUN),
    ("predictions.resolve", PREDICTIONS_RUN),
    ("predictions.cancel", PREDICTIONS_RUN),
    ("markers.get", STATE_READ),
    ("markers.add", MARKERS_WRITE),
    ("ads.get", STATE_READ),
    ("ads.snooze", LIVE),
    ("clips.list", EVENTS_READ),
    ("clips.cut", ADMIN),
    ("clips.decide", ADMIN),
    ("uploads.list", EVENTS_READ),
    ("uploads.retry", ADMIN),
    ("uploads.cancel", ADMIN),
    ("uploads.queue", ADMIN),
    ("credits.get", EVENTS_READ),
    ("credits.roll", ADMIN),
    // A credits page's roll came to rest: it can only end End stream's wait for a roll the
    // engine cued itself, so the overlay token may say so.
    ("credits.rested", EVENTS_READ),
    ("end-stream.get", LIVE),
    ("end-stream.start", LIVE),
    ("end-stream.skip", LIVE),
    ("end-stream.cancel", LIVE),
    ("end-stream.raid", LIVE),
    ("end-stream.raid-skip", LIVE),
    ("recaps.list", EVENTS_READ),
    ("recaps.get", EVENTS_READ),
    ("recaps.edit", ADMIN),
    ("recaps.post", ADMIN),
    ("treats.menu.get", ADMIN),
    ("treats.menu.set", ADMIN),
    ("treats.queue.get", ADMIN),
    ("treats.queue.add", ADMIN),
    ("treats.queue.mark", ADMIN),
    ("treats.queue.swap", ADMIN),
    ("treats.queue.remove", ADMIN),
    ("treats.queue.threshold", ADMIN),
    ("treats.queue.food-run", ADMIN),
    ("import.obs.collections", ADMIN),
    ("import.obs.preview", ADMIN),
    ("import.obs.apply", ADMIN),
    ("scene.still", STATE_READ),
    ("tokens.list", ADMIN),
    ("tokens.revoke", ADMIN),
    ("plugins.list", ADMIN),
    ("plugins.rescan", ADMIN),
    ("plugins.enable", ADMIN),
    ("plugins.disable", ADMIN),
    ("plugins.restart", ADMIN),
    ("plugins.grant", ADMIN),
    ("plugins.log", ADMIN),
    ("plugins.invoke", ACTIONS_INVOKE),
    ("plugins.actions", ACTIONS_INVOKE),
    ("plugin.action.result", ACTIONS_PROVIDE),
    ("chat.publish", CHAT_PUBLISH),
    ("chat.get", CHAT_READ),
    ("stream-events.publish", PER_PLATFORM),
    ("stream-events.remove", PER_PLATFORM),
    ("providers.get", ADMIN),
    ("providers.set", ADMIN),
    ("radio.list", STATE_READ),
    ("radio.get", STATE_READ),
    ("radio.start", LIVE),
    ("radio.stop", LIVE),
    ("radio.metadata", LIVE),
    ("radio.listeners", STATE_READ),
];

/// The scope `method path` needs, if the table has it.
pub(crate) fn route(method: &str, path: &str) -> Option<&'static str> {
    let method = if method == "HEAD" { "GET" } else { method };
    ROUTES
        .iter()
        .find(|(m, p, _)| *m == method && *p == path)
        .map(|(_, _, s)| *s)
}

/// The scope a WebSocket method needs, if the table has it.
pub(crate) fn method(name: &str) -> Option<&'static str> {
    METHODS.iter().find(|(m, _)| *m == name).map(|(_, s)| *s)
}

/// The scope a connection needs to hear a WebSocket event; `None`: `admin` only.
/// `data.changed` also needs the key to be one the token may read.
pub(crate) fn event(name: &str) -> Option<&'static str> {
    match name {
        "program.scene" | "live" | "record" | "preflight" | "stream-info" | "stream-type"
        | "profile.switched" | "profile.layout" | "themes.changed" | "audio.strip"
        | "audio.alert" | "audio.monitor" | "audio.guest" | "audio.bus" | "audio.program"
        | "status" | "stats" | "audio.meters" | "source.controls" | "marker" | "radio" | "ads" => {
            Some(STATE_READ)
        }
        "scene.edited" => Some(SCENES_EDIT),
        "end_stream" => Some(LIVE),
        "goals" | "goals.test" | "poll" | "prediction" | "credits" | "recap" | "clips"
        | "upload" | "themes.active" => Some(EVENTS_READ),
        "chat.message" | "chat.delete" | "chat.delete-user" | "chat.clear" => Some(CHAT_READ),
        "chat.youtube.message"
        | "chat.youtube.delete"
        | "chat.youtube.delete-user"
        | "chat.youtube.feed" => Some(CHAT_FEED_YOUTUBE),
        n if n.starts_with("stream.") => Some(EVENTS_READ),
        "data.changed" | "bench.job" | "dj.track" => Some(DATA_READ),
        _ => None,
    }
}

/// A token's scopes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Scopes(Arc<BTreeSet<String>>);

impl Scopes {
    pub(crate) fn admin() -> Self {
        Self::of([ADMIN])
    }

    pub(crate) fn of<S: Into<String>>(scopes: impl IntoIterator<Item = S>) -> Self {
        Self(Arc::new(scopes.into_iter().map(Into::into).collect()))
    }

    pub(crate) fn is_admin(&self) -> bool {
        self.0.contains(ADMIN)
    }

    /// Whether these scopes reach something that needs `need` ([`ANY`] and [`OPEN`] always;
    /// [`PER_PLATFORM`] with any `events:publish:*`).
    pub(crate) fn allow(&self, need: &str) -> bool {
        need == ANY
            || need == OPEN
            || self.is_admin()
            || self.0.contains(need)
            || (need == PER_PLATFORM && self.0.iter().any(|s| s.starts_with(EVENTS_PUBLISH)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `.route("path", get(…).post(…))` in this crate's native router, as (method, path).
    /// Methods are the `get(`/`post(`/… calls directly inside `.route(…)`'s parentheses.
    fn routed() -> Vec<(String, String)> {
        let sources = [
            include_str!("lib.rs"),
            include_str!("accounts.rs"),
            include_str!("overlays.rs"),
            include_str!("overlay_token.rs"),
            include_str!("goals.rs"),
            include_str!("polls.rs"),
            include_str!("markers.rs"),
            include_str!("ads.rs"),
            include_str!("clips.rs"),
            include_str!("uploads.rs"),
            include_str!("points.rs"),
            include_str!("bench.rs"),
            include_str!("dj.rs"),
            include_str!("predictions.rs"),
            include_str!("credits.rs"),
            include_str!("end_stream.rs"),
            include_str!("recap.rs"),
            include_str!("treats.rs"),
            include_str!("treat_queue.rs"),
            include_str!("import_obs.rs"),
            include_str!("scene_still.rs"),
            include_str!("tokens.rs"),
            include_str!("plugins.rs"),
            include_str!("actions.rs"),
            include_str!("event_actions.rs"),
            include_str!("chat.rs"),
            include_str!("providers.rs"),
            include_str!("auto_switch.rs"),
            include_str!("device_controls.rs"),
            include_str!("radio.rs"),
        ];
        let mut out = Vec::new();
        for src in sources {
            let mut rest = src;
            while let Some(at) = rest.find(".route(") {
                let args = balanced(&rest[at + ".route".len()..]);
                rest = &rest[at + 1..];
                // `.route(` then a string literal, maybe on the next line.
                let Some(path) = args[1..]
                    .trim_start()
                    .strip_prefix('"')
                    .and_then(|p| p.split('"').next())
                else {
                    continue;
                };
                for m in depth_one_calls(args) {
                    out.push((m.to_uppercase(), path.to_string()));
                }
            }
        }
        out
    }

    /// The text from an opening `(` to its match, strings skipped.
    fn balanced(s: &str) -> &str {
        let (mut depth, mut in_str, mut esc) = (0i32, false, false);
        for (i, c) in s.char_indices() {
            if in_str {
                match (esc, c) {
                    (true, _) => esc = false,
                    (false, '\\') => esc = true,
                    (false, '"') => in_str = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => in_str = true,
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return &s[..=i];
                    }
                }
                _ => {}
            }
        }
        s
    }

    /// `get`, `post`, … called at the top level of `(…)`.
    fn depth_one_calls(args: &str) -> Vec<&str> {
        let verbs = ["get", "post", "put", "delete", "patch"];
        let (mut depth, mut in_str, mut esc) = (0i32, false, false);
        let mut out = Vec::new();
        for (i, c) in args.char_indices() {
            if in_str {
                match (esc, c) {
                    (true, _) => esc = false,
                    (false, '\\') => esc = true,
                    (false, '"') => in_str = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => in_str = true,
                '(' => {
                    if depth == 1 {
                        let start = args[..i]
                            .rfind(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                            .map_or(0, |j| j + 1);
                        let word = &args[start..i];
                        if verbs.contains(&word) {
                            out.push(word);
                        }
                    }
                    depth += 1;
                }
                ')' => depth -= 1,
                _ => {}
            }
        }
        out
    }

    #[test]
    fn every_route_has_a_scope() {
        let routed = routed();
        assert!(routed.len() > 50, "found only {routed:?}");
        for (m, p) in &routed {
            assert!(
                route(m, p).is_some(),
                "`{m} {p}` has no entry in scopes::ROUTES"
            );
        }
        for (m, p, _) in ROUTES {
            assert!(
                routed.iter().any(|(rm, rp)| rm == m && rp == p),
                "scopes::ROUTES has `{m} {p}`, which isn't routed"
            );
        }
    }

    /// The `"name" =>` arms of `ws.rs`'s dispatch, plus `data.watch`, which the session
    /// answers itself.
    fn dispatched() -> Vec<&'static str> {
        let src = include_str!("ws.rs");
        let body = &src[src.find("match method {").expect("dispatch's match")..];
        let body = &body[..body.find("other =>").expect("dispatch's fallback")];
        let mut out: Vec<&str> = body
            .lines()
            .filter_map(|l| {
                let l = l.trim_start().strip_prefix('"')?;
                let (name, after) = l.split_once('"')?;
                after.trim_start().starts_with("=>").then_some(name)
            })
            .collect();
        out.push("data.watch");
        out
    }

    #[test]
    fn every_method_has_a_scope() {
        let methods = dispatched();
        assert!(methods.len() > 40, "found only {methods:?}");
        for m in &methods {
            assert!(method(m).is_some(), "`{m}` has no entry in scopes::METHODS");
        }
        for (m, _) in METHODS {
            assert!(
                methods.contains(m),
                "scopes::METHODS has `{m}`, which isn't dispatched"
            );
        }
    }

    #[test]
    fn every_scope_in_the_tables_is_a_scope() {
        for (m, p, s) in ROUTES {
            assert!(
                *s == OPEN || *s == ANY || *s == PER_PLATFORM || valid(s),
                "`{m} {p}` needs `{s}`"
            );
        }
        for (m, s) in METHODS {
            assert!(*s == PER_PLATFORM || valid(s), "`{m}` needs `{s}`");
        }
    }

    #[test]
    fn open_routes_are_the_ones_auth_lets_through() {
        for (_, p, s) in ROUTES {
            let concrete = p
                .replace("{id}", "dark")
                .replace("{folder}", "fonts")
                .replace('{', "x")
                .replace('}', "");
            assert_eq!(
                *s == OPEN,
                crate::auth::is_open(&concrete),
                "`{p}` (as `{concrete}`)"
            );
        }
    }

    #[test]
    fn scopes_parse() {
        assert!(valid("state:read"));
        assert!(valid("events:publish:youtube"));
        assert!(!valid("events:publish:"));
        assert!(!valid("events:publish:You Tube"));
        assert!(!valid("state:write"));
        assert!(!valid(OPEN));
        assert!(!valid(ANY));
    }

    #[test]
    fn admin_allows_everything_and_others_only_theirs() {
        assert!(Scopes::admin().allow(LIVE));
        let s = Scopes::of([STATE_READ]);
        assert!(s.allow(STATE_READ) && s.allow(ANY) && s.allow(OPEN));
        assert!(!s.allow(LIVE) && !s.allow(ADMIN));
        assert_eq!(route("HEAD", "/status"), Some(STATE_READ));
        assert_eq!(method("live.set"), Some(LIVE));
        assert_eq!(method("nope"), None);
        let yt = Scopes::of(["events:publish:youtube"]);
        assert!(yt.allow(PER_PLATFORM) && yt.allow("events:publish:youtube"));
        assert!(!yt.allow("events:publish:twitch"));
        assert!(!s.allow(PER_PLATFORM));
    }

    /// Every `emit("…", …)` event name in this crate's sources.
    fn emitted() -> Vec<&'static str> {
        let sources = [
            include_str!("lib.rs"),
            include_str!("alerts.rs"),
            include_str!("credits.rs"),
            include_str!("end_stream.rs"),
            include_str!("treats.rs"),
            include_str!("treat_queue.rs"),
            include_str!("goals.rs"),
            include_str!("import_obs.rs"),
            include_str!("overlay_token.rs"),
            include_str!("plugins.rs"),
            include_str!("polls.rs"),
            include_str!("predictions.rs"),
            include_str!("markers.rs"),
            include_str!("ads.rs"),
            include_str!("clips.rs"),
            include_str!("uploads.rs"),
            include_str!("providers.rs"),
            include_str!("stats.rs"),
            include_str!("stream_events.rs"),
            include_str!("stream_type.rs"),
            include_str!("tokens.rs"),
        ];
        let mut out = Vec::new();
        for src in sources {
            let mut rest = src;
            while let Some(at) = rest.find("emit(") {
                rest = &rest[at + "emit(".len()..];
                if let Some(name) = rest
                    .trim_start()
                    .strip_prefix('"')
                    .and_then(|n| n.split('"').next())
                {
                    out.push(name);
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Events only `admin` hears, on purpose: what they tell is read with `admin` too.
    const ADMIN_EVENTS: &[&str] = &[
        "import.obs.applied",
        "overlay-token.rotated",
        "plugin.providers",
        "plugin.state",
        "providers",
        "scene.item",
        "tokens",
        "treats.menu",
        "treats.queue",
    ];

    #[test]
    fn every_emitted_event_has_a_scope_or_is_admin_on_purpose() {
        let names = emitted();
        assert!(names.contains(&"stream-type"), "{names:?}");
        let missing: Vec<_> = names
            .iter()
            .filter(|n| event(n).is_none() && !ADMIN_EVENTS.contains(n))
            .collect();
        assert!(missing.is_empty(), "events with no scope: {missing:?}");
        for n in ADMIN_EVENTS {
            assert_eq!(event(n), None, "{n}");
        }
    }

    #[test]
    fn events_need_the_scope_that_reads_the_same_state() {
        for (event_name, read) in [
            ("stream-type", "stream-type.get"),
            ("record", "live.get"),
            ("live", "live.get"),
            ("profile.switched", "profiles.get"),
            ("profile.layout", "profiles.layout.get"),
            ("themes.changed", "themes.list"),
            ("scene.edited", "edit.get"),
            ("program.scene", "program.get"),
            ("stream-info", "stream-info.get"),
            ("end_stream", "end-stream.get"),
        ] {
            assert_eq!(event(event_name), method(read), "{event_name} vs {read}");
        }
    }

    #[test]
    fn state_read_hears_stream_type_and_others_do_not() {
        let role = |scopes: &[&str]| {
            crate::auth::Role::token(
                crate::tokens::Found {
                    id: "p".into(),
                    hash: "h".into(),
                    scopes: Scopes::of(scopes.iter().copied()),
                },
                false,
            )
        };
        let e = crate::Event {
            event: "stream-type",
            data: serde_json::json!({ "active": "BENCH", "layout": null }),
        };
        assert_eq!(
            crate::ws::for_role(&e, &role(&[STATE_READ])),
            Some(e.data.clone())
        );
        assert_eq!(
            crate::ws::for_role(&e, &role(&[EVENTS_READ, SCENES_SWITCH])),
            None
        );
    }
}
