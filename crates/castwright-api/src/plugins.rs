// SPDX-License-Identifier: AGPL-3.0-or-later
//! Managing plugins (#234, #236, `docs/plugin-api.md` §6). All `admin`:
//!
//! - `plugins.list` / `GET /plugins` → `{"plugins": [...]}`: each plugin's state, grant and
//!   manifest details ([`castwright_core::plugins::Plugin::to_json`]). A connected plugin
//!   also carries its `base_url` and what it offers now (`provides`): its sources and docks
//!   with their `plugin://` URLs, and its actions with their params schemas.
//! - `plugins.rescan` / `POST /plugins/rescan`: read the plugins folder again, then answer
//!   like `plugins.list`.
//! - `plugins.enable {id, scopes?}` / `POST /plugins/{id}/enable`: enable it, and with
//!   `scopes` replace its grant (∩ its manifest). Approves what its manifest asks for now,
//!   so a `needs-approval` plugin comes back with what was granted.
//! - `plugins.disable {id}` / `POST /plugins/{id}/disable`: back to `found`, grant kept.
//! - `plugins.grant {id, scopes}` / `POST /plugins/{id}/grant`: replace the grant. A running
//!   plugin restarts with it (the supervisor sees the change).
//! - `plugins.restart {id}` / `POST /plugins/{id}/restart`: through [`PluginControl`] for a
//!   managed plugin (also the way out of `failed`); an attached one gets `plugin.shutdown`
//!   (`restart`) and its socket closed, and reconnects itself.
//! - `plugins.log {id, lines?}` / `GET /plugins/{id}/log?lines=`: the last lines of a
//!   managed plugin's log (200 by default, at most 2000), tokens redacted.
//!
//! These four answer with the plugin's `plugins.list` entry. Each plugin whose state changed
//! goes out as `plugin.state`. Enable, disable and grant are kept in a file of their own
//! ([`crate::Api::with_plugins_file`]), read over the config's `[plugins.*]` at the next
//! start, like `providers.json`, so the scene editor's saves of the config never fight
//! them. Without a registry (no plugins folder) the list is empty and the rest are 404.

use std::collections::BTreeMap;
use std::path::Path;

use axum::http::StatusCode;
use castwright_core::plugins::{Mode, Plugin, PluginConfig, Registry, State, valid_scope};
use serde::{Deserialize, Serialize};

use crate::{ApiError, AppState, Reply};

/// The default and most `plugins.log` lines.
pub const LOG_LINES: usize = 200;
pub const LOG_MAX_LINES: usize = 2000;

/// What the API asks of the engine's plugin supervisor, which this crate can't see.
pub trait PluginControl: Send + Sync {
    /// Starts managed plugin `id` again now. `Err` says why not, for a person.
    fn restart(&self, id: &str) -> Result<(), String>;
    /// The last `lines` lines of plugin `id`'s log, tokens redacted. No log yet: empty.
    fn log(&self, id: &str, lines: usize) -> Result<Vec<String>, String>;
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EnableParams {
    id: String,
    #[serde(default)]
    scopes: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GrantParams {
    id: String,
    scopes: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LogParams {
    id: String,
    #[serde(default)]
    lines: Option<usize>,
}

/// What enable, disable and grant change.
enum Change {
    Enable(Option<Vec<String>>),
    Disable,
    Grant(Vec<String>),
}

/// One `[plugins.<id>]` entry as `plugins.json` keeps it.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    enabled: bool,
    #[serde(default)]
    granted: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

fn internal(message: String) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, message)
}

fn no_plugin(id: &str) -> ApiError {
    ApiError::not_found(format!("no plugin `{id}`"))
}

impl AppState {
    /// One `plugins.list` entry: the registry's, plus what a connected plugin offers now.
    fn plugin_json(&self, r: &Registry, p: &Plugin) -> serde_json::Value {
        let mut v = p.to_json(r.providers());
        let (Some(m), Some(c)) = (&p.manifest, self.links.connected(&p.id)) else {
            return v;
        };
        if let Some(u) = &c.base_url {
            v["base_url"] = u.as_str().into();
        }
        let url = |path: &str| format!("plugin://{}{path}", p.id);
        let sources: Vec<_> = m
            .provides
            .sources
            .iter()
            .filter(|e| c.provides.sources.contains(&e.id))
            .map(|e| {
                let mut s = serde_json::json!({
                    "id": e.id, "name": e.name, "path": e.path, "url": url(&e.path),
                });
                if let Some(size) = e.size {
                    s["size"] = serde_json::json!(size);
                }
                s
            })
            .collect();
        let docks: Vec<_> = m
            .provides
            .docks
            .iter()
            .filter(|e| c.provides.docks.contains(&e.id))
            .map(|e| {
                serde_json::json!({ "id": e.id, "name": e.name, "path": e.path, "url": url(&e.path) })
            })
            .collect();
        let actions: Vec<_> = c.actions.iter().map(|a| a.to_json()).collect();
        v["provides"] =
            serde_json::json!({ "sources": sources, "docks": docks, "actions": actions });
        v
    }

    pub(crate) fn plugins_list(&self) -> Reply {
        Ok(match &self.plugins {
            Some(r) => {
                let r = r.lock().unwrap();
                let list: Vec<_> = r
                    .plugins()
                    .iter()
                    .map(|p| self.plugin_json(&r, p))
                    .collect();
                serde_json::json!({ "plugins": list })
            }
            None => serde_json::json!({ "plugins": [] }),
        })
    }

    fn plugin_entry(&self, id: &str) -> Reply {
        let r = self.plugins.as_ref().ok_or_else(|| no_plugin(id))?;
        let r = r.lock().unwrap();
        let p = r.get(id).ok_or_else(|| no_plugin(id))?;
        Ok(self.plugin_json(&r, p))
    }

    /// The first time a scan finds a renamed plugin under its new id (chatwright, once
    /// duplexchat; [`castwright_core::plugins::RENAMED`]), copies its old data keys
    /// (`plugin.duplexchat.*`) to the new id's (`plugin.chatwright.*`) where those have no
    /// value yet. Copies, never moves: the old keys stay until the alias goes.
    pub(crate) fn copy_renamed_data(&self) {
        let (Some(r), Some(data)) = (&self.plugins, &self.data) else {
            return;
        };
        let found: Vec<(&str, &str)> = {
            let r = r.lock().unwrap_or_else(|e| e.into_inner());
            castwright_core::plugins::RENAMED
                .iter()
                .filter(|(_, new)| {
                    r.plugins()
                        .iter()
                        .any(|p| p.id == *new && p.manifest.is_some())
                })
                .copied()
                .collect()
        };
        let mut done = self.renamed_data.lock().unwrap_or_else(|e| e.into_inner());
        for (old, new) in found {
            if done.insert(new.to_string()) {
                let n = data.copy_missing(&format!("plugin.{old}."), &format!("plugin.{new}."));
                if n > 0 {
                    tracing::info!(
                        from = old,
                        to = new,
                        keys = n,
                        "copied a renamed plugin's data keys"
                    );
                }
            }
        }
    }

    /// Reading the folder touches the disk: off the async workers.
    pub(crate) async fn plugins_rescan(&self) -> Reply {
        let Some(r) = self.plugins.clone() else {
            return self.plugins_list();
        };
        let changes = tokio::task::spawn_blocking(move || r.lock().unwrap().rescan())
            .await
            .map_err(|e| internal(format!("rescan stopped: {e}")))?;
        self.copy_renamed_data();
        for c in changes {
            self.emit("plugin.state", c.to_json());
        }
        self.plugins_list()
    }

    pub(crate) async fn plugins_enable(&self, p: EnableParams) -> Reply {
        self.plugins_change(&p.id, Change::Enable(p.scopes)).await
    }

    pub(crate) async fn plugins_disable(&self, id: &str) -> Reply {
        self.plugins_change(id, Change::Disable).await
    }

    pub(crate) async fn plugins_grant(&self, p: GrantParams) -> Reply {
        self.plugins_change(&p.id, Change::Grant(p.scopes)).await
    }

    /// Enable, disable or grant: the new config, kept, then the registry follows.
    async fn plugins_change(&self, id: &str, change: Change) -> Reply {
        let scopes = match &change {
            Change::Enable(Some(s)) | Change::Grant(s) => Some(s),
            _ => None,
        };
        if let Some(bad) = scopes.into_iter().flatten().find(|s| !valid_scope(s)) {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("`{bad}` isn't a plugin scope"),
            ));
        }
        let r = self.plugins.clone().ok_or_else(|| no_plugin(id))?;
        // An attached plugin's token is the extra token named after it (or after the id it
        // had before a rename).
        let token_id = self.tokens.id_for(id);
        let (config, all) = {
            let r = r.lock().unwrap();
            let p = r.get(id).ok_or_else(|| no_plugin(id))?;
            let Some(m) = &p.manifest else {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    format!(
                        "`{id}`'s manifest is broken: {}",
                        p.reason.as_deref().unwrap_or("see the plugin manager")
                    ),
                ));
            };
            let mut c = r.config(id).cloned().unwrap_or_default();
            match change {
                Change::Enable(scopes) => {
                    c.enabled = true;
                    if let Some(s) = scopes {
                        c.granted = s;
                    }
                    c.asked = Some(m.permissions.clone());
                }
                Change::Disable => c.enabled = false,
                Change::Grant(s) => {
                    c.granted = s;
                    c.asked = Some(m.permissions.clone());
                }
            }
            // What it holds is the grant ∩ its manifest, so keep only that.
            let asked_for = std::mem::take(&mut c.granted);
            for s in asked_for {
                if m.permissions.contains(&s) && !c.granted.contains(&s) {
                    c.granted.push(s);
                }
            }
            if m.mode() == Mode::Attached && c.token.is_none() {
                c.token = token_id;
            }
            let mut all = r.configs().clone();
            // Kept under the id the plugin goes by now (`duplexchat`'s grant as chatwright's).
            all.insert(
                castwright_core::plugins::canonical_plugin_id(id).to_string(),
                c.clone(),
            );
            (c, all)
        };
        if let Some(path) = self.plugins_file.clone() {
            tokio::task::spawn_blocking(move || save(&path, &all))
                .await
                .map_err(|e| internal(format!("saving stopped: {e}")))??;
        }
        let id_owned = id.to_string();
        let changes =
            tokio::task::spawn_blocking(move || r.lock().unwrap().configure(&id_owned, config))
                .await
                .map_err(|e| internal(format!("rescan stopped: {e}")))?;
        self.copy_renamed_data();
        for c in changes {
            self.emit("plugin.state", c.to_json());
        }
        self.plugin_entry(id)
    }

    pub(crate) async fn plugins_restart(&self, id: &str) -> Reply {
        let (mode, state) = {
            let r = self.plugins.as_ref().ok_or_else(|| no_plugin(id))?;
            let r = r.lock().unwrap();
            let p = r.get(id).ok_or_else(|| no_plugin(id))?;
            (p.mode(), p.state)
        };
        if matches!(state, State::Found | State::Invalid | State::NeedsApproval) {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!("`{id}` is {}; enable it first", state.as_str()),
            ));
        }
        match mode {
            Some(Mode::Managed) => {
                let Some(control) = self.plugin_control.get().cloned() else {
                    return Err(ApiError::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "no plugin supervisor is running",
                    ));
                };
                let id_owned = id.to_string();
                tokio::task::spawn_blocking(move || control.restart(&id_owned))
                    .await
                    .map_err(|e| internal(format!("restart stopped: {e}")))?
                    .map_err(|why| ApiError::new(StatusCode::CONFLICT, why))?;
            }
            _ => {
                // Attached: it reconnects by itself.
                let grace = std::time::Duration::from_secs(2);
                if !self
                    .links
                    .shutdown(id, crate::plugin_links::ShutdownReason::Restart, grace)
                {
                    return Err(ApiError::new(
                        StatusCode::CONFLICT,
                        format!("`{id}` is attached and isn't connected; start it yourself"),
                    ));
                }
                self.links.close(id);
            }
        }
        self.plugin_entry(id)
    }

    pub(crate) async fn plugins_log(&self, p: LogParams) -> Reply {
        let lines = p.lines.unwrap_or(LOG_LINES);
        if !(1..=LOG_MAX_LINES).contains(&lines) {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("`lines` must be 1 to {LOG_MAX_LINES}"),
            ));
        }
        let known = self
            .plugins
            .as_ref()
            .is_some_and(|r| r.lock().unwrap().get(&p.id).is_some());
        if !known {
            return Err(no_plugin(&p.id));
        }
        let Some(control) = self.plugin_control.get().cloned() else {
            return Ok(serde_json::json!({ "lines": [] }));
        };
        let id = p.id;
        let lines = tokio::task::spawn_blocking(move || control.log(&id, lines))
            .await
            .map_err(|e| internal(format!("reading the log stopped: {e}")))?
            .map_err(internal)?;
        Ok(serde_json::json!({ "lines": lines }))
    }

    /// Reads entries a past `plugins.enable`/`disable`/`grant` kept in `path` over the
    /// config's. A bad entry is skipped; the problems are returned for the log.
    pub(crate) fn load_plugins(&self, path: &Path) -> Vec<String> {
        let Some(r) = &self.plugins else {
            return Vec::new();
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        let saved: BTreeMap<String, Saved> = match serde_json::from_str(&text) {
            Ok(m) => m,
            Err(e) => return vec![format!("{}: {e}", path.display())],
        };
        let mut problems = Vec::new();
        let mut r = r.lock().unwrap();
        let renamed: Vec<String> = saved
            .keys()
            .filter(|id| {
                let now = castwright_core::plugins::canonical_plugin_id(id);
                now != id.as_str() && saved.contains_key(now)
            })
            .cloned()
            .collect();
        for (id, s) in saved {
            // A renamed plugin's entry under its new id wins over the one under its old id.
            if renamed.contains(&id) {
                continue;
            }
            if !castwright_core::plugins::valid_id(&id) {
                problems.push(format!(
                    "{}: `{id}` isn't a plugin id; skipped",
                    path.display()
                ));
                continue;
            }
            let bad: Vec<&String> = s
                .granted
                .iter()
                .chain(s.asked.iter().flatten())
                .filter(|x| !valid_scope(x))
                .collect();
            if !bad.is_empty() {
                // Half an entry could grant the wrong thing: leave the config's.
                problems.push(format!(
                    "{}: `{id}` has scopes that aren't scopes ({bad:?}); skipped",
                    path.display()
                ));
                continue;
            }
            r.configure(
                &id,
                PluginConfig {
                    enabled: s.enabled,
                    granted: s.granted,
                    asked: s.asked,
                    token: s.token,
                },
            );
        }
        problems
    }
}

/// Every plugin's entry, written whole and atomically.
fn save(path: &Path, all: &BTreeMap<String, PluginConfig>) -> Result<(), ApiError> {
    let fail = |e: std::io::Error| {
        internal(format!(
            "couldn't save the plugins to {}: {e}",
            path.display()
        ))
    };
    let saved: BTreeMap<&str, Saved> = all
        .iter()
        .map(|(id, c)| {
            (
                id.as_str(),
                Saved {
                    enabled: c.enabled,
                    granted: c.granted.clone(),
                    asked: c.asked.clone(),
                    token: c.token.clone(),
                },
            )
        })
        .collect();
    let text = serde_json::to_string_pretty(&saved).map_err(|e| fail(std::io::Error::other(e)))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(fail)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopesBody {
    #[serde(default)]
    scopes: Option<Vec<String>>,
}

/// An optional JSON body: empty is the default.
fn body<T: Default + serde::de::DeserializeOwned>(b: &[u8]) -> Result<T, ApiError> {
    if b.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(b).map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))
}

#[derive(Debug, Default, Deserialize)]
struct LinesQuery {
    lines: Option<usize>,
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::body::Bytes;
    use axum::extract::{Path as UrlPath, Query, State};
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/plugins",
            get(|State(s): State<AppState>| async move { s.plugins_list().map(Json) }),
        )
        .route(
            "/plugins/rescan",
            post(|State(s): State<AppState>| async move { s.plugins_rescan().await.map(Json) }),
        )
        .route(
            "/plugins/{id}/enable",
            post(
                |State(s): State<AppState>, UrlPath(id): UrlPath<String>, b: Bytes| async move {
                    let ScopesBody { scopes } = body(&b)?;
                    s.plugins_enable(EnableParams { id, scopes })
                        .await
                        .map(Json)
                },
            ),
        )
        .route(
            "/plugins/{id}/disable",
            post(
                |State(s): State<AppState>, UrlPath(id): UrlPath<String>| async move {
                    s.plugins_disable(&id).await.map(Json)
                },
            ),
        )
        .route(
            "/plugins/{id}/restart",
            post(
                |State(s): State<AppState>, UrlPath(id): UrlPath<String>| async move {
                    s.plugins_restart(&id).await.map(Json)
                },
            ),
        )
        .route(
            "/plugins/{id}/grant",
            post(
                |State(s): State<AppState>, UrlPath(id): UrlPath<String>, b: Bytes| async move {
                    let ScopesBody { scopes } = body(&b)?;
                    let scopes = scopes.ok_or_else(|| {
                        ApiError::new(StatusCode::BAD_REQUEST, "`scopes` is needed")
                    })?;
                    s.plugins_grant(GrantParams { id, scopes }).await.map(Json)
                },
            ),
        )
        .route(
            "/plugins/{id}/log",
            get(
                |State(s): State<AppState>,
                 UrlPath(id): UrlPath<String>,
                 Query(q): Query<LinesQuery>| async move {
                    s.plugins_log(LogParams { id, lines: q.lines })
                        .await
                        .map(Json)
                },
            ),
        )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use castwright_core::plugins::{MANIFEST, Registry};
    use tower::ServiceExt;

    use crate::{Api, Controls};

    async fn call(app: axum::Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let res = app.oneshot(req).await.unwrap();
        let code = res.status();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (code, serde_json::from_slice(&body).unwrap_or_default())
    }

    #[tokio::test]
    async fn list_and_rescan() {
        let dir = std::env::temp_dir().join(format!("cw-api-plugins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("echo")).unwrap();
        std::fs::write(
            dir.join("echo").join(MANIFEST),
            "id = 'echo'\nname = 'Echo'\nversion = '0.1.0'\napi = '1'\npermissions = []\n",
        )
        .unwrap();
        let (registry, problems) = Registry::from_config(Some(dir.clone()), &toml::Table::new());
        assert!(problems.is_empty());
        let api = Api::new(
            Arc::new(|| serde_json::json!({})),
            Controls {
                plugins: Some(Arc::new(Mutex::new(registry))),
                ..Default::default()
            },
        );
        let mut events = api.state.events.subscribe();

        let (code, json) = call(
            api.router(),
            Request::get("/plugins").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["plugins"][0]["id"], "echo");
        assert_eq!(json["plugins"][0]["state"], "found");
        assert_eq!(json["plugins"][0]["mode"], "attached");

        // Break the manifest; a rescan says so, and announces it.
        std::fs::write(dir.join("echo").join(MANIFEST), "id = 'echo'\napi = '1'\n").unwrap();
        let (code, json) = call(
            api.router(),
            Request::post("/plugins/rescan")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["plugins"][0]["state"], "invalid");
        let e = events.try_recv().unwrap();
        assert_eq!(e.event, "plugin.state");
        assert_eq!(e.data["id"], "echo");
        assert_eq!(e.data["state"], "invalid");

        // Over the WebSocket too.
        let ws = api
            .state
            .handle(
                r#"{"id": 1, "method": "plugins.list"}"#,
                true,
                &crate::auth::Role::admin(),
            )
            .await;
        assert_eq!(ws["result"]["plugins"][0]["state"], "invalid");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_registry_is_an_empty_list() {
        let api = Api::new(Arc::new(|| serde_json::json!({})), Controls::default());
        let (code, json) = call(
            api.router(),
            Request::post("/plugins/rescan")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json, serde_json::json!({ "plugins": [] }));
    }
}
