// SPDX-License-Identifier: AGPL-3.0-or-later
//! The plugins the engine found (#234, `docs/plugin-api.md` §6), read-only for now:
//!
//! - `GET /plugins` and `plugins.list` → `{"plugins": [...]}`: each plugin's state, grant
//!   and manifest details ([`castwright_core::plugins::Plugin::to_json`]).
//! - `POST /plugins/rescan` and `plugins.rescan`: read the plugins folder again, then
//!   answer like `plugins.list`. Each plugin whose state changed goes out as `plugin.state`.
//!
//! All `admin`. Without a registry (an engine with no plugins folder) the list is empty.
//! Enabling, granting and the rest of `plugins.*` come with #236.

use crate::{ApiError, AppState, Reply};

impl AppState {
    pub(crate) fn plugins_list(&self) -> Reply {
        Ok(match &self.plugins {
            Some(r) => r.lock().unwrap().list_json(),
            None => serde_json::json!({ "plugins": [] }),
        })
    }

    /// Reading the folder touches the disk: off the async workers.
    pub(crate) async fn plugins_rescan(&self) -> Reply {
        let Some(r) = self.plugins.clone() else {
            return self.plugins_list();
        };
        let (list, changes) = tokio::task::spawn_blocking(move || {
            let mut r = r.lock().unwrap();
            let changes = r.rescan();
            (r.list_json(), changes)
        })
        .await
        .map_err(|e| {
            ApiError::new(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("rescan stopped: {e}"),
            )
        })?;
        for c in changes {
            self.emit("plugin.state", c.to_json());
        }
        Ok(list)
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::State;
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
