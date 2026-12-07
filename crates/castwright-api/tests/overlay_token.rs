// SPDX-License-Identifier: AGPL-3.0-or-later
//! `GET /overlay-token` and `POST /overlay-token/rotate` (#275) against a real listener: only
//! the API token gets the overlay token, a rotate kills the old one everywhere (pages, routes,
//! open WebSockets) and tells API clients, and no token ever reaches a log line.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_api::Controls;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "full-t0k-2f9c";
const OVERLAY: &str = "overlay-t0k-8b1e";
const ROTATED: &str = "rotated-t0k-55d0";

/// Every log line, at every level, from every crate.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One subscriber for the whole test binary, so every crate's lines land in it
/// whatever thread they come from.
fn logs() -> &'static Captured {
    static LOGS: std::sync::OnceLock<Captured> = std::sync::OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Captured::default();
        let sink = logs.clone();
        // Everything at TRACE except this test's own WebSocket client, which logs the
        // request it sends, token and all. The engine never runs that code.
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(
                "trace,tungstenite::handshake::client=off",
            ))
            .with_writer(move || sink.clone())
            .with_ansi(false)
            .init();
        logs
    })
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

async fn serve(
    rotate: Option<castwright_api::overlay_token::RotateOverlayToken>,
) -> std::net::SocketAddr {
    logs();
    let api = castwright_api::Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            rotate_overlay_token: rotate,
            ..Controls::default()
        },
    );
    let app = api.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// A request over a raw socket: `(status, body)`.
async fn call(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\n{auth}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    let code = head[9..12].parse().unwrap();
    (code, serde_json::from_str(body).unwrap_or(Value::Null))
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn ws(addr: std::net::SocketAddr, token: &str) -> Socket {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token={token}"))
        .await
        .unwrap();
    next(&mut ws, |v| v["event"] == "hello").await;
    ws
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
    .expect("timed out")
}

/// Whether the server hangs up on `ws` within a few seconds.
async fn closes(ws: &mut Socket) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return true,
                Some(Ok(_)) => {}
            }
        }
    })
    .await
    .unwrap_or(false)
}

fn rotate_to(token: &'static str) -> castwright_api::overlay_token::RotateOverlayToken {
    Arc::new(move || Ok(token.to_string()))
}

#[tokio::test]
async fn the_api_token_gets_the_overlay_token_and_the_overlay_token_gets_403() {
    let addr = serve(None).await;
    let (code, body) = call(addr, "GET", "/overlay-token", Some(TOKEN)).await;
    assert_eq!(code, 200);
    assert_eq!(body, json!({ "token": OVERLAY }));

    let (code, body) = call(addr, "GET", "/overlay-token", Some(OVERLAY)).await;
    assert_eq!(code, 403, "{body}");
    assert!(!body.to_string().contains(OVERLAY));
    let (code, _) = call(
        addr,
        "GET",
        &format!("/overlay-token?token={OVERLAY}"),
        None,
    )
    .await;
    assert_eq!(code, 403, "the query-string form too");
    let (code, _) = call(addr, "POST", "/overlay-token/rotate", Some(OVERLAY)).await;
    assert_eq!(code, 403, "nor can it rotate");
    let (code, _) = call(addr, "GET", "/overlay-token", None).await;
    assert_eq!(code, 401);
    let (code, _) = call(addr, "GET", "/overlay-token", Some("wrong")).await;
    assert_eq!(code, 401);

    // Not over the WebSocket: its frames are logged at TRACE.
    let mut full = ws(addr, TOKEN).await;
    full.send(Message::text(r#"{"id":1,"method":"overlay-token.get"}"#))
        .await
        .unwrap();
    let r = next(&mut full, |v| v["id"] == 1).await;
    assert_eq!(r["error"]["code"], 404, "{r}");
}

#[tokio::test]
async fn rotating_kills_the_old_token_everywhere_and_tells_api_clients() {
    let addr = serve(Some(rotate_to(ROTATED))).await;
    let page = |t: &str| format!("/overlays/leaderboard?token={t}");
    assert_eq!(call(addr, "GET", &page(OVERLAY), None).await.0, 200);
    let mut desk = ws(addr, TOKEN).await;
    let mut overlay = ws(addr, OVERLAY).await;

    let (code, body) = call(addr, "POST", "/overlay-token/rotate", Some(TOKEN)).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body, json!({ "token": ROTATED }));

    // The event carries no token: desks fetch it again.
    let ev = next(&mut desk, |v| v["event"] == "overlay-token.rotated").await;
    assert_eq!(ev["data"], json!({}));
    assert!(
        closes(&mut overlay).await,
        "an overlay connected with the old token is hung up"
    );

    // The old token is dead on every route an overlay uses; the new one works.
    assert_eq!(call(addr, "GET", &page(OVERLAY), None).await.0, 401);
    assert_eq!(
        call(addr, "GET", "/stream-events", Some(OVERLAY)).await.0,
        401
    );
    assert!(
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token={OVERLAY}"))
            .await
            .is_err()
    );
    assert_eq!(call(addr, "GET", &page(ROTATED), None).await.0, 200);
    let (_, body) = call(addr, "GET", "/overlay-token", Some(TOKEN)).await;
    assert_eq!(body, json!({ "token": ROTATED }));
    assert_eq!(call(addr, "GET", "/program", Some(ROTATED)).await.0, 403);
}

#[tokio::test]
async fn a_rotate_that_cant_be_kept_changes_nothing() {
    let addr = serve(Some(Arc::new(|| {
        Err("the overlay token comes from CASTWRIGHT_OVERLAY_TOKEN".into())
    })))
    .await;
    let (code, body) = call(addr, "POST", "/overlay-token/rotate", Some(TOKEN)).await;
    assert_eq!(code, 409);
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|e| e.contains("CASTWRIGHT_OVERLAY_TOKEN")),
        "{body}"
    );
    let (_, body) = call(addr, "GET", "/overlay-token", Some(TOKEN)).await;
    assert_eq!(body, json!({ "token": OVERLAY }), "the old token stays");

    // An engine with no way to rotate says so.
    let addr = serve(None).await;
    assert_eq!(
        call(addr, "POST", "/overlay-token/rotate", Some(TOKEN))
            .await
            .0,
        501
    );
}

#[tokio::test]
async fn no_token_ever_reaches_a_log_line() {
    let logs = logs();
    let addr = serve(Some(rotate_to(ROTATED))).await;
    call(addr, "GET", "/overlay-token", Some(TOKEN)).await;
    call(addr, "GET", "/overlay-token", Some(OVERLAY)).await;
    call(
        addr,
        "GET",
        &format!("/overlay-token?token={OVERLAY}"),
        None,
    )
    .await;
    call(
        addr,
        "GET",
        &format!("/overlays/leaderboard?token={OVERLAY}"),
        None,
    )
    .await;
    let mut overlay = ws(addr, OVERLAY).await;
    call(addr, "POST", "/overlay-token/rotate", Some(TOKEN)).await;
    assert!(closes(&mut overlay).await);
    call(
        addr,
        "GET",
        &format!("/overlays/leaderboard?token={OVERLAY}"),
        None,
    )
    .await;
    call(addr, "GET", "/overlay-token", Some(TOKEN)).await;

    // Every test in this file logs here, so this checks all of them.
    let text = logs.text();
    assert!(
        text.contains("overlay token rotated"),
        "the rotate is logged:\n{text}"
    );
    for t in [TOKEN, OVERLAY, ROTATED] {
        assert!(!text.contains(t), "{t} leaked into the logs:\n{text}");
    }
}
