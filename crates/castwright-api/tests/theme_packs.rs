// SPDX-License-Identifier: AGPL-3.0-or-later
//! `.cwtheme` packages over the API (castwright/castwright#177): a theme that carries its own
//! fonts and images. Imported through `themes.check` / `themes.install` with `package` (the
//! zip, base64), served at `/themes/<id>/fonts|images/<file>`, exported at
//! `/themes/<id>.cwtheme`. Every bad archive is refused and nothing is written.

use std::io::{Cursor, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use castwright_api::{Api, Controls};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "t0k";
const OVERLAY: &str = "0verlay";

const THEME: &str = r##"
name = "Grain"
author = "Someone"
version = "1.0.0"
license = "CC0-1.0"
base = "dark"
css = ".panel { background-image: url('images/grain.png'); }"

[fonts]
ui = ["Plex", "sans-serif"]

[[faces]]
family = "Plex"
src = "fonts/plex.woff2"
weight = 400
"##;

const WOFF2: &[u8] = b"wOF2\x00\x01\x00\x00a font, as far as anyone checks";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR a picture";

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("cw-api-packs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

async fn serve(themes: PathBuf, tokens: bool) -> std::net::SocketAddr {
    let api = Api::new(
        Arc::new(|| json!({"units": {}})),
        Controls {
            themes_dir: Some(themes),
            token: tokens.then(|| TOKEN.into()),
            overlay_token: tokens.then(|| OVERLAY.into()),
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
    tokio::time::timeout(Duration::from_secs(10), async {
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

/// One plain HTTP request; the status, the lowercased headers and the body's bytes.
async fn http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, String, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..split]).to_ascii_lowercase();
    let code = head[9..12].parse().unwrap();
    (code, head, out[split + 4..].to_vec())
}

fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in files {
        z.start_file(*name, o).unwrap();
        z.write_all(bytes).unwrap();
    }
    z.finish().unwrap().into_inner()
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn good() -> Vec<u8> {
    zip_of(&[
        ("theme.cwtheme.toml", THEME.as_bytes()),
        ("fonts/plex.woff2", WOFF2),
        ("images/grain.png", PNG),
    ])
}

/// A good package: previewed, installed, served, worn and exported.
#[tokio::test]
async fn a_package_with_a_font_and_an_image_is_served_and_used() {
    let d = dir("good");
    let addr = serve(d.clone(), false).await;
    let mut ws = connect(addr).await;

    // The check previews the stylesheet: the engine's own @font-face, the image pointed at
    // where the engine will serve it.
    let r = call(
        &mut ws,
        1,
        "themes.check",
        json!({"id": "grain", "package": b64(&good())}),
    )
    .await;
    assert_eq!(r["result"]["ok"], true, "{r}");
    assert_eq!(
        r["result"]["assets"],
        json!(["fonts/plex.woff2", "images/grain.png"])
    );
    assert!(!d.exists(), "a check saves nothing");

    let r = call(
        &mut ws,
        2,
        "themes.install",
        json!({"id": "grain", "package": b64(&good())}),
    )
    .await;
    assert_eq!(r["result"]["valid"], true, "{r}");
    assert_eq!(r["result"]["faces"][0]["family"], "Plex");
    assert_eq!(
        r["result"]["assets"],
        json!(["fonts/plex.woff2", "images/grain.png"])
    );

    // The files are served with their own type and nosniff.
    let (code, head, body) = http(addr, "GET", "/themes/grain/fonts/plex.woff2", None).await;
    assert_eq!(code, 200);
    assert!(head.contains("content-type: font/woff2"), "{head}");
    assert!(head.contains("x-content-type-options: nosniff"), "{head}");
    assert_eq!(body, WOFF2);
    let (code, head, body) = http(addr, "GET", "/themes/grain/images/grain.png", None).await;
    assert_eq!(code, 200);
    assert!(head.contains("content-type: image/png"), "{head}");
    assert_eq!(body, PNG);

    // The theme's stylesheet uses them.
    let (code, _, css) = http(addr, "GET", "/themes/grain.css", None).await;
    assert_eq!(code, 200);
    let css = String::from_utf8(css).unwrap();
    assert!(
        css.contains(
            "@font-face { font-family: \"Plex\"; src: url(\"/themes/grain/fonts/plex.woff2\") \
             format(\"woff2\");"
        ),
        "{css}"
    );
    assert!(css.contains("--cw-font: \"Plex\", sans-serif;"), "{css}");
    assert!(
        css.contains(".panel { background-image: url(\"/themes/grain/images/grain.png\"); }"),
        "{css}"
    );

    // Worn as the active theme, overlays get the same.
    let r = call(&mut ws, 3, "themes.use", json!({"id": "grain"})).await;
    assert_eq!(r["result"]["id"], "grain", "{r}");
    let (_, _, active) = http(addr, "GET", "/themes/active.css", None).await;
    assert!(
        String::from_utf8(active)
            .unwrap()
            .contains("/themes/grain/images/grain.png")
    );

    // Exported as a .cwtheme, it carries the theme and both files.
    let (code, head, bytes) = http(addr, "GET", "/themes/grain.cwtheme", None).await;
    assert_eq!(code, 200);
    assert!(head.contains("content-type: application/zip"), "{head}");
    assert!(
        head.contains("content-disposition: attachment; filename=\"grain.cwtheme\""),
        "{head}"
    );
    let mut z = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut names: Vec<String> = z.file_names().map(|n| n.unwrap().into_owned()).collect();
    names.sort();
    assert_eq!(
        names,
        ["fonts/plex.woff2", "images/grain.png", "theme.cwtheme.toml"]
    );
    let mut font = Vec::new();
    z.by_name("fonts/plex.woff2")
        .unwrap()
        .read_to_end(&mut font)
        .unwrap();
    assert_eq!(font, WOFF2);

    // A built-in exports too, as a package of one file.
    let (code, _, bytes) = http(addr, "GET", "/themes/dark.cwtheme", None).await;
    assert_eq!(code, 200);
    assert_eq!(zip::ZipArchive::new(Cursor::new(bytes)).unwrap().len(), 1);

    // Saving an edit as text keeps the files the theme carries.
    let r = call(
        &mut ws,
        4,
        "themes.install",
        json!({"id": "grain", "text": THEME.replace("\"Grain\"", "\"Grain 2\""), "replace": true}),
    )
    .await;
    assert_eq!(r["result"]["name"], "Grain 2", "{r}");
    assert_eq!(r["result"]["valid"], true, "{r}");
    let (code, _, _) = http(addr, "GET", "/themes/grain/images/grain.png", None).await;
    assert_eq!(code, 200);

    // Only the theme's own files: no other folders, names or paths.
    for path in [
        "/themes/grain/images/nope.png",
        "/themes/grain/scripts/grain.png",
        "/themes/grain/images/..%2F..%2Fgrain.cwtheme.toml",
        "/themes/nope/images/grain.png",
        "/themes/Grain/images/grain.png",
    ] {
        let (code, _, _) = http(addr, "GET", path, None).await;
        assert_eq!(code, 404, "{path}");
    }
    std::fs::remove_dir_all(&d).unwrap();
}

/// A big package goes over HTTP past axum's usual 2 MB body limit.
#[tokio::test]
async fn a_big_package_installs_over_http() {
    let d = dir("big");
    let addr = serve(d.clone(), false).await;
    // 1.9 MiB that won't compress.
    let mut img = PNG.to_vec();
    let mut x: u32 = 1;
    while img.len() < 1900 * 1024 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        img.extend_from_slice(&x.to_le_bytes());
    }
    let bytes = zip_of(&[
        ("theme.cwtheme.toml", THEME.as_bytes()),
        ("fonts/plex.woff2", WOFF2),
        ("images/grain.png", &img),
    ]);
    assert!(b64(&bytes).len() > 2 * 1024 * 1024);
    let (code, _, body) = http(
        addr,
        "POST",
        "/themes/install",
        Some(json!({"id": "grain", "package": b64(&bytes)})),
    )
    .await;
    assert_eq!(code, 200, "{}", String::from_utf8_lossy(&body));
    let (code, _, body) = http(addr, "GET", "/themes/grain/images/grain.png", None).await;
    assert_eq!(code, 200);
    assert_eq!(body, img);
    std::fs::remove_dir_all(&d).unwrap();
}

/// A theme's files load without the token (a stylesheet's `url()` can't send it); nothing
/// else under `/themes` does.
#[tokio::test]
async fn theme_files_are_open_and_nothing_else_is() {
    let d = dir("auth");
    let addr = serve(d.clone(), true).await;
    let (code, _, _) = http(
        addr,
        "POST",
        &format!("/themes/install?token={TOKEN}"),
        Some(json!({"id": "grain", "package": b64(&good())})),
    )
    .await;
    assert_eq!(code, 200);
    let (code, _, body) = http(addr, "GET", "/themes/grain/fonts/plex.woff2", None).await;
    assert_eq!(code, 200);
    assert_eq!(body, WOFF2);
    for path in ["/themes/grain.cwtheme", "/themes/grain.css", "/themes"] {
        let (code, _, _) = http(addr, "GET", path, None).await;
        assert_eq!(code, 401, "{path}");
    }
    let (code, _, _) = http(addr, "GET", "/themes/grain/scripts/x.png", None).await;
    assert_eq!(code, 401);
    // Overlays wear it with the overlay token.
    let (code, _, css) = http(
        addr,
        "GET",
        &format!("/themes/active.css?token={OVERLAY}"),
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert!(String::from_utf8(css).unwrap().contains("color-scheme"));
    std::fs::remove_dir_all(&d).unwrap();
}

/// Every bad archive the issue names is refused by the check and by the install, which
/// writes nothing.
#[tokio::test]
async fn bad_packages_are_refused() {
    let d = dir("bad");
    let addr = serve(d.clone(), false).await;
    let theme = THEME.as_bytes();

    let zeros = vec![0u8; 40 * 1024 * 1024];
    let bomb = zip_of(&[("theme.cwtheme.toml", theme), ("images/grain.png", &zeros)]);

    let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default();
    z.start_file("theme.cwtheme.toml", o).unwrap();
    z.write_all(theme).unwrap();
    z.start_file("fonts/plex.woff2", o).unwrap();
    z.write_all(WOFF2).unwrap();
    z.add_symlink("images/grain.png", "/etc/passwd", o).unwrap();
    let symlink = z.finish().unwrap().into_inner();

    let remote = THEME.replace("'images/grain.png'", "'https://tracker.example/p.png'");
    let names: Vec<String> = (0..70).map(|i| format!("images/{i}.png")).collect();
    let mut many: Vec<(&str, &[u8])> = vec![("theme.cwtheme.toml", theme)];
    many.extend(names.iter().map(|n| (n.as_str(), PNG)));

    let svg: &[u8] = b"<svg xmlns='http://www.w3.org/2000/svg'><script>fetch('//x')</script></svg>";
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("zip bomb", bomb, "bigger than"),
        (
            "..",
            zip_of(&[("theme.cwtheme.toml", theme), ("../../evil.png", PNG)]),
            "outside the archive",
        ),
        (
            "absolute path",
            zip_of(&[("theme.cwtheme.toml", theme), ("/tmp/evil.png", PNG)]),
            "absolute path",
        ),
        ("symlink", symlink, "is a symlink"),
        (
            "svg",
            zip_of(&[
                ("theme.cwtheme.toml", theme),
                ("fonts/plex.woff2", WOFF2),
                ("images/grain.svg", svg),
            ]),
            "SVG isn't allowed",
        ),
        (
            "remote url",
            zip_of(&[
                ("theme.cwtheme.toml", remote.as_bytes()),
                ("fonts/plex.woff2", WOFF2),
            ]),
            "`url(` may only hold",
        ),
        ("too many entries", zip_of(&many), "entries; at most"),
    ];
    for (i, (what, bytes, needle)) in cases.into_iter().enumerate() {
        let (code, _, body) = http(
            addr,
            "POST",
            "/themes/check",
            Some(json!({"id": "grain", "package": b64(&bytes)})),
        )
        .await;
        assert_eq!(code, 200, "{what}");
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], false, "{what}: {v}");
        assert!(
            v["problems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p.as_str().unwrap().contains(needle)),
            "{what}: wanted {needle:?} in {v}"
        );
        let (code, _, body) = http(
            addr,
            "POST",
            "/themes/install",
            Some(json!({"id": format!("bad-{i}"), "package": b64(&bytes)})),
        )
        .await;
        assert_eq!(code, 422, "{what}: {}", String::from_utf8_lossy(&body));
        assert!(!d.exists(), "{what}: nothing is written");
    }

    // Text and a package at once, or a package that isn't base64, is a bad request.
    let (code, _, _) = http(
        addr,
        "POST",
        "/themes/check",
        Some(json!({"id": "grain", "text": THEME, "package": b64(&good())})),
    )
    .await;
    assert_eq!(code, 400);
    let (code, _, _) = http(
        addr,
        "POST",
        "/themes/check",
        Some(json!({"id": "grain", "package": "not base64!"})),
    )
    .await;
    assert_eq!(code, 400);
}
