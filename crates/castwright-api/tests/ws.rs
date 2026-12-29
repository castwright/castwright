// SPDX-License-Identifier: AGPL-3.0-or-later
//! The WebSocket API and the token, against a real listener.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{
    Controls, Live, Program, StripChange, StripInfo, SwitchError, Transition, router_with,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

struct FakeProgram(Mutex<String>);
impl Program for FakeProgram {
    fn scenes(&self) -> Vec<String> {
        vec!["scope".into(), "overhead".into()]
    }
    fn current(&self) -> String {
        self.0.lock().unwrap().clone()
    }
    fn switch(&self, scene: &str, _: Transition) -> Result<(), SwitchError> {
        if !self.scenes().iter().any(|s| s == scene) {
            return Err(SwitchError::UnknownScene(scene.into()));
        }
        *self.0.lock().unwrap() = scene.into();
        Ok(())
    }
}

struct FakeLive(Mutex<Option<std::time::SystemTime>>);
impl Live for FakeLive {
    fn live_since(&self) -> Option<std::time::SystemTime> {
        *self.0.lock().unwrap()
    }
    fn set_live(&self, live: bool, _end: bool) -> Result<(), String> {
        *self.0.lock().unwrap() = live.then(std::time::SystemTime::now);
        Ok(())
    }
}

/// One strip and one `[[bus]]`, `phones`.
struct FakeAudio(Mutex<StripInfo>, Mutex<castwright_api::BusInfo>);
impl castwright_api::Audio for FakeAudio {
    fn strips(&self) -> Vec<StripInfo> {
        vec![self.0.lock().unwrap().clone()]
    }
    fn buses(&self) -> Vec<castwright_api::BusInfo> {
        vec![self.1.lock().unwrap().clone()]
    }
    fn set_bus(
        &self,
        bus: &str,
        c: castwright_api::BusChange,
    ) -> Result<castwright_api::BusInfo, String> {
        let mut b = self.1.lock().unwrap();
        if b.id != bus {
            return Err(format!("no bus `{bus}`"));
        }
        if let Some(v) = c.volume {
            b.volume = v;
        }
        if let Some(m) = c.mute {
            b.mute = m;
        }
        Ok(b.clone())
    }
    fn set(&self, source: &str, c: StripChange) -> Result<StripInfo, String> {
        let mut s = self.0.lock().unwrap();
        if s.source != source {
            return Err(format!("no audio strip `{source}`"));
        }
        if let Some(m) = c.mute {
            s.mute = m;
        }
        Ok(s.clone())
    }
    fn devices(&self) -> Vec<castwright_api::AudioDevice> {
        vec![
            castwright_api::AudioDevice {
                kind: "system",
                node: "@DEFAULT_MONITOR@".into(),
                name: "System audio".into(),
                default: false,
                following: Some("LG TV".into()),
                ..Default::default()
            },
            castwright_api::AudioDevice {
                kind: "input",
                node: "mic".into(),
                name: "DJI Mic".into(),
                default: true,
                following: None,
                ..Default::default()
            },
            castwright_api::AudioDevice {
                kind: "app",
                name: "Spotify".into(),
                app: Some("spotify".into()),
                streams: Some(1),
                playing: Some(false),
                ..Default::default()
            },
        ]
    }
}

/// The engine's editor without an engine: a document with nowhere to save.
struct Editing(Mutex<castwright_core::edit::Document>);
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
    fn apply(
        &self,
        op: castwright_core::edit::Op,
    ) -> Result<castwright_core::edit::Change, String> {
        self.0.lock().unwrap().apply(op).map_err(|e| e.to_string())
    }
    fn undo(&self) -> Result<castwright_core::edit::Change, String> {
        self.0.lock().unwrap().undo().map_err(|e| e.to_string())
    }
    fn redo(&self) -> Result<castwright_core::edit::Change, String> {
        self.0.lock().unwrap().redo().map_err(|e| e.to_string())
    }
}

fn editing() -> Editing {
    let config = castwright_core::Config::from_toml(
        r#"
schema_version = 1
[[source]]
id = "cam"
name = "Camera"
kind = "test-pattern"
[[scene]]
id = "scope"
name = "Scope Camera"
[[scene.items]]
source = "cam"
"#,
    )
    .unwrap();
    Editing(Mutex::new(castwright_core::edit::Document::unsaved(config)))
}

/// Frames for the editor: the camera has one, at 1280×720.
struct Sizes;
impl castwright_api::Screenshots for Sizes {
    fn screenshot(
        &self,
        _: &str,
        _: castwright_api::Shot,
    ) -> Result<Vec<u8>, castwright_api::ScreenshotError> {
        Err(castwright_api::ScreenshotError::NoSuchSource)
    }
    fn size(&self, source: &str) -> Option<(u32, u32)> {
        (source == "cam").then_some((1280, 720))
    }
}

/// An engine-shaped server on a free port; returns its address.
async fn serve(token: Option<&str>) -> std::net::SocketAddr {
    let controls = Controls {
        program: Some(Arc::new(FakeProgram(Mutex::new("scope".into())))),
        live: Some(Arc::new(FakeLive(Mutex::new(None)))),
        audio: Some(Arc::new(FakeAudio(
            Mutex::new(StripInfo {
                source: "mic".into(),
                volume: 1.0,
                mute: false,
                offset_ms: 0,
                peak_db: Some(-18.0),
                sends: Default::default(),
                ducking: None,
                ducked_db: 0.0,
                filters: Vec::new(),
                filters_off: Vec::new(),
                filters_dropped: Vec::new(),
                buffered_ms: None,
                trimmed_ms: None,
                battery: None,
                input: None,
                lost: None,
                muted_talking: None,
                gate_open: Some(true),
                kind: Some("pipewire-audio".into()),
                monitor: Default::default(),
            }),
            Mutex::new(castwright_api::BusInfo {
                id: "phones".into(),
                name: "Headphones".into(),
                device: None,
                volume: 1.0,
                mute: false,
                peak_db: Some(-20.0),
            }),
        ))),
        screenshots: Some(Arc::new(Sizes)),
        scene_items: None,
        editor: Some(Arc::new(editing())),
        layouts: None,
        stream_info: None,
        accounts: None,
        data: Some(Arc::new(castwright_core::data::DataStore::default())),
        program_shm: None,
        token: token.map(Into::into),
        overlay_token: None,
        rotate_overlay_token: None,
        stream_events: None,
        alerts: Default::default(),
        goals: None,
        markers: None,
        markers_config: Default::default(),
        clips_config: Default::default(),
        ads_config: Default::default(),
        credits_config: Default::default(),
        themes_dir: None,
        obs_probe: None,
        obs_dirs: None,
        plugins: None,
        points: None,
        bench: Default::default(),
        dj: Default::default(),
        dj_tracklists: None,
        predictions: None,
        end_stream: None,
        catalog: castwright_api::Catalog {
            plugin_sources: Vec::new(),
            scenes: vec![castwright_api::Named {
                id: "scope".into(),
                name: "Scope Camera".into(),
            }],
            units: vec![castwright_api::CatalogUnit {
                id: "twitch".into(),
                name: "Twitch".into(),
                role: "output",
            }],
        },
    };
    let app = router_with(
        Arc::new(|| json!({"units": {"program": {"state": "live"}}})),
        controls,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The next frame that matches `want`, skipping heartbeats and meters.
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

#[tokio::test]
async fn requests_get_replies_and_changes_reach_every_client() {
    let addr = serve(None).await;
    let (mut a, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let (mut b, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();

    let hello = next(&mut a, |v| v["event"] == "hello").await;
    assert_eq!(hello["data"]["program"]["scene"], "scope");
    assert_eq!(hello["data"]["live"]["live"], false);
    assert_eq!(hello["data"]["audio"]["strips"][0]["source"], "mic");
    assert_eq!(
        hello["data"]["catalog"]["scenes"][0]["name"],
        "Scope Camera"
    );
    assert_eq!(hello["data"]["catalog"]["units"][0]["role"], "output");
    next(&mut b, |v| v["event"] == "hello").await;
    // The same names on request, for clients that refresh after an edit.
    let c = call(&mut a, 9, "catalog.get", json!({})).await;
    assert_eq!(c["result"], hello["data"]["catalog"]);

    let r = call(&mut a, 1, "program.switch", json!({"scene": "overhead"})).await;
    assert_eq!(r["result"]["scene"], "overhead");
    let ev = next(&mut b, |v| v["event"] == "program.scene").await;
    assert_eq!(ev["data"]["scene"], "overhead", "the other client hears it");

    // A change made over plain HTTP is announced too.
    let res = http_post(addr, "/live", json!({"live": true}), None).await;
    assert_eq!(res.0, 200);
    let ev = next(&mut a, |v| v["event"] == "live").await;
    assert_eq!(ev["data"]["live"], true);

    let r = call(
        &mut b,
        2,
        "audio.set",
        json!({"source": "mic", "mute": true}),
    )
    .await;
    assert_eq!(r["result"]["mute"], true);
    let d = call(&mut b, 3, "audio.devices", json!(null)).await;
    assert_eq!(
        d["result"]["devices"],
        json!([
            {"kind": "system", "node": "@DEFAULT_MONITOR@", "name": "System audio",
             "default": false, "following": "LG TV"},
            {"kind": "input", "node": "mic", "name": "DJI Mic", "default": true},
            {"kind": "app", "name": "Spotify", "default": false, "app": "spotify",
             "streams": 1, "playing": false}
        ])
    );
    next(&mut a, |v| {
        v["event"] == "audio.strip" && v["data"]["mute"] == true
    })
    .await;

    let m = next(&mut a, |v| v["event"] == "audio.meters").await;
    assert_eq!(
        m["data"]["mic"], -18.0,
        "strips' peaks stay where they were"
    );
    // The rest of the mix beside them (booth#143); no monitor, guest or Program here.
    assert_eq!(
        m["data"]["@mix"],
        json!({"buses": {"phones": -20.0}, "ducked_db": {"mic": 0.0}, "gate_open": {"mic": true}})
    );

    // A bus's level and mute, announced to every client.
    assert_eq!(
        hello["data"]["audio"]["strips"][0]["kind"],
        "pipewire-audio"
    );
    assert_eq!(hello["data"]["audio"]["buses"][0]["volume"], 1.0);
    let r = call(
        &mut b,
        30,
        "audio.bus.set",
        json!({"bus": "phones", "volume": 0.5, "mute": true}),
    )
    .await;
    assert_eq!(
        (r["result"]["volume"].clone(), r["result"]["mute"].clone()),
        (json!(0.5), json!(true)),
        "{r}"
    );
    let ev = next(&mut a, |v| v["event"] == "audio.bus").await;
    assert_eq!(
        (ev["data"]["id"].clone(), ev["data"]["mute"].clone()),
        (json!("phones"), json!(true))
    );
    let r = call(
        &mut b,
        31,
        "audio.bus.set",
        json!({"bus": "stage", "mute": true}),
    )
    .await;
    assert_eq!(r["error"]["code"], 404, "{r}");
    let r = call(&mut b, 32, "audio.bus.set", json!({"mute": true})).await;
    assert_eq!(r["error"]["code"], 400, "no bus: {r}");
    let r = call(
        &mut b,
        33,
        "audio.bus.set",
        json!({"bus": "phones", "level": 0.2}),
    )
    .await;
    assert_eq!(r["error"]["code"], 400, "a field it doesn't know: {r}");
    let res = http_post(addr, "/buses/phones", json!({"volume": 0.8}), None).await;
    assert_eq!(res.0, 200);
    let ev = next(&mut a, |v| v["event"] == "audio.bus").await;
    assert_eq!(ev["data"]["volume"], 0.8, "an HTTP change is announced too");
    let s = next(&mut a, |v| v["event"] == "status").await;
    assert_eq!(s["data"]["units"]["program"]["state"], "live");

    // A change it doesn't understand is refused, not answered as if it worked (#635).
    let r = call(
        &mut b,
        20,
        "audio.set",
        json!({"source": "mic", "change": {"volume": 0.05}}),
    )
    .await;
    assert_eq!(r["error"]["code"], 400, "{r}");
    assert!(
        r["error"]["message"].as_str().unwrap().contains("change"),
        "names the field: {r}"
    );
    let r = call(
        &mut b,
        21,
        "audio.set",
        json!({"source": "mic", "volum": 0.5}),
    )
    .await;
    assert_eq!(r["error"]["code"], 400, "a misspelling too: {r}");
    let r = call(&mut b, 22, "audio.set", json!({"mute": true})).await;
    assert_eq!(r["error"]["code"], 400, "no source: {r}");
    let r = call(
        &mut b,
        23,
        "audio.duck",
        json!({"source": "mic", "on": true}),
    )
    .await;
    assert_eq!(r["error"]["code"], 400, "{r}");
    let r = call(
        &mut b,
        24,
        "audio.monitor.mode",
        json!({"source": "mic", "mode": "off", "extra": 1}),
    )
    .await;
    assert_eq!(r["error"]["code"], 400, "{r}");

    let r = call(&mut a, 3, "program.switch", json!({"scene": "nope"})).await;
    assert_eq!(r["error"]["code"], 404);
    assert_eq!(r["error"]["message"], "no scene `nope`");
    let r = call(&mut a, 4, "warp.drive", json!({})).await;
    assert_eq!(r["error"]["code"], 404);
    let r = call(&mut a, 5, "program.switch", json!({"scene": 7})).await;
    assert_eq!(r["error"]["code"], 400);
    a.send(Message::text("not json")).await.unwrap();
    let r = next(&mut a, |v| v.get("error").is_some() && v["id"].is_null()).await;
    assert_eq!(r["error"]["code"], 400);
}

#[tokio::test]
async fn the_token_guards_everything_but_health_and_the_page() {
    let addr = serve(Some("s3cret-token")).await;
    assert_eq!(http_get(addr, "/health", None).await, 200);
    let (code, page) = raw(
        addr,
        "GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".into(),
    )
    .await;
    assert_eq!(
        code, 200,
        "the control page is open; it asks for the token itself"
    );
    assert!(page.contains("<title>Castwright</title>"));
    assert!(page.contains("Content-Security-Policy") || page.contains("content-security-policy"));
    assert!(
        !page.contains("s3cret-token"),
        "the page never embeds the token"
    );
    assert_eq!(http_get(addr, "/status", None).await, 401);
    assert_eq!(http_get(addr, "/status", Some("wrong")).await, 401);
    assert_eq!(http_get(addr, "/status", Some("s3cret-token")).await, 200);
    assert_eq!(
        http_get(addr, "/status?token=s3cret-token", None).await,
        200
    );
    assert_eq!(
        http_post(addr, "/live", json!({"live": true}), None)
            .await
            .0,
        401
    );

    let refused = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await;
    assert!(refused.is_err(), "no token, no socket");
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token=s3cret-token"))
            .await
            .unwrap();
    next(&mut ws, |v| v["event"] == "hello").await;
}

/// Minimal HTTP/1.1 over a raw socket, so the tests don't need an HTTP client crate.
async fn raw(addr: std::net::SocketAddr, req: String) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let code = out[9..12].parse().unwrap();
    (code, out)
}

fn auth_header(token: Option<&str>) -> String {
    token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default()
}

async fn http_get(addr: std::net::SocketAddr, path: &str, token: Option<&str>) -> u16 {
    raw(
        addr,
        format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\n{}Connection: close\r\n\r\n",
            auth_header(token)
        ),
    )
    .await
    .0
}

async fn http_post(
    addr: std::net::SocketAddr,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> (u16, String) {
    let body = body.to_string();
    raw(
        addr,
        format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            auth_header(token),
            body.len()
        ),
    )
    .await
}

#[tokio::test]
async fn the_editor_reads_scenes_sources_and_frame_sizes() {
    let addr = serve(None).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    next(&mut ws, |v| v["event"] == "hello").await;
    let label = json!({"op": "set-item", "scene": "scope", "index": 0,
        "name": "Wide", "locked": true});
    call(&mut ws, 1, "edit.apply", label).await;

    let c = call(&mut ws, 2, "edit.config", json!({})).await["result"].clone();
    assert_eq!(c["seq"], 1, "{c}");
    assert_eq!(c["can_undo"], true);
    assert_eq!(c["canvas"]["width"], 1920);
    assert_eq!(c["sources"][0]["id"], "cam");
    assert_eq!(c["sources"][0]["kind"], "test-pattern");
    let item = &c["scenes"][0]["items"][0];
    assert_eq!(
        (&item["source"], &item["name"], &item["locked"]),
        (&json!("cam"), &json!("Wide"), &json!(true))
    );
    assert_eq!(c["sizes"], json!({"cam": [1280, 720]}));
    assert!(c.get("outputs").is_none());

    // The same over HTTP.
    let (code, body) = raw(
        addr,
        "GET /edit/config HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".into(),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert!(body.contains("\"sizes\""), "{body}");
}

#[tokio::test]
async fn edits_apply_undo_and_reach_every_client_and_refusals_say_why() {
    let addr = serve(None).await;
    let (mut a, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let (mut b, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    next(&mut a, |v| v["event"] == "hello").await;
    next(&mut b, |v| v["event"] == "hello").await;

    let move_it = json!({"op": "set-item", "scene": "scope", "index": 0,
        "transform": {"x": 10, "y": 20, "width": 640, "height": 360}});
    let reply = call(&mut a, 1, "edit.apply", move_it).await;
    assert_eq!(reply["result"]["change"]["seq"], 1, "{reply}");
    assert_eq!(reply["result"]["change"]["kind"], "edit");
    assert_eq!(reply["result"]["state"]["can_undo"], true);
    let seen = next(&mut b, |v| v["event"] == "scene.edited").await;
    assert_eq!(seen["data"]["change"]["op"]["transform"]["x"], 10.0);

    let undo = call(&mut b, 2, "edit.undo", json!({})).await;
    assert_eq!(undo["result"]["change"]["kind"], "undo");
    assert_eq!(
        undo["result"]["change"]["op"]["transform"],
        Value::Null,
        "the inverse clears the transform again: {undo}"
    );
    let state = call(&mut a, 3, "edit.get", json!({})).await;
    assert_eq!(
        state["result"],
        json!({"seq": 2, "can_undo": false, "can_redo": true})
    );

    // The camera is on screen: removing it is refused, with the reason.
    let (code, body) = http_post(
        addr,
        "/edit",
        json!({"op": "remove-source", "id": "cam"}),
        None,
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert!(body.contains("cam"), "{body}");
    let (code, _) = http_post(addr, "/edit/redo", json!({}), None).await;
    assert_eq!(code, 200);
    let (code, body) = http_post(addr, "/edit/redo", json!({}), None).await;
    assert_eq!(
        (code, body.contains("nothing to redo")),
        (409, true),
        "{body}"
    );
}

#[tokio::test]
async fn data_values_are_set_read_and_watched_by_pattern() {
    let addr = serve(None).await;
    let (mut a, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let (mut b, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    next(&mut a, |v| v["event"] == "hello").await;
    next(&mut b, |v| v["event"] == "hello").await;

    let res = http_post(
        addr,
        "/data",
        json!({"key": "psu.watts", "value": "12.0 W"}),
        None,
    )
    .await;
    assert_eq!(res.0, 200);
    let r = call(&mut a, 1, "data.watch", json!({"keys": ["psu.*"]})).await;
    assert_eq!(r["result"]["values"]["psu.watts"]["value"], "12.0 W");
    assert_eq!(r["result"]["values"]["psu.watts"]["on_air"], true);

    // b sets a key a isn't watching, then one it is: a hears only the second.
    let r = call(
        &mut b,
        2,
        "data.set",
        json!({"key": "job.customer", "value": "Jo"}),
    )
    .await;
    assert_eq!(r["result"]["on_air"], false, "a customer never goes on air");
    let r = call(
        &mut b,
        3,
        "data.set",
        json!({"key": "psu.watts", "value": "13.1 W"}),
    )
    .await;
    assert_eq!(r["result"]["by"], "api");
    let ev = next(&mut a, |v| v["event"] == "data.changed").await;
    assert_eq!(ev["data"]["key"], "psu.watts");
    assert_eq!(ev["data"]["value"], "13.1 W");

    // b never asked to watch, so it hears no data.changed; its next frame is its own reply.
    let r = call(&mut b, 4, "data.get", json!({"keys": ["job.*"]})).await;
    assert_eq!(r["result"]["values"]["job.customer"]["value"], "Jo");
    assert!(r["result"]["values"].get("psu.watts").is_none());

    let r = call(&mut a, 5, "data.set", json!({"key": "Bad Key", "value": 1})).await;
    assert_eq!(r["error"]["code"], 400);
    assert_eq!(http_get(addr, "/data/psu.watts", None).await, 200);
    assert_eq!(http_get(addr, "/data/nope", None).await, 404);
}

#[tokio::test]
async fn a_loopback_client_leases_the_program_in_shared_memory() {
    use castwright_core::program_shm::ProgramShm;
    let shm = Arc::new(ProgramShm::new(std::env::temp_dir(), 1280, 720, 30));
    let app = router_with(
        Arc::new(|| json!({"units": {}})),
        Controls {
            program_shm: Some(shm.clone()),
            token: Some("t0k".into()),
            ..Controls::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token=t0k"))
        .await
        .unwrap();
    let r = call(&mut ws, 1, "program.shm", json!({"width": 640, "fps": 15})).await;
    let lease = &r["result"];
    assert_eq!(
        (lease["width"].as_u64(), lease["height"].as_u64()),
        (Some(640), Some(360))
    );
    assert_eq!(lease["fps"], 15.0);
    assert!(shm.current(std::time::Instant::now()).is_some());
    let r = call(&mut ws, 2, "program.shm.release", Value::Null).await;
    assert_eq!(r["result"]["released"], true);
    assert!(shm.current(std::time::Instant::now()).is_none());

    // A server that doesn't know who's connected can't tell a local client: refused.
    let addr = serve(None).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let r = call(&mut ws, 1, "program.shm", json!({})).await;
    assert_eq!(r["error"]["code"], 403);
}
