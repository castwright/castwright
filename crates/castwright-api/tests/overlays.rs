// SPDX-License-Identifier: AGPL-3.0-or-later
//! Overlay pages (#222) against a real listener: the token check, the CSP, option checks,
//! the open assets and the index.

use std::sync::Arc;

use castwright_api::{Controls, overlays};
use serde_json::{Value, json};

const TOKEN: &str = "full-t0k";
const OVERLAY: &str = "overlay-t0k";

async fn serve() -> std::net::SocketAddr {
    let api = castwright_api::Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            ..Controls::default()
        },
    );
    let app = api.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

struct Reply {
    code: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

/// A GET over a raw socket, the way a browser source asks: the token in the query string.
async fn get(addr: std::net::SocketAddr, path: &str) -> Reply {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let req = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    let mut lines = head.lines();
    let code = lines.next().unwrap()[9..12].parse().unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Reply {
        code,
        headers,
        body: body.to_string(),
    }
}

#[tokio::test]
async fn the_leaderboard_needs_a_token_and_wears_a_strict_csp() {
    let addr = serve().await;

    let r = get(addr, "/overlays/leaderboard").await;
    assert_eq!(r.code, 401, "no token: {}", r.body);
    let r = get(addr, "/overlays/leaderboard?token=wrong").await;
    assert_eq!(r.code, 401, "wrong token: {}", r.body);

    for token in [OVERLAY, TOKEN] {
        let r = get(
            addr,
            &format!("/overlays/leaderboard?token={token}&limit=3"),
        )
        .await;
        assert_eq!(r.code, 200, "{token}: {}", r.body);
        assert_eq!(r.header("content-security-policy"), Some(overlays::CSP));
        assert_eq!(r.header("referrer-policy"), Some("no-referrer"));
        assert!(r.header("content-type").unwrap().starts_with("text/html"));
        assert!(r.body.contains("cw-leaderboard"));
    }

    // Only the engine itself: no inline script, nothing from elsewhere.
    for want in [
        "default-src 'none'",
        "script-src 'self';",
        "style-src 'self';",
        "connect-src 'self';",
        "base-uri 'none'",
    ] {
        assert!(overlays::CSP.contains(want), "CSP lacks {want}");
    }
    assert!(!overlays::CSP.contains("unsafe"));
    assert!(!overlays::CSP.contains("http"));
}

#[tokio::test]
async fn bad_options_and_unknown_pages_say_why() {
    let addr = serve().await;
    let r = get(
        addr,
        &format!("/overlays/leaderboard?token={OVERLAY}&period=week"),
    )
    .await;
    assert_eq!(r.code, 400);
    assert!(r.json()["error"].as_str().unwrap().contains("session, all"));
    let r = get(
        addr,
        &format!("/overlays/leaderboard?token={OVERLAY}&limit=99"),
    )
    .await;
    assert_eq!(r.code, 400);
    let r = get(
        addr,
        &format!("/overlays/leaderboard?token={OVERLAY}&someday=1"),
    )
    .await;
    assert_eq!(r.code, 200, "an option from a later version is ignored");
    let r = get(addr, &format!("/overlays/nope?token={OVERLAY}")).await;
    assert_eq!(r.code, 404);
    assert!(r.json()["error"].as_str().unwrap().contains("leaderboard"));
}

#[tokio::test]
async fn the_pages_files_are_open_and_typed() {
    let addr = serve().await;
    let page = get(addr, &format!("/overlays/leaderboard?token={OVERLAY}")).await;
    let files: Vec<&str> = page
        .body
        .split("\"assets/")
        .skip(1)
        .map(|s| s.split('"').next().unwrap())
        .collect();
    assert!(files.len() >= 4, "{files:?}");
    for f in files {
        let r = get(addr, &format!("/overlays/assets/{f}")).await;
        assert_eq!(r.code, 200, "{f} without a token");
        let want = if f.ends_with(".js") {
            "text/javascript"
        } else {
            "text/css"
        };
        assert!(r.header("content-type").unwrap().starts_with(want), "{f}");
        assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    }
    assert_eq!(get(addr, "/overlays/assets/secret.toml").await.code, 404);
    assert_eq!(
        get(addr, "/overlays/assets/..%2Fsrc%2Flib.rs").await.code,
        404
    );
}

#[tokio::test]
async fn the_index_lists_pages_and_options_for_the_picker() {
    let addr = serve().await;
    assert_eq!(get(addr, "/overlays").await.code, 401);
    let r = get(addr, &format!("/overlays?token={OVERLAY}")).await;
    assert_eq!(r.code, 200, "{}", r.body);
    let v = r.json();
    let lb = v["overlays"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "leaderboard")
        .expect("leaderboard listed");
    assert_eq!(lb["path"], "/overlays/leaderboard");
    let period = lb["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["name"] == "period")
        .unwrap();
    assert_eq!(period["type"], "choice");
    assert_eq!(period["choices"], json!(["session", "all"]));
    assert_eq!(period["default"], "session");
    let limit = lb["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["name"] == "limit")
        .unwrap();
    assert_eq!(
        (limit["min"].as_i64(), limit["max"].as_i64()),
        (Some(1), Some(20))
    );
}

#[tokio::test]
async fn the_overlay_token_still_cant_reach_controls() {
    let addr = serve().await;
    let r = get(addr, &format!("/program?token={OVERLAY}")).await;
    assert_eq!(r.code, 403);
}

#[tokio::test]
async fn the_poll_overlay_is_served_like_the_others() {
    let addr = serve().await;
    assert_eq!(get(addr, "/overlays/poll").await.code, 401);
    let r = get(
        addr,
        &format!("/overlays/poll?token={OVERLAY}&split=on&hold=5"),
    )
    .await;
    assert_eq!(r.code, 200, "{}", r.body);
    assert_eq!(r.header("content-security-policy"), Some(overlays::CSP));
    assert!(r.body.contains("cw-poll"));
    for f in ["poll.js", "poll.css"] {
        assert!(r.body.contains(&format!("assets/{f}")), "{f}");
        assert_eq!(get(addr, &format!("/overlays/assets/{f}")).await.code, 200);
    }
    let r = get(addr, &format!("/overlays/poll?token={OVERLAY}&hold=600")).await;
    assert_eq!(r.code, 400, "hold over a minute");
    let index = get(addr, &format!("/overlays?token={OVERLAY}"))
        .await
        .json();
    assert!(
        index["overlays"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "poll" && p["path"] == "/overlays/poll"),
        "the picker lists it"
    );
}

#[tokio::test]
async fn the_prediction_overlay_is_served_like_the_others() {
    let addr = serve().await;
    assert_eq!(get(addr, "/overlays/predictions").await.code, 401);
    let r = get(
        addr,
        &format!("/overlays/predictions?token={OVERLAY}&hold=30&numbers=percent&bettors=off"),
    )
    .await;
    assert_eq!(r.code, 200, "{}", r.body);
    assert_eq!(r.header("content-security-policy"), Some(overlays::CSP));
    assert_eq!(r.header("referrer-policy"), Some("no-referrer"));
    assert!(r.body.contains("cw-pred"));
    for f in ["predictions.js", "predictions.css"] {
        assert!(r.body.contains(&format!("assets/{f}")), "{f}");
        assert_eq!(get(addr, &format!("/overlays/assets/{f}")).await.code, 200);
    }
    let r = get(
        addr,
        &format!("/overlays/predictions?token={OVERLAY}&hold=600"),
    )
    .await;
    assert_eq!(r.code, 400, "hold over two minutes");
    assert!(r.body.contains("hold"), "{}", r.body);
    let index = get(addr, &format!("/overlays?token={OVERLAY}"))
        .await
        .json();
    let page = index["overlays"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "predictions")
        .expect("the picker lists it");
    assert_eq!(page["path"], "/overlays/predictions");
    let names: Vec<&str> = page["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["hold", "numbers", "bettors", "device"]);
}
