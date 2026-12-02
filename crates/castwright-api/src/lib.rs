// SPDX-License-Identifier: AGPL-3.0-or-later
//! Castwright's control API. For now a health endpoint; the native WebSocket API
//! (castwright/castwright#44) and the obs-websocket subset (#45) land here.

use std::sync::Arc;

use axum::{Json, Router, routing::get};
use castwright_core::Health;

/// Produces the current `/status` document: units, their states, stats.
pub type StatusFn = Arc<dyn Fn() -> serde_json::Value + Send + Sync>;

/// The engine's HTTP router with nothing to report beyond health.
pub fn router() -> Router {
    router_with_status(Arc::new(|| serde_json::json!({ "units": {} })))
}

/// The engine's HTTP router, with `/status` answered by `status`.
pub fn router_with_status(status: StatusFn) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/status", get(move || async move { Json(status()) }))
}

async fn health() -> Json<Health> {
    Json(Health::ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[tokio::test]
    async fn health_returns_ok_and_version() {
        let res = router()
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "ok");
        assert_eq!(json["version"], castwright_core::VERSION);
    }

    #[tokio::test]
    async fn status_serves_what_the_engine_reports() {
        let res = router_with_status(Arc::new(
            || serde_json::json!({"units": {"bars": {"state": "live"}}}),
        ))
        .oneshot(Request::get("/status").body(Body::empty()).unwrap())
        .await
        .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["units"]["bars"]["state"], "live");
    }

    #[tokio::test]
    async fn unknown_route_is_404() {
        let res = router()
            .oneshot(Request::get("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }
}
