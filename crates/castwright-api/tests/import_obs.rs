// SPDX-License-Identifier: AGPL-3.0-or-later
//! OBS import over the API (#282): the BENCH collection fixture through the collection list,
//! preview, merge and replace against the live scene model (a document saved to disk), undo,
//! a second apply that changes nothing, and the overlay token shut out.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{Api, Controls, Program, SwitchError, Transition};
use castwright_core::Config;
use castwright_core::edit::{Change, Document, Op};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "full-t0k";
const OVERLAY: &str = "overlay-t0k";
const BENCH_TOML: &str = include_str!("../../castwright-core/tests/fixtures/bench.toml");
const BENCH_OBS: &str = include_str!("../../castwright-core/tests/fixtures/bench-obs.json");

/// The engine's editor over a document saved to a file, as in the engine.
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
    fn config(&self) -> Config {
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
}

/// `scope` is on program.
struct OnProgram;
impl Program for OnProgram {
    fn scenes(&self) -> Vec<String> {
        vec!["scope".into()]
    }
    fn current(&self) -> String {
        "scope".into()
    }
    fn switch(&self, scene: &str, _: Transition) -> Result<(), SwitchError> {
        Err(SwitchError::UnknownScene(scene.into()))
    }
}

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("cw-api-import-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server {
    addr: std::net::SocketAddr,
    dir: TempDir,
}

impl Server {
    fn config_path(&self) -> std::path::PathBuf {
        self.dir.0.join("bench.toml")
    }
    fn obs_path(&self) -> String {
        self.dir
            .0
            .join("scenes")
            .join("BENCH.json")
            .display()
            .to_string()
    }
    /// The config as saved.
    fn saved(&self) -> Config {
        Config::from_toml(&std::fs::read_to_string(self.config_path()).unwrap()).unwrap()
    }
}

async fn serve(name: &str) -> Server {
    serve_with(name, BENCH_OBS, None).await
}

async fn serve_with(
    name: &str,
    obs: &str,
    plugins: Option<castwright_api::SharedPlugins>,
) -> Server {
    let dir = TempDir::new(name);
    std::fs::write(dir.0.join("bench.toml"), BENCH_TOML).unwrap();
    let scenes = dir.0.join("scenes");
    std::fs::create_dir_all(&scenes).unwrap();
    std::fs::write(scenes.join("BENCH.json"), obs).unwrap();
    // Not collections: skipped.
    std::fs::write(scenes.join("BENCH.json.bak"), BENCH_OBS).unwrap();
    std::fs::write(scenes.join("other.json"), r#"{"modules": {}}"#).unwrap();
    let doc = Document::open(&dir.0.join("bench.toml")).unwrap();
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            program: Some(Arc::new(OnProgram)),
            editor: Some(Arc::new(Editing(Mutex::new(doc)))),
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            obs_dirs: Some(vec![scenes, dir.0.join("no-such-folder")]),
            plugins,
            ..Controls::default()
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    Server { addr, dir }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: std::net::SocketAddr, token: &str) -> Socket {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token={token}"))
        .await
        .unwrap();
    next(&mut ws, |v| v["event"] == "hello").await;
    ws
}

async fn next(ws: &mut Socket, want: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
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

async fn http(
    addr: std::net::SocketAddr,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let out = String::from_utf8(out).unwrap();
    let code = out[9..12].parse().unwrap();
    let json = out
        .split_once("\r\n\r\n")
        .and_then(|(_, b)| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    (code, json)
}

fn ids(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .collect()
}

fn scene_ids(c: &Config) -> Vec<&str> {
    c.scenes.iter().map(|s| s.id.as_str()).collect()
}

const IMPORTED: [&str; 5] = [
    "starting-soon",
    "overhead-camera",
    "scope-camera",
    "terminal",
    "overhead-background",
];

#[tokio::test]
async fn collections_are_listed_from_obs_folders() {
    let s = serve("list").await;
    let (code, v) = http(s.addr, TOKEN, "GET", "/import/obs/collections", None).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["dirs"].as_array().unwrap().len(), 2);
    let c = v["collections"].as_array().unwrap();
    assert_eq!(
        c.len(),
        1,
        "only the collection, not the .bak or other JSON: {v}"
    );
    assert_eq!(c[0]["name"], "Bench");
    assert_eq!(c[0]["path"], s.obs_path());
    assert_eq!(c[0]["scenes"], 5);
    assert!(c[0]["modified_ms"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn preview_shows_what_both_modes_would_do() {
    let s = serve("preview").await;
    let before = s.saved();
    let mut ws = connect(s.addr, TOKEN).await;
    let r = call(
        &mut ws,
        1,
        "import.obs.preview",
        json!({"path": s.obs_path()}),
    )
    .await;
    let p = &r["result"];
    assert_eq!(p["name"], "Bench", "{r}");
    assert_eq!(p["resolution"], Value::Null, "the fixture doesn't say");
    assert_eq!(p["canvas"]["fps"], 60, "the engine's canvas");
    assert_eq!(p["program_scene"], "scope-camera");
    let scenes: Vec<_> = p["scenes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(scenes, IMPORTED);
    assert_eq!(p["sources"].as_array().unwrap().len(), 10);
    assert!(
        p["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "pixy" && s["kind"] == "v4l2"),
        "{p}"
    );
    // The CLI's notes, word for word.
    let json: Value = serde_json::from_str(BENCH_OBS).unwrap();
    let cli = castwright_core::import_obs::import(
        &json,
        before.canvas.clone(),
        &castwright_core::import_obs::FileProbe,
    );
    assert_eq!(p["notes"], json!(cli.notes));
    assert!(!p["notes"].to_string().contains("s3cr3t-token"));

    let replace = &p["replace"];
    assert_eq!(replace["problems"], json!([]), "{replace}");
    assert_eq!(replace["unchanged"], false);
    assert_eq!(ids(&replace["scenes"]["replace"]), ["starting-soon"]);
    assert_eq!(
        replace["scenes"]["keep"],
        json!([{"id": "scope", "why": "it's on program"}])
    );
    assert_eq!(
        ids(&replace["scenes"]["remove"]),
        ["overhead-bg", "logic-analyzer"]
    );

    let merge = &p["merge"];
    assert_eq!(merge["problems"], json!([]), "{merge}");
    assert!(
        merge["renamed"].as_array().unwrap().contains(&json!({
            "kind": "scene", "from": "starting-soon", "to": "starting-soon-2",
            "name": "Starting Soon (2)"
        })),
        "{merge}"
    );
    assert_eq!(merge["scenes"]["remove"], json!([]));

    // Uploading does the same as a path, over HTTP too. Nothing has changed yet.
    let (code, up) = http(
        s.addr,
        TOKEN,
        "POST",
        "/import/obs/preview",
        Some(json!({"collection": json})),
    )
    .await;
    assert_eq!(code, 200, "{up}");
    assert_eq!(&up, p);
    assert_eq!(s.saved(), before, "a preview changes nothing");

    // OBS drew on another size: said so.
    let mut small = json.clone();
    small["resolution"] = json!({"x": 1280, "y": 720});
    let r = call(
        &mut ws,
        3,
        "import.obs.preview",
        json!({"collection": small}),
    )
    .await;
    assert_eq!(r["result"]["resolution"], json!([1280, 720]));
    let notes = r["result"]["notes"].to_string();
    assert!(notes.contains("OBS's canvas was 1280×720"), "{notes}");

    for (bad, want) in [
        (json!({}), 400),
        (json!({"path": s.obs_path(), "collection": {}}), 400),
        (json!({"collection": {"name": "not one"}}), 400),
        (json!({"path": "/no/such/collection.json"}), 404),
        (json!({"path": s.obs_path(), "mode": "merge"}), 400),
    ] {
        let r = call(&mut ws, 2, "import.obs.preview", bad.clone()).await;
        assert_eq!(r["error"]["code"], want, "{bad} → {r}");
    }
}

#[tokio::test]
async fn merge_then_replace_through_the_live_scene_model() {
    let s = serve("apply").await;
    let before = s.saved();
    let mut ws = connect(s.addr, TOKEN).await;
    let mut watcher = connect(s.addr, TOKEN).await;
    let path = s.obs_path();

    let r = call(&mut ws, 1, "import.obs.apply", json!({"path": path})).await;
    assert_eq!(r["error"]["code"], 400, "a mode is required: {r}");

    // Merge: everything that was there stays; the import goes in after it.
    let r = call(
        &mut ws,
        2,
        "import.obs.apply",
        json!({"path": path, "mode": "merge"}),
    )
    .await;
    let m = &r["result"];
    assert_eq!(m["unchanged"], false, "{r}");
    assert_eq!(m["mode"], "merge");
    assert!(m["change"]["seq"].as_u64().unwrap() >= 1);
    assert_eq!(m["state"]["can_undo"], true);
    let ev = next(&mut watcher, |v| v["event"] == "scene.edited").await;
    assert_eq!(ev["data"]["change"]["seq"], m["change"]["seq"]);
    let ev = next(&mut watcher, |v| v["event"] == "import.obs.applied").await;
    assert_eq!(ev["data"]["mode"], "merge");
    assert_eq!(ev["data"]["name"], "Bench");
    assert_eq!(ev["data"]["seq"], m["change"]["seq"]);

    let merged = s.saved();
    assert_eq!(
        scene_ids(&merged),
        [
            "scope",
            "overhead-bg",
            "logic-analyzer",
            "starting-soon",
            "starting-soon-2",
            "overhead-camera",
            "scope-camera",
            "terminal",
            "overhead-background",
        ]
    );
    assert_eq!(merged.validate(), vec![]);
    assert_eq!(
        merged.scenes[..4],
        before.scenes[..],
        "old scenes untouched"
    );
    assert_eq!(merged.sources[..before.sources.len()], before.sources[..]);
    // A renamed source is what the renamed scenes show.
    let pixy2 = merged.source(&castwright_core::model::Id::new("pixy-2"));
    assert_eq!(pixy2.unwrap().name, "PIXY (2)");
    let oc = merged
        .scene(&castwright_core::model::Id::new("overhead-camera"))
        .unwrap();
    assert!(
        oc.items
            .iter()
            .any(|i| i.source.as_ref().map(|s| s.as_str()) == Some("pixy-2"))
    );
    assert_eq!(merged.encoders, before.encoders);
    assert_eq!(
        merged.outputs, before.outputs,
        "outputs and keyring refs untouched"
    );
    assert_eq!(merged.canvas, before.canvas);
    assert_eq!(merged.program_scene, before.program_scene);

    // Again: nothing to do.
    let r = call(
        &mut ws,
        3,
        "import.obs.apply",
        json!({"path": path, "mode": "merge"}),
    )
    .await;
    assert_eq!(r["result"]["unchanged"], true, "{r}");
    assert_eq!(r["result"]["change"], Value::Null);
    assert_eq!(ids(&r["result"]["scenes"]["add"]), Vec::<String>::new());
    assert_eq!(s.saved(), merged);

    // Undo takes the whole import back in one step.
    let r = call(&mut ws, 4, "edit.undo", json!({})).await;
    assert!(r["result"]["change"].is_object(), "{r}");
    assert_eq!(s.saved(), before);

    // Replace: the import's scenes, plus the one on program.
    let r = call(
        &mut ws,
        5,
        "import.obs.apply",
        json!({"path": path, "mode": "replace"}),
    )
    .await;
    assert_eq!(r["result"]["unchanged"], false, "{r}");
    let replaced = s.saved();
    let mut want: Vec<&str> = IMPORTED.to_vec();
    want.push("scope");
    assert_eq!(scene_ids(&replaced), want);
    assert_eq!(replaced.validate(), vec![]);
    assert!(
        replaced
            .source(&castwright_core::model::Id::new("pulseview"))
            .is_none(),
        "only kept scenes keep their sources"
    );
    assert_eq!(replaced.encoders, before.encoders);
    assert_eq!(replaced.outputs, before.outputs);
    assert!(
        std::fs::read_to_string(s.config_path())
            .unwrap()
            .contains("stream_key_ref = \"keyring:castwright/twitch\"")
    );
    let bak = std::path::PathBuf::from(format!("{}.bak", s.config_path().display()));
    assert!(bak.exists(), "saved atomically, the old file kept as .bak");

    // Again, over HTTP with the upload: nothing to do.
    let json: Value = serde_json::from_str(BENCH_OBS).unwrap();
    let (code, v) = http(
        s.addr,
        TOKEN,
        "POST",
        "/import/obs/apply",
        Some(json!({"collection": json, "mode": "replace"})),
    )
    .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["unchanged"], true, "{v}");
    assert_eq!(s.saved(), replaced);

    // Merging on top of the replace is a no-op too: it's all there already.
    let r = call(
        &mut ws,
        6,
        "import.obs.apply",
        json!({"path": path, "mode": "merge"}),
    )
    .await;
    assert_eq!(r["result"]["unchanged"], true, "{r}");
}

#[tokio::test]
async fn the_overlay_token_cant_import() {
    let s = serve("overlay").await;
    for (method, path, body) in [
        ("GET", "/import/obs/collections", None),
        (
            "POST",
            "/import/obs/preview",
            Some(json!({"path": s.obs_path()})),
        ),
        (
            "POST",
            "/import/obs/apply",
            Some(json!({"path": s.obs_path(), "mode": "replace"})),
        ),
    ] {
        let (code, _) = http(s.addr, OVERLAY, method, path, body).await;
        assert_eq!(code, 403, "{method} {path}");
    }
    let mut ws = connect(s.addr, OVERLAY).await;
    for (i, m) in [
        "import.obs.collections",
        "import.obs.preview",
        "import.obs.apply",
    ]
    .iter()
    .enumerate()
    {
        let r = call(
            &mut ws,
            i as u64,
            m,
            json!({"path": s.obs_path(), "mode": "merge"}),
        )
        .await;
        assert_eq!(r["error"]["code"], 403, "{m}: {r}");
    }
    assert_eq!(
        s.saved(),
        Config::from_toml(BENCH_TOML).unwrap(),
        "nothing changed"
    );
}

fn browser_urls(c: &Config) -> Vec<String> {
    c.sources
        .iter()
        .filter_map(|s| match &s.kind {
            castwright_core::model::SourceKind::Browser { url, .. } => Some(url.clone()),
            _ => None,
        })
        .collect()
}

/// #239: with `plugin_urls`, a browser source at duplexchat's old port comes in as
/// `plugin://chatwright/…` (its new id), but only when it's installed, here still as
/// duplexchat 1.x.
#[tokio::test]
async fn plugin_urls_map_duplexchats_port_when_installed() {
    let obs = BENCH_OBS.replace(
        "http://127.0.0.1:8080/meter?token=s3cr3t-token",
        "http://127.0.0.1:3131/overlay?size=22",
    );
    let plugins_dir = TempDir::new("plugin-urls-plugins");
    let dc = plugins_dir.0.join("duplexchat");
    std::fs::create_dir_all(&dc).unwrap();
    std::fs::write(
        dc.join(castwright_core::plugins::MANIFEST),
        "id = \"duplexchat\"\nname = \"duplexchat\"\nversion = \"1.4.0\"\napi = \"1\"\npermissions = []\n",
    )
    .unwrap();
    let registry = castwright_core::plugins::Registry::new(
        Some(plugins_dir.0.clone()),
        Default::default(),
        Default::default(),
    );
    assert!(registry.get("duplexchat").unwrap().manifest.is_some());
    let s = serve_with("plugin-urls", &obs, Some(Arc::new(Mutex::new(registry)))).await;
    let mut ws = connect(s.addr, TOKEN).await;

    // Off by default.
    let off = call(
        &mut ws,
        1,
        "import.obs.preview",
        json!({"path": s.obs_path()}),
    )
    .await;
    let notes = off["result"]["notes"].to_string();
    assert!(!notes.contains("plugin://"), "{notes}");

    let on = call(
        &mut ws,
        2,
        "import.obs.apply",
        json!({"path": s.obs_path(), "mode": "merge", "plugin_urls": true}),
    )
    .await;
    assert!(on["error"].is_null(), "{on}");
    let notes = on["result"]["notes"].to_string();
    assert!(notes.contains("plugin://chatwright/"), "{notes}");
    assert!(
        !notes.contains("3131"),
        "notes never carry the URL: {notes}"
    );
    let urls = browser_urls(&s.saved());
    assert!(
        urls.contains(&"plugin://chatwright/overlay?size=22".to_string()),
        "{urls:?}"
    );
    assert!(!urls.iter().any(|u| u.contains("3131")), "{urls:?}");
}

#[tokio::test]
async fn plugin_urls_leave_ports_alone_without_the_plugin() {
    let obs = BENCH_OBS.replace(
        "http://127.0.0.1:8080/meter?token=s3cr3t-token",
        "http://127.0.0.1:3131/overlay",
    );
    let s = serve_with("plugin-urls-none", &obs, None).await;
    let mut ws = connect(s.addr, TOKEN).await;
    let on = call(
        &mut ws,
        1,
        "import.obs.apply",
        json!({"path": s.obs_path(), "mode": "merge", "plugin_urls": true}),
    )
    .await;
    assert!(on["error"].is_null(), "{on}");
    let urls = browser_urls(&s.saved());
    assert!(
        urls.contains(&"http://127.0.0.1:3131/overlay".to_string()),
        "{urls:?}"
    );
}
