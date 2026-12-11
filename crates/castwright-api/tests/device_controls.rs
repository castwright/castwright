// SPDX-License-Identifier: AGPL-3.0-or-later
//! Camera controls over the API (castwright/castwright#439): `/sources/{id}/controls` in
//! front of the engine's devices, saving through the editor.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use castwright_api::device_controls::DeviceControls;
use castwright_api::{Api, Controls};
use castwright_core::device_controls::{Applied, Control, parse_v4l2_ctl};
use castwright_core::edit::{Change, Document, Op};
use castwright_core::model::{Source, SourceKind};
use serde_json::{Value, json};

const TOKEN: &str = "full-t0k";
const BENCH: &str = include_str!("../../castwright-core/tests/fixtures/bench.toml");
const PIXY: &str = include_str!("../../castwright-core/tests/fixtures/pixy-ctrls.txt");

struct Editing(Mutex<Document>);

impl castwright_api::Editor for Editing {
    fn state(&self) -> castwright_api::EditState {
        let d = self.0.lock().unwrap();
        castwright_api::EditState {
            seq: d.seq(),
            can_undo: d.can_undo(),
            can_redo: d.can_redo(),
        }
    }
    fn config(&self) -> castwright_core::Config {
        self.0.lock().unwrap().config().clone()
    }
    fn apply(&self, op: Op) -> Result<Change, String> {
        self.0.lock().unwrap().apply(op).map_err(|e| e.to_string())
    }
    fn undo(&self) -> Result<Change, String> {
        self.0.lock().unwrap().undo().map_err(|e| e.to_string())
    }
    fn redo(&self) -> Result<Change, String> {
        self.0.lock().unwrap().redo().map_err(|e| e.to_string())
    }
    fn catalog(&self) -> Option<castwright_api::Catalog> {
        None
    }
}

/// The PIXY as `v4l2-ctl` listed it, remembering what it was set to.
#[derive(Default)]
struct FakePixy {
    sets: Mutex<Vec<(String, BTreeMap<String, i64>)>>,
}

impl FakePixy {
    fn controls(&self) -> Vec<Control> {
        let mut c = parse_v4l2_ctl(PIXY);
        for (_, values) in self.sets.lock().unwrap().iter() {
            for control in &mut c {
                if let Some(v) = values.get(&control.id) {
                    control.value = Some(*v);
                }
            }
        }
        c
    }
}

impl DeviceControls for FakePixy {
    fn list(&self, source: &Source) -> Result<Vec<Control>, String> {
        match &source.kind {
            SourceKind::V4l2 { device, .. } if device == "/dev/video0" => Ok(self.controls()),
            _ => Err("can't open the device: No such file or directory".into()),
        }
    }
    fn set(&self, source: &Source, values: &BTreeMap<String, i64>) -> Result<Applied, String> {
        self.sets
            .lock()
            .unwrap()
            .push((source.id.to_string(), values.clone()));
        Ok(Applied {
            controls: self.controls(),
            skipped: Vec::new(),
        })
    }
}

async fn serve() -> (std::net::SocketAddr, Arc<FakePixy>, Arc<Editing>) {
    let editor = Arc::new(Editing(Mutex::new(Document::unsaved(
        castwright_core::Config::from_toml(BENCH).unwrap(),
    ))));
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            editor: Some(editor.clone()),
            token: Some(TOKEN.into()),
            ..Controls::default()
        },
    );
    let pixy = Arc::new(FakePixy::default());
    api.set_device_controls(pixy.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (addr, pixy, editor)
}

async fn call(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out);
    let code = text[9..12].parse().unwrap();
    let json = text
        .split_once("\r\n\r\n")
        .and_then(|(_, b)| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    (code, json)
}

fn saved(editor: &Editing) -> BTreeMap<String, i64> {
    use castwright_api::Editor;
    let c = editor.config();
    let s = c.source(&castwright_core::model::Id::new("pixy")).unwrap();
    s.kind.controls().unwrap().clone()
}

#[tokio::test]
async fn lists_the_cameras_controls() {
    let (addr, _, _) = serve().await;
    let (code, body) = call(addr, "GET", "/sources/pixy/controls", None).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["source"], "pixy");
    assert_eq!(body["saved"], json!({}));
    let zoom = body["controls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "zoom_absolute")
        .unwrap();
    assert_eq!(
        zoom,
        &json!({
            "id": "zoom_absolute", "name": "Zoom absolute", "group": "Camera Controls",
            "type": "int", "min": 100, "max": 150, "step": 1, "default": 100, "value": 113
        })
    );
}

#[tokio::test]
async fn a_source_without_controls_or_a_missing_one_is_a_404() {
    let (addr, _, _) = serve().await;
    let (code, body) = call(addr, "GET", "/sources/nope/controls", None).await;
    assert_eq!(code, 404, "{body}");
    let (code, body) = call(addr, "GET", "/sources/mevo/controls", None).await;
    assert_eq!(code, 404, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("has no camera controls"),
        "{body}"
    );
}

#[tokio::test]
async fn a_device_that_cant_be_read_is_a_409() {
    let (addr, _, _) = serve().await;
    // benchhud is a v4l2 source the fake doesn't answer for.
    let (code, body) = call(addr, "GET", "/sources/benchhud/controls", None).await;
    assert_eq!(code, 409, "{body}");
}

#[tokio::test]
async fn setting_saves_and_undoes_like_any_edit() {
    let (addr, pixy, editor) = serve().await;
    let (code, body) = call(
        addr,
        "POST",
        "/sources/pixy/controls",
        Some(json!({"values": {"zoom_absolute": 120}})),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["saved"], json!({"zoom_absolute": 120}));
    assert_eq!(body["edit"]["state"]["can_undo"], true);
    assert_eq!(pixy.sets.lock().unwrap().len(), 1);
    assert_eq!(
        saved(&editor),
        BTreeMap::from([("zoom_absolute".into(), 120)])
    );

    // A second value joins the first.
    call(
        addr,
        "POST",
        "/sources/pixy/controls",
        Some(json!({"values": {"auto_exposure": 1}})),
    )
    .await;
    assert_eq!(saved(&editor).len(), 2);

    let (code, _) = call(addr, "POST", "/edit/undo", None).await;
    assert_eq!(code, 200);
    assert_eq!(
        saved(&editor),
        BTreeMap::from([("zoom_absolute".into(), 120)])
    );
}

#[tokio::test]
async fn a_drag_sets_the_camera_without_saving() {
    let (addr, pixy, editor) = serve().await;
    let (code, body) = call(
        addr,
        "POST",
        "/sources/pixy/controls",
        Some(json!({"values": {"zoom_absolute": 130}, "save": false})),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["edit"], Value::Null);
    assert_eq!(pixy.sets.lock().unwrap().len(), 1);
    assert!(saved(&editor).is_empty());
}

#[tokio::test]
async fn a_value_the_camera_doesnt_take_is_a_400_and_sets_nothing() {
    let (addr, pixy, editor) = serve().await;
    for values in [
        json!({"zoom_absolute": 151}),
        json!({"iris": 1}),
        json!({"auto_exposure": 2}),
    ] {
        let (code, body) = call(
            addr,
            "POST",
            "/sources/pixy/controls",
            Some(json!({ "values": values })),
        )
        .await;
        assert_eq!(code, 400, "{values}: {body}");
    }
    assert!(pixy.sets.lock().unwrap().is_empty());
    assert!(saved(&editor).is_empty());
}
