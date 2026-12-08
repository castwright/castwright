// SPDX-License-Identifier: AGPL-3.0-or-later
//! The API token. Clients send it as `Authorization: Bearer <token>`, or as `?token=<token>`
//! where they can't set headers (a browser's WebSocket). `/health` and the control page itself
//! are open; the page reads the token from its URL fragment, which browsers never send. So
//! are the overlay pages' scripts and stylesheets (`/overlays/assets/`): built in, the same
//! for everyone, no secrets. And a theme's own fonts and images (`/themes/<id>/fonts/…`,
//! `/themes/<id>/images/…`, #177), which a stylesheet fetches without the token.
//!
//! **The overlay token** (#215) is a second, read-only token for overlay pages and browser
//! sources. It reads stream events (`GET /stream-events`, `GET /stream-events/totals`), on-air
//! data (`GET /data`, `GET /data/{key}`) and the active theme's stylesheet
//! (`GET /themes/active.css`, so overlay pages wear the streamer's look), loads the overlay
//! pages themselves (`GET /overlays/<name>`, [`crate::overlays`]), and watches events,
//! data and theme changes over `/ws`; anything else is refused
//! with 403. So a leaked overlay URL can't switch scenes or go live, or fetch a token
//! (`GET /overlay-token` is for the API token only, [`crate::overlay_token`]). Rotating it
//! (`POST /overlay-token/rotate`) makes the old one fail here at once. A viewer's message text
//! only reaches an overlay that asks for it with `messages=1`.

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::{ApiError, AppState};

fn is_open(path: &str) -> bool {
    path == "/health"
        || path == "/"
        || path.starts_with("/ui/")
        || path.starts_with("/overlays/assets/")
        || theme_asset(path)
}

/// `/themes/<id>/fonts/<file>` or `/themes/<id>/images/<file>`: a theme's own fonts and
/// images (#177). Open because a stylesheet's `url()` and `@font-face` can't carry the token;
/// they're fonts and pictures the streamer chose to wear on stream, no secrets.
fn theme_asset(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/themes/") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    parts.len() == 3
        && castwright_core::theme_pack::FOLDERS.contains(&parts[1])
        && !parts.iter().any(|p| p.is_empty())
}

/// The token a request carries, if any.
fn presented(req: &Request) -> Option<&str> {
    let bearer = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    bearer.or_else(|| {
        req.uri()
            .query()?
            .split('&')
            .find_map(|kv| kv.strip_prefix("token="))
    })
}

/// Compare without stopping at the first difference, so timing doesn't leak the token.
pub(crate) fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// Who a request is from, as far as the API cares. Handlers read it from the request's
/// extensions; a request with none is [`Role::Full`] (no token configured, or an open path).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Role {
    /// The API token: everything.
    #[default]
    Full,
    /// The overlay token: stream events and on-air data, read-only. `messages`: the overlay
    /// asked for viewers' message text (`messages=1`).
    Overlay { messages: bool },
}

impl Role {
    pub(crate) fn of(ext: &axum::http::Extensions) -> Self {
        ext.get::<Role>().copied().unwrap_or_default()
    }

    pub(crate) fn is_overlay(self) -> bool {
        matches!(self, Role::Overlay { .. })
    }
}

/// What the overlay token may reach: reads of stream events and data, and the WebSocket
/// (whose methods are checked again there).
fn overlay_may(req: &Request) -> bool {
    let path = req.uri().path();
    req.method() == axum::http::Method::GET
        && (path == "/stream-events"
            || path == "/stream-events/totals"
            || path == "/goals"
            || path == "/credits"
            || path == "/data"
            || path.starts_with("/data/")
            || path == "/themes/active.css"
            || path == "/overlays"
            || path.starts_with("/overlays/")
            || path == "/ws")
}

fn query_flag(req: &Request, name: &str) -> bool {
    req.uri().query().is_some_and(|q| {
        q.split('&')
            .any(|kv| kv == format!("{name}=1") || kv == format!("{name}=true"))
    })
}

pub(crate) async fn require_token(
    State(s): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(want) = &s.token else {
        return next.run(req).await;
    };
    if is_open(req.uri().path()) || presented(&req).is_some_and(|t| same(t, want)) {
        return next.run(req).await;
    }
    if let Some(overlay) = s.overlay_token.get()
        && presented(&req).is_some_and(|t| same(t, &overlay))
    {
        if !overlay_may(&req) {
            return ApiError::new(
                StatusCode::FORBIDDEN,
                "the overlay token can only read stream events and on-air data",
            )
            .into_response();
        }
        let messages = query_flag(&req, "messages");
        req.extensions_mut().insert(Role::Overlay { messages });
        return next.run(req).await;
    }
    ApiError::new(StatusCode::UNAUTHORIZED, "missing or wrong API token").into_response()
}

#[cfg(test)]
mod tests {
    use super::same;

    #[test]
    fn tokens_compare_exactly() {
        assert!(same("abc123", "abc123"));
        assert!(!same("abc123", "abc124"));
        assert!(!same("abc", "abc123"));
        assert!(!same("", "x"));
    }
}
