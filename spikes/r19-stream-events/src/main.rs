// SPDX-License-Identifier: AGPL-3.0-or-later
//! R19 (castwright/castwright#213): an EventSub WebSocket client against the Twitch CLI's mock
//! server. It checks the session flow the engine's client (#217) has to get right: the welcome,
//! subscribing inside the deadline, keepalives, events, and `session_reconnect` without a gap.
//!
//! `twitch event websocket start-server -S` (port 8080), then
//! `cargo run -- ws://127.0.0.1:8080/ws http://127.0.0.1:8080/eventsub/subscriptions`.
//! Every message is printed as one JSON line with the time since start, so a driver script can
//! check what arrived and when. Talks only to the URLs it's given.

use futures_util::StreamExt;
use serde_json::{Value, json};
use std::time::Instant;
use tokio_tungstenite::connect_async;

/// What the engine would subscribe to with the broadcaster's own token (cost 0 each).
const TYPES: &[(&str, &str)] = &[
    ("channel.follow", "2"),
    ("channel.subscribe", "1"),
    ("channel.subscription.message", "1"),
    ("channel.subscription.gift", "1"),
    ("channel.cheer", "1"),
    ("channel.raid", "1"),
    ("channel.channel_points_custom_reward_redemption.add", "1"),
    ("channel.hype_train.begin", "1"),
    ("channel.goal.progress", "1"),
    ("channel.charity_campaign.donate", "1"),
    ("stream.online", "1"),
    ("stream.offline", "1"),
];

const BROADCASTER: &str = "1234";

fn line(t0: Instant, what: &str, v: Value) {
    println!("{}", json!({"t_ms": t0.elapsed().as_millis() as u64, "what": what, "data": v}));
}

fn subscribe(api: &str, session: &str, t0: Instant) -> usize {
    let mut ok = 0;
    for (ty, ver) in TYPES {
        let cond = match *ty {
            "channel.follow" => json!({"broadcaster_user_id": BROADCASTER, "moderator_user_id": BROADCASTER}),
            "channel.raid" => json!({"to_broadcaster_user_id": BROADCASTER}),
            _ => json!({"broadcaster_user_id": BROADCASTER}),
        };
        let body = json!({"type": ty, "version": ver, "condition": cond,
                          "transport": {"method": "websocket", "session_id": session}});
        // The mock accepts any client id and token; never a real one here.
        let r = ureq::post(api)
            .header("Client-Id", "mock-client")
            .header("Authorization", "Bearer mock-token")
            .config().http_status_as_error(false).build()
            .send_json(&body);
        match r {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                let v: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
                if status == 202 { ok += 1; }
                line(t0, "subscribe", json!({"type": ty, "status": status,
                    "cost": v["data"][0]["cost"], "total_cost": v["total_cost"], "max_total_cost": v["max_total_cost"]}));
            }
            Err(e) => line(t0, "subscribe_error", json!({"type": ty, "error": e.to_string()})),
        }
    }
    ok
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let mut url = args.next().expect("ws url");
    let api = args.next().expect("subscriptions url");
    let run_for = std::time::Duration::from_secs(args.next().and_then(|s| s.parse().ok()).unwrap_or(60));
    let t0 = Instant::now();
    let mut subscribed = false;
    let mut seen = std::collections::HashSet::new();

    let (mut ws, _) = connect_async(url.as_str()).await.expect("connect");
    loop {
        let next = tokio::time::timeout(run_for.saturating_sub(t0.elapsed()), ws.next()).await;
        let Ok(Some(msg)) = next else { line(t0, "done", Value::Null); break };
        let msg = match msg {
            Ok(m) => m,
            Err(e) => { line(t0, "ws_error", json!(e.to_string())); break }
        };
        let text = match msg {
            tokio_tungstenite::tungstenite::Message::Text(t) => t.to_string(),
            tokio_tungstenite::tungstenite::Message::Close(c) => {
                line(t0, "close", json!(c.map(|c| (u16::from(c.code), c.reason.to_string()))));
                break;
            }
            _ => continue,
        };
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let kind = v["metadata"]["message_type"].as_str().unwrap_or("?").to_string();
        let id = v["metadata"]["message_id"].as_str().unwrap_or("").to_string();
        let dup = !id.is_empty() && !seen.insert(id.clone());
        match kind.as_str() {
            "session_welcome" => {
                let s = &v["payload"]["session"];
                line(t0, "welcome", json!({"id": s["id"], "keepalive": s["keepalive_timeout_seconds"]}));
                if !subscribed && std::env::var_os("R19_NO_SUBSCRIBE").is_none() {
                    let sid = s["id"].as_str().unwrap().to_string();
                    let api2 = api.clone();
                    let n = tokio::task::spawn_blocking(move || subscribe(&api2, &sid, t0)).await.unwrap();
                    line(t0, "subscribed", json!(n));
                    subscribed = true;
                }
            }
            "session_keepalive" => line(t0, "keepalive", Value::Null),
            "notification" => line(t0, "event", json!({"type": v["metadata"]["subscription_type"],
                "version": v["metadata"]["subscription_version"], "dup": dup, "event": v["payload"]["event"]})),
            "session_reconnect" => {
                // Open the new session first; the old one stays until the new welcome arrives.
                url = v["payload"]["session"]["reconnect_url"].as_str().unwrap().to_string();
                line(t0, "reconnect", json!({"url": url}));
                let (mut new_ws, _) = connect_async(url.as_str()).await.expect("reconnect");
                if let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t))) = new_ws.next().await {
                    let w: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                    line(t0, "welcome_after_reconnect", json!({"type": w["metadata"]["message_type"], "id": w["payload"]["session"]["id"]}));
                }
                let _ = ws.close(None).await;
                ws = new_ws;
            }
            "revocation" => line(t0, "revocation", v["payload"]["subscription"].clone()),
            other => line(t0, "other", json!({"type": other, "raw": v})),
        }
    }
}
