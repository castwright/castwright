// SPDX-License-Identifier: AGPL-3.0-or-later
//! Tokens. Clients send one as `Authorization: Bearer <token>`, or as `?token=<token>` where
//! they can't set headers (a browser's WebSocket). `/health` and the control page itself are
//! open; the page reads the token from its URL fragment, which browsers never send. So are the
//! overlay pages' scripts and stylesheets (`/overlays/assets/`): built in, the same for
//! everyone, no secrets. And a theme's own fonts and images (`/themes/<id>/fonts/…`,
//! `/themes/<id>/images/…`, #177), which a stylesheet fetches without the token.
//!
//! Every other route needs a token, and the token needs the route's scope
//! ([`crate::scopes`], #233); a WebSocket method's scope is checked in [`crate::ws`]. There
//! are three kinds of token:
//!
//! - **The API token** is `admin`: everything, exactly as before scopes.
//! - **The overlay token** (#215) is `events:read` + `data:read`, for overlay pages and
//!   browser sources. It reads stream events, goals, credits, recaps, on-air data and the active
//!   theme's stylesheet (`GET /themes/active.css`, so overlay pages wear the streamer's look),
//!   loads the overlay pages themselves, and watches events, data and theme changes over
//!   `/ws`. So a leaked overlay URL can't switch scenes or go live, or fetch a token
//!   (`GET /overlay-token` is `admin`, [`crate::overlay_token`]). Rotating it
//!   (`POST /overlay-token/rotate`) makes the old one fail here at once.
//! - **Extra tokens** ([`crate::tokens`]) carry the scopes they were made with.
//!
//! A token without a route's scope gets 403. Any token but the API token reads only on-air
//! data keys (and an extra token its own `plugin.<id>.*` keys too), and a viewer's message
//! text only reaches it when it asks with `messages=1`.

use std::sync::Arc;

use axum::extract::{MatchedPath, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::scopes::{self, Scopes};
use crate::{ApiError, AppState};

pub(crate) fn is_open(path: &str) -> bool {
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

/// Which token a request came with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Who {
    /// The API token, or no token configured, or an open path.
    #[default]
    Api,
    Overlay,
    /// An extra token ([`crate::tokens`]): its id and its hash, to notice a revoke.
    Token {
        id: Arc<str>,
        hash: Arc<str>,
    },
}

/// Who a request is from and what it may do. Handlers read it from the request's extensions;
/// a request with none is the API token ([`Role::admin`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Role {
    pub who: Who,
    pub scopes: Scopes,
    /// It asked for viewers' message text (`messages=1`). The API token always gets it.
    pub messages: bool,
}

impl Default for Role {
    fn default() -> Self {
        Self::admin()
    }
}

impl Role {
    pub(crate) fn admin() -> Self {
        Self {
            who: Who::Api,
            scopes: Scopes::admin(),
            messages: true,
        }
    }

    pub(crate) fn overlay(messages: bool) -> Self {
        Self {
            who: Who::Overlay,
            scopes: Scopes::of([scopes::EVENTS_READ, scopes::DATA_READ]),
            messages,
        }
    }

    pub(crate) fn token(found: crate::tokens::Found, messages: bool) -> Self {
        Self {
            who: Who::Token {
                id: found.id,
                hash: found.hash,
            },
            scopes: found.scopes,
            messages,
        }
    }

    pub(crate) fn of(ext: &axum::http::Extensions) -> Self {
        ext.get::<Role>().cloned().unwrap_or_default()
    }

    pub(crate) fn is_admin(&self) -> bool {
        self.scopes.is_admin()
    }

    pub(crate) fn is_overlay(&self) -> bool {
        self.who == Who::Overlay
    }

    pub(crate) fn allow(&self, need: &str) -> bool {
        self.scopes.allow(need)
    }

    /// Leave viewers' message text out of what this role sees.
    pub(crate) fn hides_messages(&self) -> bool {
        !self.is_admin() && !self.messages
    }

    /// An extra token's id: the plugin id its `data:write:own` writes under.
    pub(crate) fn owner(&self) -> Option<&str> {
        match &self.who {
            Who::Token { id, .. } => Some(id),
            _ => None,
        }
    }

    /// `plugin.<id>.`, the prefix this role's own data keys start with.
    pub(crate) fn own_prefix(&self) -> Option<String> {
        self.owner().map(|id| format!("plugin.{id}."))
    }

    /// Every prefix this role's own data keys may start with: [`Self::own_prefix`], and for
    /// a token made under a renamed plugin's old id, the new id's too
    /// (`plugin.duplexchat.` and `plugin.chatwright.`), so chatwright keeps its old token.
    fn own_prefixes(&self) -> Vec<String> {
        let Some(id) = self.owner() else {
            return Vec::new();
        };
        let now = castwright_core::plugins::canonical_plugin_id(id);
        let mut out = vec![format!("plugin.{id}.")];
        if now != id {
            out.push(format!("plugin.{now}."));
        }
        out
    }

    /// Whether this role may read data key `key`: the API token every key, others on-air
    /// keys and their own.
    pub(crate) fn may_read_key(&self, key: &str, on_air: bool) -> bool {
        self.is_admin()
            || on_air
            || self
                .own_prefixes()
                .iter()
                .any(|prefix| key.starts_with(prefix.as_str()))
    }

    /// Whether this role may write data key `key`.
    pub(crate) fn may_write_key(&self, key: &str) -> bool {
        self.is_admin()
            || (self.allow(scopes::DATA_WRITE_OWN)
                && self
                    .own_prefixes()
                    .iter()
                    .any(|prefix| key.starts_with(prefix.as_str()) && key.len() > prefix.len()))
    }

    /// The 403 for reaching something that needs `need` (`None`: nothing in the table).
    pub(crate) fn refusal(&self, what: &str, need: Option<&str>) -> ApiError {
        let message = match (&self.who, need) {
            (Who::Overlay, _) => {
                format!("the overlay token can only read stream events and on-air data, not {what}")
            }
            (_, Some(need)) => format!("this token doesn't have the `{need}` scope {what} needs"),
            (_, None) => format!("only the API token can reach {what}"),
        };
        ApiError::new(StatusCode::FORBIDDEN, message)
    }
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
    if is_open(req.uri().path()) {
        return next.run(req).await;
    }
    let Some(t) = presented(&req) else {
        return ApiError::new(StatusCode::UNAUTHORIZED, "missing or wrong API token")
            .into_response();
    };
    if same(t, want) {
        return next.run(req).await;
    }
    let messages = query_flag(&req, "messages");
    let role = if s.overlay_token.get().is_some_and(|o| same(t, &o)) {
        Role::overlay(messages)
    } else if let Some(found) = s.tokens.find(t) {
        Role::token(found, messages)
    } else {
        return ApiError::new(StatusCode::UNAUTHORIZED, "missing or wrong API token")
            .into_response();
    };
    let need = req
        .extensions()
        .get::<MatchedPath>()
        .and_then(|p| scopes::route(req.method().as_str(), p.as_str()));
    if !need.is_some_and(|n| role.allow(n)) {
        let what = format!("{} {}", req.method(), req.uri().path());
        return role.refusal(&what, need).into_response();
    }
    req.extensions_mut().insert(role);
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_compare_exactly() {
        assert!(same("abc123", "abc123"));
        assert!(!same("abc123", "abc124"));
        assert!(!same("abc", "abc123"));
        assert!(!same("", "x"));
    }

    fn token(id: &str, scopes: &[&str]) -> Role {
        Role::token(
            crate::tokens::Found {
                id: id.into(),
                hash: "h".into(),
                scopes: Scopes::of(scopes.iter().copied()),
            },
            false,
        )
    }

    #[test]
    fn data_write_own_stays_under_its_prefix() {
        let r = token("duplexchat", &["data:write:own"]);
        assert!(r.may_write_key("plugin.duplexchat.viewers"));
        assert!(!r.may_write_key("plugin.duplexchat."));
        assert!(!r.may_write_key("plugin.duplexchatter.x"));
        assert!(!r.may_write_key("plugin.other.x"));
        assert!(!r.may_write_key("psu.volts"));
        assert!(!token("duplexchat", &["data:read"]).may_write_key("plugin.duplexchat.x"));
        assert!(!Role::overlay(true).may_write_key("plugin..x"));
        assert!(Role::admin().may_write_key("psu.volts"));
    }

    #[test]
    fn reading_data_is_on_air_or_own() {
        let r = token("duplexchat", &["data:read"]);
        assert!(r.may_read_key("plugin.duplexchat.x", false));
        assert!(!r.may_read_key("psu.volts", false));
        assert!(r.may_read_key("psu.volts", true));
        assert!(!Role::overlay(false).may_read_key("plugin.duplexchat.x", false));
        assert!(Role::admin().may_read_key("psu.volts", false));
    }
}
