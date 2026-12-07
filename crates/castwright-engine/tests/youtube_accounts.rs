// SPDX-License-Identifier: AGPL-3.0-or-later
//! Signing in to YouTube from the API (#272), end to end: the native API (HTTP and `/ws`) over
//! the engine's [`Accounts`], against a fake Google on loopback: the device-code endpoint, the
//! token endpoint (device polls and refreshes) and the Data API's `channels`. It goes through
//! waiting, signed in, declined, expired and cancelled, a missing or wrong-type client, and
//! the overlay token's 403; and checks that no token or client secret reaches a reply, an
//! event, `status` or the log. Nothing here talks to Google or touches the keyring: sign-ins
//! are kept in the test's own store.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use castwright_engine::accounts::{Accounts, YouTubeSetup};
use castwright_engine::stream_info::{Platforms, YouTubeSource};
use castwright_engine::twitch;
use castwright_engine::youtube::{self, Client, Credentials, Endpoints};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "full-api-token";
const OVERLAY: &str = "overlay-api-token";
/// Made-up secrets: none may show up anywhere the test can see.
const SECRETS: &[&str] = &[
    "TV-CLIENT-SECRET-0000",
    "YT-DEVICE-SECRET-1111",
    "YT-ACCESS-SECRET-2222",
    "YT-REFRESH-SECRET-3333",
];
const WAIT: Duration = Duration::from_secs(15);

/// How the fake answers.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// `authorization_pending` this many times, then the tokens.
    ApproveAfter(u32),
    /// `authorization_pending`, then `access_denied`.
    Deny,
    /// `authorization_pending`, then `expired_token`.
    Expire,
    /// `authorization_pending` for ever (the test cancels).
    Pending,
    /// The device endpoint refuses the client, as Google does for a "Desktop app" client.
    WrongClientType,
}

struct World {
    mode: Mode,
    polls: u32,
    seen: Vec<String>,
    /// The device request's body.
    device_body: String,
}

type Shared = Arc<Mutex<World>>;

const GRANTED: &str =
    "https://www.googleapis.com/auth/youtube https://www.googleapis.com/auth/youtube.readonly";

fn answer(w: &mut World, method: &str, path: &str, head: &str, body: &str) -> (u16, Value) {
    let pending = || {
        (
            428,
            json!({"error": "authorization_pending", "error_description": "Precondition Required"}),
        )
    };
    match (method, path.split('?').next().unwrap_or_default()) {
        ("POST", "/device/code") => {
            w.device_body = body.to_string();
            if w.mode == Mode::WrongClientType {
                return (
                    401,
                    json!({"error": "invalid_client", "error_description": "Invalid client type."}),
                );
            }
            (
                200,
                json!({"device_code": "YT-DEVICE-SECRET-1111", "user_code": "WXYZ-ABCD",
                       "verification_url": "https://www.google.com/device",
                       "interval": 1, "expires_in": 60}),
            )
        }
        ("POST", "/token") if body.contains("grant_type=refresh_token") => {
            assert!(
                body.contains("refresh_token=YT-REFRESH-SECRET-3333"),
                "{body}"
            );
            assert!(body.contains("client_id=tv-client"), "{body}");
            (
                200,
                json!({"access_token": "YT-ACCESS-SECRET-2222", "expires_in": 3599,
                       "scope": GRANTED, "token_type": "Bearer"}),
            )
        }
        ("POST", "/token") => {
            assert!(body.contains("device_code=YT-DEVICE-SECRET-1111"), "{body}");
            assert!(body.contains("grant-type%3Adevice_code"), "{body}");
            w.polls += 1;
            match w.mode {
                Mode::ApproveAfter(n) if w.polls > n => (
                    200,
                    json!({"access_token": "YT-ACCESS-SECRET-2222", "expires_in": 3599,
                           "refresh_token": "YT-REFRESH-SECRET-3333", "scope": GRANTED,
                           "token_type": "Bearer"}),
                ),
                Mode::Deny if w.polls > 1 => (
                    403,
                    json!({"error": "access_denied", "error_description": "Forbidden"}),
                ),
                Mode::Expire if w.polls > 1 => (
                    400,
                    json!({"error": "expired_token", "error_description": "Expired"}),
                ),
                _ => pending(),
            }
        }
        ("GET", "/youtube/v3/channels") => {
            assert!(
                head.contains("authorization: bearer yt-access-secret-2222"),
                "{head}"
            );
            (
                200,
                json!({"items": [{"id": "UCfakechannel", "snippet": {"title": "YOLO Repair"}}]}),
            )
        }
        _ => (404, json!({"error": {"code": 404, "message": "not here"}})),
    }
}

/// A stand-in for Google's OAuth endpoints and the Data API.
fn fake(world: Shared) -> Endpoints {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            let head_end = loop {
                if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break req.len(),
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            };
            let head = String::from_utf8_lossy(&req[..head_end]).to_string();
            let len = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            while req.len() < head_end + len {
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let body = String::from_utf8_lossy(&req[head_end..]).to_string();
            let mut first = head.lines().next().unwrap_or_default().split(' ');
            let (method, path) = (
                first.next().unwrap_or_default().to_string(),
                first.next().unwrap_or_default().to_string(),
            );
            let (status, out) = {
                let mut w = world.lock().unwrap();
                w.seen.push(format!("{method} {path}"));
                answer(&mut w, &method, &path, &head.to_ascii_lowercase(), &body)
            };
            let out = out.to_string();
            let _ = write!(
                c,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                out.len()
            );
        }
    });
    Endpoints {
        device: format!("{base}/device/code"),
        token: format!("{base}/token"),
        api: format!("{base}/youtube/v3"),
        stream: format!("{base}/youtube/v3"),
    }
}

/// Everything the engine logs, from every test in this file.
fn log() -> &'static Arc<Mutex<Vec<u8>>> {
    static LOG: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOG.get_or_init(|| {
        #[derive(Clone)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Arc::new(Mutex::new(Vec::new()));
        let w = Buf(buf.clone());
        let _ = tracing_subscriber::fmt()
            .with_writer(move || w.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .try_init();
        buf
    })
}

fn assert_no_secrets(what: &str, text: &str) {
    for s in SECRETS {
        assert!(!text.contains(s), "a secret reached {what}: {text}");
    }
}

fn assert_clean_log() {
    assert_no_secrets("the log", &String::from_utf8_lossy(&log().lock().unwrap()));
}

struct Server {
    addr: std::net::SocketAddr,
    world: Shared,
    platforms: Arc<Platforms>,
    kept: Arc<Mutex<Option<Credentials>>>,
}

/// The API over the engine's accounts, with the limited-input client `client` (`None`: none
/// set up).
async fn serve(mode: Mode, client: Option<Client>) -> Server {
    log();
    let world = Arc::new(Mutex::new(World {
        mode,
        polls: 0,
        seen: Vec::new(),
        device_body: String::new(),
    }));
    let endpoints = fake(world.clone());
    let kept: Arc<Mutex<Option<Credentials>>> = Arc::default();
    let platforms = {
        let (ep, kept_c, kept_s) = (endpoints.clone(), kept.clone(), kept.clone());
        Arc::new(Platforms::new(None).with_youtube(YouTubeSource {
            connect: Arc::new(move || {
                let creds = kept_c.lock().unwrap().clone().ok_or("not signed in")?;
                youtube::Api::connect_with(&ep, &creds)
            }),
            stored: Arc::new(move || kept_s.lock().unwrap().is_some()),
        }))
    };
    let accounts = {
        let k = kept.clone();
        Arc::new(
            Accounts::with(
                platforms.clone(),
                twitch::Endpoints::default(),
                Arc::new(|| None),
                Arc::new(|_| Err("no Twitch here".into())),
            )
            .with_youtube(YouTubeSetup {
                endpoints,
                client: Arc::new(move || client.clone().ok_or(youtube::NO_DEVICE_CLIENT.into())),
                keep: Arc::new(move |c| {
                    *k.lock().unwrap() = Some(c.clone());
                    Ok(())
                }),
            }),
        )
    };
    // `status` as the engine builds it.
    let (p, a) = (platforms.clone(), accounts.clone());
    let status = Arc::new(move || {
        let mut r = json!({ "units": {}, "platforms": { "youtube": p.youtube_status() } });
        r["platforms"]["youtube"]["sign_in"] = a.waiting_json("youtube").unwrap_or(Value::Null);
        r
    });
    let api = castwright_api::Api::new(
        status,
        castwright_api::Controls {
            accounts: Some(accounts),
            token: Some(TOKEN.into()),
            overlay_token: Some(OVERLAY.into()),
            ..Default::default()
        },
    );
    let app = api.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server {
        addr,
        world,
        platforms,
        kept,
    }
}

fn tv_client() -> Option<Client> {
    Some(Client {
        client_id: "tv-client".into(),
        client_secret: "TV-CLIENT-SECRET-0000".into(),
    })
}

/// Minimal HTTP/1.1: the status and the JSON body.
async fn post(addr: std::net::SocketAddr, path: &str, token: &str) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    assert_no_secrets("an HTTP reply", &out);
    let code = out[9..12].parse().unwrap();
    let json = out
        .split_once("\r\n\r\n")
        .and_then(|(_, b)| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    (code, json)
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: std::net::SocketAddr, token: &str) -> Socket {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token={token}"))
        .await
        .unwrap();
    ws
}

/// The next frame that `pick` keeps, every frame checked for secrets on the way.
async fn next(ws: &mut Socket, pick: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(WAIT, async {
        loop {
            let Some(Ok(Message::Text(t))) = ws.next().await else {
                panic!("socket closed")
            };
            assert_no_secrets("a WebSocket frame", &t);
            let v: Value = serde_json::from_str(&t).unwrap();
            if pick(&v) {
                return v;
            }
        }
    })
    .await
    .expect("timed out")
}

async fn call(ws: &mut Socket, id: u64, method: &str, params: Value) -> Value {
    ws.send(Message::text(
        json!({"id": id, "method": method, "params": params}).to_string(),
    ))
    .await
    .unwrap();
    next(ws, |v| v["id"] == id).await
}

/// How the sign-in ended: the next `accounts` event past `waiting`.
async fn accounts_end(ws: &mut Socket) -> Value {
    next(ws, |v| {
        v["event"] == "accounts" && v["data"]["state"] != "waiting"
    })
    .await["data"]
        .clone()
}

async fn youtube_status(ws: &mut Socket, id: u64) -> Value {
    call(ws, id, "status.get", json!({})).await["result"]["platforms"]["youtube"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_waits_then_signs_in_and_status_shows_the_channel_and_scopes() {
    let s = serve(Mode::ApproveAfter(1), tv_client()).await;
    let mut sign_ins = s.platforms.youtube_sign_ins();
    let mut ws = connect(s.addr, TOKEN).await;
    let before = youtube_status(&mut ws, 1).await;
    assert_eq!(
        before["signed_in"],
        Value::Null,
        "nobody has looked yet: {before}"
    );
    assert_eq!(before["account"], Value::Null);
    assert_eq!(before["scopes"], json!([]));

    let (code, r) = post(s.addr, "/accounts/youtube/sign-in", TOKEN).await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["platform"], "youtube");
    assert_eq!(r["state"], "waiting");
    assert_eq!(r["user_code"], "WXYZ-ABCD");
    assert_eq!(r["verification_uri"], "https://www.google.com/device");
    assert!(r["expires_in"].as_u64().unwrap() > 50, "{r}");

    // The limited-input client asked for both scopes.
    let device = s.world.lock().unwrap().device_body.clone();
    assert!(device.contains("client_id=tv-client"), "{device}");
    assert!(
        device.contains("auth%2Fyoutube+") || device.contains("auth%2Fyoutube%20"),
        "{device}"
    );
    assert!(device.contains("auth%2Fyoutube.readonly"), "{device}");
    assert!(
        !device.contains("SECRET"),
        "the device request needs no secret: {device}"
    );

    // A second desk asking while it waits gets the same code, not a second flow.
    let again = call(
        &mut ws,
        2,
        "accounts.sign-in",
        json!({"platform": "youtube"}),
    )
    .await;
    assert_eq!(again["result"]["user_code"], "WXYZ-ABCD", "{again}");
    let waiting = youtube_status(&mut ws, 3).await["sign_in"].clone();
    assert_eq!(waiting["state"], "waiting", "{waiting}");
    assert_eq!(waiting["user_code"], "WXYZ-ABCD");

    let e = accounts_end(&mut ws).await;
    assert_eq!(e["platform"], "youtube", "{e}");
    assert_eq!(e["state"], "signed_in", "{e}");
    assert_eq!(e["account"], "YOLO Repair");
    assert!(
        e["message"].as_str().unwrap().contains("YOLO Repair"),
        "{e}"
    );

    // Kept with the limited-input client, marked as a device sign-in.
    {
        let kept = s.kept.lock().unwrap().clone().expect("kept");
        assert_eq!(kept.client_id, "tv-client");
        assert!(kept.device);
    }
    // The chat and counts readers were told.
    assert!(sign_ins.has_changed().unwrap(), "the readers weren't told");
    sign_ins.borrow_and_update();

    let y = youtube_status(&mut ws, 4).await;
    assert_eq!(y["signed_in"], true, "{y}");
    assert_eq!(y["account"], "YOLO Repair");
    assert_eq!(y["channel"], "UCfakechannel");
    assert_eq!(y["scopes"], json!(["youtube", "youtube.readonly"]));
    assert_eq!(y["sign_in"], Value::Null, "nothing waits any more");

    let seen = s.world.lock().unwrap().seen.clone();
    assert_eq!(
        seen.iter()
            .filter(|r| r.starts_with("POST /device/code"))
            .count(),
        1,
        "{seen:?}"
    );
    assert_clean_log();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_code_says_denied() {
    let s = serve(Mode::Deny, tv_client()).await;
    let mut ws = connect(s.addr, TOKEN).await;
    let (code, _) = post(s.addr, "/accounts/youtube/sign-in", TOKEN).await;
    assert_eq!(code, 200);
    let e = accounts_end(&mut ws).await;
    assert_eq!(e["state"], "denied", "{e}");
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("declined on Google"),
        "{e}"
    );
    assert!(s.kept.lock().unwrap().is_none());
    assert_clean_log();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_google_calls_expired_says_expired() {
    let s = serve(Mode::Expire, tv_client()).await;
    let mut ws = connect(s.addr, TOKEN).await;
    let r = call(
        &mut ws,
        1,
        "accounts.sign-in",
        json!({"platform": "youtube"}),
    )
    .await;
    assert_eq!(r["result"]["state"], "waiting", "{r}");
    let e = accounts_end(&mut ws).await;
    assert_eq!(e["state"], "expired", "{e}");
    assert!(s.kept.lock().unwrap().is_none());
    assert_eq!(youtube_status(&mut ws, 2).await["sign_in"], Value::Null);
    assert_clean_log();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_sign_in_can_be_cancelled() {
    let s = serve(Mode::Pending, tv_client()).await;
    let mut ws = connect(s.addr, TOKEN).await;
    call(
        &mut ws,
        1,
        "accounts.sign-in",
        json!({"platform": "youtube"}),
    )
    .await;
    let r = call(
        &mut ws,
        2,
        "accounts.cancel",
        json!({"platform": "youtube"}),
    )
    .await;
    assert_eq!(
        r["result"],
        json!({"platform": "youtube", "cancelled": true}),
        "{r}"
    );
    let e = accounts_end(&mut ws).await;
    assert_eq!(e["state"], "cancelled", "{e}");
    let (code, r) = post(s.addr, "/accounts/youtube/cancel", TOKEN).await;
    assert_eq!(
        (code, r),
        (200, json!({"platform": "youtube", "cancelled": false}))
    );
    assert!(s.kept.lock().unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_limited_input_client_the_sign_in_says_what_to_set_up() {
    let s = serve(Mode::ApproveAfter(0), None).await;
    let (code, r) = post(s.addr, "/accounts/youtube/sign-in", TOKEN).await;
    assert_eq!(code, 400, "{r}");
    let text = r.to_string();
    for want in [
        "TVs and Limited Input devices",
        "youtube-device-client",
        "device_client_id",
        "youtube-login",
    ] {
        assert!(text.contains(want), "missing `{want}`: {text}");
    }
    assert!(s.world.lock().unwrap().seen.is_empty(), "Google was asked");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_of_the_wrong_type_is_a_400_that_names_the_right_one() {
    let s = serve(Mode::WrongClientType, tv_client()).await;
    let mut ws = connect(s.addr, TOKEN).await;
    let r = call(
        &mut ws,
        1,
        "accounts.sign-in",
        json!({"platform": "youtube"}),
    )
    .await;
    assert_eq!(r["error"]["code"], 400, "{r}");
    let text = r.to_string();
    assert!(text.contains("TVs and Limited Input devices"), "{text}");
    assert!(text.contains("invalid_client"), "{text}");
    assert_eq!(youtube_status(&mut ws, 2).await["sign_in"], Value::Null);
    assert_clean_log();
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_full_token_signs_in_to_youtube() {
    let s = serve(Mode::Pending, tv_client()).await;
    for path in ["/accounts/youtube/sign-in", "/accounts/youtube/cancel"] {
        let (code, r) = post(s.addr, path, OVERLAY).await;
        assert_eq!(code, 403, "{path}: {r}");
    }
    let mut ws = connect(s.addr, OVERLAY).await;
    for (i, m) in ["accounts.sign-in", "accounts.cancel"].iter().enumerate() {
        let r = call(&mut ws, i as u64, m, json!({"platform": "youtube"})).await;
        assert_eq!(r["error"]["code"], 403, "{m}: {r}");
    }
    assert!(
        s.world.lock().unwrap().seen.is_empty(),
        "the overlay token reached Google"
    );
}
