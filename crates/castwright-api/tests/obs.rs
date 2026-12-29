// SPDX-License-Identifier: AGPL-3.0-or-later
//! The obs-websocket subset, against a real listener, speaking the protocol as OBS tools do.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{
    Api, Catalog, CatalogUnit, Controls, Live, Named, Program, SceneItemInfo, SceneItems,
    ScreenshotError, Screenshots, Shot, StripChange, StripInfo, SwitchError, Transition,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

struct FakeProgram(Mutex<String>);
impl Program for FakeProgram {
    fn scenes(&self) -> Vec<String> {
        vec!["scope".into(), "overhead".into(), "brb".into()]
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

/// Live and recording, as the engine does them: going live records unless a recording is
/// running; going off air stops the recording going live started.
#[derive(Default)]
struct FakeLive {
    live: Mutex<Option<std::time::SystemTime>>,
    /// When, and whether going live started it.
    record: Mutex<Option<(std::time::SystemTime, bool)>>,
    paused: Mutex<bool>,
}
impl Live for FakeLive {
    fn live_since(&self) -> Option<std::time::SystemTime> {
        *self.live.lock().unwrap()
    }
    fn set_live(&self, live: bool, _end: bool) -> Result<(), String> {
        *self.live.lock().unwrap() = live.then(std::time::SystemTime::now);
        let mut rec = self.record.lock().unwrap();
        match (live, *rec) {
            (true, None) => *rec = Some((std::time::SystemTime::now(), true)),
            (false, Some((_, true))) => *rec = None,
            _ => {}
        }
        Ok(())
    }
    fn recording_since(&self) -> Option<std::time::SystemTime> {
        self.record.lock().unwrap().map(|(t, _)| t)
    }
    fn set_recording(&self, on: bool) -> Result<Option<String>, String> {
        *self.record.lock().unwrap() = on.then(|| (std::time::SystemTime::now(), false));
        *self.paused.lock().unwrap() = false;
        Ok(Some("/rec/castwright-1.mkv".into()))
    }
    fn recording_paused(&self) -> bool {
        *self.paused.lock().unwrap()
    }
    fn recording_paused_for(&self) -> Duration {
        // Paused since the recording started, as far as the duration is concerned.
        match (*self.paused.lock().unwrap(), *self.record.lock().unwrap()) {
            (true, Some((t, _))) => t.elapsed().unwrap_or_default(),
            _ => Duration::ZERO,
        }
    }
    fn pause_recording(&self, paused: bool) -> Result<bool, String> {
        if self.record.lock().unwrap().is_none() {
            return Err("not recording".into());
        }
        let mut p = self.paused.lock().unwrap();
        let changed = *p != paused;
        *p = paused;
        Ok(changed)
    }
}

struct FakeAudio(Mutex<StripInfo>);
impl castwright_api::Audio for FakeAudio {
    fn strips(&self) -> Vec<StripInfo> {
        vec![self.0.lock().unwrap().clone()]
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
}

/// Answers with a description of what was asked, so tests can check the request reached it.
struct FakeShots;
impl Screenshots for FakeShots {
    fn screenshot(&self, source: &str, shot: Shot) -> Result<Vec<u8>, ScreenshotError> {
        match source {
            "cam" | "program" => Ok(format!(
                "{source} {:?} {:?}x{:?} q{:?}",
                shot.format, shot.width, shot.height, shot.quality
            )
            .into_bytes()),
            "mic" => Err(ScreenshotError::NoSuchSource),
            _ => Err(ScreenshotError::Failed("no frame yet".into())),
        }
    }
}

/// Scope Camera holds a camera, a nested background scene and two copies of a logo.
struct FakeItems(Mutex<Vec<SceneItemInfo>>);
impl FakeItems {
    fn new() -> Self {
        let item = |id, source: &str, name: &str, is_scene, enabled| SceneItemInfo {
            id,
            source: source.into(),
            name: name.into(),
            is_scene,
            enabled,
        };
        Self(Mutex::new(vec![
            item(1, "overhead", "Overhead Camera", true, true),
            item(2, "pixy", "PIXY", false, true),
            item(3, "logo", "Logo", false, false),
            item(4, "logo", "Logo", false, true),
        ]))
    }
}
impl SceneItems for FakeItems {
    fn items(&self, scene: &str) -> Option<Vec<SceneItemInfo>> {
        (scene == "scope").then(|| self.0.lock().unwrap().clone())
    }
    fn set_enabled(&self, scene: &str, id: u32, enabled: bool) -> Result<(), String> {
        let mut items = self.0.lock().unwrap();
        match items.iter_mut().find(|i| scene == "scope" && i.id == id) {
            Some(i) => {
                i.enabled = enabled;
                Ok(())
            }
            None => Err("no such item".into()),
        }
    }
}

const PASSWORD: &str = "bench-password";

/// Both listeners over one set of controls; returns (native, obs) addresses.
async fn serve() -> (std::net::SocketAddr, std::net::SocketAddr) {
    serve_with(Arc::new(FakeLive::default())).await
}

/// The API and obs-websocket listeners, over `live`.
async fn serve_with(live: Arc<dyn Live>) -> (std::net::SocketAddr, std::net::SocketAddr) {
    serve_full(live, None).await
}

/// As [`serve_with`], with the engine's radio outputs if given.
async fn serve_full(
    live: Arc<dyn Live>,
    radio: Option<Arc<dyn castwright_api::radio::Radio>>,
) -> (std::net::SocketAddr, std::net::SocketAddr) {
    let named = |id: &str, name: &str| Named {
        id: id.into(),
        name: name.into(),
    };
    let api = Api::new(
        Arc::new(
            || json!({"units": {"program": {"state": "live", "fps": 60.0}, "twitch": {"state": "live"}, "rec": {"state": "stopped"}}, "stats": {"cpu_percent": 12.5}}),
        ),
        Controls {
            program: Some(Arc::new(FakeProgram(Mutex::new("scope".into())))),
            live: Some(live),
            audio: Some(Arc::new(FakeAudio(Mutex::new(StripInfo {
                source: "mic".into(),
                volume: 1.0,
                mute: false,
                offset_ms: 0,
                peak_db: None,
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
                gate_open: None,
                kind: None,
                monitor: Default::default(),
            })))),
            screenshots: Some(Arc::new(FakeShots)),
            scene_items: Some(Arc::new(FakeItems::new())),
            editor: None,
            layouts: None,
            stream_info: None,
            accounts: None,
            data: None,
            program_shm: None,
            token: None,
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
            catalog: Catalog {
                plugin_sources: Vec::new(),
                scenes: vec![
                    named("scope", "Scope Camera"),
                    named("overhead", "Overhead Camera"),
                    named("brb", "Be Right Back"),
                ],
                units: vec![
                    CatalogUnit {
                        id: "mic".into(),
                        name: "Mic".into(),
                        role: "source",
                    },
                    CatalogUnit {
                        id: "cam".into(),
                        name: "Overhead Cam".into(),
                        role: "source",
                    },
                    CatalogUnit {
                        id: "youtube".into(),
                        name: "YouTube".into(),
                        role: "output",
                    },
                    CatalogUnit {
                        id: "twitch".into(),
                        name: "Twitch".into(),
                        role: "output",
                    },
                    CatalogUnit {
                        id: "rec".into(),
                        name: "Local recording".into(),
                        role: "recording",
                    },
                ],
            },
        },
    );
    if let Some(r) = radio {
        api.set_radio(r);
    }
    let mut addrs = Vec::new();
    for app in [api.router(), api.obs_router(Some(PASSWORD.into()))] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        addrs.push(l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    }
    (addrs[0], addrs[1])
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn recv(ws: &mut Socket) -> Message {
    tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out")
        .expect("closed")
        .expect("error")
}

async fn next_op(ws: &mut Socket, op: u64, want: impl Fn(&Value) -> bool) -> Value {
    loop {
        if let Message::Text(t) = recv(ws).await {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["op"] == op && want(&v["d"]) {
                return v["d"].clone();
            }
        }
    }
}

/// Connect and identify the way benchhud does.
async fn identify(addr: std::net::SocketAddr, password: &str, subs: Option<u32>) -> Socket {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .unwrap();
    let hello = next_op(&mut ws, 0, |_| true).await;
    assert_eq!(hello["rpcVersion"], 1);
    let auth = &hello["authentication"];
    let mut d = json!({
        "rpcVersion": 1,
        "authentication": castwright_api::obs::auth_response(
            password,
            auth["salt"].as_str().unwrap(),
            auth["challenge"].as_str().unwrap()
        ),
    });
    if let Some(s) = subs {
        d["eventSubscriptions"] = s.into();
    }
    ws.send(Message::text(json!({"op": 1, "d": d}).to_string()))
        .await
        .unwrap();
    ws
}

async fn request(ws: &mut Socket, kind: &str, data: Value) -> Value {
    let id = format!("{kind}-{}", rand_id());
    ws.send(Message::text(
        json!({"op": 6, "d": {"requestType": kind, "requestId": id, "requestData": data}})
            .to_string(),
    ))
    .await
    .unwrap();
    next_op(ws, 7, |d| d["requestId"] == id.as_str()).await
}

fn rand_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

async fn closed_with(ws: &mut Socket) -> CloseCode {
    loop {
        match recv(ws).await {
            Message::Close(Some(f)) => return f.code,
            Message::Close(None) => panic!("closed without a code"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn wrong_password_and_skipping_identify_are_refused() {
    let (_, obs) = serve().await;
    let mut ws = identify(obs, "not-the-password", None).await;
    assert_eq!(closed_with(&mut ws).await, CloseCode::Library(4009));

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{obs}"))
        .await
        .unwrap();
    next_op(&mut ws, 0, |_| true).await;
    ws.send(Message::text(
        json!({"op": 6, "d": {"requestType": "GetSceneList", "requestId": "1"}}).to_string(),
    ))
    .await
    .unwrap();
    assert_eq!(closed_with(&mut ws).await, CloseCode::Library(4007));
}

#[tokio::test]
async fn benchhud_lists_and_switches_scenes() {
    let (native, obs) = serve().await;
    // benchhud subscribes to scene events only.
    let mut hud = identify(obs, PASSWORD, Some(1 << 2)).await;
    assert_eq!(
        next_op(&mut hud, 2, |_| true).await["negotiatedRpcVersion"],
        1
    );
    let mut deck = identify(obs, PASSWORD, None).await;
    next_op(&mut deck, 2, |_| true).await;

    let list = request(&mut hud, "GetSceneList", json!(null)).await;
    assert_eq!(list["requestStatus"]["code"], 100);
    let body = &list["responseData"];
    assert_eq!(body["currentProgramSceneName"], "Scope Camera");
    // Bottom-first, as OBS sends it; benchhud reverses it back.
    let names: Vec<&str> = body["scenes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["sceneName"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Be Right Back", "Overhead Camera", "Scope Camera"]);
    assert_eq!(body["scenes"][0]["sceneIndex"], 0);

    let r = request(
        &mut hud,
        "SetCurrentProgramScene",
        json!({"sceneName": "Overhead Camera"}),
    )
    .await;
    assert_eq!(r["requestStatus"]["result"], true);
    let ev = next_op(&mut deck, 5, |d| {
        d["eventType"] == "CurrentProgramSceneChanged"
    })
    .await;
    assert_eq!(ev["eventData"]["sceneName"], "Overhead Camera");
    assert_eq!(ev["eventIntent"], 4);

    // A switch from the control page reaches benchhud too.
    let body = r#"{"scene":"brb"}"#;
    let req = format!(
        "POST /program/scene HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(native).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    }
    let ev = next_op(&mut hud, 5, |d| {
        d["eventType"] == "CurrentProgramSceneChanged"
            && d["eventData"]["sceneName"] == "Be Right Back"
    })
    .await;
    assert_eq!(ev["eventData"]["sceneUuid"], "brb");

    let r = request(
        &mut hud,
        "SetCurrentProgramScene",
        json!({"sceneName": "Nope"}),
    )
    .await;
    assert_eq!(r["requestStatus"]["code"], 600);
    let r = request(&mut hud, "SetCurrentProgramScene", json!({})).await;
    assert_eq!(r["requestStatus"]["code"], 300);
    let r = request(&mut hud, "GetCurrentProgramScene", json!({})).await;
    assert_eq!(r["responseData"]["sceneName"], "Be Right Back");
}

#[tokio::test]
async fn stream_inputs_stats_and_unknown_requests() {
    let (_, obs) = serve().await;
    let mut ws = identify(obs, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;

    let r = request(&mut ws, "GetStreamStatus", json!({})).await;
    assert_eq!(r["responseData"]["outputActive"], false);
    let r = request(&mut ws, "StopStream", json!({})).await;
    assert_eq!(r["requestStatus"]["code"], 501);
    let r = request(&mut ws, "StartStream", json!({})).await;
    assert_eq!(r["requestStatus"]["code"], 100);
    let ev = next_op(&mut ws, 5, |d| d["eventType"] == "StreamStateChanged").await;
    assert_eq!(ev["eventData"]["outputActive"], true);
    let r = request(&mut ws, "StartStream", json!({})).await;
    assert_eq!(r["requestStatus"]["code"], 500);
    let r = request(&mut ws, "ToggleStream", json!({})).await;
    assert_eq!(r["responseData"]["outputActive"], false);

    let r = request(&mut ws, "ToggleInputMute", json!({"inputName": "Mic"})).await;
    assert_eq!(r["responseData"]["inputMuted"], true);
    let ev = next_op(&mut ws, 5, |d| d["eventType"] == "InputMuteStateChanged").await;
    assert_eq!(ev["eventData"]["inputName"], "Mic");
    let r = request(&mut ws, "GetInputMute", json!({"inputName": "Mic"})).await;
    assert_eq!(r["responseData"]["inputMuted"], true);
    let r = request(
        &mut ws,
        "SetInputMute",
        json!({"inputName": "Mic", "inputMuted": false}),
    )
    .await;
    assert_eq!(r["requestStatus"]["result"], true);
    let r = request(
        &mut ws,
        "SetInputMute",
        json!({"inputName": "Kazoo", "inputMuted": true}),
    )
    .await;
    assert_eq!(r["requestStatus"]["code"], 600);

    let r = request(&mut ws, "GetStats", json!({})).await;
    assert_eq!(r["responseData"]["activeFps"], 60.0);
    assert_eq!(r["responseData"]["cpuUsage"], 12.5);
    let r = request(&mut ws, "GetVersion", json!({})).await;
    assert_eq!(r["responseData"]["rpcVersion"], 1);
    assert!(
        r["responseData"]["availableRequests"]
            .as_array()
            .unwrap()
            .contains(&json!("SetCurrentProgramScene"))
    );
    assert_eq!(
        r["responseData"]["supportedImageFormats"],
        json!(["png", "jpg", "jpeg"])
    );
    let r = request(&mut ws, "SplitRecordFile", json!({})).await;
    assert_eq!(
        r["requestStatus"]["code"], 204,
        "not here: OBS's answer for an unknown request"
    );

    ws.send(Message::text(
        json!({"op": 8, "d": {"requestId": "b", "haltOnFailure": true, "requests": [
            {"requestType": "GetCurrentProgramScene", "requestId": "1"},
            {"requestType": "Nope", "requestId": "2"},
            {"requestType": "GetVersion", "requestId": "3"},
        ]}})
        .to_string(),
    ))
    .await
    .unwrap();
    let b = next_op(&mut ws, 9, |d| d["requestId"] == "b").await;
    let results = b["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "halts at the failure");
    assert_eq!(results[1]["requestStatus"]["code"], 204);
}

fn decoded(r: &Value) -> String {
    use base64::Engine;
    let data = r["responseData"]["imageData"].as_str().unwrap();
    let (head, b64) = data.split_once(',').unwrap();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap();
    format!("{head},{}", String::from_utf8(bytes).unwrap())
}

#[tokio::test]
async fn a_scene_switcher_screenshots_a_camera_and_the_program() {
    let (_, obs) = serve().await;
    let mut ws = identify(obs, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;

    // By name, as OBS tools send it; a lone width keeps the aspect ratio.
    let r = request(
        &mut ws,
        "GetSourceScreenshot",
        json!({"sourceName": "Overhead Cam", "imageFormat": "jpg", "imageWidth": 320, "imageCompressionQuality": 70}),
    )
    .await;
    assert_eq!(r["requestStatus"]["code"], 100, "{r}");
    assert_eq!(
        decoded(&r),
        "data:image/jpeg;base64,cam Jpeg Some(320)xNone qSome(70)"
    );
    // By UUID (the source id), PNG, default quality.
    let r = request(
        &mut ws,
        "GetSourceScreenshot",
        json!({"sourceUuid": "cam", "imageFormat": "png", "imageCompressionQuality": -1}),
    )
    .await;
    assert_eq!(decoded(&r), "data:image/png;base64,cam Png NonexNone qNone");
    // The scene on program is the program output.
    let r = request(
        &mut ws,
        "GetSourceScreenshot",
        json!({"sourceName": "Scope Camera", "imageFormat": "png"}),
    )
    .await;
    assert_eq!(
        decoded(&r),
        "data:image/png;base64,program Png NonexNone qNone"
    );
}

#[tokio::test]
async fn screenshot_requests_that_cant_be_met_say_why() {
    let (_, obs) = serve().await;
    let mut ws = identify(obs, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;
    let code = |r: Value| r["requestStatus"]["code"].as_u64().unwrap();
    let cases = [
        (json!({"imageFormat": "png"}), 300, "no source"),
        (json!({"sourceName": "Overhead Cam"}), 300, "no format"),
        (
            json!({"sourceName": "Overhead Cam", "imageFormat": "webp"}),
            400,
            "format",
        ),
        (
            json!({"sourceName": "Overhead Cam", "imageFormat": 3}),
            401,
            "format type",
        ),
        (
            json!({"sourceName": "Overhead Cam", "imageFormat": "png", "imageWidth": 4}),
            402,
            "too small",
        ),
        (
            json!({"sourceName": "Overhead Cam", "imageFormat": "png", "imageHeight": "big"}),
            401,
            "size type",
        ),
        (
            json!({"sourceName": "Overhead Cam", "imageFormat": "jpg", "imageCompressionQuality": 101}),
            402,
            "quality",
        ),
        (
            json!({"sourceName": "Nope", "imageFormat": "png"}),
            600,
            "unknown source",
        ),
        (
            json!({"sourceName": "YouTube", "imageFormat": "png"}),
            600,
            "an output isn't a source",
        ),
        (
            json!({"sourceName": "Mic", "imageFormat": "png"}),
            600,
            "audio only",
        ),
        (
            json!({"sourceName": "Be Right Back", "imageFormat": "png"}),
            702,
            "scene not on program",
        ),
    ];
    for (data, want, why) in cases {
        let r = request(&mut ws, "GetSourceScreenshot", data.clone()).await;
        assert_eq!(code(r.clone()), want, "{why}: {data} → {r}");
        assert!(r["requestStatus"]["comment"].is_string(), "{why}: says why");
    }
}

#[tokio::test]
async fn recording_starts_and_stops_on_its_own_or_with_the_stream() {
    let (_, obs) = serve().await;
    let mut ws = identify(obs, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;
    let active = |r: &Value| r["responseData"]["outputActive"].clone();

    let r = request(&mut ws, "GetRecordStatus", json!({})).await;
    assert_eq!(active(&r), false);
    assert_eq!(r["responseData"]["outputPaused"], false);
    let r = request(&mut ws, "StopRecord", json!({})).await;
    assert_eq!(r["requestStatus"]["code"], 501, "not recording");

    // Off air, on its own.
    let r = request(&mut ws, "StartRecord", json!({})).await;
    assert_eq!(r["requestStatus"]["code"], 100, "{r}");
    let ev = next_op(&mut ws, 5, |d| d["eventType"] == "RecordStateChanged").await;
    assert_eq!(ev["eventData"]["outputActive"], true);
    assert_eq!(
        ev["eventData"]["outputState"],
        "OBS_WEBSOCKET_OUTPUT_STARTED"
    );
    let r = request(&mut ws, "StartRecord", json!({})).await;
    assert_eq!(r["requestStatus"]["code"], 500, "already recording");
    let r = request(&mut ws, "GetRecordStatus", json!({})).await;
    assert_eq!(active(&r), true);
    let r = request(&mut ws, "StopRecord", json!({})).await;
    assert_eq!(r["responseData"]["outputPath"], "/rec/castwright-1.mkv");
    let ev = next_op(&mut ws, 5, |d| d["eventType"] == "RecordStateChanged").await;
    assert_eq!(ev["eventData"]["outputActive"], false);
    assert_eq!(ev["eventData"]["outputPath"], "/rec/castwright-1.mkv");

    // Going live records too, and says so; going off air stops it.
    request(&mut ws, "StartStream", json!({})).await;
    let ev = next_op(&mut ws, 5, |d| d["eventType"] == "RecordStateChanged").await;
    assert_eq!(ev["eventData"]["outputActive"], true);
    request(&mut ws, "StopStream", json!({})).await;
    let ev = next_op(&mut ws, 5, |d| d["eventType"] == "RecordStateChanged").await;
    assert_eq!(ev["eventData"]["outputActive"], false);

    // A recording started first keeps going after the stream ends.
    let r = request(&mut ws, "ToggleRecord", json!({})).await;
    assert_eq!(active(&r), true);
    request(&mut ws, "StartStream", json!({})).await;
    request(&mut ws, "StopStream", json!({})).await;
    let r = request(&mut ws, "GetRecordStatus", json!({})).await;
    assert_eq!(active(&r), true, "still recording");
    let r = request(&mut ws, "ToggleRecord", json!({})).await;
    assert_eq!(active(&r), false);
}

#[tokio::test]
async fn a_stream_deck_lists_and_toggles_scene_items() {
    let (_, obs) = serve().await;
    let mut ws = identify(obs, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;

    let r = request(
        &mut ws,
        "GetSceneItemList",
        json!({"sceneName": "Scope Camera"}),
    )
    .await;
    let items = r["responseData"]["sceneItems"].as_array().unwrap().clone();
    assert_eq!(items.len(), 4);
    assert_eq!(items[0]["sceneItemId"], 1);
    assert_eq!(
        items[0]["sceneItemIndex"], 0,
        "bottom first, as OBS lists them"
    );
    assert_eq!(items[0]["sourceName"], "Overhead Camera");
    assert_eq!(items[0]["sourceType"], "OBS_SOURCE_TYPE_SCENE");
    assert_eq!(items[1]["sourceName"], "PIXY");
    assert_eq!(items[1]["sourceType"], "OBS_SOURCE_TYPE_INPUT");
    assert_eq!(items[2]["sceneItemEnabled"], false);

    let id = |r: Value| r["responseData"]["sceneItemId"].clone();
    let find = |name: &str, offset: i64| json!({"sceneName": "Scope Camera", "sourceName": name, "searchOffset": offset});
    assert_eq!(
        id(request(&mut ws, "GetSceneItemId", find("PIXY", 0)).await),
        2
    );
    assert_eq!(
        id(request(&mut ws, "GetSceneItemId", find("Logo", 0)).await),
        3
    );
    assert_eq!(
        id(request(&mut ws, "GetSceneItemId", find("Logo", 1)).await),
        4
    );
    assert_eq!(
        id(request(&mut ws, "GetSceneItemId", find("Logo", -1)).await),
        4
    );
    assert_eq!(
        id(request(&mut ws, "GetSceneItemId", find("pixy", 0)).await),
        2,
        "by uuid"
    );

    let r = request(
        &mut ws,
        "SetSceneItemEnabled",
        json!({"sceneUuid": "scope", "sceneItemId": 2, "sceneItemEnabled": false}),
    )
    .await;
    assert_eq!(r["requestStatus"]["code"], 100, "{r}");
    let ev = next_op(&mut ws, 5, |d| {
        d["eventType"] == "SceneItemEnableStateChanged"
    })
    .await;
    assert_eq!(
        ev["eventData"],
        json!({"sceneName": "Scope Camera", "sceneUuid": "scope", "sceneItemId": 2, "sceneItemEnabled": false})
    );
    let r = request(
        &mut ws,
        "GetSceneItemEnabled",
        json!({"sceneName": "Scope Camera", "sceneItemId": 2}),
    )
    .await;
    assert_eq!(r["responseData"]["sceneItemEnabled"], false);
}

#[tokio::test]
async fn scene_item_requests_that_cant_be_met_say_why() {
    let (_, obs) = serve().await;
    let mut ws = identify(obs, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;
    let cases = [
        ("GetSceneItemList", json!({}), 300),
        ("GetSceneItemList", json!({"sceneName": "Nope"}), 600),
        ("GetSceneItemId", json!({"sceneName": "Scope Camera"}), 300),
        (
            "GetSceneItemId",
            json!({"sceneName": "Scope Camera", "sourceName": "Nope"}),
            600,
        ),
        (
            "GetSceneItemId",
            json!({"sceneName": "Scope Camera", "sourceName": "Logo", "searchOffset": 5}),
            600,
        ),
        (
            "GetSceneItemId",
            json!({"sceneName": "Scope Camera", "sourceName": "Logo", "searchOffset": -2}),
            402,
        ),
        (
            "GetSceneItemEnabled",
            json!({"sceneName": "Scope Camera"}),
            300,
        ),
        (
            "GetSceneItemEnabled",
            json!({"sceneName": "Scope Camera", "sceneItemId": "2"}),
            401,
        ),
        (
            "GetSceneItemEnabled",
            json!({"sceneName": "Scope Camera", "sceneItemId": 9}),
            600,
        ),
        (
            "SetSceneItemEnabled",
            json!({"sceneName": "Scope Camera", "sceneItemId": 2}),
            300,
        ),
        (
            "SetSceneItemEnabled",
            json!({"sceneName": "Scope Camera", "sceneItemId": 2, "sceneItemEnabled": "no"}),
            401,
        ),
    ];
    for (kind, data, want) in cases {
        let r = request(&mut ws, kind, data.clone()).await;
        assert_eq!(r["requestStatus"]["code"], want, "{kind} {data} → {r}");
    }
}

#[tokio::test]
async fn a_multistream_helper_sees_which_outputs_are_running() {
    let (_, obs) = serve().await;
    let mut ws = identify(obs, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;
    let r = request(&mut ws, "GetOutputList", json!({})).await;
    assert_eq!(r["requestStatus"]["code"], 100, "{r}");
    let outputs = r["responseData"]["outputs"].as_array().unwrap();
    let seen: Vec<(&str, &str, bool)> = outputs
        .iter()
        .map(|o| {
            (
                o["outputName"].as_str().unwrap(),
                o["outputKind"].as_str().unwrap(),
                o["outputActive"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("YouTube", "rtmp_output", false),
            ("Twitch", "rtmp_output", true),
            ("Local recording", "ffmpeg_muxer", false),
        ],
        "sources aren't outputs; a stopped or absent unit isn't active"
    );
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

/// An obs-websocket listener over an editable config: a camera in "Scope Camera".
async fn serve_editing() -> std::net::SocketAddr {
    let config = castwright_core::Config::from_toml(
        r##"
schema_version = 1
[[source]]
id = "cam"
name = "Camera"
kind = "test-pattern"
[[source]]
id = "page"
name = "Chat"
kind = "browser"
url = "https://example.invalid/chat"
width = 400
height = 600
[[scene]]
id = "scope"
name = "Scope Camera"
[[scene.items]]
source = "cam"
filters = [{ type = "chroma-key", color = "#00ff00" }, { type = "sharpen", amount = 0.2 }]
[[scene]]
id = "overhead"
name = "Overhead"
[[scene.items]]
source = "cam"
filters = [{ type = "chroma-key", color = "#00ff00" }, { type = "sharpen", amount = 0.2 }]
"##,
    )
    .unwrap();
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            editor: Some(Arc::new(Editing(Mutex::new(
                castwright_core::edit::Document::unsaved(config),
            )))),
            ..Controls::default()
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = api.obs_router(Some(PASSWORD.into()));
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    addr
}

fn ok(r: &Value) -> &Value {
    assert_eq!(r["requestStatus"]["result"], true, "{r}");
    &r["responseData"]
}

fn code(r: &Value) -> u64 {
    assert_eq!(r["requestStatus"]["result"], false, "{r}");
    r["requestStatus"]["code"].as_u64().unwrap()
}

#[tokio::test]
async fn a_stream_deck_moves_resizes_and_builds_scenes() {
    let addr = serve_editing().await;
    let mut ws = identify(addr, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;
    let scope = json!({"sceneName": "Scope Camera", "sceneItemId": 1});

    let t = request(&mut ws, "GetSceneItemTransform", scope.clone()).await;
    assert_eq!(
        ok(&t)["sceneItemTransform"]["boundsType"],
        "OBS_BOUNDS_NONE"
    );
    // It draws at its own size: a position alone has nothing to move.
    let mut d = scope.clone();
    d["sceneItemTransform"] = json!({"positionX": 10});
    assert_eq!(
        code(&request(&mut ws, "SetSceneItemTransform", d.clone()).await),
        300
    );

    d["sceneItemTransform"] = json!({"positionX": 10, "positionY": 20, "boundsWidth": 640, "boundsHeight": 360, "cropLeft": 8});
    ok(&request(&mut ws, "SetSceneItemTransform", d.clone()).await);
    let ev = next_op(&mut ws, 5, |e| {
        e["eventType"] == "SceneItemTransformChanged"
    })
    .await;
    assert_eq!(ev["eventData"]["sceneName"], "Scope Camera");
    assert_eq!(ev["eventData"]["sceneItemTransform"]["positionX"], 10.0);
    let t = request(&mut ws, "GetSceneItemTransform", scope.clone()).await;
    let t = &ok(&t)["sceneItemTransform"];
    assert_eq!(
        (&t["boundsWidth"], &t["boundsType"], &t["cropLeft"]),
        (&json!(640.0), &json!("OBS_BOUNDS_STRETCH"), &json!(8))
    );
    d["sceneItemTransform"] =
        json!({"positionX": 30, "boundsAlignment": 0, "boundsType": "OBS_BOUNDS_SCALE_INNER"});
    ok(&request(&mut ws, "SetSceneItemTransform", d.clone()).await);
    let t = request(&mut ws, "GetSceneItemTransform", scope.clone()).await;
    let t = &ok(&t)["sceneItemTransform"];
    assert_eq!(
        (&t["positionX"], &t["positionY"], &t["boundsType"]),
        (&json!(30.0), &json!(20.0), &json!("OBS_BOUNDS_SCALE_INNER"))
    );

    for bad in [
        json!({"scaleX": 2}),
        json!({"rotation": 45}),
        json!({"alignment": 0}),
    ] {
        d["sceneItemTransform"] = bad;
        assert_eq!(
            code(&request(&mut ws, "SetSceneItemTransform", d.clone()).await),
            400
        );
    }

    let made = request(
        &mut ws,
        "CreateScene",
        json!({"sceneName": "Be Right Back"}),
    )
    .await;
    assert_eq!(ok(&made)["sceneUuid"], "be-right-back");
    next_op(&mut ws, 5, |e| e["eventType"] == "SceneCreated").await;
    assert_eq!(
        code(
            &request(
                &mut ws,
                "CreateScene",
                json!({"sceneName": "Be Right Back"})
            )
            .await
        ),
        400
    );
    let brb = |extra: Value| {
        let mut v = json!({"sceneName": "Be Right Back"});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    };
    let item = request(
        &mut ws,
        "CreateSceneItem",
        brb(json!({"sourceName": "Camera"})),
    )
    .await;
    assert_eq!(ok(&item)["sceneItemId"], 1);
    let ev = next_op(&mut ws, 5, |e| e["eventType"] == "SceneItemCreated").await;
    assert_eq!(ev["eventData"]["sourceName"], "Camera");
    assert_eq!(
        code(
            &request(
                &mut ws,
                "CreateSceneItem",
                brb(json!({"sourceName": "Nope"}))
            )
            .await
        ),
        600
    );

    let mut dup = scope.clone();
    dup["destinationSceneName"] = "Be Right Back".into();
    let copy = request(&mut ws, "DuplicateSceneItem", dup).await;
    assert_eq!(ok(&copy)["sceneItemId"], 2);
    let t = request(
        &mut ws,
        "GetSceneItemTransform",
        brb(json!({"sceneItemId": 2})),
    )
    .await;
    assert_eq!(
        ok(&t)["sceneItemTransform"]["positionX"],
        30.0,
        "the copy keeps its box"
    );

    ok(&request(
        &mut ws,
        "SetSceneItemIndex",
        brb(json!({"sceneItemId": 2, "sceneItemIndex": 0})),
    )
    .await);
    next_op(&mut ws, 5, |e| e["eventType"] == "SceneItemListReindexed").await;
    let i = request(&mut ws, "GetSceneItemIndex", brb(json!({"sceneItemId": 1}))).await;
    assert_eq!(ok(&i)["sceneItemIndex"], 0);
    let t = request(
        &mut ws,
        "GetSceneItemTransform",
        brb(json!({"sceneItemId": 1})),
    )
    .await;
    assert_eq!(
        ok(&t)["sceneItemTransform"]["positionX"],
        30.0,
        "the copy is at the bottom now"
    );
    assert_eq!(
        code(
            &request(
                &mut ws,
                "SetSceneItemIndex",
                brb(json!({"sceneItemId": 1, "sceneItemIndex": 5}))
            )
            .await
        ),
        402
    );

    ok(&request(&mut ws, "SetSceneName", brb(json!({"newSceneName": "BRB"}))).await);
    let ev = next_op(&mut ws, 5, |e| e["eventType"] == "SceneNameChanged").await;
    assert_eq!(ev["eventData"]["sceneName"], "BRB");
    ok(&request(
        &mut ws,
        "RemoveSceneItem",
        json!({"sceneName": "BRB", "sceneItemId": 1}),
    )
    .await);
    next_op(&mut ws, 5, |e| e["eventType"] == "SceneItemRemoved").await;
    ok(&request(&mut ws, "RemoveScene", json!({"sceneName": "BRB"})).await);
    next_op(&mut ws, 5, |e| e["eventType"] == "SceneRemoved").await;
    // The camera is in "Scope Camera" and nothing refers to that scene: it can go too, but
    // an unknown one can't.
    assert_eq!(
        code(&request(&mut ws, "RemoveScene", json!({"sceneName": "BRB"})).await),
        600
    );
}

#[tokio::test]
async fn a_stream_deck_tunes_and_toggles_filters_and_edits_an_input() {
    let addr = serve_editing().await;
    let mut ws = identify(addr, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;

    let list = request(
        &mut ws,
        "GetSourceFilterList",
        json!({"sourceName": "Camera"}),
    )
    .await;
    let filters = ok(&list)["filters"].as_array().unwrap().clone();
    let names: Vec<_> = filters
        .iter()
        .map(|f| f["filterName"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Chroma Key", "Sharpen"]);
    assert_eq!(filters[0]["filterKind"], "chroma_key_filter_v2");
    assert_eq!(filters[0]["filterSettings"]["similarity"], 400.0);

    let set = json!({"sourceName": "Camera", "filterName": "Chroma Key",
        "filterSettings": {"similarity": 120}});
    ok(&request(&mut ws, "SetSourceFilterSettings", set).await);
    let ev = next_op(&mut ws, 5, |e| {
        e["eventType"] == "SourceFilterSettingsChanged"
    })
    .await;
    assert_eq!(ev["eventData"]["filterSettings"]["similarity"], 120.0);
    let f = request(
        &mut ws,
        "GetSourceFilter",
        json!({"sourceName": "Camera", "filterName": "Chroma Key"}),
    )
    .await;
    let f = ok(&f);
    assert_eq!(
        (
            &f["filterSettings"]["similarity"],
            &f["filterSettings"]["key_color"]
        ),
        (&json!(120.0), &json!(0xFF00_FF00u32)),
        "overlay keeps the colour: {f}"
    );

    let off = json!({"sourceName": "Camera", "filterName": "Chroma Key", "filterEnabled": false});
    ok(&request(&mut ws, "SetSourceFilterEnabled", off).await);
    let ev = next_op(&mut ws, 5, |e| {
        e["eventType"] == "SourceFilterEnableStateChanged"
    })
    .await;
    assert_eq!(ev["eventData"]["filterEnabled"], false);
    let list = request(
        &mut ws,
        "GetSourceFilterList",
        json!({"sourceName": "Camera"}),
    )
    .await;
    let filters = ok(&list)["filters"].as_array().unwrap().clone();
    assert_eq!(
        filters
            .iter()
            .map(|f| (f["filterName"].clone(), f["filterEnabled"].clone()))
            .collect::<Vec<_>>(),
        [
            (json!("Sharpen"), json!(true)),
            (json!("Chroma Key"), json!(false))
        ]
    );
    assert_eq!(
        filters[1]["filterSettings"]["similarity"], 120.0,
        "kept while off"
    );
    let on = json!({"sourceName": "Camera", "filterName": "Chroma Key", "filterEnabled": true});
    ok(&request(&mut ws, "SetSourceFilterEnabled", on).await);

    for (kind, d, want) in [
        (
            "GetSourceFilter",
            json!({"sourceName": "Camera", "filterName": "Nope"}),
            600,
        ),
        ("GetSourceFilterList", json!({"sourceName": "Nope"}), 600),
        (
            "SetSourceFilterEnabled",
            json!({"sourceName": "Camera", "filterName": "Sharpen"}),
            300,
        ),
    ] {
        assert_eq!(code(&request(&mut ws, kind, d).await), want, "{kind}");
    }

    let s = request(&mut ws, "GetInputSettings", json!({"inputName": "Chat"})).await;
    let s = ok(&s);
    assert_eq!(
        (&s["inputKind"], &s["inputSettings"]["width"]),
        (&json!("browser_source"), &json!(400))
    );
    ok(&request(
        &mut ws,
        "SetInputSettings",
        json!({"inputName": "Chat", "inputSettings": {"width": 500}}),
    )
    .await);
    let ev = next_op(&mut ws, 5, |e| e["eventType"] == "InputSettingsChanged").await;
    assert_eq!(
        (
            &ev["eventData"]["inputSettings"]["width"],
            &ev["eventData"]["inputSettings"]["height"]
        ),
        (&json!(500), &json!(600))
    );
    let bad = json!({"inputName": "Chat", "inputSettings": {"width": "wide"}});
    assert_eq!(code(&request(&mut ws, "SetInputSettings", bad).await), 400);
}

#[tokio::test]
async fn pausing_a_recording_answers_and_announces_like_obs() {
    let (_, obs) = serve().await;
    let mut ws = identify(obs, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;
    let code = |r: &Value| r["requestStatus"]["code"].clone();
    let status = |r: &Value| {
        (
            r["responseData"]["outputActive"].clone(),
            r["responseData"]["outputPaused"].clone(),
        )
    };

    // Nothing recording: every pause request is OutputNotRunning.
    for kind in ["PauseRecord", "ResumeRecord", "ToggleRecordPause"] {
        let r = request(&mut ws, kind, json!({})).await;
        assert_eq!(code(&r), 501, "{kind}: {r}");
    }

    request(&mut ws, "StartRecord", json!({})).await;
    next_op(&mut ws, 5, |d| d["eventType"] == "RecordStateChanged").await;
    let r = request(&mut ws, "ResumeRecord", json!({})).await;
    assert_eq!(code(&r), 503, "not paused: {r}");

    let r = request(&mut ws, "PauseRecord", json!({})).await;
    assert_eq!(code(&r), 100, "{r}");
    let ev = next_op(&mut ws, 5, |d| d["eventType"] == "RecordStateChanged").await;
    assert_eq!(ev["eventData"]["outputActive"], true);
    assert_eq!(
        ev["eventData"]["outputState"],
        "OBS_WEBSOCKET_OUTPUT_PAUSED"
    );
    assert_eq!(ev["eventData"]["outputPath"], Value::Null);
    let r = request(&mut ws, "GetRecordStatus", json!({})).await;
    assert_eq!(status(&r), (json!(true), json!(true)));
    // Time paused isn't recorded: the fake has been paused all along.
    assert!(
        r["responseData"]["outputDuration"].as_u64().unwrap() < 50,
        "{r}"
    );
    let r = request(&mut ws, "PauseRecord", json!({})).await;
    assert_eq!(code(&r), 502, "already paused: {r}");

    let r = request(&mut ws, "ResumeRecord", json!({})).await;
    assert_eq!(code(&r), 100, "{r}");
    let ev = next_op(&mut ws, 5, |d| d["eventType"] == "RecordStateChanged").await;
    assert_eq!(
        ev["eventData"]["outputState"],
        "OBS_WEBSOCKET_OUTPUT_RESUMED"
    );
    assert_eq!(ev["eventData"]["outputActive"], true);

    let r = request(&mut ws, "ToggleRecordPause", json!({})).await;
    assert_eq!(r["responseData"]["outputPaused"], true, "{r}");
    let ev = next_op(&mut ws, 5, |d| d["eventType"] == "RecordStateChanged").await;
    assert_eq!(
        ev["eventData"]["outputState"],
        "OBS_WEBSOCKET_OUTPUT_PAUSED"
    );
    let r = request(&mut ws, "ToggleRecordPause", json!({})).await;
    assert_eq!(r["responseData"]["outputPaused"], false, "{r}");
    next_op(&mut ws, 5, |d| {
        d["eventData"]["outputState"] == "OBS_WEBSOCKET_OUTPUT_RESUMED"
    })
    .await;

    // Stopping while paused stops, and says so.
    request(&mut ws, "PauseRecord", json!({})).await;
    next_op(&mut ws, 5, |d| {
        d["eventData"]["outputState"] == "OBS_WEBSOCKET_OUTPUT_PAUSED"
    })
    .await;
    let r = request(&mut ws, "StopRecord", json!({})).await;
    assert_eq!(code(&r), 100, "{r}");
    let ev = next_op(&mut ws, 5, |d| d["eventType"] == "RecordStateChanged").await;
    assert_eq!(
        ev["eventData"]["outputState"],
        "OBS_WEBSOCKET_OUTPUT_STOPPED"
    );
    let r = request(&mut ws, "GetRecordStatus", json!({})).await;
    assert_eq!(status(&r), (json!(false), json!(false)));
}

/// One HTTP request to the API (no token configured), and its status and JSON body.
async fn http(addr: std::net::SocketAddr, method: &str, path: &str, body: &str) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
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

#[tokio::test]
async fn the_api_pauses_and_resumes_a_recording() {
    let (api, _) = serve().await;
    let (code, body) = http(api, "POST", "/record/pause", "").await;
    assert_eq!(code, 409, "not recording: {body}");
    assert_eq!(body["error"], "not recording");

    http(api, "POST", "/record", r#"{"recording": true}"#).await;
    let (code, body) = http(api, "POST", "/record/pause", "").await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        (body["recording_paused"].clone(), body["changed"].clone()),
        (json!(true), json!(true))
    );
    // Pausing again is fine and changes nothing.
    let (code, body) = http(api, "POST", "/record/pause", "").await;
    assert_eq!((code, body["changed"].clone()), (200, json!(false)));
    let (_, live) = http(api, "GET", "/live", "").await;
    assert_eq!(live["recording_paused"], true, "{live}");
    let (code, body) = http(api, "POST", "/record/resume", "").await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["recording_paused"], false);
    assert_eq!(body["changed"], true);
}

/// Recording on a clock the test moves by hand, with the engine's own pause count.
struct ClockLive {
    wall: std::time::SystemTime,
    mono: std::time::Instant,
    /// How far the test has moved the clock.
    moved: Mutex<Duration>,
    record: Mutex<Option<std::time::SystemTime>>,
    pause: Mutex<castwright_api::PauseClock>,
}
impl ClockLive {
    fn new() -> Self {
        Self {
            wall: std::time::SystemTime::now(),
            mono: std::time::Instant::now(),
            moved: Mutex::new(Duration::ZERO),
            record: Mutex::new(None),
            pause: Mutex::new(Default::default()),
        }
    }
    fn advance(&self, by: Duration) {
        *self.moved.lock().unwrap() += by;
    }
    fn mono_now(&self) -> std::time::Instant {
        self.mono + *self.moved.lock().unwrap()
    }
}
impl Live for ClockLive {
    fn live_since(&self) -> Option<std::time::SystemTime> {
        None
    }
    fn set_live(&self, _live: bool, _end: bool) -> Result<(), String> {
        Err("not in this test".into())
    }
    fn now(&self) -> std::time::SystemTime {
        self.wall + *self.moved.lock().unwrap()
    }
    fn recording_since(&self) -> Option<std::time::SystemTime> {
        *self.record.lock().unwrap()
    }
    fn set_recording(&self, on: bool) -> Result<Option<String>, String> {
        *self.record.lock().unwrap() = on.then(|| self.now());
        *self.pause.lock().unwrap() = Default::default();
        Ok(Some("/rec/castwright-1.mkv".into()))
    }
    fn recording_paused(&self) -> bool {
        self.pause.lock().unwrap().paused()
    }
    fn recording_paused_for(&self) -> Duration {
        self.pause.lock().unwrap().total(self.mono_now())
    }
    fn pause_recording(&self, paused: bool) -> Result<bool, String> {
        if self.record.lock().unwrap().is_none() {
            return Err("not recording".into());
        }
        let now = self.mono_now();
        let mut p = self.pause.lock().unwrap();
        Ok(if paused { p.pause(now) } else { p.resume(now) })
    }
}

/// `/live`, the `record` event and `GetRecordStatus` agree on the recorded time, and `/live`
/// says how long the recording has been paused, a running pause included.
#[tokio::test]
async fn live_says_recorded_and_paused_time_as_get_record_status_does() {
    let live = Arc::new(ClockLive::new());
    let (api, obs) = serve_with(live.clone()).await;
    let (mut events, _) = tokio_tungstenite::connect_async(format!("ws://{api}/ws"))
        .await
        .unwrap();
    let mut deck = identify(obs, PASSWORD, None).await;
    next_op(&mut deck, 2, |_| true).await;
    let times = |v: &Value| (v["recording_ms"].clone(), v["recording_paused_ms"].clone());
    let record_event = async |ws: &mut Socket| loop {
        let Message::Text(t) = recv(ws).await else {
            continue;
        };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["event"] == "record" {
            break v["data"].clone();
        }
    };
    // `/live` and `GetRecordStatus` at the same moment: the two times, and the duration.
    let mut check = async |recorded: u64, paused: u64| {
        let (_, l) = http(api, "GET", "/live", "").await;
        assert_eq!(times(&l), (json!(recorded), json!(paused)), "{l}");
        let r = request(&mut deck, "GetRecordStatus", json!({})).await;
        assert_eq!(r["responseData"]["outputDuration"], recorded, "{r}");
        assert_eq!(l["recording_ms"], r["responseData"]["outputDuration"]);
    };

    // Not recording: the fields are left out.
    let (_, l) = http(api, "GET", "/live", "").await;
    assert!(l.get("recording_ms").is_none(), "{l}");
    assert!(l.get("recording_paused_ms").is_none(), "{l}");

    http(api, "POST", "/record", r#"{"recording": true}"#).await;
    let ev = record_event(&mut events).await;
    assert_eq!(times(&ev), (json!(0), json!(0)), "{ev}");
    live.advance(Duration::from_secs(10));
    check(10_000, 0).await;

    // After a pause, nothing's been paused yet.
    let (_, body) = http(api, "POST", "/record/pause", "").await;
    assert_eq!(times(&body), (json!(10_000), json!(0)), "{body}");
    let ev = record_event(&mut events).await;
    assert_eq!(ev["state"], "paused");
    assert_eq!(times(&ev), (json!(10_000), json!(0)), "{ev}");

    // During it, the paused time grows and the recorded time holds.
    live.advance(Duration::from_millis(4_250));
    check(10_000, 4_250).await;

    // After the resume, the recorded time grows again and the paused time holds.
    let (_, body) = http(api, "POST", "/record/resume", "").await;
    assert_eq!(times(&body), (json!(10_000), json!(4_250)), "{body}");
    let ev = record_event(&mut events).await;
    assert_eq!(ev["state"], "resumed");
    assert_eq!(times(&ev), (json!(10_000), json!(4_250)), "{ev}");
    live.advance(Duration::from_secs(5));
    check(15_000, 4_250).await;

    // A second pause adds to the first.
    http(api, "POST", "/record/pause", "").await;
    live.advance(Duration::from_secs(2));
    check(15_000, 6_250).await;

    // Stopped: left out again, from the reply, the event and `/live`.
    let (_, body) = http(api, "POST", "/record", r#"{"recording": false}"#).await;
    assert!(body.get("recording_ms").is_none(), "{body}");
    let ev = loop {
        let ev = record_event(&mut events).await;
        if ev["recording"] == false {
            break ev;
        }
    };
    assert!(ev.get("recording_paused_ms").is_none(), "{ev}");
    let (_, l) = http(api, "GET", "/live", "").await;
    assert!(l.get("recording_ms").is_none(), "{l}");
    let r = request(&mut deck, "GetRecordStatus", json!({})).await;
    assert_eq!(r["responseData"]["outputDuration"], 0, "{r}");
}

/// One radio output, as the engine reports it, that remembers what it was asked.
#[derive(Default)]
struct FakeRadio(Mutex<Vec<String>>);
impl castwright_api::radio::Radio for FakeRadio {
    fn list(&self) -> Vec<Value> {
        vec![self.status("night").unwrap()]
    }
    fn status(&self, id: &str) -> Result<Value, castwright_api::radio::RadioError> {
        if id != "night" {
            return Err(castwright_api::radio::RadioError::NotFound(format!(
                "no radio output `{id}`"
            )));
        }
        let live = self.0.lock().unwrap().last().is_some_and(|c| c != "stop");
        Ok(json!({
            "id": "night", "protocol": "icecast", "host": "127.0.0.1", "port": 8000,
            "mount": "/live", "tls": false, "codec": "mp3", "bitrate_kbps": 128,
            "state": if live { "live" } else { "disconnected" },
            "listeners": if live { json!(4) } else { Value::Null },
        }))
    }
    fn start(&self, id: &str) -> Result<Value, castwright_api::radio::RadioError> {
        self.0.lock().unwrap().push("start".into());
        self.status(id)
    }
    fn stop(&self, id: &str) -> Result<Value, castwright_api::radio::RadioError> {
        self.0.lock().unwrap().push("stop".into());
        self.status(id)
    }
    fn push_metadata(
        &self,
        id: &str,
        song: &str,
    ) -> Result<Value, castwright_api::radio::RadioError> {
        self.0.lock().unwrap().push(format!("song {song}"));
        self.status(id)
    }
    fn listeners(&self, id: &str) -> Result<Value, castwright_api::radio::RadioError> {
        self.status(id)
    }
}

async fn vendor(ws: &mut Socket, kind: &str, data: Value) -> Value {
    request(
        ws,
        "CallVendorRequest",
        json!({"vendorName": "obs-radio-output", "requestType": kind, "requestData": data}),
    )
    .await
}

#[tokio::test]
async fn a_tool_built_for_obs_radio_output_drives_the_radio() {
    let radio = Arc::new(FakeRadio::default());
    let (_, obs) = serve_full(Arc::new(FakeLive::default()), Some(radio.clone())).await;
    let mut ws = identify(obs, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;

    let r = request(&mut ws, "GetVersion", json!({})).await;
    let available = r["responseData"]["availableRequests"].as_array().unwrap();
    assert!(available.iter().any(|k| k == "CallVendorRequest"));

    let r = vendor(&mut ws, "radio.status", json!({})).await;
    assert_eq!(r["requestStatus"]["code"], 100, "{r}");
    let out = &r["responseData"];
    assert_eq!(out["vendorName"], "obs-radio-output");
    assert_eq!(out["requestType"], "radio.status");
    assert_eq!(out["responseData"]["outputActive"], false);
    assert_eq!(out["responseData"]["source"], "config");
    assert_eq!(out["responseData"]["mount"], "/live");

    let r = vendor(&mut ws, "radio.start", json!({})).await;
    assert_eq!(r["responseData"]["responseData"], json!({"ok": true}));
    let r = vendor(&mut ws, "radio.status", json!({})).await;
    assert_eq!(r["responseData"]["responseData"]["state"], "connected");
    let r = vendor(&mut ws, "radio.getListeners", json!({})).await;
    assert_eq!(
        r["responseData"]["responseData"],
        json!({"listeners": 4, "valid": true})
    );
    let r = vendor(
        &mut ws,
        "radio.pushMetadata",
        json!({"title": "Artist - Title"}),
    )
    .await;
    assert_eq!(r["responseData"]["responseData"], json!({"ok": true}));
    // No request data at all is fine, as in obs-websocket.
    let r = request(
        &mut ws,
        "CallVendorRequest",
        json!({"vendorName": "obs-radio-output", "requestType": "radio.stop"}),
    )
    .await;
    assert_eq!(r["responseData"]["responseData"], json!({"ok": true}));
    assert_eq!(
        *radio.0.lock().unwrap(),
        ["start", "song Artist - Title", "stop"]
    );

    // What obs-websocket says for a vendor or request it doesn't have.
    let r = request(
        &mut ws,
        "CallVendorRequest",
        json!({"vendorName": "obs-advanced-scene-switcher", "requestType": "x"}),
    )
    .await;
    assert_eq!(r["requestStatus"]["code"], 600);
    let r = vendor(&mut ws, "radio.rewind", json!({})).await;
    assert_eq!(r["requestStatus"]["code"], 600);
    let r = request(
        &mut ws,
        "CallVendorRequest",
        json!({"requestType": "radio.status"}),
    )
    .await;
    assert_eq!(r["requestStatus"]["code"], 300);
    let r = request(
        &mut ws,
        "CallVendorRequest",
        json!({"vendorName": "obs-radio-output", "requestType": "radio.status", "requestData": 3}),
    )
    .await;
    assert_eq!(r["requestStatus"]["code"], 401);
}

#[tokio::test]
async fn without_radio_outputs_the_vendor_isnt_there() {
    let (_, obs) = serve().await;
    let mut ws = identify(obs, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;
    let r = vendor(&mut ws, "radio.status", json!({})).await;
    assert_eq!(r["requestStatus"]["code"], 600);
    assert_eq!(
        r["requestStatus"]["comment"],
        "No vendor was found by that name."
    );
}

/// The engine's editor without an engine, naming what's running from its config as the
/// engine's `catalog()` does: every scene, and every source as a `source` unit.
struct LiveEditing(Mutex<castwright_core::edit::Document>);
impl castwright_api::Editor for LiveEditing {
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
    fn catalog(&self) -> Option<Catalog> {
        let c = self.config();
        Some(Catalog {
            plugin_sources: Vec::new(),
            scenes: c
                .scenes
                .iter()
                .map(|s| Named {
                    id: s.id.as_str().into(),
                    name: s.name.clone(),
                })
                .collect(),
            units: c
                .sources
                .iter()
                .map(|s| CatalogUnit {
                    id: s.id.as_str().into(),
                    name: s.name.clone(),
                    role: "source",
                })
                .collect(),
        })
    }
}

/// A program switch over whatever scenes the editor has now, as the engine's is.
struct EditedProgram {
    editor: Arc<LiveEditing>,
    current: Mutex<String>,
}
impl Program for EditedProgram {
    fn scenes(&self) -> Vec<String> {
        use castwright_api::Editor;
        self.editor
            .config()
            .scenes
            .iter()
            .map(|s| s.id.as_str().to_string())
            .collect()
    }
    fn current(&self) -> String {
        self.current.lock().unwrap().clone()
    }
    fn switch(&self, scene: &str, _: Transition) -> Result<(), SwitchError> {
        if !self.scenes().iter().any(|s| s == scene) {
            return Err(SwitchError::UnknownScene(scene.into()));
        }
        *self.current.lock().unwrap() = scene.into();
        Ok(())
    }
}

/// Every source has a frame: the still says which one was asked for.
struct AnyShots;
impl Screenshots for AnyShots {
    fn screenshot(&self, source: &str, _: Shot) -> Result<Vec<u8>, ScreenshotError> {
        Ok(source.as_bytes().to_vec())
    }
}

/// The API and obs-websocket listeners over a live editor: one camera in one scene at
/// start-up, and an empty start-up catalog, so every name has to come from the editor.
async fn serve_live_editing() -> (std::net::SocketAddr, std::net::SocketAddr) {
    let config = castwright_core::Config::from_toml(
        r#"
schema_version = 1
[[source]]
id = "cam"
name = "Overhead Cam"
kind = "test-pattern"
[[scene]]
id = "scope"
name = "Scope Camera"
[[scene.items]]
source = "cam"
"#,
    )
    .unwrap();
    let editor = Arc::new(LiveEditing(Mutex::new(
        castwright_core::edit::Document::unsaved(config),
    )));
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            program: Some(Arc::new(EditedProgram {
                editor: editor.clone(),
                current: Mutex::new("scope".into()),
            })),
            screenshots: Some(Arc::new(AnyShots)),
            editor: Some(editor),
            ..Controls::default()
        },
    );
    let mut addrs = Vec::new();
    for app in [api.router(), api.obs_router(Some(PASSWORD.into()))] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        addrs.push(l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    }
    (addrs[0], addrs[1])
}

/// What a screenshot request got back: the still's text, or the status code and comment.
async fn shot_of(ws: &mut Socket, data: Value) -> Result<String, (u64, String)> {
    let mut data = data;
    data["imageFormat"] = "png".into();
    let r = request(ws, "GetSourceScreenshot", data).await;
    match r["requestStatus"]["code"].as_u64().unwrap() {
        100 => Ok(decoded(&r)
            .trim_start_matches("data:image/png;base64,")
            .to_string()),
        code => Err((
            code,
            r["requestStatus"]["comment"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )),
    }
}

async fn edit(api: std::net::SocketAddr, op: Value) {
    let (code, body) = http(api, "POST", "/edit", &op.to_string()).await;
    assert_eq!(code, 200, "{op} → {body}");
}

#[tokio::test]
async fn scenes_and_sources_edited_live_can_be_screenshotted_without_a_restart() {
    let (api, obs) = serve_live_editing().await;
    let mut ws = identify(obs, PASSWORD, None).await;
    next_op(&mut ws, 2, |_| true).await;

    // Added through the editor, as the booth adds them (#872).
    edit(
        api,
        json!({"op": "add-source", "index": 1, "source":
            {"id": "credits-bg", "name": "Credits Background", "kind": "test-pattern"}}),
    )
    .await;
    edit(
        api,
        json!({"op": "add-scene", "index": 1, "scene":
            {"id": "credits", "name": "Credits", "items": [{"source": "credits-bg"}]}}),
    )
    .await;
    let r = request(
        &mut ws,
        "SetCurrentProgramScene",
        json!({"sceneName": "Credits"}),
    )
    .await;
    assert_eq!(r["requestStatus"]["code"], 100, "{r}");

    let by_name = |n: &str| json!({ "sourceName": n });
    assert_eq!(
        shot_of(&mut ws, by_name("Credits")).await,
        Ok("program".into())
    );
    assert_eq!(
        shot_of(&mut ws, by_name("Credits Background")).await,
        Ok("credits-bg".into())
    );
    assert_eq!(
        shot_of(&mut ws, json!({"sourceUuid": "credits-bg"})).await,
        Ok("credits-bg".into())
    );
    // The start-up camera still answers.
    assert_eq!(
        shot_of(&mut ws, by_name("Overhead Cam")).await,
        Ok("cam".into())
    );

    // Renamed: the new names answer, the old ones don't.
    edit(
        api,
        json!({"op": "rename-scene", "id": "credits", "name": "Roll Credits"}),
    )
    .await;
    edit(
        api,
        json!({"op": "set-source", "source":
            {"id": "credits-bg", "name": "Credits Plate", "kind": "test-pattern"}}),
    )
    .await;
    assert_eq!(
        shot_of(&mut ws, by_name("Roll Credits")).await,
        Ok("program".into())
    );
    assert_eq!(
        shot_of(&mut ws, by_name("Credits Plate")).await,
        Ok("credits-bg".into())
    );
    for old in ["Credits", "Credits Background"] {
        let r = shot_of(&mut ws, by_name(old)).await;
        assert_eq!(r.as_ref().map_err(|e| e.0), Err(600), "{old}: {r:?}");
    }
    let r = request(&mut ws, "GetSceneList", json!({})).await;
    assert_eq!(
        r["responseData"]["currentProgramSceneName"], "Roll Credits",
        "{r}"
    );

    // Off program, the scene is known but not rendered.
    let r = request(
        &mut ws,
        "SetCurrentProgramScene",
        json!({"sceneName": "Scope Camera"}),
    )
    .await;
    assert_eq!(r["requestStatus"]["code"], 100, "{r}");
    let r = shot_of(&mut ws, by_name("Roll Credits")).await;
    assert_eq!(r.as_ref().map_err(|e| e.0), Err(702), "{r:?}");

    // Removed: refused cleanly, by name and by id, with the reason.
    edit(api, json!({"op": "remove-scene", "id": "credits"})).await;
    edit(api, json!({"op": "remove-source", "id": "credits-bg"})).await;
    for gone in [
        by_name("Roll Credits"),
        by_name("Credits Plate"),
        json!({"sourceUuid": "credits-bg"}),
    ] {
        let r = shot_of(&mut ws, gone.clone()).await;
        let (code, why) = r.clone().unwrap_err();
        assert_eq!(code, 600, "{gone}: {r:?}");
        assert!(why.starts_with("No source named"), "{gone}: {why}");
    }
}
