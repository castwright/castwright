// SPDX-License-Identifier: AGPL-3.0-or-later
//! End-of-stream credits over the API (#226). Who is credited, and how, is in
//! [`castwright_core::credits`].
//!
//! ```text
//! credits.get                   GET /credits
//! ← {"credits": {"session": 1765051200000, "live": true,
//!                "groups": [{"group": "gifts", "heading": "Gifted subs & memberships",
//!                            "names": [{"platform": "twitch", "display": "Pat"}, …]}, …]}}
//!    (`credits` is null before the first stream; after a stream ends it's that stream's,
//!     with `live: false`, until the next one starts)
//! credits.roll {action?}        POST /credits/roll   {"action": "roll" | "stop"}
//! ← {"action": "roll", "at_ms": 1765055000000}
//! event credits: {"action": "roll" | "stop", "at_ms": …}
//! credits.rested {at_ms}        (WebSocket; the page) ← {"moved": bool}
//! ```
//!
//! A page whose roll came from the cue says when it's done (at rest, or rolled off) with
//! `credits.rested` and the cue's `at_ms`: End stream's `until = "credits-rest"` waits on it
//! ([`crate::end_stream`]).
//!
//! The credits also ride along in `stream.totals` and `hello` (under `stream_events`), so a
//! page has them as soon as it connects and keeps up as names come in.
//!
//! A cue goes out once, so a page still loading when it does would miss it and stay blank
//! (#911). A page that connects within [`CUE_KEPT`] of the last cue gets it in `hello`, as
//! `stream_events.credits_cue` (`{"action", "at_ms"}`, left out otherwise).
//!
//! `[credits] logos` are the streamer's own pictures for the end of the roll. `hello` lists them
//! as `stream_events.credit_logos` (`[{"name", "src"}]`, left out when there are none), and
//! `GET /overlays/logos/<n>` serves each one from its file, read when asked.
//!
//! `hello` also lists the enabled plugins' ids as `stream_events.plugins_on`, so the page's
//! "Made with" can list the tools this engine actually runs (`tools=auto`, the default).
//!
//! `credits.roll` is the desk's button for the outro (castwright/desk#46): `roll` starts every
//! `/overlays/credits` page from the top (a page opened with `start=command` waits for it),
//! and `stop` hides them. It changes nothing in the engine; it's a cue. The overlay token may
//! read the credits and hears the `credits` event, but may not send the cue.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ApiError, AppState, Reply};

/// How long after a cue a page that connects still gets it: long enough for a browser source
/// that reloads as its scene goes on, too short to replay an old roll.
const CUE_KEPT: Duration = Duration::from_secs(15);

/// The biggest logo file served.
const MAX_LOGO_BYTES: u64 = 4 * 1024 * 1024;

/// The last cue sent, and when.
#[derive(Debug, Clone, Default)]
pub(crate) struct LastCue(Arc<Mutex<Option<(Instant, Value)>>>);

impl LastCue {
    fn set(&self, at: Instant, cue: Value) {
        *self.0.lock().unwrap() = Some((at, cue));
    }

    /// The cue, while it's still fresh at `now`.
    fn fresh(&self, now: Instant) -> Option<Value> {
        let last = self.0.lock().unwrap();
        let (at, cue) = last.as_ref()?;
        (now.saturating_duration_since(*at) < CUE_KEPT).then(|| cue.clone())
    }
}

/// What `credits.roll` asks the pages to do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Action {
    /// From the top.
    #[default]
    Roll,
    /// Off the screen.
    Stop,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Action::Roll => "roll",
            Action::Stop => "stop",
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RollParams {
    #[serde(default)]
    pub action: Action,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl AppState {
    /// `credits.get` / `GET /credits`.
    pub(crate) fn credits_get(&self) -> Reply {
        let store = self
            .stream_events
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no credits: stream events are off"))?;
        Ok(json!({ "credits": store.lock().unwrap().credits() }))
    }

    /// `credits.roll` / `POST /credits/roll`: the `credits` cue.
    pub(crate) fn credits_roll(&self, p: RollParams) -> Reply {
        if self.stream_events.is_none() {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "no credits: stream events are off",
            ));
        }
        let data: Value = json!({ "action": p.action.name(), "at_ms": now_ms() });
        // Kept before it's sent: a page connecting in between then has it one way or the other.
        self.credits_cue.set(Instant::now(), data.clone());
        self.emit("credits", data.clone());
        Ok(data)
    }

    /// `[credits] logos` for `hello`: each one's name and where the page gets it.
    pub(crate) fn credit_logos(&self) -> Vec<Value> {
        self.credits_config
            .logos
            .iter()
            .enumerate()
            .map(|(i, l)| json!({ "name": l.name.trim(), "src": format!("/overlays/logos/{i}") }))
            .collect()
    }

    /// The ids of the plugins turned on (running or meant to be), for `hello`.
    pub(crate) fn plugins_on(&self) -> Vec<Value> {
        use castwright_core::plugins::State;
        let Some(reg) = self.plugins.as_ref() else {
            return Vec::new();
        };
        let reg = reg.lock().unwrap();
        reg.plugins()
            .iter()
            .filter(|p| {
                matches!(
                    p.state,
                    State::Enabled
                        | State::Starting
                        | State::Running
                        | State::Degraded
                        | State::Crashed
                        | State::Backoff
                )
            })
            .map(|p| Value::String(p.id.clone()))
            .collect()
    }

    /// `GET /overlays/logos/<n>`: logo `n`'s file.
    pub(crate) fn credit_logo(&self, n: usize) -> Result<(&'static str, Vec<u8>), ApiError> {
        let none = || ApiError::not_found(format!("no credits logo {n}"));
        let logo = self.credits_config.logos.get(n).ok_or_else(none)?;
        let mime = match castwright_core::credits::logo_type(&logo.file).ok_or_else(none)? {
            "svg" => "image/svg+xml",
            "png" => "image/png",
            "webp" => "image/webp",
            _ => "image/jpeg",
        };
        let meta = std::fs::metadata(&logo.file).map_err(|_| none())?;
        if meta.len() > MAX_LOGO_BYTES {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("credits logo {n} is over 4 MB"),
            ));
        }
        let bytes = std::fs::read(&logo.file).map_err(|_| none())?;
        Ok((mime, bytes))
    }

    /// The last cue, for a page connecting just after it.
    pub(crate) fn recent_credits_cue(&self) -> Option<Value> {
        self.credits_cue.fresh(Instant::now())
    }
}

/// The HTTP routes, merged into the native router.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::State;
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/credits",
            get(|State(s): State<AppState>| async move { s.credits_get().map(Json) }),
        )
        .route(
            "/credits/roll",
            post(
                |State(s): State<AppState>, body: Option<Json<RollParams>>| async move {
                    s.credits_roll(body.map(|Json(p)| p).unwrap_or_default())
                        .map(Json)
                },
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cue_is_kept_for_a_page_still_loading_and_no_longer() {
        let last = LastCue::default();
        let t0 = Instant::now();
        assert_eq!(last.fresh(t0), None);
        last.set(t0, json!({"action": "roll", "at_ms": 1}));
        assert_eq!(last.fresh(t0).unwrap()["at_ms"], 1);
        assert!(
            last.fresh(t0 + CUE_KEPT - Duration::from_millis(1))
                .is_some()
        );
        assert_eq!(last.fresh(t0 + CUE_KEPT), None);
        // The newest wins, so a stop isn't undone by the roll before it.
        last.set(t0, json!({"action": "stop", "at_ms": 2}));
        assert_eq!(last.fresh(t0).unwrap()["action"], "stop");
    }
}
