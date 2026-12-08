// SPDX-License-Identifier: AGPL-3.0-or-later
//! `/stats` and the WebSocket's `stats.*`, against a real listener (castwright/castwright#266).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use castwright_api::{Catalog, CatalogUnit, Controls, router_with};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A listener whose Twitch destination has sent `sent` bytes and dropped a frame in a hundred.
async fn serve(sent: Arc<AtomicU64>) -> std::net::SocketAddr {
    let unit = |id: &str, name: &str, role| CatalogUnit {
        id: id.into(),
        name: name.into(),
        role,
    };
    let controls = Controls {
        catalog: Catalog {
            plugin_sources: Vec::new(),
            scenes: vec![],
            units: vec![
                unit("program", "Program", "core"),
                unit("encoder:main", "main encoder", "encoder"),
                unit("twitch", "Twitch", "output"),
            ],
        },
        ..Default::default()
    };
    let app = router_with(
        Arc::new(move || {
            let n = sent.load(Ordering::Relaxed) as f64;
            json!({
                "units": {
                    "program": {"state": "live", "fps": 30.0, "frames_rendered": 300.0,
                                "frames_missed": 0.0, "render_ms": 3.2},
                    "encoder:main": {"state": "live", "encoder": "x264enc",
                                     "frames_in": 300.0, "frames_skipped": 3.0},
                    "twitch": {"state": "live", "kbps": 2500.0, "bytes_sent": n,
                               "frames_sent": n / 1000.0, "frames_dropped": n / 100_000.0},
                },
                "stats": {"cpu_percent": 20.0},
            })
        }),
        controls,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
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

async fn call(ws: &mut Socket, id: u64, method: &str) -> Value {
    ws.send(Message::text(
        json!({"id": id, "method": method}).to_string(),
    ))
    .await
    .unwrap();
    next(ws, |v| v["id"] == id).await["result"].clone()
}

async fn http(addr: std::net::SocketAddr, method: &str, path: &str) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(
        format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let code = out[9..12].parse().unwrap();
    let body = out.split("\r\n\r\n").nth(1).unwrap_or_default();
    (code, serde_json::from_str(body).unwrap_or(Value::Null))
}

#[tokio::test]
async fn stats_read_reset_and_tick_over_http_and_the_socket() {
    let sent = Arc::new(AtomicU64::new(1_000_000));
    let addr = serve(sent.clone()).await;

    let (code, s) = http(addr, "GET", "/stats").await;
    assert_eq!(code, 200);
    let twitch = &s["outputs"][0];
    assert_eq!(twitch["bytes"], 1e6);
    assert_eq!(twitch["frames_dropped"], 10.0);
    assert_eq!(twitch["dropped_percent"], 1.0);
    assert_eq!(s["encoders"][0]["hardware"], false);
    assert_eq!(s["encoders"][0]["skipped_percent"], 1.0);
    assert_eq!(s["render"]["render_ms"], 3.2);
    assert!(s["since_ms"].is_u64());

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let r = call(&mut ws, 1, "stats.reset").await;
    assert_eq!(r["outputs"][0]["bytes"], 0.0, "zeroed");
    assert_eq!(r["outputs"][0]["kbps"], 2500.0, "rates stay");
    sent.fetch_add(500_000, Ordering::Relaxed);
    let r = call(&mut ws, 2, "stats.get").await;
    assert_eq!(r["outputs"][0]["bytes"], 5e5, "counts from the reset");
    // And it ticks without being asked.
    let tick = next(&mut ws, |v| v["event"] == "stats").await;
    assert_eq!(tick["data"]["outputs"][0]["bytes"], 5e5);

    // An HTTP reset zeroes it for everyone.
    let (code, r) = http(addr, "POST", "/stats/reset").await;
    assert_eq!(code, 200);
    assert_eq!(r["outputs"][0]["bytes"], 0.0);
    // `/status` still has the whole run.
    let (_, st) = http(addr, "GET", "/status").await;
    assert_eq!(st["units"]["twitch"]["bytes_sent"], 1.5e6);
}
