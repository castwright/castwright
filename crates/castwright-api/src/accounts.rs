// SPDX-License-Identifier: AGPL-3.0-or-later
//! Platform sign-in from the API (castwright/castwright#270; YouTube #272), so a desk's **Sign in** button
//! works without the engine's command line.
//!
//! ```text
//! POST /accounts/{platform}/sign-in   (WS accounts.sign-in {platform})
//! ← {"platform": "twitch", "state": "waiting", "user_code": "ABCD-EFGH",
//!    "verification_uri": "https://www.twitch.tv/activate", "expires_in": 1800}
//! POST /accounts/{platform}/cancel    (WS accounts.cancel {platform})
//! ← {"platform": "twitch", "cancelled": true}
//! event accounts: {"platform": "twitch", "state": "waiting" | "signed_in" | "expired" |
//!                  "denied" | "cancelled" | "error", "message": "…"}
//! ```
//!
//! The engine runs the platform's device-code flow: it asks for a code, answers with what the
//! person needs to approve it, and polls for the token itself. The token goes into the
//! engine's keyring and never into a reply or an event. Starting again while a sign-in waits
//! answers with the same code, so two desks show the same screen. Where the account stands
//! (signed in, the account name, the granted scopes) is in `status.platforms.<platform>`.
//!
//! `{platform}` is `twitch` or `youtube`. YouTube uses Google's flow for "TVs and Limited
//! Input devices", which needs that type of OAuth client on the engine; without one the call
//! is a 400 that says what to set up (`docs/youtube-sign-in.md`).
//!
//! Only the full API token reaches these: the overlay token gets 403 ([`crate::auth`]).

use std::sync::Arc;

use axum::http::StatusCode;
use serde::Deserialize;

use crate::{ApiError, AppState, Event, Reply};

/// Where a sign-in's progress goes: each value is an `accounts` event's data.
pub type Progress = Arc<dyn Fn(serde_json::Value) + Send + Sync>;

/// Why a sign-in couldn't start or be cancelled.
#[derive(Debug, Clone, PartialEq)]
pub enum AccountError {
    /// The request can't work: an unknown platform, no client ID to sign in with, a platform
    /// that can't sign in this way. 400.
    Refused(String),
    /// The platform didn't give a code: the network, or its own error. 502.
    Platform(String),
}

/// Platform sign-ins. The engine implements it over the platforms' device-code flows.
pub trait Accounts: Send + Sync {
    /// Start a sign-in for `platform` and return what to show: `{platform, state: "waiting",
    /// user_code, verification_uri, expires_in}`. Blocks while the platform hands out a code;
    /// the waiting for approval happens elsewhere and reports through `progress`.
    fn sign_in(
        &self,
        platform: &str,
        progress: Progress,
    ) -> Result<serde_json::Value, AccountError>;
    /// Stop a waiting sign-in: `{platform, cancelled: bool}` (false when none was waiting).
    fn cancel(&self, platform: &str) -> Result<serde_json::Value, AccountError>;
}

/// `accounts.sign-in` and `accounts.cancel`'s params.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlatformParams {
    pub platform: String,
}

fn api_error(e: AccountError) -> ApiError {
    match e {
        AccountError::Refused(m) => ApiError::new(StatusCode::BAD_REQUEST, m),
        AccountError::Platform(m) => ApiError::new(StatusCode::BAD_GATEWAY, m),
    }
}

impl AppState {
    fn accounts(&self) -> Result<Arc<dyn Accounts>, ApiError> {
        self.accounts
            .clone()
            .ok_or_else(|| ApiError::not_found("this engine can't sign in to platforms"))
    }

    /// Start a sign-in. Its progress is announced as `accounts` events to every client.
    pub(crate) async fn account_sign_in(&self, platform: String) -> Reply {
        let a = self.accounts()?;
        let tx = self.events.clone();
        let progress: Progress = Arc::new(move |data| {
            let _ = tx.send(Event {
                event: "accounts",
                data,
            });
        });
        tokio::task::spawn_blocking(move || a.sign_in(&platform, progress))
            .await
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(api_error)
    }

    pub(crate) async fn account_cancel(&self, platform: String) -> Reply {
        let a = self.accounts()?;
        tokio::task::spawn_blocking(move || a.cancel(&platform))
            .await
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(api_error)
    }
}

/// The HTTP routes, merged into the native router.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{Path, State};
    use axum::routing::post;
    axum::Router::new()
        .route(
            "/accounts/{platform}/sign-in",
            post(
                |State(s): State<AppState>, Path(p): Path<String>| async move {
                    s.account_sign_in(p).await.map(Json)
                },
            ),
        )
        .route(
            "/accounts/{platform}/cancel",
            post(
                |State(s): State<AppState>, Path(p): Path<String>| async move {
                    s.account_cancel(p).await.map(Json)
                },
            ),
        )
}
