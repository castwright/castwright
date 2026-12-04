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

/// An engine-shaped server on a free port; returns its address.
async fn serve(token: Option<&str>) -> std::net::SocketAddr {
    let controls = Controls {
        program: Some(Arc::new(FakeProgram(Mutex::new("scope".into())))),
        live: Some(Arc::new(FakeLive(Mutex::new(None)))),
        audio: Some(Arc::new(FakeAudio(Mutex::new(StripInfo {
            source: "mic".into(),
            volume: 1.0,
            mute: false,
            offset_ms: 0,
            peak_db: Some(-18.0),
        })))),
        screenshots: None,
        scene_items: None,
        token: token.map(Into::into),
        catalog: castwright_api::Catalog {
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
    next(&mut a, |v| {
        v["event"] == "audio.strip" && v["data"]["mute"] == true
    })
    .await;

    let m = next(&mut a, |v| v["event"] == "audio.meters").await;
    assert_eq!(m["data"]["mic"], -18.0);
    let s = next(&mut a, |v| v["event"] == "status").await;
    assert_eq!(s["data"]["units"]["program"]["state"], "live");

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
