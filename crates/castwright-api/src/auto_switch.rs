// SPDX-License-Identifier: AGPL-3.0-or-later
//! Automatic scene switching's calibration and status (#415). The engine does the watching
//! (`[auto_switch]`, [`castwright_core::auto_switch`]); these routes let a person save the
//! arm's reference pictures and see what it sees.
//!
//! ```text
//! GET  /auto-switch                              what it sees right now, no switching
//! GET  /auto-switch/kinds                        switch rule kinds and transitions, for editors
//! POST /auto-switch/calibrate {"position": "in"}  save the current look as a reference
//! POST /auto-switch/forget    {"position": "parked"}  drop that position's references
//! ```
//!
//! `position` is `in` (the arm over the work) or `parked`. The arm does nothing until both
//! have at least one reference and the two can be told apart. `castwright-engine auto-switch
//! calibrate in|parked`, `forget in|parked` and `status` call these on the running engine.
//!
//! A 404 means nothing switches by itself: no `[auto_switch]` and no switch rules. Calibrating
//! needs the arm detector (`[auto_switch]`); without it those are a 409.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;

use crate::{ApiError, AppState, Reply};

/// The two arm positions a reference can be for.
pub const POSITIONS: [&str; 2] = ["in", "parked"];

/// What the engine's switcher offers the API. Each call may wait on a frame (a few
/// seconds at worst), so the routes run it off the async threads.
pub trait AutoSwitch: Send + Sync {
    /// What it sees now and how it's calibrated.
    fn status(&self) -> Result<serde_json::Value, String>;
    /// Saves the watched source's current look as a reference for `position`.
    fn calibrate(&self, position: &str) -> Result<serde_json::Value, String>;
    /// Drops `position`'s references.
    fn forget(&self, position: &str) -> Result<serde_json::Value, String>;
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PositionParams {
    position: String,
}

impl AppState {
    fn auto_switch(&self) -> Result<std::sync::Arc<dyn AutoSwitch>, ApiError> {
        self.auto_switch.get().cloned().ok_or_else(|| {
            ApiError::not_found(
                "auto switching is off: the config has no [auto_switch] and no switch rules",
            )
        })
    }

    async fn auto_switch_call(
        &self,
        f: impl FnOnce(&dyn AutoSwitch) -> Result<serde_json::Value, String> + Send + 'static,
    ) -> Reply {
        let a = self.auto_switch()?;
        tokio::task::spawn_blocking(move || f(&*a))
            .await
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| ApiError::new(StatusCode::CONFLICT, e))
    }
}

fn position(p: PositionParams) -> Result<String, ApiError> {
    if POSITIONS.contains(&p.position.as_str()) {
        Ok(p.position)
    } else {
        Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("position `{}` isn't one: use in or parked", p.position),
        ))
    }
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/auto-switch",
            get(|State(s): State<AppState>| async move {
                s.auto_switch_call(|a| a.status()).await.map(Json)
            }),
        )
        .route(
            "/auto-switch/kinds",
            get(|| async { Json(castwright_core::switch_rules::kinds()) }),
        )
        .route(
            "/auto-switch/calibrate",
            post(
                |State(s): State<AppState>, Json(p): Json<PositionParams>| async move {
                    let pos = position(p)?;
                    s.auto_switch_call(move |a| a.calibrate(&pos))
                        .await
                        .map(Json)
                },
            ),
        )
        .route(
            "/auto-switch/forget",
            post(
                |State(s): State<AppState>, Json(p): Json<PositionParams>| async move {
                    let pos = position(p)?;
                    s.auto_switch_call(move |a| a.forget(&pos)).await.map(Json)
                },
            ),
        )
}
