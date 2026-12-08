// SPDX-License-Identifier: AGPL-3.0-or-later
//! Rig profiles over the API: list, switch (refused on air), and per-profile dock layouts.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{Api, Controls, Layouts};
use castwright_core::edit::{Change, Document, Op};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const PROFILES: &str = include_str!("../../castwright-core/tests/fixtures/profiles.toml");

/// An editor that, like the engine, refuses a change of profile while on air.
struct Editing {
    doc: Mutex<Document>,
    on_air: Arc<AtomicBool>,
}

impl Editing {
    fn live(&self, next: &castwright_core::Config) -> Result<(), String> {
        let old = self.doc.lock().unwrap().config().running();
        if old.active_profile != next.running().active_profile && self.on_air.load(Ordering::SeqCst)
        {
            return Err(
                "Can't switch to Test rig while on air. Go off air first, then switch.".into(),
            );
        }
        Ok(())
    }
}

impl castwright_api::Editor for Editing {
    fn state(&self) -> castwright_api::EditState {
        let d = self.doc.lock().unwrap();
        castwright_api::EditState {
            seq: d.seq(),
            can_undo: d.can_undo(),
            can_redo: d.can_redo(),
        }
    }
    fn config(&self) -> castwright_core::Config {
        self.doc.lock().unwrap().config().clone()
    }
    fn apply(&self, op: Op) -> Result<Change, String> {
        let c = self.config();
        let mut probe = c.clone();
        op.clone().apply(&mut probe).map_err(|e| e.to_string())?;
        self.live(&probe)?;
        self.doc
            .lock()
            .unwrap()
            .apply(op)
            .map_err(|e| e.to_string())
    }
    fn undo(&self) -> Result<Change, String> {
        self.doc.lock().unwrap().undo().map_err(|e| e.to_string())
    }
    fn redo(&self) -> Result<Change, String> {
        self.doc.lock().unwrap().redo().map_err(|e| e.to_string())
    }
    fn catalog(&self) -> Option<castwright_api::Catalog> {
        let run = self.config().running();
        Some(castwright_api::Catalog {
            plugin_sources: Vec::new(),
            scenes: run
                .scenes
                .iter()
                .map(|s| castwright_api::Named {
                    id: s.id.as_str().into(),
                    name: s.name.clone(),
                })
                .collect(),
            units: vec![],
        })
    }
}

#[derive(Default)]
struct Memory(Mutex<BTreeMap<String, Value>>);
impl Layouts for Memory {
    fn get(&self, profile: &str) -> Result<Option<Value>, String> {
        Ok(self.0.lock().unwrap().get(profile).cloned())
    }
    fn put(&self, profile: &str, layout: Value) -> Result<(), String> {
        self.0.lock().unwrap().insert(profile.into(), layout);
        Ok(())
    }
}

async fn serve(config: &str) -> (std::net::SocketAddr, Arc<AtomicBool>) {
    let on_air = Arc::new(AtomicBool::new(false));
    let editor = Editing {
        doc: Mutex::new(Document::unsaved(
            castwright_core::Config::from_toml(config).unwrap(),
        )),
        on_air: on_air.clone(),
    };
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            editor: Some(Arc::new(editor)),
            layouts: Some(Arc::new(Memory::default())),
            ..Controls::default()
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (addr, on_air)
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: std::net::SocketAddr) -> (Socket, Value) {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let hello = next(&mut ws, |v| v["event"] == "hello").await;
    (ws, hello)
}

async fn next(ws: &mut Socket, want: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let Some(Ok(Message::Text(t))) = ws.next().await else {
                panic!("socket closed")
            };
            let v: Value = serde_json::from_str(&t).unwrap();
            if want(&v) {
                return v;
            }
        }
    })
    .await
    .expect("timed out waiting for a frame")
}

async fn call(ws: &mut Socket, id: u64, method: &str, params: Value) -> Value {
    ws.send(Message::text(
        json!({"id": id, "method": method, "params": params}).to_string(),
    ))
    .await
    .unwrap();
    next(ws, |v| v["id"] == id).await
}

/// One plain HTTP request; the status and the body.
async fn http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let code = out[9..12].parse().unwrap();
    let json = out
        .split_once("\r\n\r\n")
        .and_then(|(_, b)| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    (code, json)
}

#[tokio::test]
async fn profiles_are_listed_switched_and_announced() {
    let (addr, _) = serve(PROFILES).await;
    let (mut a, hello) = connect(addr).await;
    let (mut b, _) = connect(addr).await;
    assert_eq!(hello["data"]["profiles"]["active"], "bench");
    assert_eq!(hello["data"]["catalog"]["scenes"][0]["id"], "bench-main");

    let r = call(&mut a, 1, "profiles.get", json!({})).await;
    assert_eq!(
        r["result"]["profiles"],
        json!([
            {"id": "bench", "name": "BENCH", "active": true},
            {"id": "test", "name": "Test rig", "active": false},
        ])
    );

    let r = call(&mut a, 2, "profiles.switch", json!({"profile": "test"})).await;
    assert_eq!(r["result"]["profiles"]["active"], "test", "{r}");
    let ev = next(&mut b, |v| v["event"] == "profile.switched").await;
    assert_eq!(ev["data"]["active"], "test", "the other client hears it");

    // A fresh client sees the test rig's scenes.
    let (_, hello) = connect(addr).await;
    assert_eq!(hello["data"]["catalog"]["scenes"][0]["id"], "test-card");

    // Undo switches back, and is announced as a switch too.
    let r = call(&mut a, 3, "edit.undo", json!({})).await;
    assert!(r.get("result").is_some(), "{r}");
    let ev = next(&mut b, |v| v["event"] == "profile.switched").await;
    assert_eq!(ev["data"]["active"], "bench");

    let r = call(&mut a, 4, "profiles.switch", json!({"profile": "dj"})).await;
    assert_eq!(r["error"]["code"], 409);
    assert_eq!(r["error"]["message"], "no profile `dj`");
}

#[tokio::test]
async fn a_switch_on_air_is_refused_in_plain_english() {
    let (addr, on_air) = serve(PROFILES).await;
    on_air.store(true, Ordering::SeqCst);
    let (code, body) = http(
        addr,
        "POST",
        "/profiles/switch",
        Some(json!({"profile": "test"})),
    )
    .await;
    assert_eq!(code, 409);
    assert_eq!(
        body["error"],
        "Can't switch to Test rig while on air. Go off air first, then switch."
    );
    let (_, list) = http(addr, "GET", "/profiles", None).await;
    assert_eq!(list["active"], "bench", "nothing changed");

    on_air.store(false, Ordering::SeqCst);
    let (code, body) = http(
        addr,
        "POST",
        "/profiles/switch",
        Some(json!({"profile": "test"})),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["profiles"]["active"], "test");
}

#[tokio::test]
async fn each_profile_keeps_its_own_dock_layout() {
    let (addr, _) = serve(PROFILES).await;
    let layout = json!({"grid": {"root": {"type": "branch"}}, "panels": {"program": {}}});
    let (code, _) = http(addr, "PUT", "/profiles/bench/layout", Some(layout.clone())).await;
    assert_eq!(code, 200);
    let (code, got) = http(addr, "GET", "/profiles/bench/layout", None).await;
    assert_eq!(code, 200);
    assert_eq!(got, json!({"profile": "bench", "layout": layout}));
    let (_, other) = http(addr, "GET", "/profiles/test/layout", None).await;
    assert_eq!(other["layout"], Value::Null, "the test rig has its own");
    let (code, _) = http(addr, "GET", "/profiles/dj/layout", None).await;
    assert_eq!(code, 404);

    let (mut ws, _) = connect(addr).await;
    let r = call(
        &mut ws,
        1,
        "profiles.layout.set",
        json!({"profile": "test", "layout": [1, 2, 3]}),
    )
    .await;
    assert!(r.get("result").is_some(), "{r}");
    next(&mut ws, |v| {
        v["event"] == "profile.layout" && v["data"]["profile"] == "test"
    })
    .await;
    let r = call(
        &mut ws,
        2,
        "profiles.layout.get",
        json!({"profile": "test"}),
    )
    .await;
    assert_eq!(r["result"]["layout"], json!([1, 2, 3]));
}

#[tokio::test]
async fn a_config_without_profiles_keeps_one_default_layout() {
    let bare = "schema_version = 1\n";
    let (addr, _) = serve(bare).await;
    let (_, list) = http(addr, "GET", "/profiles", None).await;
    assert_eq!(list, json!({"active": null, "profiles": []}));
    let (code, _) = http(
        addr,
        "PUT",
        "/profiles/default/layout",
        Some(json!({"a": 1})),
    )
    .await;
    assert_eq!(code, 200);
    let (code, body) = http(
        addr,
        "POST",
        "/profiles/switch",
        Some(json!({"profile": "bench"})),
    )
    .await;
    assert_eq!(code, 409);
    assert_eq!(body["error"], "this config has no profiles");
}
