// SPDX-License-Identifier: MIT OR Apache-2.0
//! The reference Castwright plugin (docs/plugin-api.md). Small on purpose, and every step a
//! real plugin takes is here:
//!
//! 1. Read the token from `CASTWRIGHT_PLUGIN_TOKEN_FILE`, never from the command line.
//! 2. Serve its HTTP side on loopback: a health path and one browser source, `/card`.
//! 3. Open `<CASTWRIGHT_API>/ws` with `Authorization: Bearer <token>` and say `plugin.hello`.
//! 4. Do only what `granted` and `providing` allow: one test chat line if it holds a chat
//!    slot, one test donation with `events:publish:external`, a call count under
//!    `plugin.echo.*` with `data:write:own`.
//! 5. Answer `plugin.action`: `echo` returns its text, `fail` always errors.
//! 6. Ignore events and fields it doesn't know, and exit cleanly on `plugin.shutdown`.

use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::response::Html;
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const ID: &str = "echo";
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("echo: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let api = std::env::var("CASTWRIGHT_API").unwrap_or_else(|_| "http://127.0.0.1:4466".into());
    let token_file = std::env::var("CASTWRIGHT_PLUGIN_TOKEN_FILE").map_err(|_| {
        "CASTWRIGHT_PLUGIN_TOKEN_FILE isn't set; attached, point it at a file holding the token"
            .to_owned()
    })?;
    let token = tokio::fs::read_to_string(&token_file)
        .await
        .map_err(|e| format!("can't read the token file: {e}"))?
        .trim()
        .to_owned();

    // The HTTP side: a health path and the card source, on any free loopback port.
    let last = Arc::new(Mutex::new(String::from("nothing yet")));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("can't listen: {e}"))?;
    let base_url = format!(
        "http://{}",
        listener.local_addr().map_err(|e| e.to_string())?
    );
    let card = last.clone();
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route(
            "/card",
            get(move || {
                let text = card.lock().unwrap().clone();
                async move { Html(card_page(&text)) }
            }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // The socket, with the token in the header.
    let ws_url = format!("{}/ws", api.trim_end_matches('/').replacen("http", "ws", 1));
    let mut request = ws_url
        .as_str()
        .into_client_request()
        .map_err(|e| format!("bad CASTWRIGHT_API: {e}"))?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {token}")
            .parse()
            .map_err(|_| "the token isn't a valid header value".to_owned())?,
    );
    let (ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|e| format!("can't connect to {ws_url}: {e}"))?;
    let (mut tx, mut rx) = ws.split();

    let mut next_id = 1u64;
    let mut call = |method: &str, params: Value| {
        let frame = json!({ "id": next_id, "method": method, "params": params });
        next_id += 1;
        Message::text(frame.to_string())
    };

    tx.send(call(
        "plugin.hello",
        json!({
            "id": ID,
            "version": VERSION,
            "api": "1",
            "base_url": base_url,
            "provides": { "sources": ["card"], "actions": ["echo", "fail"] },
        }),
    ))
    .await
    .map_err(|e| e.to_string())?;

    // The hello's answer comes first; nothing else is sent before it.
    let hello = loop {
        let Some(msg) = rx.next().await else {
            return Err("the engine closed the socket before answering plugin.hello".into());
        };
        let msg = msg.map_err(|e| e.to_string())?;
        let Ok(frame) = serde_json::from_str::<Value>(msg.to_text().unwrap_or_default()) else {
            continue;
        };
        if frame["id"] == 1 {
            break frame;
        }
    };
    if let Some(e) = hello.get("error") {
        return Err(format!("plugin.hello refused: {e}"));
    }
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect()
    };
    let granted = strings(&hello["result"]["granted"]);
    let mut providing = strings(&hello["result"]["providing"]);
    let may = |scope: &str| granted.iter().any(|g| g == scope);
    eprintln!("echo: running; granted {}", granted.join(", "));

    let now = rfc3339(SystemTime::now());
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    if may("chat:publish")
        && let Some(platform) = ["twitch", "youtube"]
            .into_iter()
            .find(|p| providing.iter().any(|s| *s == format!("chat.{p}")))
    {
        let msg = call(
            "chat.publish",
            json!({
                "event": "chat.message",
                "data": {
                    "id": format!("echo-{started}"),
                    "at": now,
                    "platform": platform,
                    "channel": "echo",
                    "user": { "id": "echo", "display": "Echo" },
                    "parts": [{ "type": "text", "text": "echo plugin connected" }],
                    "kind": "system",
                },
            }),
        );
        tx.send(msg).await.map_err(|e| e.to_string())?;
    }
    if may("events:publish:external") {
        let msg = call(
            "stream-events.publish",
            json!({
                "platform_id": format!("echo-{started}"),
                "at": now,
                "platform": "external",
                "kind": "donation",
                "user": { "display": "Echo" },
                "amount": { "micros": 1_000_000, "currency": "USD" },
                "usd_cents": 100,
                "test": true,
            }),
        );
        tx.send(msg).await.map_err(|e| e.to_string())?;
    }
    let mut calls = 0u64;
    if may("data:write:own") {
        let msg = call(
            "data.set",
            json!({ "key": "plugin.echo.calls", "value": calls }),
        );
        tx.send(msg).await.map_err(|e| e.to_string())?;
    }

    loop {
        let msg = tokio::select! {
            m = rx.next() => m,
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = sigterm() => return Ok(()),
        };
        let Some(msg) = msg else {
            return Err("the engine closed the socket".into());
        };
        let msg = match msg {
            Ok(Message::Close(_)) => return Ok(()),
            Ok(m) => m,
            Err(e) => return Err(e.to_string()),
        };
        let Ok(frame) = serde_json::from_str::<Value>(msg.to_text().unwrap_or_default()) else {
            continue;
        };
        if let Some(e) = frame.get("error") {
            eprintln!("echo: call {} failed: {e}", frame["id"]);
            continue;
        }
        let data = &frame["data"];
        match frame["event"].as_str() {
            Some("plugin.action") => {
                let call_id = data["call_id"].clone();
                let answer = match data["action"].as_str() {
                    Some("echo") => {
                        let text = data["params"]["text"].as_str().unwrap_or_default();
                        *last.lock().unwrap() = text.to_owned();
                        calls += 1;
                        json!({ "call_id": call_id, "result": { "echo": text } })
                    }
                    Some("fail") => json!({
                        "call_id": call_id,
                        "error": { "code": 500, "message": "fail always fails" },
                    }),
                    other => json!({
                        "call_id": call_id,
                        "error": { "code": 404, "message": format!("no action {other:?}") },
                    }),
                };
                tx.send(call("plugin.action.result", answer))
                    .await
                    .map_err(|e| e.to_string())?;
                if may("data:write:own") && data["action"] == "echo" {
                    let msg = call(
                        "data.set",
                        json!({ "key": "plugin.echo.calls", "value": calls }),
                    );
                    tx.send(msg).await.map_err(|e| e.to_string())?;
                }
            }
            Some("plugin.providers") => {
                providing = strings(&data["providing"]);
                eprintln!("echo: now providing [{}]", providing.join(", "));
            }
            Some("plugin.shutdown") => {
                eprintln!(
                    "echo: shutting down ({})",
                    data["reason"].as_str().unwrap_or("?")
                );
                let _ = tx.send(Message::Close(None)).await;
                return Ok(());
            }
            // Results, and events from a later v1: nothing to do.
            _ => {}
        }
    }
}

#[cfg(unix)]
async fn sigterm() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut s) => {
            s.recv().await;
        }
        Err(_) => std::future::pending().await,
    }
}

#[cfg(not(unix))]
async fn sigterm() {
    std::future::pending().await
}

fn card_page(text: &str) -> String {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!(
        "<!doctype html><meta charset=utf-8><title>Echo</title>\
         <style>body{{margin:0;font:600 32px system-ui;color:#fff;background:transparent}}\
         p{{margin:0;padding:24px;text-shadow:0 2px 4px #000}}</style><p>{escaped}</p>"
    )
}

/// `2026-12-07T20:15:42Z` without a date crate.
fn rfc3339(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rfc3339_dates() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(1_796_674_542);
        assert_eq!(rfc3339(t), "2026-12-07T20:15:42Z");
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_400);
        assert_eq!(rfc3339(leap), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn card_escapes() {
        assert!(card_page("<b>&").contains("&lt;b&gt;&amp;"));
    }
}
