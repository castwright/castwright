// SPDX-License-Identifier: AGPL-3.0-or-later
//! Twitch ad breaks (#870), against a fake Twitch on loopback: Get Ad Schedule (something
//! scheduled and nothing), Snooze Next Ad and how it's refused, a sign-in without the ad
//! scopes, a token Twitch stops taking, and platforms off. Nothing here talks to twitch.tv.

mod common;

use std::sync::{Arc, Mutex};

use castwright_api::ads::AdPlatforms;
use castwright_core::ads::{AdError, AdSchedule, Snoozed};
use castwright_engine::stream_info::{Platforms, TwitchSource};
use castwright_engine::twitch::{self, AD_SCOPES, Credentials, EVENT_SCOPES, Endpoints};
use serde_json::{Value, json};

#[derive(Clone)]
struct World {
    /// Which ad scopes the sign-in carries.
    ad_scopes: Vec<&'static str>,
    /// Whether Twitch has a break scheduled.
    scheduled: bool,
    snoozes: u32,
    /// Twitch's answer to a snooze when it says no: (status, message).
    refuse: Option<(u16, &'static str)>,
    /// Tokens Twitch refuses before taking one (a token that expired mid-stream).
    refuse_tokens: u32,
    tokens: u32,
    /// `/oauth2/validate` fails, so the sign-in's scopes aren't known.
    validate_fails: bool,
    seen: Vec<(String, String)>,
}

impl Default for World {
    fn default() -> Self {
        Self {
            ad_scopes: AD_SCOPES.to_vec(),
            scheduled: true,
            snoozes: 3,
            refuse: None,
            refuse_tokens: 0,
            tokens: 0,
            validate_fails: false,
            seen: Vec::new(),
        }
    }
}

type Shared = Arc<Mutex<World>>;

fn answer(w: &mut World, method: &str, path: &str) -> (u16, Value) {
    let ok = |v: Value| (200, v);
    let route = path.split('?').next().unwrap_or_default();
    let helix = route.starts_with("/helix/channels/ads");
    if helix && w.refuse_tokens > 0 {
        w.refuse_tokens -= 1;
        return (
            401,
            json!({"error": "Unauthorized", "status": 401, "message": "Invalid OAuth token"}),
        );
    }
    if helix && !path.contains("broadcaster_id=42") {
        return (
            400,
            json!({"message": "Missing required parameter \"broadcaster_id\""}),
        );
    }
    match (method, route) {
        ("POST", "/oauth2/token") => {
            w.tokens += 1;
            ok(json!({"access_token": format!("at{}", w.tokens), "refresh_token": "rt"}))
        }
        ("GET", "/oauth2/validate") if w.validate_fails => (500, json!({"message": "down"})),
        ("GET", "/oauth2/validate") => {
            let mut scopes: Vec<&str> = EVENT_SCOPES.to_vec();
            scopes.extend(&w.ad_scopes);
            ok(json!({"login": "yolorepair", "user_id": "42", "scopes": scopes}))
        }
        ("GET", "/helix/users") => ok(json!({"data": [{"id": "42", "login": "yolorepair",
                                                     "broadcaster_type": "affiliate"}]})),
        ("GET", "/helix/channels/ads") if !w.ad_scopes.contains(&"channel:read:ads") => (
            401,
            json!({"error": "Unauthorized", "status": 401,
                   "message": "Missing scope: channel:read:ads"}),
        ),
        ("GET", "/helix/channels/ads") => {
            let (next, last) = if w.scheduled {
                (1_690_931_298u64, 1_690_930_398u64)
            } else {
                (0, 0)
            };
            ok(
                json!({"data": [{"next_ad_at": next, "last_ad_at": last, "duration": 60,
                                "preroll_free_time": 90, "snooze_count": w.snoozes,
                                "snooze_refresh_at": 1_690_932_198u64}]}),
            )
        }
        ("POST", "/helix/channels/ads/schedule/snooze") => {
            if let Some((status, message)) = w.refuse {
                return (
                    status,
                    json!({"error": "x", "status": status, "message": message}),
                );
            }
            w.snoozes -= 1;
            ok(json!({"data": [{"snooze_count": w.snoozes,
                                "snooze_refresh_at": 1_690_932_198u64,
                                "next_ad_at": 1_690_931_598u64}]}))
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
            let (head, _body) = common::read_request(&mut c);
            let mut first = head.lines().next().unwrap_or_default().split(' ');
            let (method, path) = (
                first.next().unwrap_or_default().to_string(),
                first.next().unwrap_or_default().to_string(),
            );
            let (status, out) = {
                let mut w = world.lock().unwrap();
                w.seen.push((method.clone(), path.clone()));
                answer(&mut w, &method, &path)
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

fn world(f: impl FnOnce(&mut World)) -> Shared {
    let mut w = World::default();
    f(&mut w);
    Arc::new(Mutex::new(w))
}

fn ad_calls(world: &Shared) -> Vec<(String, String)> {
    world
        .lock()
        .unwrap()
        .seen
        .iter()
        .filter(|(_, p)| p.starts_with("/helix/channels/ads"))
        .cloned()
        .collect()
}

#[test]
fn the_schedule_is_read_with_the_broadcaster_id() {
    let w = world(|_| {});
    let p = platforms(&w);
    assert_eq!(
        AdPlatforms::schedule(&p),
        Ok(AdSchedule {
            next_at_ms: Some(1_690_931_298_000),
            next_length_s: Some(60),
            snoozes_left: 3,
            next_snooze_at_ms: Some(1_690_932_198_000),
            preroll_free_s: 90,
        })
    );
    assert_eq!(
        ad_calls(&w),
        vec![("GET".into(), "/helix/channels/ads?broadcaster_id=42".into())]
    );
    assert_eq!(AdPlatforms::scopes(&p), Ok(()));
    assert_eq!(p.twitch_status()["ads"], "ready");
}

#[test]
fn nothing_scheduled_reads_as_nothing() {
    let w = world(|w| w.scheduled = false);
    let s = platforms(&w).twitch_ad_schedule().unwrap();
    assert_eq!((s.next_at_ms, s.next_length_s), (None, None));
    assert_eq!(s.snoozes_left, 3);
}

#[test]
fn a_snooze_posts_and_reads_twitchs_answer() {
    let w = world(|_| {});
    let p = platforms(&w);
    assert_eq!(
        AdPlatforms::snooze(&p),
        Ok(Snoozed {
            snoozes_left: 2,
            next_snooze_at_ms: Some(1_690_932_198_000),
            next_at_ms: Some(1_690_931_598_000),
        })
    );
    assert_eq!(
        ad_calls(&w),
        vec![(
            "POST".into(),
            "/helix/channels/ads/schedule/snooze?broadcaster_id=42".into()
        )]
    );
}

#[test]
fn twitch_saying_no_to_a_snooze_is_refused_not_failed() {
    for (status, message) in [
        (400, "The channel is not live"),
        (429, "No snoozes are available"),
    ] {
        let w = world(|w| w.refuse = Some((status, message)));
        match platforms(&w).twitch_ad_snooze() {
            Err(AdError::Refused(m)) => {
                assert!(
                    m.contains(message) && m.contains(&status.to_string()),
                    "{m}"
                )
            }
            other => panic!("{status}: {other:?}"),
        }
    }
}

#[test]
fn a_sign_in_without_the_ad_scopes_says_so_and_never_asks_twitch() {
    let w = world(|w| w.ad_scopes = vec!["channel:read:ads"]);
    let p = platforms(&w);
    match p.twitch_ad_snooze() {
        Err(AdError::MissingScope(m)) => {
            assert!(m.contains("channel:manage:ads"), "{m}");
            assert!(m.contains("sign in to Twitch again"), "{m}");
        }
        other => panic!("{other:?}"),
    }
    assert!(ad_calls(&w).is_empty(), "Twitch wasn't asked");
    // Known once connected, without asking Twitch again.
    assert!(
        AdPlatforms::scopes(&p)
            .unwrap_err()
            .contains("channel:manage:ads")
    );
    assert_eq!(p.twitch_status()["ads"], "sign_in_again");

    let none = world(|w| w.ad_scopes.clear());
    let p = platforms(&none);
    assert!(matches!(
        p.twitch_ad_schedule(),
        Err(AdError::MissingScope(m)) if m.contains("channel:read:ads and channel:manage:ads")
    ));
}

#[test]
fn a_scope_twitch_says_is_missing_is_a_missing_scope() {
    // The scope check at sign-in failed, so Twitch is asked, and its 401 names the scope.
    let w = world(|w| {
        w.ad_scopes.clear();
        w.validate_fails = true;
    });
    let p = platforms(&w);
    match p.twitch_ad_schedule() {
        Err(AdError::MissingScope(m)) => {
            assert!(m.contains("Missing scope: channel:read:ads"), "{m}");
            assert!(m.contains("sign in to Twitch again"), "{m}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        ad_calls(&w).len(),
        1,
        "asked once: signing in again won't add a scope"
    );
}

#[test]
fn a_refused_token_signs_in_again_once() {
    let w = world(|_| {});
    let p = platforms(&w);
    assert!(p.twitch_ad_schedule().is_ok());
    // The token expires mid-stream.
    w.lock().unwrap().refuse_tokens = 1;
    assert!(p.twitch_ad_schedule().is_ok());
    assert_eq!(w.lock().unwrap().tokens, 2, "signed in again");
    assert_eq!(ad_calls(&w).len(), 3);
}

#[test]
fn platforms_off_or_no_sign_in_never_reach_twitch() {
    let w = world(|_| {});
    let off = platforms(&w).with_platforms_off(true);
    assert!(matches!(off.twitch_ad_schedule(), Err(AdError::Failed(_))));
    assert!(matches!(off.twitch_ad_snooze(), Err(AdError::Failed(_))));

    let base = fake(w.clone());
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
    assert!(
        matches!(none.twitch_ad_schedule(), Err(AdError::Failed(m)) if m.contains("not signed in"))
    );
    assert_eq!(AdPlatforms::scopes(&none), Ok(()), "unknown is not missing");
    assert!(w.lock().unwrap().seen.is_empty(), "nothing reached Twitch");
}
