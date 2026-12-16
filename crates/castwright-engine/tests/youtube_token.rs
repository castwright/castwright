// SPDX-License-Identifier: AGPL-3.0-or-later
//! The YouTube access token is renewed (#528): a long-lived `Api` keeps working past the
//! token's life, a refused token (401) is renewed and the call retried once, and threads
//! sharing one `Api` renew it once between them. Against a fake token endpoint and a fake Data
//! API on loopback that refuses a token once its life is up. Nothing here talks to Google.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_engine::youtube::{Api, Credentials, Endpoints};
use serde_json::{Value, json};

/// What the fakes do and saw.
#[derive(Default)]
struct World {
    /// The `expires_in` each new token gets, in seconds.
    life_s: u64,
    /// Every token handed out: its value and when the fake stops taking it.
    tokens: Vec<(String, Instant)>,
    /// Refuse every token, even a fresh one (the sign-in was revoked).
    refuse_all: bool,
    /// Refuse the next this-many API calls whatever the token (revoked early).
    refuse_next: u32,
    /// Token endpoint calls.
    refreshes: u32,
    /// Data API calls, and how many were refused.
    calls: u32,
    refused: u32,
}

type Shared = Arc<Mutex<World>>;

fn answer(w: &Shared, method: &str, target: &str, head: &str) -> (u16, Value) {
    let mut w = w.lock().unwrap();
    if method == "POST" && target == "/token" {
        w.refreshes += 1;
        let access = format!("access-{}", w.refreshes);
        let life = w.life_s;
        w.tokens
            .push((access.clone(), Instant::now() + Duration::from_secs(life)));
        return (
            200,
            json!({"access_token": access, "expires_in": life, "token_type": "Bearer"}),
        );
    }
    w.calls += 1;
    let sent = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("authorization")
                .then(|| v.trim().strip_prefix("Bearer ").map(str::to_string))?
        })
        .unwrap_or_default();
    let valid = w
        .tokens
        .iter()
        .any(|(t, until)| *t == sent && Instant::now() < *until);
    let refuse = if w.refuse_next > 0 {
        w.refuse_next -= 1;
        true
    } else {
        w.refuse_all || !valid
    };
    if refuse {
        w.refused += 1;
        return (
            401,
            json!({"error": {"code": 401,
                "message": "Request had invalid authentication credentials. Expected OAuth 2 access token, login cookie or other valid authentication credential.",
                "errors": [{"reason": "authError"}]}}),
        );
    }
    (
        200,
        json!({"items": [{"id": "UC1", "snippet": {"title": "fake channel"}}]}),
    )
}

/// The token endpoint at `<base>/token` and the Data API at `<base>/youtube/v3`. Reads each
/// request's whole body before answering: unread bytes make Windows reset the socket.
fn fake(world: Shared) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let end = req
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map_or(req.len(), |i| i + 4);
            let head = String::from_utf8_lossy(&req[..end]).to_string();
            let length: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            while req.len() < end + length {
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let mut first = head.lines().next().unwrap_or_default().split(' ');
            let method = first.next().unwrap_or_default().to_string();
            let target = first.next().unwrap_or_default();
            let path = target.split('?').next().unwrap_or_default().to_string();
            let (status, body) = answer(&world, &method, &path, &head);
            let out = body.to_string();
            let _ = write!(
                c,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                out.len()
            );
            let _ = c.flush();
            let _ = c.shutdown(std::net::Shutdown::Write);
            let _ = c.set_read_timeout(Some(Duration::from_secs(1)));
            let _ = c.read(&mut buf);
        }
    });
    base
}

fn connect(life_s: u64) -> (Api, Shared) {
    let w: Shared = Arc::new(Mutex::new(World {
        life_s,
        ..Default::default()
    }));
    let base = fake(w.clone());
    let ep = Endpoints {
        device: format!("{base}/device"),
        token: format!("{base}/token"),
        api: format!("{base}/youtube/v3"),
        stream: format!("{base}/youtube/v3"),
    };
    let creds = Credentials {
        client_id: "fake-client".into(),
        client_secret: "fake-secret".into(),
        refresh_token: "fake-refresh".into(),
        device: false,
    };
    (Api::connect_with(&ep, &creds).unwrap(), w)
}

#[test]
fn a_long_lived_api_keeps_working_past_the_tokens_life() {
    // A 2 s token: renewed at 1.6 s, before the fake stops taking it at 2 s.
    let (api, w) = connect(2);
    assert_eq!(api.channel().unwrap(), "fake channel");
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(1700));
        assert_eq!(api.channel().unwrap(), "fake channel");
    }
    let w = w.lock().unwrap();
    assert_eq!(
        w.refreshes, 4,
        "one sign-in, then one renewal per token life"
    );
    assert_eq!(
        w.refused, 0,
        "renewed before it lapsed, so nothing was refused"
    );
    assert_eq!(w.calls, 4);
}

#[test]
fn a_refused_token_is_renewed_and_the_call_retried_once() {
    let (api, w) = connect(3600);
    assert_eq!(api.channel().unwrap(), "fake channel");
    w.lock().unwrap().refuse_next = 1;
    assert_eq!(api.channel().unwrap(), "fake channel");
    let g = w.lock().unwrap();
    assert_eq!(g.refreshes, 2, "the refusal renewed the token once");
    assert_eq!(g.calls, 3, "the refused call, then its one retry");
    assert_eq!(g.refused, 1);
}

#[test]
fn a_sign_in_youtube_keeps_refusing_is_retried_only_once() {
    let (api, w) = connect(3600);
    w.lock().unwrap().refuse_all = true;
    let e = api.channel().unwrap_err();
    assert!(
        e.contains("invalid authentication credentials"),
        "YouTube's own reason comes through: {e}"
    );
    let g = w.lock().unwrap();
    assert_eq!(g.refreshes, 2, "one renewal, not a loop");
    assert_eq!(g.calls, 2, "the call and one retry");
}

#[test]
fn threads_sharing_an_api_renew_it_once() {
    let (api, w) = connect(1);
    let api = Arc::new(api);
    std::thread::sleep(Duration::from_millis(1100));
    let threads: Vec<_> = (0..6)
        .map(|_| {
            let api = api.clone();
            std::thread::spawn(move || api.channel())
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap().unwrap(), "fake channel");
    }
    let g = w.lock().unwrap();
    assert_eq!(g.refreshes, 2, "the sign-in and one shared renewal");
    assert_eq!(g.refused, 0);
}

#[test]
fn a_token_that_lapsed_unnoticed_is_renewed_on_the_refusal() {
    // A token the fake drops early (Google revoked it, or the clock slept): the next call is
    // refused, renewed and retried, and the ones after use the new token.
    let (api, w) = connect(3600);
    w.lock().unwrap().tokens[0].1 = Instant::now();
    assert_eq!(api.channel().unwrap(), "fake channel");
    assert_eq!(api.channel().unwrap(), "fake channel");
    let g = w.lock().unwrap();
    assert_eq!(g.refreshes, 2);
    assert_eq!(g.refused, 1);
    assert_eq!(g.calls, 3);
}
