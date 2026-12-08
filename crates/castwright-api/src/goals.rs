// SPDX-License-Identifier: AGPL-3.0-or-later
//! Goals over the API (#224). What counts, the windows and the removal rule are in
//! [`castwright_core::goals`].
//!
//! ```text
//! goals.get                     GET /goals
//! ← {"goals": [{"id": "goal-1", "preset": "subs", "target": 50, "window": "stream",
//!               "label": "Sub goal", "unit": "points", "progress": 21,
//!               "started_ms": 1765051200000}],
//!    "presets": [{"id": "subs", "label": "Subs + members", "unit": "points", "help": "…"}, …],
//!    "rates": {"EUR": 1.08}}
//! goals.set {id?, preset, target, window?, label?, weights?, tier_points?}   POST /goals
//! ← {"goal": {…}}       (a new goal without `id` gets one; with one, that goal is replaced)
//! goals.reset {id}              POST /goals/{id}/reset
//! goals.delete {id}             DELETE /goals/{id}
//! event goals: the same shape as goals.get, after any change (with the totals, at most four
//!              a second, while events come in)
//! event goals.test: {"event": 12, "add": {"goal-1": 5}}: what a test event would have added;
//!              overlays show it, the engine doesn't keep it
//! ```
//!
//! The overlay token may read goals (`GET /goals`, `goals.get`, and both events) but not
//! change them.
//!
//! Twitch's own goals (#279) follow Castwright's in the same `goals` list, as Twitch reports
//! them, read-only:
//!
//! ```text
//! {"id": "twitch-<id>", "source": "twitch", "type": "subscription" | "new_subscription" |
//!  "follow" | "new_bit" | "new_cheerer" | …, "label": <description>, "unit": "points",
//!  "progress": <current_amount>, "target": <target_amount>}
//! ```
//!
//! `goals.set`, `goals.reset` and `goals.delete` refuse them with a 400: they're set on Twitch.

use axum::http::StatusCode;
use castwright_core::goals::{
    GoalError, GoalSpec, Goals, PlatformGoalUpdate, PlatformGoals, Preset, platform_goal,
};
use castwright_core::stream_events::StreamEvent;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ApiError, AppState, Reply};

pub(crate) type SharedGoals = std::sync::Arc<std::sync::Mutex<Goals>>;
/// Twitch's own goals, as it last reported them (#279).
pub(crate) type SharedPlatformGoals = std::sync::Arc<std::sync::Mutex<PlatformGoals>>;

/// A platform goal can't be changed here: 400.
fn read_only(id: &str) -> Result<(), ApiError> {
    match platform_goal(id) {
        Some(_) => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("`{id}` is a Twitch goal: set it on Twitch, not in Castwright"),
        )),
        None => Ok(()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GoalId {
    pub id: String,
}

fn goal_error(e: GoalError) -> ApiError {
    match e {
        GoalError::NotFound(_) => ApiError::not_found(e.to_string()),
        GoalError::Invalid(m) => ApiError::new(StatusCode::BAD_REQUEST, m),
        e @ GoalError::Io { .. } => ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl AppState {
    /// Both locks, the store's first (the order everywhere).
    fn goals_parts(&self) -> Result<(&crate::stream_events::SharedStore, &SharedGoals), ApiError> {
        match (&self.stream_events, &self.goals) {
            (Some(store), Some(goals)) => Ok((store, goals)),
            _ => Err(ApiError::not_found("no goals: stream events are off")),
        }
    }

    /// `goals.get` / `GET /goals`.
    pub(crate) fn goals_get(&self) -> Reply {
        let (store, goals) = self.goals_parts()?;
        let store = store.lock().unwrap();
        let goals = goals.lock().unwrap();
        let presets: Vec<Value> = Preset::ALL
            .iter()
            .map(|p| json!({ "id": p, "label": p.label(), "unit": p.unit(), "help": p.help() }))
            .collect();
        let mut list: Vec<Value> = goals
            .view(&store)
            .into_iter()
            .filter_map(|g| serde_json::to_value(g).ok())
            .collect();
        list.extend(
            self.platform_goals
                .lock()
                .unwrap()
                .list()
                .iter()
                .filter_map(|g| serde_json::to_value(g).ok()),
        );
        Ok(json!({
            "goals": list,
            "presets": presets,
            "rates": goals.rates(),
        }))
    }

    /// The `goals` event, when there are goals to tell about (or `force`, after a change).
    pub(crate) fn goals_changed(&self, force: bool) {
        let Some(goals) = &self.goals else {
            return;
        };
        if !force
            && goals.lock().unwrap().is_empty()
            && self.platform_goals.lock().unwrap().is_empty()
        {
            return;
        }
        if let Ok(v) = self.goals_get() {
            self.emit("goals", v);
        }
    }

    /// `goals.set` / `POST /goals`.
    pub(crate) fn goals_set(&self, spec: GoalSpec) -> Reply {
        let (store, goals) = self.goals_parts()?;
        if let Some(id) = &spec.id {
            read_only(id)?;
        }
        let view = {
            let store = store.lock().unwrap();
            let mut goals = goals.lock().unwrap();
            let id = goals.set(spec, &store, now_ms()).map_err(goal_error)?;
            goals
                .view(&store)
                .into_iter()
                .find(|g| g.spec.id.as_deref() == Some(id.as_str()))
        };
        self.goals_changed(true);
        Ok(json!({ "goal": view }))
    }

    /// `goals.reset` / `POST /goals/{id}/reset`.
    pub(crate) fn goals_reset(&self, id: &str) -> Reply {
        let (store, goals) = self.goals_parts()?;
        read_only(id)?;
        {
            let store = store.lock().unwrap();
            goals
                .lock()
                .unwrap()
                .reset(id, &store, now_ms())
                .map_err(goal_error)?;
        }
        self.goals_changed(true);
        Ok(json!({ "id": id, "reset": true }))
    }

    /// `goals.delete` / `DELETE /goals/{id}`.
    pub(crate) fn goals_delete(&self, id: &str) -> Reply {
        let (_, goals) = self.goals_parts()?;
        read_only(id)?;
        goals.lock().unwrap().delete(id).map_err(goal_error)?;
        self.goals_changed(true);
        Ok(json!({ "id": id, "deleted": true }))
    }

    /// A platform's goals changed (#279): kept in memory and announced.
    pub(crate) fn platform_goals_update(&self, u: PlatformGoalUpdate) {
        if self.platform_goals.lock().unwrap().apply(u) {
            self.goals_changed(true);
        }
    }

    /// After a test event: what it would have added to each goal (`goals.test`).
    pub(crate) fn goals_test(&self, e: &StreamEvent) {
        let Some(goals) = &self.goals else {
            return;
        };
        let add = goals.lock().unwrap().test_worth(e);
        if !add.is_empty() {
            self.emit("goals.test", json!({ "event": e.id, "add": add }));
        }
    }

    /// Before the session closes: `until_reset` goals carry this stream, `stream` goals start
    /// again. Call with the store locked.
    pub(crate) fn goals_end_of_stream(&self, store: &castwright_core::stream_events::Store) {
        let Some(goals) = &self.goals else {
            return;
        };
        if let Err(e) = goals.lock().unwrap().end_of_stream(store, now_ms()) {
            self.emit("stream.error", json!({ "error": e.to_string() }));
        }
    }
}

/// The HTTP routes, merged into the native router.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{Path, State};
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route(
            "/goals",
            get(|State(s): State<AppState>| async move { s.goals_get().map(Json) }).post(
                |State(s): State<AppState>, Json(spec): Json<GoalSpec>| async move {
                    s.goals_set(spec).map(Json)
                },
            ),
        )
        .route(
            "/goals/{id}/reset",
            post(
                |State(s): State<AppState>, Path(id): Path<String>| async move {
                    s.goals_reset(&id).map(Json)
                },
            ),
        )
        .route(
            "/goals/{id}",
            delete(
                |State(s): State<AppState>, Path(id): Path<String>| async move {
                    s.goals_delete(&id).map(Json)
                },
            ),
        )
}
