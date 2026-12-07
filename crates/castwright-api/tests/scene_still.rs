// SPDX-License-Identifier: AGPL-3.0-or-later
//! Scene stills over the API (castwright/castwright#284): `GET /scenes/{id}/still` and
//! `scene.still`, their limits, one still at a time, and the token rules.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use castwright_api::{Api, Controls, SceneStill, ScreenshotError, Screenshots, Shot, ShotFormat};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "full-t0k";
const OVERLAY: &str = "overlay-t0k";

/// Stills of two scenes; records what it was asked for and how many draw at once.
#[derive(Default)]
struct FakeStills {
    shots: Mutex<Vec<(String, Shot)>>,
    drawing: AtomicUsize,
    most: AtomicUsize,
}

impl Screenshots for FakeStills {
    fn screenshot(&self, _: &str, _: Shot) -> Result<Vec<u8>, ScreenshotError> {
        Err(ScreenshotError::NoSuchSource)
    }

    fn scene_still(&self, scene: &str, shot: Shot) -> Result<SceneStill, ScreenshotError> {
        if !["overhead", "scope"].contains(&scene) {
            return Err(ScreenshotError::NoSuchSource);
        }
        let now = self.drawing.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        self.drawing.fetch_sub(1, Ordering::SeqCst);
        self.shots.lock().unwrap().push((scene.into(), shot));
        let w = shot.width.unwrap();
        Ok(SceneStill {
            image: match shot.format {
                ShotFormat::Png => b"\x89PNG-fake".to_vec(),
                ShotFormat::Jpeg => b"\xff\xd8JPEG-fake".to_vec(),
            },
            width: w,
            height: w * 9 / 16,
            sources: vec![("cam".into(), "live"), ("pixy".into(), "placeholder")],
        })
    }
}

async fn serve() -> (std::net::SocketAddr, Arc<FakeStills>) {
    let stills = Arc::new(FakeStills::default());
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            screenshots: Some(stills.clone()),
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            ..Controls::default()
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (addr, stills)
}

/// A GET: its status, its headers (lower-cased) and its body.
async fn get(
    addr: std::net::SocketAddr,
    token: Option<&str>,
    path: &str,
) -> (u16, String, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    let req = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{auth}\r\n");
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..split]).to_ascii_lowercase();
    let code = head[9..12].parse().unwrap();
    (code, head, out[split + 4..].to_vec())
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: std::net::SocketAddr, token: &str) -> Socket {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token={token}"))
        .await
        .unwrap();
    ws
}

async fn call(ws: &mut Socket, id: u64, method: &str, params: Value) -> Value {
    ws.send(Message::text(
        json!({"id": id, "method": method, "params": params}).to_string(),
    ))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let Some(Ok(Message::Text(t))) = ws.next().await else {
                panic!("socket closed")
            };
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["id"] == id {
                return v;
            }
        }
    })
    .await
    .expect("timed out")
}

#[tokio::test]
async fn a_still_over_http_says_what_each_source_showed() {
    let (addr, stills) = serve().await;
    let (code, head, body) = get(addr, Some(TOKEN), "/scenes/overhead/still").await;
    assert_eq!(code, 200, "{head}");
    assert!(head.contains("content-type: image/jpeg"), "{head}");
    assert!(head.contains("cache-control: no-store"), "{head}");
    assert!(head.contains("x-castwright-still-size: 320x180"), "{head}");
    assert!(
        head.contains("x-castwright-still-sources: cam=live,pixy=placeholder"),
        "{head}"
    );
    assert_eq!(body, b"\xff\xd8JPEG-fake");

    let (code, head, body) = get(
        addr,
        Some(TOKEN),
        "/scenes/scope/still?width=99999&format=png",
    )
    .await;
    assert_eq!(code, 200);
    assert!(head.contains("content-type: image/png"), "{head}");
    assert_eq!(body, b"\x89PNG-fake");
    let shots = stills.shots.lock().unwrap().clone();
    assert_eq!(shots[0].1.width, Some(320));
    assert_eq!(shots[0].1.quality, Some(80));
    assert_eq!(shots[1].0, "scope");
    assert_eq!(shots[1].1.width, Some(640), "capped");
    assert_eq!(shots[1].1.quality, None, "PNG has no quality");

    let (code, _, _) = get(addr, Some(TOKEN), "/scenes/nope/still").await;
    assert_eq!(code, 404);
    let (code, _, _) = get(addr, Some(TOKEN), "/scenes/scope/still?format=gif").await;
    assert_eq!(code, 400);
}

#[tokio::test]
async fn a_still_over_the_websocket_is_base64() {
    let (addr, _) = serve().await;
    let mut ws = connect(addr, TOKEN).await;
    let r = call(
        &mut ws,
        1,
        "scene.still",
        json!({"scene": "overhead", "width": 160, "format": "jpg", "quality": 40}),
    )
    .await;
    let res = &r["result"];
    assert_eq!(res["mime"], "image/jpeg", "{r}");
    assert_eq!(
        (res["width"].as_u64(), res["height"].as_u64()),
        (Some(160), Some(90))
    );
    let image = base64::engine::general_purpose::STANDARD
        .decode(res["image"].as_str().unwrap())
        .unwrap();
    assert_eq!(image, b"\xff\xd8JPEG-fake");
    assert_eq!(
        res["sources"],
        json!([{"id": "cam", "shown": "live"}, {"id": "pixy", "shown": "placeholder"}])
    );
    let r = call(&mut ws, 2, "scene.still", json!({"scene": "nope"})).await;
    assert_eq!(r["error"]["code"], 404, "{r}");
}

#[tokio::test]
async fn stills_are_drawn_one_at_a_time() {
    let (addr, stills) = serve().await;
    let gets: Vec<_> = (0..4)
        .map(|_| tokio::spawn(get(addr, Some(TOKEN), "/scenes/overhead/still?width=64")))
        .collect();
    for g in gets {
        assert_eq!(g.await.unwrap().0, 200);
    }
    assert_eq!(stills.shots.lock().unwrap().len(), 4);
    assert_eq!(stills.most.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn only_the_full_token_gets_a_still() {
    let (addr, stills) = serve().await;
    let (code, _, _) = get(addr, Some(OVERLAY), "/scenes/overhead/still").await;
    assert_eq!(code, 403);
    let (code, _, _) = get(addr, None, "/scenes/overhead/still").await;
    assert_eq!(code, 401);
    let mut ws = connect(addr, OVERLAY).await;
    let r = call(&mut ws, 1, "scene.still", json!({"scene": "overhead"})).await;
    assert_eq!(r["error"]["code"], 403, "{r}");
    assert!(stills.shots.lock().unwrap().is_empty(), "nothing was drawn");
}
