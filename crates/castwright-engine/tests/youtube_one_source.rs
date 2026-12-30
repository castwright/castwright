// SPDX-License-Identifier: AGPL-3.0-or-later
//! The stream key's channel is the one source of truth for YouTube (#555), against a fake
//! YouTube with two channels on loopback and a keyring in memory.
//!
//! On 2026-12-16 the bench's sign-in and stream key were switched from one channel to another
//! while the engine ran. Video went to the new channel; stream info, polls and `status` kept
//! the sign-in from engine start. Here the keyring switches between two go-lives without a
//! restart, and everything has to follow: the broadcast, the chat and counts readers, stream
//! info off air and while live, polls, the feed's channel and `status`. A sign-in that doesn't
//! own the key refuses YouTube in preflight and at go-live, naming both channels. And the chat
//! reader hears a reused monitor-stream broadcast's chat, including when YouTube hands it a
//! new live chat id as it goes live.
//!
//! The fake answers like YouTube does for these calls: each token only sees its own channel's
//! streams and broadcasts, so a stale sign-in shows up as a missing key or broadcast. Every
//! request is read whole before the answer (`tests/common`).

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use castwright_api::StreamInfo as _;
use castwright_core::data::DataStore;
use castwright_core::model::YouTubeLatency;
use castwright_core::polls::PollSpec;
use castwright_core::preflight::Severity;
use castwright_core::stream_events::keys;
use castwright_engine::secrets::{self, MemoryStore, SignIns};
use castwright_engine::stream_info::{Platforms, YouTubeSource};
use castwright_engine::youtube::{self, Credentials, Endpoints, HeldPush, Template};
use castwright_engine::youtube_chat::{self, Cadence, Ledger, Options, Reader};
use castwright_engine::youtube_session::{KeyError, Live, Session};
use serde_json::{Value, json};

const KEY_REF: &str = "keyring:castwright/youtube";
const OUTPUT: &str = "youtube";

/// One channel in the fake.
#[derive(Clone)]
struct Chan {
    id: &'static str,
    title: &'static str,
    refresh: &'static str,
    key: &'static str,
    stream: &'static str,
    subs: u64,
}

const YOLO: Chan = Chan {
    id: "UC-yolo",
    title: "YOLO Electronics Repair",
    refresh: "rt-yolo",
    key: "key-yolo",
    stream: "S-yolo",
    subs: 120,
};

const CUPP: Chan = Chan {
    id: "UC-cupp",
    title: "IamMrCupp",
    refresh: "rt-cupp",
    key: "key-cupp",
    stream: "S-cupp",
    subs: 340,
};

fn chan_by_token(token: &str) -> Option<Chan> {
    [YOLO, CUPP]
        .into_iter()
        .find(|c| token == format!("at-{}", c.id))
}

/// A broadcast in the fake.
#[derive(Clone)]
struct Bc {
    id: String,
    owner: &'static str,
    stream: String,
    life: String,
    privacy: &'static str,
    latency: &'static str,
    monitor: bool,
    /// Its live chat id while `ready`/`testing`, and once live.
    chat_before: String,
    chat_live: String,
    title: String,
}

impl Bc {
    fn chat(&self) -> &str {
        if matches!(self.life.as_str(), "live" | "liveStarting") {
            &self.chat_live
        } else {
            &self.chat_before
        }
    }

    fn json(&self) -> Value {
        json!({
            "id": self.id,
            "snippet": {"title": self.title, "liveChatId": self.chat(),
                        "scheduledStartTime": "2026-12-15T08:00:00Z"},
            "status": {"lifeCycleStatus": self.life, "privacyStatus": self.privacy},
            "contentDetails": {
                "boundStreamId": self.stream,
                "enableAutoStop": false,
                "latencyPreference": self.latency,
                "monitorStream": {"enableMonitorStream": self.monitor},
            },
        })
    }
}

#[derive(Default)]
struct World {
    broadcasts: Vec<Bc>,
    inserted: u32,
    /// Chat items waiting for the next `streamList` open on each live chat id.
    chat: HashMap<String, Vec<Value>>,
    /// Every `streamList` open: (token's channel, live chat id).
    opens: Vec<(String, String)>,
    /// Every poll inserted: (token's channel, live chat id).
    polls: Vec<(String, String)>,
    /// Every Data API call: (token's channel, method, path).
    calls: Vec<(String, String, String)>,
}

type Shared = Arc<Mutex<World>>;

fn query(target: &str, k: &str) -> Option<String> {
    target
        .split_once('?')?
        .1
        .split('&')
        .find_map(|kv| kv.strip_prefix(&format!("{k}=")).map(str::to_string))
}

fn answer(world: &Shared, method: &str, target: &str, auth: &str, body: &str) -> (u16, Value) {
    let path = target.split('?').next().unwrap_or_default();
    if path == "/token" {
        let refresh = body
            .split('&')
            .find_map(|kv| kv.strip_prefix("refresh_token="))
            .unwrap_or_default();
        return match [YOLO, CUPP].into_iter().find(|c| c.refresh == refresh) {
            Some(c) => (
                200,
                json!({"access_token": format!("at-{}", c.id), "expires_in": 3599,
                       "scope": "https://www.googleapis.com/auth/youtube"}),
            ),
            None => (400, json!({"error": "invalid_grant"})),
        };
    }
    let Some(me) = chan_by_token(auth.trim_start_matches("Bearer ")) else {
        return (
            401,
            json!({"error": {"code": 401, "message": "Request had invalid authentication credentials."}}),
        );
    };
    let mut w = world.lock().unwrap();
    w.calls
        .push((me.id.into(), method.into(), path.to_string()));
    let q = |k| query(target, k);
    match (method, path) {
        ("GET", "/yt/channels") => (
            200,
            json!({"items": [{"id": me.id, "snippet": {"title": me.title},
                              "statistics": {"subscriberCount": me.subs.to_string()}}]}),
        ),
        ("GET", "/yt/liveStreams") => (
            200,
            json!({"items": [{"id": me.stream, "cdn": {"ingestionInfo": {"streamName": me.key}}}]}),
        ),
        ("GET", "/yt/liveBroadcasts") => {
            let mine = w.broadcasts.iter().filter(|b| b.owner == me.id);
            let items: Vec<Value> = match (q("id"), q("broadcastStatus").as_deref()) {
                // YouTube lists another channel's broadcast by id as nothing at all.
                (Some(id), _) => mine.filter(|b| b.id == id).map(Bc::json).collect(),
                (None, Some("active")) => mine
                    .filter(|b| matches!(b.life.as_str(), "live" | "liveStarting" | "testing"))
                    .map(Bc::json)
                    .collect(),
                (None, Some("upcoming")) => mine
                    .filter(|b| matches!(b.life.as_str(), "ready" | "created"))
                    .map(Bc::json)
                    .collect(),
                _ => Vec::new(),
            };
            (200, json!({"items": items}))
        }
        ("POST", "/yt/liveBroadcasts") => {
            w.inserted += 1;
            let id = format!("B-{}-{}", me.id, w.inserted);
            let req: Value = serde_json::from_str(body).unwrap_or_default();
            w.broadcasts.push(Bc {
                id: id.clone(),
                owner: me.id,
                stream: String::new(),
                life: "ready".into(),
                privacy: "public",
                latency: "ultraLow",
                monitor: false,
                chat_before: format!("chat-{id}"),
                chat_live: format!("chat-{id}"),
                title: req["snippet"]["title"].as_str().unwrap_or("").into(),
            });
            (
                200,
                json!({"id": id, "status": {"privacyStatus": "public"}}),
            )
        }
        ("POST", "/yt/liveBroadcasts/bind") => {
            let (id, stream) = (q("id").unwrap(), q("streamId").unwrap());
            match w
                .broadcasts
                .iter_mut()
                .find(|b| b.id == id && b.owner == me.id)
            {
                Some(b) => {
                    b.stream = stream;
                    (200, json!({"id": id}))
                }
                None => (404, json!({"error": {"message": "Broadcast not found"}})),
            }
        }
        ("PUT", "/yt/liveBroadcasts") | ("PUT", "/yt/videos") => (200, json!({})),
        ("GET", "/yt/videos") => {
            let id = q("id").unwrap_or_default();
            let items: Vec<Value> = w
                .broadcasts
                .iter()
                .filter(|b| b.id == id)
                .map(|b| {
                    json!({"id": b.id, "snippet": {"title": b.title, "categoryId": "28", "tags": []},
                           "liveStreamingDetails": {"concurrentViewers": "7",
                                                    "actualStartTime": "2026-12-16T08:07:17Z"}})
                })
                .collect();
            (200, json!({"items": items}))
        }
        ("GET", "/yt/videoCategories") => (
            200,
            json!({"items": [{"id": "28", "snippet": {"title": "Science & Technology"}}]}),
        ),
        ("GET", "/yt/superChatEvents") => (200, json!({"items": []})),
        ("GET", "/yt/liveChat/messages/stream") => {
            let chat = q("liveChatId").unwrap_or_default();
            w.opens.push((me.id.into(), chat.clone()));
            let items = w.chat.remove(&chat).unwrap_or_default();
            (
                200,
                json!({"items": items, "nextPageToken": format!("p{}", w.opens.len())}),
            )
        }
        ("POST", "/yt/liveChat/messages") => {
            let req: Value = serde_json::from_str(body).unwrap_or_default();
            let chat = req["snippet"]["liveChatId"]
                .as_str()
                .unwrap_or("")
                .to_string();
            w.polls.push((me.id.into(), chat));
            (
                200,
                json!({"id": "poll-1", "snippet": {"type": "pollEvent"}}),
            )
        }
        _ => (
            404,
            json!({"error": {"message": format!("fake: no {method} {path}")}}),
        ),
    }
}

fn fake(world: Shared) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let world = world.clone();
            std::thread::spawn(move || {
                let (head, body) = common::read_request(&mut c);
                let mut first = head.lines().next().unwrap_or_default().split(' ');
                let (method, target) = (
                    first.next().unwrap_or_default().to_string(),
                    first.next().unwrap_or_default().to_string(),
                );
                let auth = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("authorization")
                            .then(|| v.trim().to_string())
                    })
                    .unwrap_or_default();
                let (status, v) = answer(&world, &method, &target, &auth, &body);
                let v = v.to_string();
                common::respond(
                    &mut c,
                    &format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{v}",
                        v.len()
                    ),
                );
            });
        }
    });
    base
}

/// The keyring is process-wide: one test at a time.
static LOCK: Mutex<()> = Mutex::new(());

struct Rig {
    _guard: MutexGuard<'static, ()>,
    world: Shared,
    store: Arc<MemoryStore>,
    platforms: Arc<Platforms>,
}

impl Rig {
    fn new() -> Self {
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        secrets::use_sign_ins(SignIns::from_vars(None, None).unwrap());
        let store = Arc::new(MemoryStore::default());
        secrets::use_store(store.clone());
        let world: Shared = Arc::default();
        let base = fake(world.clone());
        let endpoints = Endpoints {
            device: format!("{base}/device"),
            token: format!("{base}/token"),
            api: format!("{base}/yt"),
            stream: format!("{base}/yt"),
        };
        // Signs in the way the engine does, but at the fake: whatever the keyring holds now.
        let ep = endpoints.clone();
        let platforms = Arc::new(
            Platforms::new(Some((OUTPUT.into(), KEY_REF.into()))).with_youtube(YouTubeSource {
                connect: Arc::new(move || youtube::Api::connect_with(&ep, &stored()?)),
                stored: Arc::new(|| stored().is_ok()),
                identity: Arc::new(|| stored().ok().map(|c| c.identity())),
            }),
        );
        Self {
            _guard: guard,
            world,
            store,
            platforms,
        }
    }

    /// Switch the keyring: the stream key, the sign-in, or both.
    fn key(&self, c: &Chan) {
        self.store.seed("castwright", "youtube", c.key);
    }

    fn sign_in(&self, c: &Chan) {
        let creds = Credentials {
            client_id: "cid".into(),
            client_secret: "secret".into(),
            refresh_token: c.refresh.into(),
            device: false,
        };
        self.store.seed(
            "castwright",
            youtube::KEYRING_ACCOUNT,
            &serde_json::to_string(&creds).unwrap(),
        );
    }

    fn preflight(&self) -> Vec<castwright_core::preflight::Problem> {
        self.platforms.youtube_preflight(&[(
            OUTPUT.into(),
            KEY_REF.into(),
            YouTubeLatency::UltraLow,
        )])
    }

    /// What a go-live does for the YouTube destination (`main.rs` `start_youtube`): one
    /// session from the keyring as it is now, the key checked against it, the broadcast found
    /// or made, then chat, counts, stream info and polls on that session.
    fn go_live(&self) -> Result<GoLive, KeyError> {
        let session = Session::open(self.platforms.youtube_sign_in()).map_err(KeyError::Other)?;
        let key = secrets::resolve(KEY_REF).map_err(KeyError::Other)?;
        let b = session.prepare(&key, KEY_REF, &Template::default())?;
        self.platforms.set_youtube_live(Some(Live {
            session: session.clone(),
            output: OUTPUT.into(),
            broadcast: b.id.clone(),
        }));
        let data = Arc::new(DataStore::default());
        let feed: Arc<Mutex<Vec<(&'static str, Value)>>> = Arc::default();
        let recheck: Arc<AtomicBool> = Arc::default();
        let f = feed.clone();
        let ledger = Ledger::open(None, youtube_chat::DAILY_QUOTA);
        let chat = Reader::spawn_with(
            b.id.clone(),
            session.connector(),
            ledger.clone(),
            Arc::new(|_| Ok(true)),
            quick(),
            Options {
                feed: Some(Arc::new(move |e, d| f.lock().unwrap().push((e, d)))),
                channel: Some(session.channel().clone()),
                recheck: Some(recheck.clone()),
                ..Options::default()
            },
        );
        let counts = castwright_engine::youtube_counts::Reader::spawn_with_sign_ins(
            b.id.clone(),
            session.connector(),
            ledger,
            data.clone(),
            castwright_engine::youtube_counts::Config {
                viewers_every: Duration::from_millis(50),
                subs_every: Duration::from_millis(50),
                quota_wait: Duration::from_millis(50),
                retry: Duration::from_millis(50),
                retry_max: Duration::from_millis(200),
                ..castwright_engine::youtube_counts::Config::default()
            },
            None,
        );
        Ok(GoLive {
            broadcast: b,
            session,
            chat,
            _counts: counts,
            data,
            feed,
            recheck,
        })
    }

    fn off_air(&self, live: GoLive) {
        live.chat.stop();
        drop(live);
        self.platforms.set_youtube_live(None);
    }

    fn say(&self, chat: &str, id: &str, text: &str) {
        self.world
            .lock()
            .unwrap()
            .chat
            .entry(chat.into())
            .or_default()
            .push(text_message(id, text));
    }

    fn calls_by(&self, channel: &str) -> usize {
        let w = self.world.lock().unwrap();
        w.calls.iter().filter(|(c, _, _)| c == channel).count()
    }
}

struct GoLive {
    broadcast: youtube::Broadcast,
    session: Arc<Session>,
    chat: Reader,
    _counts: castwright_engine::youtube_counts::Reader,
    data: Arc<DataStore>,
    feed: Arc<Mutex<Vec<(&'static str, Value)>>>,
    recheck: Arc<AtomicBool>,
}

impl GoLive {
    fn heard(&self) -> Vec<String> {
        self.feed
            .lock()
            .unwrap()
            .iter()
            .filter(|(e, _)| *e == youtube_chat::FEED_MESSAGE)
            .filter_map(|(_, d)| d["parts"][0]["text"].as_str().map(str::to_string))
            .collect()
    }

    fn feed_channel(&self) -> Option<Value> {
        self.feed
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(e, _)| *e == youtube_chat::FEED_STATE)
            .map(|(_, d)| d["channel"].clone())
    }
}

fn stored() -> Result<Credentials, String> {
    let raw = secrets::load_sign_in(youtube::KEYRING_ACCOUNT)?.ok_or("not signed in")?;
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}

fn quick() -> Cadence {
    Cadence {
        min: Duration::from_millis(30),
        max: Duration::from_millis(200),
        planned: Duration::from_secs(3600),
        retry: Duration::from_millis(50),
        ..Cadence::default()
    }
}

fn text_message(id: &str, text: &str) -> Value {
    json!({
        "id": id,
        "snippet": {"type": "textMessageEvent", "publishedAt": "2026-12-16T08:10:00Z",
                    "textMessageDetails": {"messageText": text}},
        "authorDetails": {"channelId": "UC-viewer", "displayName": "Viewer"},
    })
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// IamMrCupp's scheduled broadcast from the 12-16 run: Unlisted, normal latency, a monitor
/// stream, bound to IamMrCupp's key.
fn probe(chat_live: &str) -> Bc {
    Bc {
        id: "G5_probe".into(),
        owner: CUPP.id,
        stream: CUPP.stream.into(),
        life: "ready".into(),
        privacy: "unlisted",
        latency: "normal",
        monitor: true,
        chat_before: "chat-G5".into(),
        chat_live: chat_live.into(),
        title: "Castwright R19 quota probe".into(),
    }
}

#[test]
fn a_key_switch_between_go_lives_moves_everything_to_the_new_channel_without_a_restart() {
    let rig = Rig::new();
    rig.sign_in(&YOLO);
    rig.key(&YOLO);

    // Off air on YOLO: stream info is YOLO's next broadcast (none yet), status is YOLO.
    let info = rig.platforms.get();
    assert_eq!(info["youtube"]["pending"], true, "{info}");
    assert_eq!(rig.platforms.check_youtube().as_deref(), Some(YOLO.title));
    assert!(rig.preflight().is_empty(), "{:?}", rig.preflight());

    // First go-live: YOLO, a new broadcast on YOLO's key.
    let one = rig.go_live().unwrap();
    assert_eq!(one.session.channel().id, YOLO.id);
    assert_eq!(one.broadcast.source, "created");
    assert_eq!(one.broadcast.stream_id, YOLO.stream);
    let yolo_chat = format!("chat-{}", one.broadcast.id);
    rig.say(&yolo_chat, "m1", "hi yolo");
    wait_for("YOLO's chat", || one.heard() == ["hi yolo"]);
    assert_eq!(one.feed_channel().unwrap()["id"], YOLO.id);
    rig.off_air(one);

    // The switch, without an engine restart: IamMrCupp's sign-in and key, and its broadcast
    // waiting (Unlisted, monitor stream), the way the bench was at 00:06 on 12-16.
    rig.world.lock().unwrap().broadcasts.push(probe("chat-G5"));
    rig.sign_in(&CUPP);
    rig.key(&CUPP);

    // Off air: stream info finds IamMrCupp's broadcast with IamMrCupp's sign-in. On 12-16 this
    // said "no YouTube stream key matches this destination's key".
    let info = rig.platforms.get();
    assert_eq!(info["youtube"]["broadcast"], "G5_probe", "{info}");
    assert!(info["youtube"].get("error").is_none(), "{info}");
    assert_eq!(rig.platforms.youtube_status()["account"], CUPP.title);
    // Preflight warns that the broadcast going live would reuse is Unlisted at normal latency.
    let p = rig.preflight();
    assert!(p.iter().all(|p| p.severity == Severity::Warning), "{p:?}");
    let said: String = p.iter().map(|p| p.message.as_str()).collect();
    assert!(said.contains("is unlisted"), "{said}");
    assert!(
        said.contains("normal latency, not the configured ultra-low"),
        "{said}"
    );

    // Second go-live: everything is IamMrCupp's.
    let yolo_calls = rig.calls_by(YOLO.id);
    let two = rig.go_live().unwrap();
    assert_eq!(two.session.channel().id, CUPP.id);
    assert_eq!(two.broadcast.id, "G5_probe");
    assert_eq!(two.broadcast.source, "scheduled");
    assert_eq!(two.broadcast.privacy, "unlisted");
    assert!(two.broadcast.monitor);
    rig.say("chat-G5", "m2", "hi cupp");
    wait_for("IamMrCupp's chat", || two.heard() == ["hi cupp"]);
    assert_eq!(
        two.feed_channel().unwrap(),
        json!({"id": CUPP.id, "title": CUPP.title})
    );
    assert!(two.chat.status()["messages"].as_u64().unwrap() >= 1);
    wait_for("IamMrCupp's subscriber count", || {
        two.data
            .get(keys::SUBS_YOUTUBE)
            .map(|e| e.value["value"].clone())
            == Some(json!(CUPP.subs))
    });
    // Stream info while live is the go-live's broadcast, with its sign-in.
    let info = rig.platforms.get();
    assert_eq!(info["youtube"]["broadcast"], "G5_probe", "{info}");
    // A poll goes into IamMrCupp's chat, signed in as IamMrCupp.
    let spec = PollSpec {
        question: "Next?".into(),
        options: vec!["a".into(), "b".into()],
        duration_s: 60,
    };
    rig.platforms.youtube_poll_open("chat-G5", &spec).unwrap();
    assert_eq!(
        rig.world.lock().unwrap().polls,
        [(CUPP.id.to_string(), "chat-G5".to_string())]
    );
    assert_eq!(rig.platforms.youtube_status()["account"], CUPP.title);
    // Not one call with YOLO's sign-in since the switch.
    assert_eq!(
        rig.calls_by(YOLO.id),
        yolo_calls,
        "YOLO's sign-in was used after the switch"
    );
    let opens = rig.world.lock().unwrap().opens.clone();
    assert!(
        opens
            .iter()
            .filter(|(_, chat)| chat == "chat-G5")
            .all(|(by, _)| by == CUPP.id),
        "{opens:?}"
    );
    rig.off_air(two);
}

#[test]
fn a_sign_in_that_doesnt_own_the_key_refuses_youtube_and_names_both_channels() {
    let rig = Rig::new();
    // Seen once on IamMrCupp, so the engine knows whose key it is.
    rig.sign_in(&CUPP);
    rig.key(&CUPP);
    assert!(rig.preflight().is_empty());
    // The key stays IamMrCupp's; the sign-in goes back to YOLO.
    rig.sign_in(&YOLO);

    let p = rig.preflight();
    assert_eq!(p.len(), 1, "{p:?}");
    assert_eq!(p[0].severity, Severity::Fatal);
    assert_eq!(p[0].subject, OUTPUT);
    let m = &p[0].message;
    assert!(
        m.contains("signed in as YOLO Electronics Repair (UC-yolo)"),
        "{m}"
    );
    assert!(m.contains("It's IamMrCupp (UC-cupp)'s key."), "{m}");
    assert!(m.contains(KEY_REF), "{m}");
    assert!(!m.contains(CUPP.key), "the key never shows: {m}");

    // Forced past preflight, going live still refuses YouTube: no broadcast made, nothing bound.
    match rig.go_live() {
        Err(KeyError::Mismatch(m)) => assert!(m.contains("isn't one of its stream keys"), "{m}"),
        other => panic!("expected a mismatch, got {:?}", other.map(|l| l.broadcast)),
    }
    let w = rig.world.lock().unwrap();
    assert_eq!(w.inserted, 0);
    drop(w);
    // Stream info off air says the same, rather than "no stream key matches".
    let info = rig.platforms.get();
    let e = info["youtube"]["error"].as_str().unwrap();
    assert!(e.contains("isn't one of its stream keys"), "{e}");

    // And the push the go-live held for YouTube never starts.
    let started = Arc::new(AtomicBool::new(false));
    let s = started.clone();
    let push = HeldPush::new(move || s.store(true, Ordering::SeqCst));
    assert!(push.cancel());
    assert!(!push.release());
    assert!(!started.load(Ordering::SeqCst));
}

#[test]
fn the_chat_reader_hears_a_reused_monitor_stream_broadcast_across_testing_and_live() {
    let rig = Rig::new();
    rig.sign_in(&CUPP);
    rig.key(&CUPP);
    // A monitor-stream broadcast whose chat id is the same in testing and live.
    rig.world.lock().unwrap().broadcasts.push(probe("chat-G5"));
    let live = rig.go_live().unwrap();
    rig.say("chat-G5", "t1", "while testing");
    wait_for("chat in testing", || live.heard() == ["while testing"]);
    rig.world.lock().unwrap().broadcasts[0].life = "live".into();
    live.recheck.store(true, Ordering::SeqCst);
    rig.say("chat-G5", "l1", "once live");
    wait_for("chat once live", || {
        live.heard() == ["while testing", "once live"]
    });
    rig.off_air(live);
}

#[test]
fn a_live_chat_id_that_changes_when_the_broadcast_goes_live_is_followed() {
    let rig = Rig::new();
    rig.sign_in(&CUPP);
    rig.key(&CUPP);
    // If YouTube gives a monitor-stream broadcast another chat once it's live, chat sent there
    // must still arrive: the reader reads the id again when the engine says it went live.
    rig.world
        .lock()
        .unwrap()
        .broadcasts
        .push(probe("chat-G5-live"));
    let live = rig.go_live().unwrap();
    wait_for("the reader reading", || {
        live.chat.status()["opens"].as_u64() >= Some(1)
    });
    rig.world.lock().unwrap().broadcasts[0].life = "live".into();
    rig.say("chat-G5-live", "l1", "on the live chat");
    // Without the recheck it keeps opening the testing chat and hears nothing.
    std::thread::sleep(Duration::from_millis(300));
    assert!(live.heard().is_empty());
    live.recheck.store(true, Ordering::SeqCst);
    wait_for("the live chat", || live.heard() == ["on the live chat"]);
    assert_eq!(live.chat.live_chat_id().as_deref(), Some("chat-G5-live"));
    rig.off_air(live);
}

#[test]
fn a_sign_in_switched_mid_stream_waits_for_the_next_go_live() {
    let rig = Rig::new();
    rig.sign_in(&CUPP);
    rig.key(&CUPP);
    rig.world.lock().unwrap().broadcasts.push(probe("chat-G5"));
    let live = rig.go_live().unwrap();
    rig.sign_in(&YOLO);
    // The readers asking to sign in again get a refusal, and the session keeps IamMrCupp's.
    let Err(e) = live.session.reconnect() else {
        panic!("a sign-in on another channel was taken mid-stream")
    };
    assert!(
        e.contains("changed to YOLO Electronics Repair (UC-yolo) mid-stream"),
        "{e}"
    );
    assert!(e.contains("stays on IamMrCupp (UC-cupp)"), "{e}");
    // Stream info and status while live stay on the go-live's channel.
    assert_eq!(rig.platforms.get()["youtube"]["broadcast"], "G5_probe");
    assert_eq!(rig.platforms.youtube_status()["account"], CUPP.title);
    rig.say("chat-G5", "m1", "still here");
    wait_for("chat", || live.heard() == ["still here"]);
    rig.off_air(live);
    // Off air, it follows the keyring again.
    assert_eq!(rig.platforms.check_youtube().as_deref(), Some(YOLO.title));
}

#[test]
fn preflight_answers_are_reused_briefly_and_never_across_a_switch() {
    let rig = Rig::new();
    rig.sign_in(&CUPP);
    rig.key(&CUPP);
    assert!(rig.preflight().is_empty());
    let calls = rig.calls_by(CUPP.id);
    assert!(rig.preflight().is_empty());
    assert_eq!(
        rig.calls_by(CUPP.id),
        calls,
        "a second look within 30 s costs nothing"
    );
    rig.sign_in(&YOLO);
    assert_eq!(rig.preflight()[0].severity, Severity::Fatal);
}

#[test]
fn looking_at_preflight_off_air_never_calls_youtube() {
    let rig = Rig::new();
    rig.sign_in(&YOLO);
    rig.key(&CUPP);
    let destinations = [(OUTPUT.into(), KEY_REF.into(), YouTubeLatency::UltraLow)];
    let calls = || rig.calls_by(YOLO.id) + rig.calls_by(CUPP.id);

    // The booth and the Stream Deck ask every 30 s, all day.
    assert!(rig.platforms.check_youtube_stored());
    for _ in 0..50 {
        assert!(
            rig.platforms
                .youtube_preflight_known(&destinations)
                .is_empty()
        );
    }
    assert_eq!(calls(), 0, "off air costs no quota");

    // Going live does ask, and a refusal stays readable without asking again.
    assert_eq!(rig.preflight()[0].severity, Severity::Fatal);
    let asked = calls();
    assert!(asked > 0);
    let known = rig.platforms.youtube_preflight_known(&destinations);
    assert_eq!(known[0].severity, Severity::Fatal);
    assert_eq!(calls(), asked);
}

#[test]
fn stream_info_off_air_never_calls_youtube_and_a_change_waits_for_the_go_live() {
    let rig = Rig::new();
    rig.sign_in(&YOLO);
    rig.key(&YOLO);
    let calls = || rig.calls_by(YOLO.id) + rig.calls_by(CUPP.id);

    // Announcewright reads stream info each time it connects, and so does the web page.
    for _ in 0..20 {
        let info = rig.platforms.get_off_air();
        assert!(info["youtube"].get("error").is_none(), "{info}");
        assert_eq!(info["youtube"]["title"], "", "{info}");
    }
    let info = rig
        .platforms
        .set_off_air(json!({"youtube": {"title": "Board repair"}}))
        .unwrap();
    assert_eq!(info["youtube"]["title"], "Board repair", "{info}");
    assert_eq!(calls(), 0, "off air costs no quota");

    // On air it's asked. With no broadcast yet, that's still the title that's waiting.
    let info = rig.platforms.get();
    assert_eq!(info["youtube"]["title"], "Board repair", "{info}");
    assert!(calls() > 0);
}
