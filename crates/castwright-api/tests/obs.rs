// SPDX-License-Identifier: AGPL-3.0-or-later
//! The obs-websocket subset, against a real listener, speaking the protocol as OBS tools do.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::{
    Api, Catalog, CatalogUnit, Controls, Live, Named, Program, StripChange, StripInfo, SwitchError,
    Transition,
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
        Ok(Some("/rec/castwright-1.mkv".into()))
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

const PASSWORD: &str = "bench-password";

/// Both listeners over one set of controls; returns (native, obs) addresses.
async fn serve() -> (std::net::SocketAddr, std::net::SocketAddr) {
    let named = |id: &str, name: &str| Named {
        id: id.into(),
        name: name.into(),
    };
    let api = Api::new(
        Arc::new(
            || json!({"units": {"program": {"state": "live", "fps": 60.0}}, "stats": {"cpu_percent": 12.5}}),
        ),
        Controls {
            program: Some(Arc::new(FakeProgram(Mutex::new("scope".into())))),
            live: Some(Arc::new(FakeLive::default())),
            audio: Some(Arc::new(FakeAudio(Mutex::new(StripInfo {
                source: "mic".into(),
                volume: 1.0,
                mute: false,
                offset_ms: 0,
                peak_db: None,
            })))),
            token: None,
            catalog: Catalog {
                scenes: vec![
                    named("scope", "Scope Camera"),
                    named("overhead", "Overhead Camera"),
                    named("brb", "Be Right Back"),
                ],
                units: vec![CatalogUnit {
                    id: "mic".into(),
                    name: "Mic".into(),
                    role: "source",
                }],
            },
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
    let r = request(&mut ws, "PauseRecord", json!({})).await;
    assert_eq!(
        r["requestStatus"]["code"], 204,
        "no pausing: OBS's answer for an unknown request"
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
