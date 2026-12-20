// SPDX-License-Identifier: AGPL-3.0-or-later
//! Twitch stream markers (#687), against a fake Twitch on loopback: the Helix call and what it
//! sends, a sign-in without `channel:manage:broadcast`, a channel that isn't live, and
//! platforms off. Nothing here talks to twitch.tv.

mod common;

use std::sync::{Arc, Mutex};

use castwright_api::markers::MarkerPlatforms;
use castwright_core::markers::TwitchState;
use castwright_engine::stream_info::{Platforms, TwitchSource};
use castwright_engine::twitch::{self, Credentials, EVENT_SCOPES, Endpoints, MARKER_SCOPE};
use serde_json::{Value, json};

#[derive(Clone)]
struct World {
    /// Whether the sign-in carries `channel:manage:broadcast`.
    marker_scope: bool,
    /// Whether the channel is live: Twitch answers 404 when it isn't.
    live: bool,
    seen: Vec<(String, String, String)>,
}

impl Default for World {
    fn default() -> Self {
        Self {
            marker_scope: true,
            live: true,
            seen: Vec::new(),
        }
    }
}

type Shared = Arc<Mutex<World>>;

fn answer(w: &World, method: &str, path: &str, body: &str) -> (u16, Value) {
    let ok = |v: Value| (200, v);
    match (method, path.split('?').next().unwrap_or_default()) {
        ("POST", "/oauth2/token") => ok(json!({"access_token": "at", "refresh_token": "rt"})),
        ("GET", "/oauth2/validate") => {
            let mut scopes: Vec<&str> = EVENT_SCOPES.to_vec();
            if w.marker_scope {
                scopes.push(MARKER_SCOPE);
            }
            ok(json!({"login": "yolorepair", "user_id": "42", "scopes": scopes}))
        }
        ("GET", "/helix/users") => ok(json!({"data": [{"id": "42", "login": "yolorepair",
                                                     "broadcaster_type": "affiliate"}]})),
        ("POST", "/helix/streams/markers") if !w.live => (
            404,
            json!({"error": "Not Found", "status": 404, "message": "user is not live"}),
        ),
        ("POST", "/helix/streams/markers") => {
            let b: Value = serde_json::from_str(body).unwrap();
            ok(
                json!({"data": [{"id": "123", "created_at": "2026-12-20T21:00:00Z",
                               "description": b["description"], "position_seconds": 244}]}),
            )
        }
        _ => (404, json!({"message": "not here"})),
    }
}

fn fake(world: Shared) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let (head, body) = common::read_request(&mut c);
            let mut first = head.lines().next().unwrap_or_default().split(' ');
            let (method, path) = (
                first.next().unwrap_or_default().to_string(),
                first.next().unwrap_or_default().to_string(),
            );
            let (status, out) = {
                let mut w = world.lock().unwrap();
                w.seen.push((method.clone(), path.clone(), body.clone()));
                answer(&w, &method, &path, &body)
            };
            let out = out.to_string();
            common::respond(
                &mut c,
                &format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                ),
            );
        }
    });
    base
}

fn platforms(world: &Shared) -> Platforms {
    let base = fake(world.clone());
    let endpoints = Endpoints {
        id: format!("{base}/oauth2"),
        helix: format!("{base}/helix"),
    };
    Platforms::new(None).with_twitch(TwitchSource {
        connect: Arc::new(move || {
            twitch::Api::connect_with(
                endpoints.clone(),
                Credentials {
                    client_id: "cid".into(),
                    refresh_token: "rt".into(),
                },
                |_| Ok(()),
            )
        }),
        stored: Arc::new(|| true),
    })
}

fn marker_posts(world: &Shared) -> Vec<Value> {
    world
        .lock()
        .unwrap()
        .seen
        .iter()
        .filter(|(m, p, _)| m == "POST" && p == "/helix/streams/markers")
        .map(|(_, _, b)| serde_json::from_str(b).unwrap_or(Value::Null))
        .collect()
}

#[test]
fn a_marker_goes_to_helix_with_its_note() {
    let world = Shared::default();
    let p = platforms(&world);
    let r = p.twitch_marker(Some("cap blew"));
    assert_eq!(r.state, TwitchState::Created, "{r:?}");
    assert_eq!(r.id.as_deref(), Some("123"));
    assert_eq!(r.position_s, Some(244));
    assert_eq!(
        marker_posts(&world),
        vec![json!({"user_id": "42", "description": "cap blew"})]
    );
    // No note, no description.
    let r = MarkerPlatforms::twitch_marker(&p, None);
    assert_eq!(r.state, TwitchState::Created);
    assert_eq!(marker_posts(&world)[1], json!({"user_id": "42"}));
    assert!(p.check_twitch_markers().unwrap().is_ok());
    assert_eq!(p.twitch_status()["markers"], "ready");
}

#[test]
fn a_sign_in_without_the_scope_says_so_and_never_asks_twitch() {
    let world = Shared::new(Mutex::new(World {
        marker_scope: false,
        ..World::default()
    }));
    let p = platforms(&world);
    let r = p.twitch_marker(Some("x"));
    assert_eq!(r.state, TwitchState::MissingScope, "{r:?}");
    assert!(
        r.message.as_deref().unwrap().contains(MARKER_SCOPE),
        "{r:?}"
    );
    assert!(marker_posts(&world).is_empty(), "Twitch wasn't asked");
    // Preflight hears the same, as a warning.
    let problem = castwright_engine::preflight::twitch_markers(p.check_twitch_markers()).unwrap();
    assert_eq!(
        problem.severity,
        castwright_core::preflight::Severity::Warning
    );
    assert!(problem.message.contains("sign in to Twitch again"));
    assert_eq!(p.twitch_status()["markers"], "sign_in_again");
}

#[test]
fn twitch_off_air_is_not_live_not_a_failure() {
    let world = Shared::new(Mutex::new(World {
        live: false,
        ..World::default()
    }));
    let r = platforms(&world).twitch_marker(None);
    assert_eq!(r.state, TwitchState::NotLive, "{r:?}");
    assert!(r.message.unwrap().contains("not live"));
}

#[test]
fn platforms_off_or_no_sign_in_never_reach_twitch() {
    let world = Shared::default();
    let off = platforms(&world).with_platforms_off(true);
    assert_eq!(off.twitch_marker(None).state, TwitchState::Off);
    assert_eq!(off.check_twitch_markers(), None);

    let base = fake(world.clone());
    let none = Platforms::new(None).with_twitch(TwitchSource {
        connect: Arc::new(move || {
            twitch::Api::connect_with(
                Endpoints {
                    id: format!("{base}/oauth2"),
                    helix: format!("{base}/helix"),
                },
                Credentials {
                    client_id: "cid".into(),
                    refresh_token: "rt".into(),
                },
                |_| Ok(()),
            )
        }),
        stored: Arc::new(|| false),
    });
    assert_eq!(none.twitch_marker(None).state, TwitchState::NotSignedIn);
    assert!(world.lock().unwrap().seen.is_empty());
}
