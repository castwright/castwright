// SPDX-License-Identifier: AGPL-3.0-or-later
//! The API token. Clients send it as `Authorization: Bearer <token>`, or as `?token=<token>`
//! where they can't set headers (a browser's WebSocket). `/health` and the control page itself
//! are open; the page reads the token from its URL fragment, which browsers never send.

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::{ApiError, AppState};

fn is_open(path: &str) -> bool {
    path == "/health" || path == "/" || path.starts_with("/ui/")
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

pub(crate) async fn require_token(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let Some(want) = &s.token else {
        return next.run(req).await;
    };
    if is_open(req.uri().path()) || presented(&req).is_some_and(|t| same(t, want)) {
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
