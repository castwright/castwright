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
//! `credits.roll` is the desk's button for the outro (castwright/desk#46): `roll` starts every
//! `/overlays/credits` page from the top (a page opened with `start=command` waits for it),
//! and `stop` hides them. It changes nothing in the engine; it's a cue. The overlay token may
//! read the credits and hears the `credits` event, but may not send the cue.

use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ApiError, AppState, Reply};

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
        self.emit("credits", data.clone());
        Ok(data)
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
