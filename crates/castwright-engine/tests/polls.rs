// SPDX-License-Identifier: AGPL-3.0-or-later
//! Polls on the platforms (#443), against a fake Twitch and a fake YouTube on loopback:
//! opening and closing on both, the Twitch chat-vote fallback (no Affiliate, or Twitch says
//! no), a sign-in from before polls, YouTube without a live chat, and the counts each
//! platform reports, mapped to one shape. Nothing here talks to twitch.tv or googleapis.com.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use castwright_api::polls::PollPlatforms;
use castwright_core::polls::{Mode, PollSpec, PollUpdate, Side};
use castwright_engine::polls::Backend;
use castwright_engine::stream_info::{Platforms, TwitchSource, YouTubeSource};
use castwright_engine::twitch::{self, Credentials, EVENT_SCOPES, Endpoints, POLL_SCOPE};
use castwright_engine::youtube;
use serde_json::{Value, json};

/// How the fake platforms behave.
#[derive(Clone)]
struct World {
    /// Twitch's `broadcaster_type`: empty for neither Affiliate nor Partner.
    broadcaster_type: &'static str,
    /// Whether the Twitch sign-in carries `channel:manage:polls`.
    poll_scope: bool,
    /// What `POST /helix/polls` answers with, when not 200.
    create_status: u16,
    seen: Vec<(String, String, String)>,
}

impl Default for World {
    fn default() -> Self {
        Self {
            broadcaster_type: "affiliate",
            poll_scope: true,
            create_status: 200,
            seen: Vec::new(),
        }
    }
}

type Shared = Arc<Mutex<World>>;

fn answer(w: &World, method: &str, path: &str, body: &str) -> (u16, Value) {
    let ok = |v: Value| (200, v);
    match (method, path.split('?').next().unwrap_or_default()) {
        // Twitch.
        ("POST", "/oauth2/token") => ok(json!({"access_token": "at", "refresh_token": "rt"})),
        ("GET", "/oauth2/validate") => {
            let mut scopes = vec!["channel:manage:broadcast"];
            scopes.extend(EVENT_SCOPES);
            if w.poll_scope {
                scopes.push(POLL_SCOPE);
            }
            ok(json!({"login": "yolorepair", "user_id": "42", "scopes": scopes}))
        }
        ("GET", "/helix/users") => ok(json!({"data": [{"id": "42", "login": "yolorepair",
                                                     "broadcaster_type": w.broadcaster_type}]})),
        ("POST", "/helix/polls") if w.create_status != 200 => (
            w.create_status,
            json!({"status": w.create_status, "message": "The broadcaster is not a partner or affiliate."}),
        ),
        ("POST", "/helix/polls") => {
            let b: Value = serde_json::from_str(body).unwrap();
            ok(
                json!({"data": [{"id": "tw-poll-1", "title": b["title"], "status": "ACTIVE",
                                "choices": b["choices"]}]}),
            )
        }
        ("PATCH", "/helix/polls") => {
            ok(json!({"data": [{"id": "tw-poll-1", "status": "TERMINATED",
            "choices": [{"id": "a", "title": "DnB", "votes": 12, "channel_points_votes": 2},
                        {"id": "b", "title": "Dubstep", "votes": 9, "channel_points_votes": 0}]}]}))
        }
        // YouTube.
        ("POST", "/yt/liveChat/messages") => ok(json!({"id": "yt-poll-1", "snippet": {
            "type": "pollEvent", "pollDetails": {"status": "active"}}})),
        ("POST", "/yt/liveChat/messages/transition") => ok(json!({"id": "yt-poll-1", "snippet": {
            "type": "pollEvent", "pollDetails": {"status": "closed", "metadata": {
                "questionText": "Next drop?",
                "options": [{"optionText": "DnB", "tally": "4"},
                            {"optionText": "Dubstep", "tally": "11"}]}}}})),
        _ => (404, json!({"message": "not here"})),
    }
}

/// One loopback server standing in for both: Twitch under `/oauth2` and `/helix`, YouTube
/// under `/yt`. Returns its base URL.
fn fake(world: Shared) -> String {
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
                w.seen.push((method.clone(), path.clone(), body.clone()));
                answer(&w, &method, &path, &body)
            };
            let out = out.to_string();
            let _ = write!(
                c,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                out.len()
            );
        }
    });
    base
}

/// The engine's backend over the fakes, with YouTube's live chat `chat`.
fn backend(world: &Shared, chat: Option<&str>) -> Backend {
    let base = fake(world.clone());
    let endpoints = Endpoints {
        id: format!("{base}/oauth2"),
        helix: format!("{base}/helix"),
    };
    let yt = format!("{base}/yt");
    let platforms = Platforms::new(None)
        .with_twitch(TwitchSource {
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
        .with_youtube(YouTubeSource {
            connect: Arc::new(move || Ok(youtube::Api::at(&yt, "yt-token", None))),
            stored: Arc::new(|| true),
        });
    let chat = chat.map(str::to_string);
    Backend::new(Arc::new(platforms), Arc::new(move || chat.clone()))
}

fn spec() -> PollSpec {
    PollSpec {
        question: "Next drop?".into(),
        options: vec!["DnB".into(), "Dubstep".into()],
        duration_s: 90,
    }
}

fn posts(world: &Shared, path: &str) -> Vec<Value> {
    world
        .lock()
        .unwrap()
        .seen
        .iter()
        .filter(|(m, p, _)| m != "GET" && p.split('?').next() == Some(path))
        .map(|(_, _, b)| serde_json::from_str(b).unwrap_or(Value::Null))
        .collect()
}

fn queries(world: &Shared, path: &str) -> Vec<String> {
    world
        .lock()
        .unwrap()
        .seen
        .iter()
        .filter(|(_, p, _)| p.split('?').next() == Some(path))
        .map(|(_, p, _)| p.clone())
        .collect()
}

#[test]
fn a_poll_opens_and_closes_natively_on_both() {
    let world = Shared::default();
    let b = backend(&world, Some("chat-1"));

    let tw = b.open(Side::Twitch, &spec()).unwrap();
    assert_eq!(tw.mode, Mode::Native);
    assert_eq!(tw.platform_id.as_deref(), Some("tw-poll-1"));
    let sent = &posts(&world, "/helix/polls")[0];
    assert_eq!(
        sent,
        &json!({"broadcaster_id": "42", "title": "Next drop?",
                "choices": [{"title": "DnB"}, {"title": "Dubstep"}], "duration": 90})
    );

    let yt = b.open(Side::Youtube, &spec()).unwrap();
    assert_eq!(yt.mode, Mode::Native);
    assert_eq!(yt.platform_id.as_deref(), Some("yt-poll-1"));
    let sent = &posts(&world, "/yt/liveChat/messages")[0];
    assert_eq!(sent["snippet"]["liveChatId"], "chat-1");
    assert_eq!(sent["snippet"]["type"], "pollEvent");
    assert_eq!(
        sent["snippet"]["pollDetails"]["metadata"],
        json!({"questionText": "Next drop?",
               "options": [{"optionText": "DnB"}, {"optionText": "Dubstep"}]})
    );

    // Ending early hands back each platform's final counts.
    assert_eq!(b.close(Side::Twitch, "tw-poll-1"), Ok(Some(vec![12, 9])));
    let ended = &posts(&world, "/helix/polls")[1];
    assert_eq!(
        ended,
        &json!({"broadcaster_id": "42", "id": "tw-poll-1", "status": "TERMINATED"})
    );
    assert_eq!(b.close(Side::Youtube, "yt-poll-1"), Ok(Some(vec![4, 11])));
    let q = &queries(&world, "/yt/liveChat/messages/transition")[0];
    assert!(
        q.contains("id=yt-poll-1") && q.contains("status=closed"),
        "{q}"
    );
}

#[test]
fn twitch_without_affiliate_counts_chat_votes_without_asking_twitch() {
    let world = Shared::new(Mutex::new(World {
        broadcaster_type: "",
        ..World::default()
    }));
    let b = backend(&world, None);
    let tw = b.open(Side::Twitch, &spec()).unwrap();
    assert_eq!((tw.mode, tw.platform_id), (Mode::Chat, None));
    assert!(posts(&world, "/helix/polls").is_empty());
}

#[test]
fn twitch_refusing_a_native_poll_falls_back_to_chat_votes() {
    let world = Shared::new(Mutex::new(World {
        create_status: 403,
        ..World::default()
    }));
    let b = backend(&world, None);
    let tw = b.open(Side::Twitch, &spec()).unwrap();
    assert_eq!(tw.mode, Mode::Chat);
}

#[test]
fn a_sign_in_from_before_polls_says_re_authorize() {
    let world = Shared::new(Mutex::new(World {
        poll_scope: false,
        ..World::default()
    }));
    let b = backend(&world, None);
    let m = b.open(Side::Twitch, &spec()).unwrap_err();
    assert_eq!(m.code, "sign_in_again");
    assert!(
        m.message.contains("re-authorizing for polls"),
        "{}",
        m.message
    );
    assert!(
        posts(&world, "/helix/polls").is_empty(),
        "Twitch wasn't asked"
    );
}

#[test]
fn youtube_without_a_live_chat_is_not_live() {
    let world = Shared::default();
    let b = backend(&world, None);
    let m = b.open(Side::Youtube, &spec()).unwrap_err();
    assert_eq!(m.code, "not_live");
    assert!(posts(&world, "/yt/liveChat/messages").is_empty());
}

#[test]
fn platforms_off_opens_nothing() {
    let b = Backend::new(
        Arc::new(Platforms::new(None).with_platforms_off(true)),
        Arc::new(|| None),
    );
    for side in Side::ALL {
        assert_eq!(b.open(side, &spec()).unwrap_err().code, "off", "{side:?}");
    }
}

#[test]
fn each_platforms_counts_map_to_one_shape() {
    // Twitch EventSub: progress, then end (which comes twice: completed, then archived).
    let progress = json!({"id": "tw-poll-1", "title": "Next drop?", "choices": [
        {"id": "a", "title": "DnB", "votes": 5, "channel_points_votes": 1, "bits_votes": 0},
        {"id": "b", "title": "Dubstep", "votes": 3, "channel_points_votes": 0, "bits_votes": 0}]});
    assert_eq!(
        castwright_engine::eventsub::to_poll("channel.poll.progress", &progress),
        Some(PollUpdate {
            platform: Side::Twitch,
            platform_id: "tw-poll-1".into(),
            counts: vec![5, 3],
            closed: false
        })
    );
    let mut end = progress.clone();
    end["status"] = "completed".into();
    let u = castwright_engine::eventsub::to_poll("channel.poll.end", &end).unwrap();
    assert!(u.closed);
    assert_eq!(
        castwright_engine::eventsub::to_poll("channel.goal.progress", &progress),
        None
    );

    // YouTube: the stream's `activePollItem`, tallies as strings.
    let active = json!({"id": "yt-poll-1", "snippet": {"type": "pollEvent", "pollDetails": {
        "status": "active", "metadata": {"questionText": "Next drop?", "options": [
            {"optionText": "DnB", "tally": "2"}, {"optionText": "Dubstep"}]}}}});
    assert_eq!(
        castwright_engine::youtube_chat::to_poll(&active),
        Some(PollUpdate {
            platform: Side::Youtube,
            platform_id: "yt-poll-1".into(),
            counts: vec![2, 0],
            closed: false
        })
    );
    let text = json!({"id": "m1", "snippet": {"type": "textMessageEvent"}});
    assert_eq!(castwright_engine::youtube_chat::to_poll(&text), None);
}
