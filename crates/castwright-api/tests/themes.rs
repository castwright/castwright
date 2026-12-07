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

const TOKEN: &str = "t0k";
const OVERLAY: &str = "0verlay";

async fn serve_with_tokens(themes: PathBuf) -> std::net::SocketAddr {
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            themes_dir: Some(themes),
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            ..Controls::default()
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = api.router();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    addr
}

async fn connect_as(addr: std::net::SocketAddr, token: &str) -> Socket {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token={token}"))
        .await
        .unwrap();
    next(&mut ws, |v| v["event"] == "hello").await;
    ws
}

/// The active theme (#221): what overlays wear, at `/themes/active.css`. The overlay token may
/// read that stylesheet and hear when it changes, and nothing else about themes.
#[tokio::test]
async fn the_active_theme_is_served_to_overlays_and_follows_changes() {
    let d = dir("active");
    let addr = serve_with_tokens(d.clone()).await;
    let get = |path: &str, token: &str| {
        let url = format!("{path}?token={token}");
        async move { http(addr, "GET", &url, None).await }
    };

    // Until one's picked it's `dark`, overlay tokens and all.
    let (code, head, css) = get("/themes/active.css", OVERLAY).await;
    assert_eq!(code, 200, "{css}");
    assert!(head.contains("content-type: text/css"), "{head}");
    assert!(css.contains("color-scheme: dark;"), "{css}");
    for want in [
        "--cw-overlay-bg: rgba(16, 16, 20, .78);",
        "--cw-overlay-fg: #ffffff;",
        "--cw-overlay-accent: #8fb0ff;",
        "--cw-twitch: #9146ff;",
        "--cw-youtube: #ff0000;",
        "--cw-font-overlay: \"Inter\"",
    ] {
        assert!(css.contains(want), "{want} in {css}");
    }

    let mut full = connect_as(addr, TOKEN).await;
    let mut overlay = connect_as(addr, OVERLAY).await;
    let r = call(&mut full, 1, "themes.active", json!({})).await;
    assert_eq!(r["result"]["id"], "dark");

    // An old theme, written before the overlay tokens, installs and can be made active. It
    // wears its base's overlay colours.
    let r = call(
        &mut full,
        2,
        "themes.install",
        json!({"id": "midnight", "text": GOOD}),
    )
    .await;
    assert_eq!(r["result"]["valid"], true, "{r}");
    let r = call(&mut full, 3, "themes.use", json!({"id": "midnight"})).await;
    assert_eq!(r["result"]["id"], "midnight", "{r}");
    let ev = next(&mut overlay, |v| v["event"] == "themes.active").await;
    assert_eq!(ev["data"]["id"], "midnight", "overlays hear it live");
    let (_, _, css) = get("/themes/active.css", OVERLAY).await;
    assert!(css.contains("--cw-bg: #0b1020;"), "{css}");
    assert!(
        css.contains("--cw-overlay-bg: rgba(16, 16, 20, .78);"),
        "{css}"
    );
    assert_eq!(
        std::fs::read_to_string(d.join(".active")).unwrap().trim(),
        "midnight"
    );
    let (_, _, list) = get("/themes", TOKEN).await;
    assert!(list.contains("\"active\":\"midnight\""), "{list}");

    // Reinstalling the active theme tells overlays to fetch it again.
    let changed = format!("{GOOD}overlay-fg = \"#ffee00\"\n");
    let r = call(
        &mut full,
        4,
        "themes.install",
        json!({"id": "midnight", "text": changed, "replace": true}),
    )
    .await;
    assert_eq!(r["result"]["vars"]["--cw-overlay-fg"], "#ffee00", "{r}");
    let ev = next(&mut overlay, |v| v["event"] == "themes.active").await;
    assert_eq!(ev["data"]["id"], "midnight");
    let (_, _, css) = get("/themes/active.css", OVERLAY).await;
    assert!(css.contains("--cw-overlay-fg: #ffee00;"), "{css}");

    // Over HTTP too; a theme that isn't there or isn't valid can't be made active.
    let (code, _, body) = http(
        addr,
        "POST",
        &format!("/themes/active?token={TOKEN}"),
        Some(json!({"id": "light"})),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let (code, _, body) = get("/themes/active", TOKEN).await;
    assert_eq!((code, body.as_str()), (200, "{\"id\":\"light\"}"));
    let r = call(&mut full, 5, "themes.use", json!({"id": "nope"})).await;
    assert_eq!(r["error"]["code"], 404, "{r}");
    std::fs::write(d.join("broken.cwtheme.toml"), REMOTE).unwrap();
    let r = call(&mut full, 6, "themes.use", json!({"id": "broken"})).await;
    assert_eq!(r["error"]["code"], 422, "{r}");

    // The overlay token reads the active stylesheet and nothing else about themes.
    for (method, path, body) in [
        ("GET", "/themes", None),
        ("GET", "/themes/active", None),
        ("GET", "/themes/dark.css", None),
        ("GET", "/themes/light.cwtheme.toml", None),
        ("POST", "/themes/active", Some(json!({"id": "dark"}))),
        (
            "POST",
            "/themes/install",
            Some(json!({"id": "x", "text": GOOD})),
        ),
    ] {
        let (code, _, reply) = http(addr, method, &format!("{path}?token={OVERLAY}"), body).await;
        assert_eq!(code, 403, "{method} {path}: {reply}");
    }
    for (i, method) in ["themes.list", "themes.active", "themes.use"]
        .into_iter()
        .enumerate()
    {
        let r = call(&mut overlay, 10 + i as u64, method, json!({"id": "dark"})).await;
        assert_eq!(r["error"]["code"], 403, "{method}: {r}");
    }

    // The choice outlives the engine.
    let again = serve_with_tokens(d.clone()).await;
    let (_, _, body) = http(again, "GET", &format!("/themes/active?token={TOKEN}"), None).await;
    assert_eq!(body, "{\"id\":\"light\"}");
    std::fs::remove_dir_all(&d).unwrap();
}

/// If the active theme's file breaks after it was picked, overlays get its base built-in
/// rather than no look at all.
#[tokio::test]
async fn a_broken_active_theme_falls_back_to_its_base() {
    let d = dir("active-broken");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("midnight.cwtheme.toml"), GOOD).unwrap();
    std::fs::write(d.join(".active"), "midnight\n").unwrap();
    let addr = serve(Some(d.clone())).await;
    let (_, _, css) = http(addr, "GET", "/themes/active.css", None).await;
    assert!(css.contains("--cw-bg: #0b1020;"), "{css}");
    std::fs::write(
        d.join("midnight.cwtheme.toml"),
        GOOD.replace("#0b1020", "nope"),
    )
    .unwrap();
    let (code, _, css) = http(addr, "GET", "/themes/active.css", None).await;
    assert_eq!(code, 200);
    assert!(
        css.starts_with("/* the active theme `midnight` isn't valid: using `dark` */"),
        "{css}"
    );
    assert!(css.contains("--cw-bg: #151517;"), "{css}");
    std::fs::remove_dir_all(&d).unwrap();
}
