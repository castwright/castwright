// SPDX-License-Identifier: AGPL-3.0-or-later
//! Plugin connections (#235, `docs/plugin-api.md` §4): `plugin.hello`, and the one socket
//! per plugin that said it.
//!
//! A plugin opens `/ws` with its plugin token (an extra token whose id is the plugin's id,
//! [`crate::tokens`]) and sends `plugin.hello {id, version, api, base_url?, provides?}`
//! first. Until some connection of that plugin has said hello, anything else it sends is a
//! 403, and it doesn't get the desk's `hello` snapshot. The engine answers
//! `{api, api_versions, engine: {version}, granted, providing}`, or refuses with 400
//! (params), 403 (not this plugin's token) or 409 (version, provides, grant, state, api, or
//! already connected) and closes the socket.
//!
//! The engine's plugin supervisor reads [`PluginLinks`] to see who's connected, and sends
//! `plugin.shutdown` and hang-ups down the hello'd socket. Nothing here moves a plugin
//! through its states: the supervisor does, from what it sees here.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use castwright_core::plugins::{API_MAJORS, State};
use serde::{Deserialize, Serialize};

use crate::auth::{Role, Who};
use crate::{ApiError, AppState};

/// What a plugin offers on this run: ids from its manifest's `[provides]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelloProvides {
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub docks: Vec<String>,
    #[serde(default)]
    pub actions: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HelloParams {
    id: String,
    version: String,
    api: String,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    provides: HelloProvides,
}

/// An action a connected plugin offers: its manifest entry, with its params schema read
/// from the plugin's folder at hello (#236).
#[derive(Debug, Clone, PartialEq)]
pub struct OfferedAction {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// The params schema, inlined. `None`: it takes no params schema, anything goes.
    pub params: Option<serde_json::Value>,
}

impl OfferedAction {
    /// One entry of `plugins.list`'s and `plugins.actions`' `actions`.
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({ "id": self.id, "name": self.name });
        if let Some(d) = &self.description {
            v["description"] = d.as_str().into();
        }
        if let Some(p) = &self.params {
            v["params"] = p.clone();
        }
        v
    }
}

/// A plugin that said hello and is still connected.
#[derive(Debug, Clone, PartialEq)]
pub struct Connected {
    /// This connection's number; a reconnect gets a new one.
    pub conn: u64,
    pub version: String,
    pub api: String,
    pub base_url: Option<String>,
    pub provides: HelloProvides,
    /// The actions in `provides.actions`, in that order, with their schemas.
    pub actions: Vec<OfferedAction>,
}

/// Why a plugin is being stopped: `plugin.shutdown`'s `reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownReason {
    EngineExit,
    Disabled,
    Restart,
    Revoked,
    Update,
}

impl ShutdownReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EngineExit => "engine-exit",
            Self::Disabled => "disabled",
            Self::Restart => "restart",
            Self::Revoked => "revoked",
            Self::Update => "update",
        }
    }
}

/// What the supervisor asks of a plugin's socket.
#[derive(Debug)]
pub(crate) enum LinkCmd {
    Shutdown {
        reason: ShutdownReason,
        grace: Duration,
    },
    Close,
    /// Sends `plugin.action {call_id, action, params, timeout_ms}` (#236).
    Action {
        call_id: String,
        action: String,
        params: serde_json::Value,
        timeout: Duration,
    },
}

/// What a plugin answered an action call with: its `result`, or its own error.
pub(crate) type CallAnswer = Result<serde_json::Value, ApiError>;

/// An action call waiting for `plugin.action.result`.
struct Pending {
    plugin: String,
    conn: u64,
    tx: tokio::sync::oneshot::Sender<CallAnswer>,
}

struct Link {
    info: Connected,
    tx: tokio::sync::mpsc::UnboundedSender<LinkCmd>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    live: HashMap<String, Link>,
    /// Hellos accepted per plugin, ever: a supervisor that saw `n` and now sees more, with
    /// nobody connected, knows a socket came and went between two looks.
    hellos: HashMap<String, u64>,
    /// Action calls waiting for an answer, by `call_id`.
    calls: HashMap<String, Pending>,
    next_call: u64,
}

/// Every plugin's hello'd connection. Cheap to clone; clones share.
#[derive(Clone, Default)]
pub struct PluginLinks(Arc<Mutex<Inner>>);

impl PluginLinks {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The plugin's connection, if it said hello and is still there.
    pub fn connected(&self, id: &str) -> Option<Connected> {
        self.lock().live.get(id).map(|l| l.info.clone())
    }

    /// How many hellos from this plugin were accepted since the engine started.
    pub fn hellos(&self, id: &str) -> u64 {
        self.lock().hellos.get(id).copied().unwrap_or(0)
    }

    /// Sends `plugin.shutdown {reason, grace_ms}` down its socket. `false`: not connected.
    pub fn shutdown(&self, id: &str, reason: ShutdownReason, grace: Duration) -> bool {
        self.lock()
            .live
            .get(id)
            .is_some_and(|l| l.tx.send(LinkCmd::Shutdown { reason, grace }).is_ok())
    }

    /// Hangs up its socket. `false`: not connected.
    pub fn close(&self, id: &str) -> bool {
        self.lock()
            .live
            .get(id)
            .is_some_and(|l| l.tx.send(LinkCmd::Close).is_ok())
    }

    fn attach(
        &self,
        id: &str,
        mut info: Connected,
    ) -> Result<(u64, tokio::sync::mpsc::UnboundedReceiver<LinkCmd>), ApiError> {
        let mut inner = self.lock();
        if inner.live.contains_key(id) {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!("`{id}` is already connected; one connection per plugin says hello"),
            ));
        }
        inner.next += 1;
        info.conn = inner.next;
        let conn = info.conn;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        inner.live.insert(id.to_string(), Link { info, tx });
        *inner.hellos.entry(id.to_string()).or_default() += 1;
        Ok((conn, rx))
    }

    /// The hello'd socket `conn` closed. Its calls still waiting get nothing: their callers
    /// see the sender gone and answer 504.
    pub(crate) fn detach(&self, id: &str, conn: u64) {
        let mut inner = self.lock();
        if inner.live.get(id).is_some_and(|l| l.info.conn == conn) {
            inner.live.remove(id);
        }
        inner
            .calls
            .retain(|_, c| !(c.plugin == id && c.conn == conn));
    }

    /// Sends `action` down the plugin's socket as a new call and hands back where its answer
    /// will arrive, with the call's id. `None`: the plugin isn't connected.
    pub(crate) fn call(
        &self,
        id: &str,
        action: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Option<(String, tokio::sync::oneshot::Receiver<CallAnswer>)> {
        let mut inner = self.lock();
        inner.next_call += 1;
        let call_id = format!("c-{:x}", inner.next_call);
        let link = inner.live.get(id)?;
        let conn = link.info.conn;
        link.tx
            .send(LinkCmd::Action {
                call_id: call_id.clone(),
                action: action.to_string(),
                params,
                timeout,
            })
            .ok()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        inner.calls.insert(
            call_id.clone(),
            Pending {
                plugin: id.to_string(),
                conn,
                tx,
            },
        );
        Some((call_id, rx))
    }

    /// Forgets a call nobody waits for any more (it timed out).
    pub(crate) fn forget(&self, call_id: &str) {
        self.lock().calls.remove(call_id);
    }

    /// `plugin.action.result` from plugin `id`: hands the answer to the waiting caller.
    /// `false`: no such call of this plugin's is waiting (it was answered, timed out, or
    /// isn't this plugin's).
    pub(crate) fn answer(&self, id: &str, call_id: &str, answer: CallAnswer) -> bool {
        let mut inner = self.lock();
        if !inner.calls.get(call_id).is_some_and(|c| c.plugin == id) {
            return false;
        }
        let Some(c) = inner.calls.remove(call_id) else {
            return false;
        };
        c.tx.send(answer).is_ok()
    }
}

/// `http://127.0.0.1:<port>`, `http://[::1]:<port>` or `http://localhost:<port>`, with an
/// optional trailing `/`: the only base URLs v1 takes.
fn loopback_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !h.ends_with(':') => (h, Some(p)),
        _ => (rest, None),
    };
    let port_ok =
        port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()));
    port_ok && matches!(host, "127.0.0.1" | "[::1]" | "localhost")
}

fn conflict(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, message)
}

/// A hello the engine took: its answer, and the socket's link to the supervisor.
pub(crate) struct Accepted {
    pub(crate) id: String,
    pub(crate) conn: u64,
    pub(crate) rx: tokio::sync::mpsc::UnboundedReceiver<LinkCmd>,
    pub(crate) answer: serde_json::Value,
}

impl AppState {
    /// The plugin a role's token belongs to: an extra token whose id is a plugin with a
    /// readable manifest. Such a token has to say `plugin.hello` before anything else.
    pub(crate) fn plugin_of(&self, role: &Role) -> Option<String> {
        let id = role.owner()?;
        let registry = self.plugins.as_ref()?.lock().unwrap();
        registry
            .get(id)
            .filter(|p| p.manifest.is_some())
            .map(|p| p.id.clone())
    }

    /// `plugin.hello`, checked against the manifest, the grant and the token.
    pub(crate) fn plugin_hello(
        &self,
        role: &Role,
        p: serde_json::Value,
    ) -> Result<Accepted, ApiError> {
        let Who::Token { id: token_id, .. } = &role.who else {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "`plugin.hello` needs a plugin token",
            ));
        };
        let p: HelloParams = serde_json::from_value(p)
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
        if p.id != **token_id {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                format!("this token was made for `{token_id}`, not `{}`", p.id),
            ));
        }
        let (answer, info) = {
            let Some(registry) = &self.plugins else {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    format!("`{}` isn't a plugin here", p.id),
                ));
            };
            let registry = registry.lock().unwrap();
            let Some(plugin) = registry.get(&p.id) else {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    format!("`{}` isn't a plugin here", p.id),
                ));
            };
            let Some(m) = &plugin.manifest else {
                return Err(conflict(format!(
                    "`{}`'s manifest is broken: {}",
                    p.id,
                    plugin.reason.as_deref().unwrap_or("see the plugin manager")
                )));
            };
            match plugin.state {
                State::Found => return Err(conflict(format!("`{}` isn't enabled", p.id))),
                State::Invalid | State::NeedsApproval => {
                    return Err(conflict(format!(
                        "`{}` is {}: {}",
                        p.id,
                        plugin.state.as_str(),
                        plugin.reason.as_deref().unwrap_or("see the plugin manager")
                    )));
                }
                _ => {}
            }
            if p.version != m.version {
                return Err(conflict(format!(
                    "this is version {}, but the manifest says {}; rescan the plugins folder",
                    p.version, m.version
                )));
            }
            if !API_MAJORS.contains(&p.api.as_str()) {
                let mut e = conflict(format!(
                    "plugin API {} isn't supported here; this engine speaks {}",
                    p.api,
                    API_MAJORS.join(", ")
                ));
                e.data = Some(serde_json::json!({ "api_versions": API_MAJORS }));
                return Err(e);
            }
            if let Some(url) = &p.base_url
                && !loopback_url(url)
            {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "`base_url` must be http://127.0.0.1, http://[::1] or http://localhost, \
                     with a port",
                ));
            }
            let health = m.run.as_ref().and_then(|r| r.health.as_ref()).is_some();
            let serves = !p.provides.sources.is_empty() || !p.provides.docks.is_empty();
            if p.base_url.is_none() && (serves || health) {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "`base_url` is needed to offer sources or docks, or to be health-checked",
                ));
            }
            let lists = [
                (
                    "sources",
                    &p.provides.sources,
                    m.provides.sources.iter().map(|e| &e.id).collect::<Vec<_>>(),
                    "sources:provide",
                ),
                (
                    "docks",
                    &p.provides.docks,
                    m.provides.docks.iter().map(|e| &e.id).collect(),
                    "docks:provide",
                ),
                (
                    "actions",
                    &p.provides.actions,
                    m.provides.actions.iter().map(|e| &e.id).collect(),
                    "actions:provide",
                ),
            ];
            for (what, asked, has, scope) in lists {
                if let Some(x) = asked.iter().find(|x| !has.contains(x)) {
                    return Err(conflict(format!(
                        "`provides.{what}` names `{x}`, which the manifest doesn't"
                    )));
                }
                if !asked.is_empty() && !plugin.granted.iter().any(|g| g == scope) {
                    return Err(conflict(format!(
                        "offering {what} needs `{scope}`, which wasn't granted"
                    )));
                }
            }
            let actions = crate::actions::offered(&plugin.dir, m, &p.provides.actions)?;
            let answer = serde_json::json!({
                "api": p.api,
                "api_versions": API_MAJORS,
                "engine": { "version": castwright_core::VERSION },
                "granted": plugin.granted,
                "providing": registry.providers().providing(&p.id),
            });
            let info = Connected {
                conn: 0,
                version: p.version.clone(),
                api: p.api.clone(),
                base_url: p.base_url.clone(),
                provides: p.provides.clone(),
                actions,
            };
            (answer, info)
        };
        let (conn, rx) = self.links.attach(&p.id, info)?;
        tracing::info!(plugin = %p.id, version = %p.version, conn, "plugin said hello");
        Ok(Accepted {
            id: p.id,
            conn,
            rx,
            answer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls_are_loopback_only() {
        for good in [
            "http://127.0.0.1:3131",
            "http://127.0.0.1:3131/",
            "http://[::1]:8080",
            "http://localhost:1",
            "http://localhost",
        ] {
            assert!(loopback_url(good), "{good}");
        }
        for bad in [
            "https://127.0.0.1:3131",
            "http://192.168.1.2:3131",
            "http://127.0.0.1:3131/overlay",
            "http://127.0.0.1:",
            "http://127.0.0.1:123456",
            "http://evil.com#@127.0.0.1:1",
            "http://localhost.evil.com:1",
            "http://::1:80",
        ] {
            assert!(!loopback_url(bad), "{bad}");
        }
    }

    #[test]
    fn one_connection_per_plugin() {
        let links = PluginLinks::default();
        let info = Connected {
            conn: 0,
            version: "1.0.0".into(),
            api: "1".into(),
            base_url: None,
            provides: HelloProvides::default(),
            actions: Vec::new(),
        };
        let (a, mut rx) = links.attach("echo", info.clone()).unwrap();
        assert_eq!(links.attach("echo", info.clone()).unwrap_err().code, 409);
        assert_eq!(links.connected("echo").unwrap().conn, a);
        assert!(links.shutdown("echo", ShutdownReason::Restart, Duration::from_secs(2)));
        assert!(matches!(
            rx.try_recv(),
            Ok(LinkCmd::Shutdown {
                reason: ShutdownReason::Restart,
                ..
            })
        ));
        // A stale detach (an old connection) leaves the current one alone.
        links.detach("echo", a + 100);
        assert!(links.connected("echo").is_some());
        links.detach("echo", a);
        assert!(links.connected("echo").is_none());
        assert!(!links.close("echo"));
        let (b, _rx) = links.attach("echo", info).unwrap();
        assert!(b > a);
        assert_eq!(links.hellos("echo"), 2);
    }
}
