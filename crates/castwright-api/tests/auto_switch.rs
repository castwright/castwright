// SPDX-License-Identifier: AGPL-3.0-or-later
//! Auto switching over the API (#415): `/auto-switch` routes in front of the engine's
//! switcher, and the switch path it uses.

use std::sync::{Arc, Mutex};

use castwright_api::auto_switch::AutoSwitch;
use castwright_api::{Api, Controls, Program, SwitchError, Transition};
use serde_json::{Value, json};

const TOKEN: &str = "full-t0k";

#[derive(Default)]
struct FakeSwitcher {
    calls: Mutex<Vec<String>>,
}

impl AutoSwitch for FakeSwitcher {
    fn status(&self) -> Result<Value, String> {
        Ok(json!({ "calibrated": false }))
    }
    fn calibrate(&self, position: &str) -> Result<Value, String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("calibrate {position}"));
        if position == "parked" {
            return Err("no picture from `mevo`".into());
        }
        Ok(json!({ "saved": "x.png" }))
    }
    fn forget(&self, position: &str) -> Result<Value, String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("forget {position}"));
        Ok(json!({ "removed": 2 }))
    }
}

struct FakeProgram(Mutex<String>);

impl Program for FakeProgram {
    fn scenes(&self) -> Vec<String> {
        vec!["overhead".into(), "scope".into()]
    }
    fn current(&self) -> String {
        self.0.lock().unwrap().clone()
    }
    fn switch(&self, scene: &str, t: Transition) -> Result<(), SwitchError> {
        assert_eq!(t, Transition::Cut);
        if !self.scenes().iter().any(|s| s == scene) {
            return Err(SwitchError::UnknownScene(scene.into()));
        }
        *self.0.lock().unwrap() = scene.into();
        Ok(())
    }
}

fn api() -> Api {
    Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            program: Some(Arc::new(FakeProgram(Mutex::new("overhead".into())))),
            token: Some(TOKEN.into()),
            ..Controls::default()
        },
    )
}

async fn serve(api: &Api) -> std::net::SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    addr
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

#[tokio::test]
async fn without_a_switcher_the_routes_say_it_is_off() {
    let addr = serve(&api()).await;
    let (code, body) = call(addr, "GET", "/auto-switch", None).await;
    assert_eq!(code, 404);
    assert!(
        body["error"].as_str().unwrap().contains("[auto_switch]"),
        "{body}"
    );
}

#[tokio::test]
async fn the_routes_reach_the_switcher() {
    let api = api();
    let fake = Arc::new(FakeSwitcher::default());
    api.set_auto_switch(fake.clone());
    let addr = serve(&api).await;
    let (code, body) = call(addr, "GET", "/auto-switch", None).await;
    assert_eq!((code, body), (200, json!({ "calibrated": false })));
    let (code, body) = call(
        addr,
        "POST",
        "/auto-switch/calibrate",
        Some(json!({"position": "in"})),
    )
    .await;
    assert_eq!((code, body), (200, json!({ "saved": "x.png" })));
    let (code, body) = call(
        addr,
        "POST",
        "/auto-switch/calibrate",
        Some(json!({"position": "parked"})),
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"], "no picture from `mevo`");
    let (code, _) = call(
        addr,
        "POST",
        "/auto-switch/forget",
        Some(json!({"position": "sideways"})),
    )
    .await;
    assert_eq!(code, 400);
    let (code, body) = call(
        addr,
        "POST",
        "/auto-switch/forget",
        Some(json!({"position": "in"})),
    )
    .await;
    assert_eq!((code, body), (200, json!({ "removed": 2 })));
    assert_eq!(
        *fake.calls.lock().unwrap(),
        ["calibrate in", "calibrate parked", "forget in"]
    );
}

#[tokio::test]
async fn switch_program_cuts_like_the_api_does() {
    let api = api();
    assert_eq!(api.program_scene().as_deref(), Some("overhead"));
    api.switch_program("scope").unwrap();
    assert_eq!(api.program_scene().as_deref(), Some("scope"));
    let e = api.switch_program("nope").unwrap_err();
    assert_eq!(e.code, 404);
}
