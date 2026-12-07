// SPDX-License-Identifier: AGPL-3.0-or-later
//! Handing the overlay token ([`crate::auth`], #215) to API-token clients (#275), so a desk on
//! another machine can build overlay URLs for browser sources without anyone copying the token
//! off the engine's disk.
//!
//! - `GET /overlay-token` → `{"token": "…"}`. 404 when the engine has no
//!   overlay token.
//! - `POST /overlay-token/rotate` → `{"token": "<the new one>"}`. The
//!   old token stops working at once: every overlay page and browser-source URL that carries
//!   it gets 401 from then on, and WebSockets that connected with it are closed. Overlays have
//!   to be given the new URL. Then every connection with the API token hears
//!   `overlay-token.rotated` (`{}`, never the token), so other desks can fetch it again. A desk
//!   should say all this, and ask, before it calls rotate.
//!
//! HTTP only, on purpose: tungstenite logs every WebSocket frame's payload at TRACE, so a
//! token sent over `/ws` would land in the log of anyone running with `RUST_LOG=trace`.
//!
//! Both are for the API token only: the overlay token gets 403, like every other control
//! route, so a leaked overlay URL can't be turned into a fresh token. The routes sit outside
//! `/overlays/` for that reason. Nothing here ever logs a token.

use std::sync::{Arc, RwLock};

use axum::http::StatusCode;

use crate::{ApiError, AppState, Reply};

/// Makes a new overlay token, keeps it wherever the engine keeps its token, and returns it.
/// `Err` says why it can't (say, the token comes from an environment variable).
pub type RotateOverlayToken = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;

/// The overlay token as it is now, swapped by a rotate, plus a counter that ticks on each
/// rotate so overlay WebSockets can hang up.
#[derive(Clone)]
pub(crate) struct OverlayToken {
    current: Arc<RwLock<Option<Arc<str>>>>,
    rotated: tokio::sync::watch::Sender<u64>,
    rotate: Option<RotateOverlayToken>,
}

impl OverlayToken {
    pub(crate) fn new(token: Option<String>, rotate: Option<RotateOverlayToken>) -> Self {
        Self {
            current: Arc::new(RwLock::new(token.map(Arc::from))),
            rotated: tokio::sync::watch::channel(0).0,
            rotate,
        }
    }

    pub(crate) fn get(&self) -> Option<Arc<str>> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Wakes when the token is rotated.
    pub(crate) fn watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.rotated.subscribe()
    }
}

impl AppState {
    pub(crate) fn overlay_token_get(&self) -> Reply {
        let token = self
            .overlay_token
            .get()
            .ok_or_else(|| ApiError::not_found("this engine has no overlay token"))?;
        Ok(serde_json::json!({ "token": &*token }))
    }

    pub(crate) fn overlay_token_rotate(&self) -> Reply {
        let ot = &self.overlay_token;
        if ot.get().is_none() {
            return Err(ApiError::not_found("this engine has no overlay token"));
        }
        let rotate = ot.rotate.as_ref().ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_IMPLEMENTED,
                "this engine can't rotate its overlay token",
            )
        })?;
        // Kept first, swapped second: a token that couldn't be saved never goes live.
        let token = rotate().map_err(|why| ApiError::new(StatusCode::CONFLICT, why))?;
        if token.trim().is_empty() {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the new overlay token came back empty",
            ));
        }
        *ot.current.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::from(token.as_str()));
        ot.rotated.send_modify(|n| *n += 1);
        tracing::info!(
            "overlay token rotated: overlay pages and browser sources with the old one stop working"
        );
        self.emit("overlay-token.rotated", serde_json::json!({}));
        Ok(serde_json::json!({ "token": token }))
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::State;
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/overlay-token",
            get(|State(s): State<AppState>| async move { s.overlay_token_get().map(Json) }),
        )
        .route(
            "/overlay-token/rotate",
            post(|State(s): State<AppState>| async move { s.overlay_token_rotate().map(Json) }),
        )
}
