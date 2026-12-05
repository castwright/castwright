// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stream types on the running engine (§2.16, castwright/castwright#163): which one is active,
//! picking one by title or by id, and what picking one changes.
//!
//! Picking a type off air puts its `scene` on program and makes its `layout` the one the desk
//! shows. **Nothing here changes the scene on air** (live or recording): a title often changes
//! mid-show, so a title match on air changes nothing at all, and an explicit pick on air
//! switches only the desk layout. The operator cuts scenes on air themselves.

use axum::http::StatusCode;
use serde_json::{Value, json};

use castwright_core::model::Id;
use castwright_core::stream_types::StreamType;

use crate::{ApiError, AppState, Reply, Transition};

/// What `stream-type.set` and `POST /stream-type` were asked.
enum Pick {
    /// Match this title.
    Title(String),
    /// This type; `None` clears it.
    Id(Option<String>),
}

fn pick(req: &Value) -> Result<Pick, ApiError> {
    let bad = || {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "expected {\"title\": \"…\"} or {\"id\": \"…\"} (null clears it)",
        )
    };
    if let Some(t) = req.get("title") {
        return t.as_str().map(|t| Pick::Title(t.into())).ok_or_else(bad);
    }
    match req.get("id") {
        Some(Value::Null) => Ok(Pick::Id(None)),
        Some(Value::String(id)) => Ok(Pick::Id(Some(id.clone()))),
        _ => Err(bad()),
    }
}

fn type_json(t: &StreamType) -> Value {
    json!({
        "id": t.id.as_str(),
        "name": t.label(),
        "keywords": t.keywords,
        "scene": t.scene.as_ref().map(Id::as_str),
        "layout": t.layout,
    })
}

impl AppState {
    /// Why nothing may change the scene now: live or recording. `None` when off air.
    fn on_air(&self) -> Option<&'static str> {
        let l = self.live.as_ref()?;
        if l.live_since().is_some() {
            Some("on air")
        } else if l.recording_since().is_some() {
            Some("recording")
        } else {
            None
        }
    }

    fn active_type(&self) -> Option<String> {
        self.stream_type.lock().unwrap().clone()
    }

    /// The types in the config, the active one, and the desk layout key it names (`null`:
    /// the profile's own).
    pub(crate) fn get_stream_type(&self) -> Reply {
        let c = self.editor()?.config();
        let active = self
            .active_type()
            .and_then(|id| c.stream_type(&Id::new(id)).cloned());
        Ok(json!({
            "active": active.as_ref().map(|t| t.id.as_str()),
            "layout": active.as_ref().and_then(|t| t.layout.clone()),
            "types": c.stream_types.iter().map(type_json).collect::<Vec<_>>(),
        }))
    }

    /// Whether `key` is some stream type's layout, for the layout routes.
    pub(crate) fn is_type_layout(&self, key: &str) -> bool {
        self.editor().is_ok_and(|e| {
            e.config()
                .stream_types
                .iter()
                .any(|t| t.layout.as_deref() == Some(key))
        })
    }

    /// Pick a type by `{"title"}` or `{"id"}`. Announced as `stream-type` when it changes
    /// anything.
    pub(crate) fn set_stream_type(&self, req: Value) -> Reply {
        let c = self.editor()?.config();
        let held = self.on_air();
        let (t, by_title) = match pick(&req)? {
            Pick::Title(title) => match c.stream_type_for(&title) {
                Some(t) => (Some(t.clone()), true),
                // No keyword: keep the type there is.
                None => return self.stream_type_reply(None, None, None),
            },
            Pick::Id(None) => (None, false),
            Pick::Id(Some(id)) => {
                let t = c.stream_type(&Id::new(&id)).cloned().ok_or_else(|| {
                    let ids: Vec<_> = c.stream_types.iter().map(|t| t.id.as_str()).collect();
                    ApiError::not_found(if ids.is_empty() {
                        format!("no stream type `{id}`: the config has no [[stream_type]]")
                    } else {
                        format!("no stream type `{id}` (there's {})", ids.join(", "))
                    })
                })?;
                (Some(t), false)
            }
        };
        let matched = t.as_ref().map(|t| t.id.as_str().to_string());
        if by_title && let Some(why) = held {
            return self.stream_type_reply(
                matched,
                None,
                Some(format!(
                    "{why}: the title's stream type changes nothing until off air"
                )),
            );
        }
        *self.stream_type.lock().unwrap() = matched.clone();
        let mut scene = None;
        let mut note = None;
        if let Some(start) = t.as_ref().and_then(|t| t.scene.as_ref()) {
            if let Some(why) = held {
                note = Some(format!("{why}: the scene stays; only the layout changed"));
            } else {
                scene = self.start_scene(start.as_str());
            }
        }
        let reply = self.stream_type_reply(matched, scene, note)?;
        self.emit("stream-type", reply.clone());
        Ok(reply)
    }

    /// Put `scene` on program if the running profile has it and it isn't there already.
    /// Returns it when it switched.
    fn start_scene(&self, scene: &str) -> Option<String> {
        let p = self.program.as_ref()?;
        if p.current() == scene || !p.scenes().iter().any(|s| s == scene) {
            return None;
        }
        p.switch(scene, Transition::Cut).ok()?;
        self.emit("program.scene", json!({ "scene": p.current() }));
        Some(scene.to_string())
    }

    fn stream_type_reply(
        &self,
        matched: Option<String>,
        scene: Option<String>,
        held: Option<String>,
    ) -> Reply {
        let mut v = self.get_stream_type()?;
        v["matched"] = json!(matched);
        v["scene"] = json!(scene);
        v["held"] = json!(held);
        Ok(v)
    }

    /// After the title changed on the platforms: pick the type their title names, if any.
    pub(crate) fn follow_title(&self, after: &Value) -> Option<Value> {
        let has_types = self
            .editor()
            .is_ok_and(|e| !e.config().stream_types.is_empty());
        if !has_types {
            return None;
        }
        ["twitch", "youtube"]
            .iter()
            .filter_map(|p| after[p]["title"].as_str())
            .find_map(|title| {
                let r = self.set_stream_type(json!({ "title": title })).ok()?;
                r["matched"].is_string().then_some(r)
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::SystemTime;

    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::*;

    const CONFIG: &str = r##"
        schema_version = 1
        [[source]]
        id = "bars"
        name = "Bars"
        kind = "color"
        color = "#3050a0"
        [[scene]]
        id = "scope"
        name = "Scope"
        items = [{ source = "bars" }]
        [[scene]]
        id = "overhead"
        name = "Overhead"
        items = [{ source = "bars" }]

        [[stream_type]]
        id = "repair"
        name = "Board repair"
        keywords = ["repair"]
        scene = "scope"
        layout = "repair"

        [[stream_type]]
        id = "chat"
        keywords = ["chat"]
        scene = "overhead"
    "##;

    struct FakeEditor(castwright_core::Config);
    impl Editor for FakeEditor {
        fn state(&self) -> EditState {
            EditState {
                seq: 0,
                can_undo: false,
                can_redo: false,
            }
        }
        fn config(&self) -> castwright_core::Config {
            self.0.clone()
        }
        fn apply(
            &self,
            _: castwright_core::edit::Op,
        ) -> Result<castwright_core::edit::Change, String> {
            Err("read-only".into())
        }
        fn undo(&self) -> Result<castwright_core::edit::Change, String> {
            Err("read-only".into())
        }
        fn redo(&self) -> Result<castwright_core::edit::Change, String> {
            Err("read-only".into())
        }
    }

    struct FakeProgram(Mutex<String>);
    impl Program for FakeProgram {
        fn scenes(&self) -> Vec<String> {
            vec!["scope".into(), "overhead".into()]
        }
        fn current(&self) -> String {
            self.0.lock().unwrap().clone()
        }
        fn switch(&self, scene: &str, _: Transition) -> Result<(), SwitchError> {
            *self.0.lock().unwrap() = scene.into();
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeLive {
        live: Mutex<bool>,
        recording: Mutex<bool>,
    }
    impl Live for FakeLive {
        fn live_since(&self) -> Option<SystemTime> {
            self.live.lock().unwrap().then(SystemTime::now)
        }
        fn set_live(&self, live: bool, _: bool) -> Result<(), String> {
            *self.live.lock().unwrap() = live;
            Ok(())
        }
        fn recording_since(&self) -> Option<SystemTime> {
            self.recording.lock().unwrap().then(SystemTime::now)
        }
    }

    struct FakeInfo(Mutex<Value>);
    impl StreamInfo for FakeInfo {
        fn get(&self) -> Value {
            self.0.lock().unwrap().clone()
        }
        fn set(&self, change: Value) -> Result<Value, String> {
            if let Some(t) = change["twitch"]["title"].as_str() {
                self.0.lock().unwrap()["twitch"]["title"] = t.into();
            }
            Ok(self.get())
        }
    }

    #[derive(Default)]
    struct MemLayouts(Mutex<std::collections::BTreeMap<String, Value>>);
    impl Layouts for MemLayouts {
        fn get(&self, key: &str) -> Result<Option<Value>, String> {
            Ok(self.0.lock().unwrap().get(key).cloned())
        }
        fn put(&self, key: &str, layout: Value) -> Result<(), String> {
            self.0.lock().unwrap().insert(key.into(), layout);
            Ok(())
        }
    }

    struct Rig {
        app: Router,
        program: Arc<FakeProgram>,
        live: Arc<FakeLive>,
    }

    fn rig() -> Rig {
        let program = Arc::new(FakeProgram(Mutex::new("overhead".into())));
        let live = Arc::new(FakeLive::default());
        let config = castwright_core::Config::from_toml(CONFIG).unwrap();
        let app = router_with(
            Arc::new(|| json!({})),
            Controls {
                program: Some(program.clone()),
                live: Some(live.clone()),
                editor: Some(Arc::new(FakeEditor(config))),
                layouts: Some(Arc::new(MemLayouts::default())),
                stream_info: Some(Arc::new(FakeInfo(Mutex::new(
                    json!({"twitch": {"title": "old"}}),
                )))),
                ..Default::default()
            },
        );
        Rig { app, program, live }
    }

    async fn call(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let code = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn a_title_keyword_picks_the_type_its_scene_and_layout_off_air() {
        let r = rig();
        let (code, v) = call(&r.app, "GET", "/stream-type", Value::Null).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["active"], Value::Null);
        assert_eq!(v["types"][0]["name"], "Board repair");

        let (code, v) = call(
            &r.app,
            "POST",
            "/stream-type",
            json!({"title": "PS5 Repair"}),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(
            (&v["active"], &v["layout"], &v["scene"], &v["held"]),
            (
                &json!("repair"),
                &json!("repair"),
                &json!("scope"),
                &Value::Null
            )
        );
        assert_eq!(r.program.current(), "scope");

        // A title with no keyword keeps the type there is.
        let (_, v) = call(&r.app, "POST", "/stream-type", json!({"title": "Sunday"})).await;
        assert_eq!(
            (&v["active"], &v["matched"]),
            (&json!("repair"), &Value::Null)
        );

        // The type's layout is a key the layout routes take.
        let (code, _) = call(&r.app, "PUT", "/profiles/repair/layout", json!({"grid": 1})).await;
        assert_eq!(code, StatusCode::OK);
        let (code, _) = call(&r.app, "GET", "/profiles/chat/layout", Value::Null).await;
        assert_eq!(code, StatusCode::NOT_FOUND, "chat has no layout of its own");
    }

    #[tokio::test]
    async fn setting_the_stream_title_follows_the_type() {
        let r = rig();
        let (code, v) = call(
            &r.app,
            "POST",
            "/stream-info",
            json!({"twitch": {"title": "Friday chat"}}),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(v["twitch"]["title"], "Friday chat");
        assert_eq!(v["stream_type"]["active"], "chat");
        assert_eq!(
            v["stream_type"]["layout"],
            Value::Null,
            "chat keeps the profile's"
        );
        // Already on overhead: nothing to switch.
        assert_eq!(v["stream_type"]["scene"], Value::Null);
        assert_eq!(r.program.current(), "overhead");
    }

    #[tokio::test]
    async fn nothing_changes_the_scene_on_air() {
        let r = rig();
        *r.live.live.lock().unwrap() = true;
        // A title on air changes nothing at all.
        let (_, v) = call(
            &r.app,
            "POST",
            "/stream-type",
            json!({"title": "repair time"}),
        )
        .await;
        assert_eq!(v["matched"], "repair");
        assert_eq!(v["active"], Value::Null);
        assert_eq!(
            v["held"],
            "on air: the title's stream type changes nothing until off air"
        );
        assert_eq!(r.program.current(), "overhead");
        // Picking one on purpose switches the layout, never the scene.
        let (_, v) = call(&r.app, "POST", "/stream-type", json!({"id": "repair"})).await;
        assert_eq!(
            (&v["active"], &v["layout"]),
            (&json!("repair"), &json!("repair"))
        );
        assert_eq!(
            v["held"],
            "on air: the scene stays; only the layout changed"
        );
        assert_eq!(r.program.current(), "overhead");
        // Recording counts too.
        *r.live.live.lock().unwrap() = false;
        *r.live.recording.lock().unwrap() = true;
        let (_, v) = call(&r.app, "POST", "/stream-type", json!({"title": "chat"})).await;
        assert!(v["held"].as_str().unwrap().starts_with("recording"), "{v}");
        assert_eq!(v["active"], "repair");
        // Off air again, the same title does it.
        *r.live.recording.lock().unwrap() = false;
        let (_, v) = call(&r.app, "POST", "/stream-type", json!({"title": "repair"})).await;
        assert_eq!(v["scene"], "scope");
    }

    #[tokio::test]
    async fn bad_picks_say_why() {
        let r = rig();
        let (code, v) = call(&r.app, "POST", "/stream-type", json!({"id": "dj"})).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(v["error"], "no stream type `dj` (there's repair, chat)");
        let (code, v) = call(&r.app, "POST", "/stream-type", json!({"name": "x"})).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(v["error"].as_str().unwrap().contains("\"title\""), "{v}");
        // `null` clears it.
        call(&r.app, "POST", "/stream-type", json!({"id": "chat"})).await;
        let (_, v) = call(&r.app, "POST", "/stream-type", json!({"id": null})).await;
        assert_eq!(v["active"], Value::Null);
    }

    #[tokio::test]
    async fn get_reports_the_active_type() {
        let r = rig();
        call(&r.app, "POST", "/stream-type", json!({"id": "repair"})).await;
        let (_, v) = call(&r.app, "GET", "/stream-type", Value::Null).await;
        assert_eq!(v["active"], "repair");
    }
}
