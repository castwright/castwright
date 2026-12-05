// SPDX-License-Identifier: AGPL-3.0-or-later
//! Themes over the API (castwright/castwright#167): what the desk uses to preview, import,
//! save and export a theme. Every theme goes through `castwright_core::theme`'s checks.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use castwright_api::{Api, Controls};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const GOOD: &str = "name = \"Midnight\"\nauthor = \"Someone\"\nversion = \"1.0.0\"\nlicense = \"CC0-1.0\"\nbase = \"dark\"\n\n[colors]\nbg = \"#0b1020\"\n";
const REMOTE: &str = "css = \"body { background: url(https://tracker.example/p.png) }\"\nname = \"Sneaky\"\nauthor = \"x\"\nversion = \"1\"\nlicense = \"MIT\"\nbase = \"dark\"\n";

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("cw-api-themes-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

async fn serve(themes: Option<PathBuf>) -> std::net::SocketAddr {
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            themes_dir: themes,
            ..Controls::default()
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    addr
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: std::net::SocketAddr) -> Socket {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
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

/// One plain HTTP request; the status, the headers and the body.
async fn http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, String, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let code = out[9..12].parse().unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    (code, head.to_ascii_lowercase(), body.to_string())
}

#[tokio::test]
async fn a_theme_is_checked_previewed_installed_and_announced() {
    let d = dir("install");
    let addr = serve(Some(d.clone())).await;
    let mut ws = connect(addr).await;
    let mut other = connect(addr).await;

    // A check that passes comes back as the stylesheet it makes, so the desk can preview it.
    let r = call(
        &mut ws,
        1,
        "themes.check",
        json!({"id": "midnight", "text": GOOD}),
    )
    .await;
    assert_eq!(r["result"]["ok"], true, "{r}");
    assert_eq!(r["result"]["exists"], false);
    let css = r["result"]["stylesheet"].as_str().unwrap();
    assert!(
        css.contains("--cw-bg: #0b1020;") && css.contains("--cw-accent:"),
        "{css}"
    );
    assert!(!d.exists(), "a check saves nothing");

    // One that fails says why, in words, and isn't an error.
    let r = call(
        &mut ws,
        2,
        "themes.check",
        json!({"id": "sneaky", "text": REMOTE}),
    )
    .await;
    assert_eq!(r["result"]["ok"], false);
    assert!(
        r["result"]["problems"][0]
            .as_str()
            .unwrap()
            .contains("url("),
        "{r}"
    );

    // Installing writes the file and tells every client.
    let r = call(
        &mut ws,
        3,
        "themes.install",
        json!({"id": "midnight", "text": GOOD}),
    )
    .await;
    assert_eq!(r["result"]["id"], "midnight", "{r}");
    assert_eq!(r["result"]["vars"]["--cw-bg"], "#0b1020");
    assert_eq!(
        std::fs::read_to_string(d.join("midnight.cwtheme.toml")).unwrap(),
        GOOD
    );
    let ev = next(&mut other, |v| v["event"] == "themes.changed").await;
    assert_eq!(ev["data"]["id"], "midnight");
    let list = call(&mut other, 4, "themes.list", json!({})).await;
    let ids: Vec<_> = list["result"]["themes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].clone())
        .collect();
    assert_eq!(ids, [json!("dark"), json!("light"), json!("midnight")]);

    // A second install with the same id asks first.
    let r = call(
        &mut ws,
        5,
        "themes.install",
        json!({"id": "midnight", "text": GOOD}),
    )
    .await;
    assert_eq!(r["error"]["code"], 409, "{r}");
    assert_eq!(
        r["error"]["message"],
        "There's already a theme called `midnight`"
    );
    let changed = GOOD.replace("#0b1020", "#101010");
    let r = call(
        &mut ws,
        6,
        "themes.install",
        json!({"id": "midnight", "text": changed, "replace": true}),
    )
    .await;
    assert_eq!(r["result"]["vars"]["--cw-bg"], "#101010", "{r}");

    // A bad one is refused with the reason and nothing is written.
    let r = call(
        &mut ws,
        7,
        "themes.install",
        json!({"id": "sneaky", "text": REMOTE}),
    )
    .await;
    assert_eq!(r["error"]["code"], 422);
    let msg = r["error"]["message"].as_str().unwrap();
    assert!(
        msg.starts_with("That theme can't be used: `css`: `url(` may only hold"),
        "{msg}"
    );
    assert!(!d.join("sneaky.cwtheme.toml").exists());

    // A built-in's name can't be taken.
    let r = call(
        &mut ws,
        8,
        "themes.install",
        json!({"id": "dark", "text": GOOD, "replace": true}),
    )
    .await;
    assert!(
        r["error"]["message"].as_str().unwrap().contains("built-in"),
        "{r}"
    );
    std::fs::remove_dir_all(&d).unwrap();
}

#[tokio::test]
async fn themes_get_has_what_the_editor_needs() {
    let addr = serve(None).await;
    let mut ws = connect(addr).await;
    let r = call(&mut ws, 1, "themes.get", json!({"id": "light"})).await;
    let t = &r["result"];
    assert_eq!(t["name"], "Light");
    assert!(t["source"].as_str().unwrap().contains("base = \"light\""));
    assert_eq!(t["vars"]["--cw-radius"], t["own"]["--cw-radius"]);
    let tokens = t["tokens"].as_array().unwrap();
    assert_eq!(
        tokens[0],
        json!({"table": "colors", "key": "bg", "var": "--cw-bg"})
    );
    assert!(tokens.iter().any(|k| k["var"] == "--cw-font-mono"));
    let r = call(&mut ws, 2, "themes.get", json!({"id": "nope"})).await;
    assert_eq!(r["error"]["code"], 404);
    // No themes folder: nothing to install into, and it says so.
    let r = call(
        &mut ws,
        3,
        "themes.install",
        json!({"id": "midnight", "text": GOOD}),
    )
    .await;
    assert_eq!(
        r["error"]["message"],
        "this engine has no user themes folder"
    );
}

#[tokio::test]
async fn http_checks_installs_and_exports() {
    let d = dir("http");
    let addr = serve(Some(d.clone())).await;
    let (code, _, body) = http(
        addr,
        "POST",
        "/themes/check",
        Some(json!({"id": "sneaky", "text": REMOTE})),
    )
    .await;
    assert_eq!(code, 200);
    assert!(body.contains("\"ok\":false"), "{body}");
    let (code, _, _) = http(
        addr,
        "POST",
        "/themes/install",
        Some(json!({"id": "midnight", "text": GOOD})),
    )
    .await;
    assert_eq!(code, 200);
    let (code, head, body) = http(addr, "GET", "/themes/midnight.cwtheme.toml", None).await;
    assert_eq!(code, 200);
    assert_eq!(body, GOOD);
    assert!(
        head.contains("content-disposition: attachment; filename=\"midnight.cwtheme.toml\""),
        "{head}"
    );
    let (code, _, body) = http(addr, "GET", "/themes/dark.cwtheme.toml", None).await;
    assert_eq!(code, 200);
    assert!(body.contains("name = \"Dark\""), "{body}");
    let (code, _, _) = http(addr, "GET", "/themes/midnight.json", None).await;
    assert_eq!(code, 404);
    std::fs::remove_dir_all(&d).unwrap();
}
