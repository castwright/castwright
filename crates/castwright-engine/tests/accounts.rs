// SPDX-License-Identifier: AGPL-3.0-or-later
//! Signing in to Twitch from the API (#270), end to end: the native API (HTTP and `/ws`) over
//! the engine's [`Accounts`], against a fake Twitch device-code server on loopback. It goes
//! through waiting, signed in, expired, denied and cancelled; checks that the overlay token
//! gets 403; and that no token reaches a reply, an event, `status` or the log. Nothing here
//! talks to twitch.tv or touches the keyring: sign-ins are kept in the test's own store.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use castwright_engine::accounts::Accounts;
use castwright_engine::stream_info::{Platforms, TwitchSource};
use castwright_engine::twitch::{self, Credentials, EVENT_SCOPES, Endpoints};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "full-api-token";
const OVERLAY: &str = "overlay-api-token";
/// Made-up secrets the fake hands out: none may show up anywhere the test can see.
const SECRETS: &[&str] = &[
    "DEVICE-SECRET-1111",
    "ACCESS-SECRET-2222",
    "REFRESH-SECRET-3333",
    "REFRESH-SECRET-4444",
];
const WAIT: Duration = Duration::from_secs(15);

/// How the fake answers the token poll.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// `authorization_pending` this many times, then the tokens.
    ApproveAfter(u32),
    /// `authorization_pending`, then `access_denied`.
    Deny,
    /// `authorization_pending` for ever (the code runs out, or the test cancels).
    Pending,
}

struct World {
    mode: Mode,
    /// The device code's `expires_in`.
    expires_in: u64,
    polls: u32,
    seen: Vec<String>,
}

type Shared = Arc<Mutex<World>>;

fn answer(w: &mut World, method: &str, path: &str, body: &str) -> (u16, Value) {
    let pending = || {
        (
            400,
            json!({"status": 400, "message": "authorization_pending"}),
        )
    };
    match (method, path.split('?').next().unwrap_or_default()) {
        ("POST", "/oauth2/device") => {
            assert!(body.contains("client_id=fake-client"), "{body}");
            (
                200,
                json!({"device_code": "DEVICE-SECRET-1111", "user_code": "ABCD-EFGH",
                       "verification_uri": "https://www.twitch.tv/activate",
                       "interval": 1, "expires_in": w.expires_in}),
            )
        }
        ("POST", "/oauth2/token") if body.contains("grant_type=refresh_token") => (
            200,
            json!({"access_token": "ACCESS-SECRET-2222", "refresh_token": "REFRESH-SECRET-4444"}),
        ),
        ("POST", "/oauth2/token") => {
            w.polls += 1;
            match w.mode {
                Mode::ApproveAfter(n) if w.polls > n => (
                    200,
                    json!({"access_token": "ACCESS-SECRET-2222",
                           "refresh_token": "REFRESH-SECRET-3333"}),
                ),
                Mode::Deny if w.polls > 1 => {
                    (400, json!({"status": 400, "message": "access_denied"}))
                }
                _ => pending(),
            }
        }
        ("GET", "/oauth2/validate") => {
            let mut scopes = vec!["channel:manage:broadcast"];
            scopes.extend(EVENT_SCOPES);
            (
                200,
                json!({"login": "yolorepair", "user_id": "42", "scopes": scopes}),
            )
        }
        ("GET", "/helix/users") => (200, json!({"data": [{"id": "42", "login": "yolorepair"}]})),
        _ => (404, json!({"message": "not here"})),
    }
}

/// A stand-in for Twitch's id and Helix servers.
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
                answer(&mut w, &method, &path, &body)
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
        id: format!("{base}/oauth2"),
        helix: format!("{base}/helix"),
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
        assert!(!text.contains(s), "a token reached {what}: {text}");
    }
}

struct Server {
    addr: std::net::SocketAddr,
    world: Shared,
    platforms: Arc<Platforms>,
    kept: Arc<Mutex<Option<Credentials>>>,
}

async fn serve(mode: Mode, expires_in: u64) -> Server {
    log();
    let world = Arc::new(Mutex::new(World {
        mode,
        expires_in,
        polls: 0,
        seen: Vec::new(),
    }));
    let endpoints = fake(world.clone());
    let kept: Arc<Mutex<Option<Credentials>>> = Arc::default();
    let platforms = {
        let (ep, kept_c, kept_s) = (endpoints.clone(), kept.clone(), kept.clone());
        let kept_k = kept.clone();
        Arc::new(Platforms::new(None).with_twitch(TwitchSource {
            connect: Arc::new(move || {
                let creds = kept_c.lock().unwrap().clone().ok_or("not signed in")?;
                let k = kept_k.clone();
                twitch::Api::connect_with(ep.clone(), creds, move |c| {
                    *k.lock().unwrap() = Some(c.clone());
                    Ok(())
                })
            }),
            stored: Arc::new(move || kept_s.lock().unwrap().is_some()),
        }))
    };
    let accounts = {
        let k = kept.clone();
        Arc::new(Accounts::with(
            platforms.clone(),
            endpoints,
            Arc::new(|| Some("fake-client".into())),
            Arc::new(move |c| {
                *k.lock().unwrap() = Some(c.clone());
                Ok(())
            }),
        ))
    };
    // `status` as the engine builds it.
    let (p, a) = (platforms.clone(), accounts.clone());
    let status = Arc::new(move || {
        let mut r = json!({ "units": {}, "platforms": { "twitch": p.twitch_status() } });
        r["platforms"]["twitch"]["sign_in"] = a.waiting_json("twitch").unwrap_or(Value::Null);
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

/// The next frame that `pick` keeps, every frame checked for tokens on the way.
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

async fn accounts_event(ws: &mut Socket) -> Value {
    next(ws, |v| v["event"] == "accounts").await["data"].clone()
}

/// How the sign-in ended: the next `accounts` event past `waiting`.
async fn accounts_end(ws: &mut Socket) -> Value {
    next(ws, |v| {
        v["event"] == "accounts" && v["data"]["state"] != "waiting"
    })
    .await["data"]
        .clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_waits_then_signs_in_and_status_shows_the_account() {
    let s = serve(Mode::ApproveAfter(1), 60).await;
    let mut sign_ins = s.platforms.sign_ins();
    let mut ws = connect(s.addr, TOKEN).await;
    let before =
        call(&mut ws, 1, "status.get", json!({})).await["result"]["platforms"]["twitch"].clone();
    assert_eq!(
        before["signed_in"],
        Value::Null,
        "nobody has looked yet: {before}"
    );
    assert_eq!(before["account"], Value::Null);

    let (code, r) = post(s.addr, "/accounts/twitch/sign-in", TOKEN).await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["platform"], "twitch");
    assert_eq!(r["state"], "waiting");
    assert_eq!(r["user_code"], "ABCD-EFGH");
    assert_eq!(r["verification_uri"], "https://www.twitch.tv/activate");
    assert!(r["expires_in"].as_u64().unwrap() > 50, "{r}");

    // Another desk asking while it waits gets the same code, not a second flow.
    let again = call(
        &mut ws,
        2,
        "accounts.sign-in",
        json!({"platform": "twitch"}),
    )
    .await;
    assert_eq!(again["result"]["user_code"], "ABCD-EFGH", "{again}");
    let waiting = call(&mut ws, 3, "status.get", json!({})).await["result"]["platforms"]["twitch"]
        ["sign_in"]
        .clone();
    assert_eq!(waiting["state"], "waiting", "{waiting}");

    let e = accounts_end(&mut ws).await;
    assert_eq!(e["state"], "signed_in", "{e}");
    assert_eq!(e["account"], "yolorepair");
    assert!(e["message"].as_str().unwrap().contains("yolorepair"));

    // Kept, and the new sign-in is announced to EventSub and the counts.
    assert_eq!(
        s.kept.lock().unwrap().as_ref().map(|c| c.client_id.clone()),
        Some("fake-client".into())
    );
    assert!(
        sign_ins.has_changed().unwrap(),
        "EventSub and the counts weren't told"
    );
    sign_ins.borrow_and_update();

    let t =
        call(&mut ws, 4, "status.get", json!({})).await["result"]["platforms"]["twitch"].clone();
    assert_eq!(t["signed_in"], true, "{t}");
    assert_eq!(t["account"], "yolorepair");
    assert_eq!(t["events"], "ready");
    assert_eq!(t["sign_in"], Value::Null, "nothing waits any more");
    let scopes: Vec<&str> = t["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert!(
        scopes.contains(&"bits:read") && scopes.contains(&"channel:manage:broadcast"),
        "{t}"
    );

    // One device code asked for, one flow polled.
    let seen = s.world.lock().unwrap().seen.clone();
    assert_eq!(
        seen.iter()
            .filter(|r| r.starts_with("POST /oauth2/device"))
            .count(),
        1,
        "{seen:?}"
    );
    assert_no_secrets("the log", &String::from_utf8_lossy(&log().lock().unwrap()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_nobody_approves_expires() {
    let s = serve(Mode::Pending, 2).await;
    let mut ws = connect(s.addr, TOKEN).await;
    let r = call(
        &mut ws,
        1,
        "accounts.sign-in",
        json!({"platform": "twitch"}),
    )
    .await;
    assert_eq!(r["result"]["state"], "waiting", "{r}");
    let e = accounts_event(&mut ws).await;
    assert_eq!(e["state"], "waiting", "every desk sees the code: {e}");
    assert_eq!(e["user_code"], "ABCD-EFGH");
    let e = accounts_end(&mut ws).await;
    assert_eq!(e["state"], "expired", "{e}");
    assert!(e["message"].as_str().unwrap().contains("expired"), "{e}");
    assert!(s.kept.lock().unwrap().is_none());
    let t =
        call(&mut ws, 2, "status.get", json!({})).await["result"]["platforms"]["twitch"].clone();
    assert_eq!(t["sign_in"], Value::Null, "{t}");
    assert_no_secrets("the log", &String::from_utf8_lossy(&log().lock().unwrap()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_code_says_denied() {
    let s = serve(Mode::Deny, 60).await;
    let mut ws = connect(s.addr, TOKEN).await;
    let (code, _) = post(s.addr, "/accounts/twitch/sign-in", TOKEN).await;
    assert_eq!(code, 200);
    let e = accounts_end(&mut ws).await;
    assert_eq!(e["state"], "denied", "{e}");
    assert!(e["message"].as_str().unwrap().contains("declined"), "{e}");
    assert!(s.kept.lock().unwrap().is_none());
    assert_no_secrets("the log", &String::from_utf8_lossy(&log().lock().unwrap()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_sign_in_can_be_cancelled() {
    let s = serve(Mode::Pending, 60).await;
    let mut ws = connect(s.addr, TOKEN).await;
    call(
        &mut ws,
        1,
        "accounts.sign-in",
        json!({"platform": "twitch"}),
    )
    .await;
    let r = call(&mut ws, 2, "accounts.cancel", json!({"platform": "twitch"})).await;
    assert_eq!(
        r["result"],
        json!({"platform": "twitch", "cancelled": true}),
        "{r}"
    );
    let e = accounts_end(&mut ws).await;
    assert_eq!(e["state"], "cancelled", "{e}");
    let (code, r) = post(s.addr, "/accounts/twitch/cancel", TOKEN).await;
    assert_eq!(
        (code, r),
        (200, json!({"platform": "twitch", "cancelled": false}))
    );
    assert!(s.kept.lock().unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_full_token_signs_in() {
    let s = serve(Mode::Pending, 60).await;
    for path in ["/accounts/twitch/sign-in", "/accounts/twitch/cancel"] {
        let (code, r) = post(s.addr, path, OVERLAY).await;
        assert_eq!(code, 403, "{path}: {r}");
        let (code, _) = post(s.addr, path, "wrong").await;
        assert_eq!(code, 401, "{path}");
    }
    let mut ws = connect(s.addr, OVERLAY).await;
    for (i, m) in ["accounts.sign-in", "accounts.cancel"].iter().enumerate() {
        let r = call(&mut ws, i as u64, m, json!({"platform": "twitch"})).await;
        assert_eq!(r["error"]["code"], 403, "{m}: {r}");
    }
    assert!(
        s.world.lock().unwrap().seen.is_empty(),
        "the overlay token reached Twitch"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_and_unsupported_platforms_are_refused() {
    let s = serve(Mode::Pending, 60).await;
    let (code, r) = post(s.addr, "/accounts/myspace/sign-in", TOKEN).await;
    assert_eq!(code, 400, "{r}");
    assert!(
        r["error"]
            .as_str()
            .unwrap_or(&r.to_string())
            .contains("myspace"),
        "{r}"
    );
    let (code, r) = post(s.addr, "/accounts/youtube/sign-in", TOKEN).await;
    assert_eq!(code, 400, "{r}");
    assert!(r.to_string().contains("youtube-login"), "{r}");
    let mut ws = connect(s.addr, TOKEN).await;
    let r = call(
        &mut ws,
        1,
        "accounts.sign-in",
        json!({"platform": "twitch", "client_id": "x"}),
    )
    .await;
    assert_eq!(
        r["error"]["code"], 400,
        "the caller can't pick a client ID: {r}"
    );
    assert!(s.world.lock().unwrap().seen.is_empty());
}
