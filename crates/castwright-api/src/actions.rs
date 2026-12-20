// SPDX-License-Identifier: AGPL-3.0-or-later
//! Plugin actions (#236, `docs/plugin-api.md` §7): something a plugin does when asked.
//!
//! - `plugins.invoke {plugin, action, params?}` / `POST /plugins/{id}/actions/{action}` (the
//!   params as the body), scope `actions:invoke`. The engine checks `params` against the
//!   action's params schema (read from the plugin's folder at `plugin.hello`), sends the
//!   plugin `plugin.action {call_id, action, params, timeout_ms}` down its own socket, and
//!   waits up to [`TIMEOUT`] for `plugin.action.result`. It answers `{result}` as the plugin
//!   sent it, or the plugin's own error. 400: params don't fit (the plugin never sees
//!   them). 404: no such plugin, or it doesn't offer that action right now. 503: it isn't
//!   running. 504: no answer in time, or it hung up mid-call; a late answer is dropped.
//! - `plugin.action.result {call_id, result | error}`, scope `actions:provide`: the plugin's
//!   answer. Answered `{}`, also for a call that's no longer waiting (with a log line).
//! - `plugins.actions` / `GET /actions`, scope `actions:invoke`: running plugins that offer
//!   actions, and those actions with their params schemas. What a Stream Deck key's property
//!   inspector needs, without `plugins.list`'s `admin`.

use std::path::{Component, Path};
use std::time::Duration;

use axum::http::StatusCode;
use castwright_core::plugins::Manifest;
use serde::Deserialize;

use crate::auth::Role;
use crate::plugin_links::OfferedAction;
use crate::{ApiError, AppState, Reply};

/// A call on its way: its id, and where its answer will arrive.
pub(crate) type Call = (
    String,
    tokio::sync::oneshot::Receiver<crate::plugin_links::CallAnswer>,
);

/// How long `plugins.invoke` waits for the plugin.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// A params schema file bigger than this is refused at hello.
const MAX_SCHEMA: u64 = 64 * 1024;

/// Schema `$ref`s never leave the file: no disk, no network.
struct NoLoader;

impl boon::UrlLoader for NoLoader {
    fn load(&self, url: &str) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        Err(format!("`{url}`: a params schema can't $ref outside itself").into())
    }
}

/// Compiles `schema` and checks `value` against it. `Err` says what's wrong, for a person.
fn check(schema: &serde_json::Value, value: Option<&serde_json::Value>) -> Result<(), String> {
    const AT: &str = "http://plugin.invalid/params.schema.json";
    let mut c = boon::Compiler::new();
    c.use_loader(Box::new(NoLoader));
    let mut schemas = boon::Schemas::new();
    c.add_resource(AT, schema.clone())
        .map_err(|e| e.to_string())?;
    let at = c.compile(AT, &mut schemas).map_err(|e| e.to_string())?;
    match value {
        Some(v) => schemas.validate(v, at).map_err(|e| format!("{e:#}")),
        None => Ok(()),
    }
}

/// The actions a hello offers, with their params schemas read from the plugin's folder.
/// A schema that's missing, unreadable, outside the folder or not a schema refuses the
/// hello (409): the manager shows why, instead of every call failing later.
pub(crate) fn offered(
    dir: &Path,
    m: &Manifest,
    asked: &[String],
) -> Result<Vec<OfferedAction>, ApiError> {
    let refuse = |id: &str, why: String| {
        ApiError::new(
            StatusCode::CONFLICT,
            format!("action `{id}`'s params schema {why}"),
        )
    };
    let mut out = Vec::new();
    for id in asked {
        let Some(a) = m.provides.actions.iter().find(|a| &a.id == id) else {
            continue;
        };
        let params = match &a.params {
            None => None,
            Some(rel) => {
                let rel_path = Path::new(rel);
                if rel_path
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
                {
                    return Err(refuse(id, "must be inside the plugin's folder".into()));
                }
                let file = dir.join(rel_path);
                let meta = std::fs::metadata(&file)
                    .map_err(|e| refuse(id, format!("({rel}) can't be read: {}", e.kind())))?;
                if meta.len() > MAX_SCHEMA {
                    return Err(refuse(
                        id,
                        format!("({rel}) is bigger than {} KiB", MAX_SCHEMA / 1024),
                    ));
                }
                let text = std::fs::read_to_string(&file)
                    .map_err(|e| refuse(id, format!("({rel}) can't be read: {}", e.kind())))?;
                let schema: serde_json::Value = serde_json::from_str(&text)
                    .map_err(|e| refuse(id, format!("({rel}) isn't JSON: {e}")))?;
                check(&schema, None)
                    .map_err(|e| refuse(id, format!("({rel}) isn't a JSON Schema: {e}")))?;
                Some(schema)
            }
        };
        out.push(OfferedAction {
            id: a.id.clone(),
            name: a.name.clone(),
            description: a.description.clone(),
            params,
        });
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InvokeParams {
    pub(crate) plugin: String,
    pub(crate) action: String,
    #[serde(default)]
    pub(crate) params: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResultError {
    code: u16,
    message: String,
    #[serde(default)]
    data: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResultParams {
    call_id: String,
    #[serde(default)]
    result: Option<serde_json::Value>,
    #[serde(default)]
    error: Option<ResultError>,
}

/// A plugin's message is for a person, but it's still the plugin's: keep it short.
fn clip(s: &str) -> String {
    const MAX: usize = 500;
    match s.char_indices().nth(MAX) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

impl AppState {
    /// `plugins.invoke`: check, forward, wait.
    pub(crate) async fn plugins_invoke(&self, p: InvokeParams) -> Reply {
        let InvokeParams {
            plugin,
            action,
            params,
        } = p;
        let params = params.unwrap_or_else(|| serde_json::json!({}));
        let call = self.action_send(&plugin, &action, params, None)?;
        self.action_wait(&plugin, &action, call).await
    }

    /// Checks a call and sends it down the plugin's socket: what `plugins.invoke` and the
    /// event rules (#683) share. 404: no such plugin, or it doesn't offer `action` right now.
    /// 503: it isn't running. 400: `params` don't fit the action's schema.
    pub(crate) fn action_send(
        &self,
        plugin: &str,
        action: &str,
        params: serde_json::Value,
        trigger: Option<serde_json::Value>,
    ) -> Result<Call, ApiError> {
        let known = self
            .plugins
            .as_ref()
            .is_some_and(|r| r.lock().unwrap().get(plugin).is_some());
        if !known {
            return Err(ApiError::not_found(format!("no plugin `{plugin}`")));
        }
        let Some(c) = self.links.connected(plugin) else {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("`{plugin}` isn't running"),
            ));
        };
        let Some(a) = c.actions.iter().find(|a| a.id == action) else {
            return Err(ApiError::not_found(format!(
                "`{plugin}` doesn't offer `{action}` right now"
            )));
        };
        if let Some(schema) = &a.params {
            check(schema, Some(&params)).map_err(|e| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    format!("params don't fit `{action}`: {e}"),
                )
            })?;
        }
        self.links
            .call(plugin, action, params, TIMEOUT, trigger)
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("`{plugin}` isn't running"),
                )
            })
    }

    /// Waits up to [`TIMEOUT`] for a sent call's answer. 504: none in time, or the plugin hung
    /// up mid-call; a late answer is dropped.
    pub(crate) async fn action_wait(&self, plugin: &str, action: &str, call: Call) -> Reply {
        let (call_id, rx) = call;
        match tokio::time::timeout(TIMEOUT, rx).await {
            Ok(Ok(Ok(result))) => Ok(serde_json::json!({ "result": result })),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(_)) => Err(ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                format!("`{plugin}` disconnected before answering `{action}`"),
            )),
            Err(_) => {
                self.links.forget(&call_id);
                tracing::warn!(plugin = %plugin, action = %action, call_id = %call_id, "action call timed out");
                Err(ApiError::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    format!(
                        "`{plugin}` didn't answer `{action}` in {} s",
                        TIMEOUT.as_secs()
                    ),
                ))
            }
        }
    }

    /// `plugin.action.result`: a plugin's answer to one of its calls.
    pub(crate) fn plugin_action_result(&self, p: serde_json::Value, role: &Role) -> Reply {
        let Some(id) = role.owner() else {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "`plugin.action.result` is for a plugin's own token",
            ));
        };
        let p: ResultParams = serde_json::from_value(p)
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
        let answer = match (p.result, p.error) {
            (Some(_), Some(_)) => {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "send `result` or `error`, not both",
                ));
            }
            (_, Some(e)) => {
                // Only an error code passes through; anything else is the plugin's fault.
                let code = StatusCode::from_u16(e.code)
                    .ok()
                    .filter(|c| c.is_client_error() || c.is_server_error())
                    .unwrap_or(StatusCode::BAD_GATEWAY);
                let mut err = ApiError::new(code, clip(&e.message));
                err.data = e.data;
                Err(err)
            }
            (r, None) => Ok(r.unwrap_or(serde_json::Value::Null)),
        };
        if !self.links.answer(id, &p.call_id, answer) {
            tracing::warn!(plugin = %id, call_id = %p.call_id, "action result for no waiting call; dropped");
        }
        Ok(serde_json::json!({}))
    }

    /// `plugins.actions`: running plugins' actions, nothing else about them.
    pub(crate) fn plugins_actions(&self) -> Reply {
        let mut out = Vec::new();
        if let Some(r) = &self.plugins {
            let r = r.lock().unwrap();
            for p in r.plugins() {
                let Some(m) = &p.manifest else { continue };
                let Some(c) = self.links.connected(&p.id) else {
                    continue;
                };
                if c.actions.is_empty() {
                    continue;
                }
                out.push(serde_json::json!({
                    "id": p.id,
                    "name": m.name,
                    "actions": c.actions.iter().map(OfferedAction::to_json).collect::<Vec<_>>(),
                }));
            }
        }
        Ok(serde_json::json!({ "plugins": out }))
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::body::Bytes;
    use axum::extract::{Path as UrlPath, State};
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/actions",
            get(|State(s): State<AppState>| async move { s.plugins_actions().map(Json) }),
        )
        .route(
            "/plugins/{id}/actions/{action}",
            post(
                |State(s): State<AppState>,
                 UrlPath((plugin, action)): UrlPath<(String, String)>,
                 body: Bytes| async move {
                    let params =
                        if body.iter().all(u8::is_ascii_whitespace) {
                            None
                        } else {
                            Some(serde_json::from_slice(&body).map_err(|e| {
                                ApiError::new(StatusCode::BAD_REQUEST, e.to_string())
                            })?)
                        };
                    s.plugins_invoke(InvokeParams {
                        plugin,
                        action,
                        params,
                    })
                    .await
                    .map(Json)
                },
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemas_check_and_stay_inside() {
        let s = serde_json::json!({
            "type": "object", "required": ["text"],
            "properties": { "text": { "type": "string", "maxLength": 5 } }
        });
        assert!(check(&s, Some(&serde_json::json!({ "text": "hi" }))).is_ok());
        assert!(check(&s, Some(&serde_json::json!({ "text": "too long" }))).is_err());
        assert!(check(&s, Some(&serde_json::json!({}))).is_err());
        let outside = serde_json::json!({ "$ref": "file:///etc/passwd" });
        assert!(check(&outside, None).is_err());
        let not_a_schema = serde_json::json!({ "type": 7 });
        assert!(check(&not_a_schema, None).is_err());
    }

    #[test]
    fn long_messages_are_clipped() {
        assert_eq!(clip("short"), "short");
        assert_eq!(clip(&"x".repeat(600)).chars().count(), 501);
    }
}
