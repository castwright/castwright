// SPDX-License-Identifier: AGPL-3.0-or-later
//! Castwright's control API: health, status and program-scene switching over HTTP. The native
//! WebSocket API (castwright/castwright#44) and the obs-websocket subset (#45) land here too.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use castwright_core::Health;
use serde::Deserialize;

/// Produces the current `/status` document: units, their states, stats.
pub type StatusFn = Arc<dyn Fn() -> serde_json::Value + Send + Sync>;

/// The program: which scene is on, and switching it. The engine implements this over the
/// compositor; tests use a fake.
pub trait Program: Send + Sync {
    fn scenes(&self) -> Vec<String>;
    fn current(&self) -> String;
    fn switch(&self, scene: &str, transition: Transition) -> Result<(), SwitchError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransitionKind {
    Cut,
    Fade,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Cut,
    Fade { duration_ms: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchError {
    UnknownScene(String),
}

#[derive(Debug, Deserialize)]
struct SwitchRequest {
    scene: String,
    #[serde(default = "cut")]
    transition: TransitionKind,
    #[serde(default = "default_fade_ms")]
    duration_ms: u32,
}

fn cut() -> TransitionKind {
    TransitionKind::Cut
}
fn default_fade_ms() -> u32 {
    300
}

#[derive(Clone)]
struct AppState {
    status: StatusFn,
    program: Option<Arc<dyn Program>>,
}

/// The engine's HTTP router with nothing to report beyond health.
pub fn router() -> Router {
    router_with(Arc::new(|| serde_json::json!({ "units": {} })), None)
}

/// The engine's HTTP router, with `/status` answered by `status`.
pub fn router_with_status(status: StatusFn) -> Router {
    router_with(status, None)
}

/// The full router: health, status, and — when the engine has a program — scene switching.
pub fn router_with(status: StatusFn, program: Option<Arc<dyn Program>>) -> Router {
    Router::new()
        .route("/health", get(|| async { Json(Health::ok()) }))
        .route(
            "/status",
            get(|State(s): State<AppState>| async move { Json((s.status)()) }),
        )
        .route("/program", get(get_program))
        .route("/program/scene", post(switch_scene))
        .with_state(AppState { status, program })
}

async fn get_program(State(s): State<AppState>) -> Result<Json<serde_json::Value>, StatusCode> {
    let p = s.program.ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(
        serde_json::json!({ "scene": p.current(), "scenes": p.scenes() }),
    ))
}

async fn switch_scene(
    State(s): State<AppState>,
    Json(req): Json<SwitchRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let err = |code, msg: String| (code, Json(serde_json::json!({ "error": msg })));
    let p = s
        .program
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no program running".into()))?;
    let transition = match req.transition {
        TransitionKind::Cut => Transition::Cut,
        TransitionKind::Fade => Transition::Fade {
            duration_ms: req.duration_ms.min(10_000),
        },
    };
    p.switch(&req.scene, transition).map_err(|e| match e {
        SwitchError::UnknownScene(name) => err(StatusCode::NOT_FOUND, format!("no scene `{name}`")),
    })?;
    Ok(Json(serde_json::json!({ "scene": p.current() })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::sync::Mutex;
    use tower::ServiceExt;

    #[derive(Default)]
    struct FakeProgram {
        current: Mutex<String>,
        last: Mutex<Option<Transition>>,
    }

    impl Program for FakeProgram {
        fn scenes(&self) -> Vec<String> {
            vec!["scope".into(), "overhead".into()]
        }
        fn current(&self) -> String {
            self.current.lock().unwrap().clone()
        }
        fn switch(&self, scene: &str, t: Transition) -> Result<(), SwitchError> {
            if !self.scenes().iter().any(|s| s == scene) {
                return Err(SwitchError::UnknownScene(scene.into()));
            }
            *self.current.lock().unwrap() = scene.into();
            *self.last.lock().unwrap() = Some(t);
            Ok(())
        }
    }

    async fn call(app: Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
        )
    }

    fn post(path: &str, json: serde_json::Value) -> Request<Body> {
        Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(json.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn health_returns_ok_and_version() {
        let (code, json) = call(
            router(),
            Request::get("/health").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        assert_eq!(json["version"], castwright_core::VERSION);
    }

    #[tokio::test]
    async fn status_serves_what_the_engine_reports() {
        let app = router_with_status(Arc::new(
            || serde_json::json!({"units": {"bars": {"state": "live"}}}),
        ));
        let (code, json) = call(app, Request::get("/status").body(Body::empty()).unwrap()).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["units"]["bars"]["state"], "live");
    }

    #[tokio::test]
    async fn program_reports_and_switches_scenes() {
        let prog = Arc::new(FakeProgram {
            current: Mutex::new("scope".into()),
            ..Default::default()
        });
        let app = || router_with(Arc::new(|| serde_json::json!({})), Some(prog.clone()));

        let (code, json) = call(app(), Request::get("/program").body(Body::empty()).unwrap()).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            json,
            serde_json::json!({"scene": "scope", "scenes": ["scope", "overhead"]})
        );

        let (code, json) = call(
            app(),
            post(
                "/program/scene",
                serde_json::json!({"scene": "overhead", "transition": "fade", "duration_ms": 500}),
            ),
        )
        .await;
        assert_eq!(
            (code, json),
            (StatusCode::OK, serde_json::json!({"scene": "overhead"}))
        );
        assert_eq!(
            *prog.last.lock().unwrap(),
            Some(Transition::Fade { duration_ms: 500 })
        );

        let (code, _) = call(
            app(),
            post("/program/scene", serde_json::json!({"scene": "scope"})),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            *prog.last.lock().unwrap(),
            Some(Transition::Cut),
            "cut by default"
        );
    }

    #[tokio::test]
    async fn unknown_scenes_and_no_program_are_404() {
        let prog = Arc::new(FakeProgram {
            current: Mutex::new("scope".into()),
            ..Default::default()
        });
        let app = router_with(Arc::new(|| serde_json::json!({})), Some(prog));
        let (code, json) = call(
            app,
            post("/program/scene", serde_json::json!({"scene": "nope"})),
        )
        .await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(json["error"], "no scene `nope`");
        let (code, _) = call(
            router(),
            Request::get("/program").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unknown_route_is_404() {
        let (code, _) = call(router(), Request::get("/nope").body(Body::empty()).unwrap()).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
    }
}
