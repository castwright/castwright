// SPDX-License-Identifier: AGPL-3.0-or-later
//! DJ streams through the API (#685): now playing into data keys, events and `dj.get`; the
//! tracklist into the recap's chapters; `!id` and the gate. Local fakes only: no players, no
//! platforms.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use castwright_core::data::{DataStore, Whitelist};
use castwright_core::dj::packets::{Slot, TrackRef, TrackType};
use castwright_core::dj::{DjConfig, NowPlaying, Played, Store};
use castwright_core::plugins::{Providers, Registry};
use castwright_core::stream_events;
use serde_json::{Value, json};

use crate::auth::Role;
use crate::bench::now_ms;
use crate::scopes::Scopes;
use crate::{Api, Controls, StreamInfo};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!(
            "cw-api-dj-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        Self(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Titles(Mutex<Value>);

impl StreamInfo for Titles {
    fn get(&self) -> Value {
        self.0.lock().unwrap().clone()
    }
    fn set(&self, _change: Value) -> Result<Value, String> {
        Err("read only".into())
    }
}

struct Rig {
    api: Api,
    data: Arc<DataStore>,
    events: Arc<Mutex<stream_events::Store>>,
    store: Arc<Store>,
    _dir: Dir,
}

fn titled(t: &str) -> Value {
    json!({"twitch": {"title": t}, "youtube": {"title": t}})
}

fn rig(name: &str, title: &str, config: DjConfig) -> Rig {
    let dir = Dir::new(name);
    let data = Arc::new(DataStore::new(Whitelist::default()));
    let events = Arc::new(Mutex::new(
        stream_events::Store::open(dir.0.join("events")).unwrap(),
    ));
    let store = Arc::new(Store::open(dir.0.join("tracklists")).unwrap());
    let api = Api::new(
        Arc::new(|| json!({})),
        Controls {
            plugins: Some(Arc::new(Mutex::new(Registry::new(
                None,
                Default::default(),
                Providers::default(),
            )))),
            data: Some(data.clone()),
            stream_info: Some(Arc::new(Titles(Mutex::new(titled(title))))),
            stream_events: Some(events.clone()),
            dj: config,
            dj_tracklists: Some(store.clone()),
            ..Default::default()
        },
    );
    Rig {
        api,
        data,
        events,
        store,
        _dir: dir,
    }
}

fn on(min_play_secs: u64) -> DjConfig {
    DjConfig {
        enabled: true,
        min_play_secs,
        ..Default::default()
    }
}

fn np(deck: u8, id: u32, title: &str, artist: &str) -> NowPlaying {
    NowPlaying {
        deck,
        track: TrackRef {
            player: deck,
            slot: Slot::Usb,
            kind: TrackType::Rekordbox,
            id,
        },
        title: Some(title.into()),
        artist: Some(artist.into()),
        bpm: Some(126.0),
        pitch_percent: 0.0,
        master: true,
        on_air: true,
    }
}

fn reader() -> Role {
    Role::token(
        crate::tokens::Found {
            id: "overlay".into(),
            hash: "h".into(),
            scopes: Scopes::of(["data:read"]),
        },
        false,
    )
}

async fn rpc(api: &Api, role: &Role, method: &str) -> Value {
    api.state
        .handle(
            &json!({"id": 1, "method": method, "params": {}}).to_string(),
            true,
            role,
        )
        .await
}

fn message(platform: &str, text: &str) -> castwright_core::chat::ChatMessage {
    serde_json::from_value(json!({
        "id": format!("m-{text}"), "at": "2026-12-22T20:00:00Z", "platform": platform,
        "channel": "c", "user": {"id": "u", "display": "ravefan", "roles": []},
        "parts": [{"type": "text", "text": text}], "kind": "chat"
    }))
    .unwrap()
}

#[tokio::test]
async fn now_playing_reaches_data_keys_events_and_dj_get() {
    let r = rig("np", "DJ set", on(30));
    let mut events = r.api.state.events.subscribe();
    let a = np(1, 10, "Drum Machine Ballet", "Señora Bassline");
    r.api.dj_update(Some(a.clone()), true);

    assert_eq!(
        r.data.on_air("dj.title"),
        Some(json!("Drum Machine Ballet"))
    );
    assert_eq!(
        r.data.on_air("dj.line"),
        Some(json!("Señora Bassline – Drum Machine Ballet"))
    );
    assert_eq!(r.data.on_air("dj.bpm"), Some(json!(126.0)));
    assert_eq!(r.data.get("dj.title").unwrap().by, "dj");

    let mut tracks = Vec::new();
    while let Ok(e) = events.try_recv() {
        if e.event == "dj.track" {
            tracks.push(e.data);
        }
    }
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0]["now_playing"]["deck"], 1);

    // The same track a second later: no new event.
    r.api.dj_update(Some(a.clone()), true);
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).all(|e| e.event != "dj.track"),
        "no repeat"
    );

    // The overlay token reads it.
    let got = rpc(&r.api, &reader(), "dj.get").await;
    let res = &got["result"];
    assert_eq!(res["enabled"], true, "{got}");
    assert_eq!(res["running"], true);
    assert_eq!(res["now_playing"]["title"], "Drum Machine Ballet");

    // A token without data:read doesn't.
    let none = Role::token(
        crate::tokens::Found {
            id: "x".into(),
            hash: "h".into(),
            scopes: Scopes::of(["chat:read"]),
        },
        false,
    );
    let denied = rpc(&r.api, &none, "dj.get").await;
    assert!(denied.get("error").is_some(), "{denied}");

    // The listener stops: the keys clear.
    r.api.dj_update(None, false);
    assert_eq!(r.data.on_air("dj.playing"), Some(json!(false)));
    assert_eq!(r.data.on_air("dj.title"), Some(Value::Null));
}

#[tokio::test]
async fn a_track_that_plays_long_enough_joins_the_stream_s_tracklist() {
    let r = rig("log", "DJ set", on(0));
    // Off air nothing is saved: there's no stream to belong to.
    r.api.dj_update(Some(np(1, 10, "A", "X")), true);
    let session = r
        .events
        .lock()
        .unwrap()
        .open_session(now_ms() - 60_000)
        .unwrap()
        .id;
    r.api.dj_update(Some(np(2, 20, "B", "Y")), true);
    r.api.dj_update(Some(np(2, 20, "B", "Y")), true);
    let list = r.store.list(session).unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(list[0].line(), "Y – B");
    let got = rpc(&r.api, &Role::admin(), "dj.get").await;
    assert_eq!(got["result"]["tracklist"][0]["title"], "B");
}

#[tokio::test]
async fn the_tracklist_becomes_recap_chapters() {
    let r = rig("recap", "DJ set", on(30));
    let start = now_ms() - 600_000;
    let session = r.events.lock().unwrap().open_session(start).unwrap().id;
    // The timeline as a go-live ten minutes ago would have left it.
    r.api
        .state
        .recaps
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .mark(
            session,
            &castwright_core::recap::Mark::Live {
                at_ms: start,
                scene: None,
            },
        )
        .unwrap();
    for (i, (t, a)) in [("Opener", "First"), ("Peak", "Second"), ("Closer", "Third")]
        .into_iter()
        .enumerate()
    {
        r.store
            .add(
                session,
                &Played {
                    at_ms: start + 5_000 + i as u64 * 120_000,
                    deck: 1 + i as u8,
                    title: Some(t.into()),
                    artist: Some(a.into()),
                    rekordbox_id: i as u32,
                    player: 1,
                },
            )
            .unwrap();
    }
    let got = rpc(&r.api, &Role::admin(), "recaps.list").await;
    let id = got["result"]["recaps"][0]["session"].clone();
    let got = r
        .api
        .state
        .handle(
            &json!({"id": 1, "method": "recaps.get", "params": {"session": id}}).to_string(),
            true,
            &Role::admin(),
        )
        .await;
    let chapters = got["result"]["recap"]["chapters"]
        .as_array()
        .unwrap()
        .clone();
    let tracks: Vec<(&str, &str)> = chapters
        .iter()
        .filter(|c| c["source"] == "track")
        .map(|c| (c["title"].as_str().unwrap(), c["source"].as_str().unwrap()))
        .collect();
    assert_eq!(
        tracks.iter().map(|t| t.0).collect::<Vec<_>>(),
        vec!["First – Opener", "Second – Peak", "Third – Closer"],
        "{got}"
    );
    // The first track is close enough to the start to take 0:00.
    assert_eq!(chapters[0]["at_secs"], 0, "{got}");
    let draft = got["result"]["recap"]["drafts"]["youtube"]
        .as_str()
        .unwrap();
    assert!(draft.contains("Second – Peak"), "{draft}");
}

#[tokio::test]
async fn the_listener_runs_on_dj_streams_only_while_live() {
    let r = rig("gate", "DJ set: garage", on(30));
    assert!(!r.api.dj_should_run().await, "off air");
    r.events.lock().unwrap().open_session(now_ms()).unwrap();
    assert!(r.api.dj_should_run().await);

    let bench = rig("gate-bench", "BENCH: Switch + DJ", on(30));
    bench.events.lock().unwrap().open_session(now_ms()).unwrap();
    assert!(!bench.api.dj_should_run().await, "never on a bench stream");

    let off = rig("gate-off", "DJ set", DjConfig::default());
    off.events.lock().unwrap().open_session(now_ms()).unwrap();
    assert!(!off.api.dj_should_run().await, "off in the config");
}

#[tokio::test]
async fn id_in_chat_answers_on_dj_streams() {
    let r = rig("id", "DJ set", on(30));
    r.api.dj_update(
        Some(np(1, 10, "Drum Machine Ballet", "Señora Bassline")),
        true,
    );
    let said = r
        .api
        .state
        .dj_command(&message("twitch", "!id"))
        .await
        .unwrap();
    assert_eq!(
        said.text,
        "@ravefan now playing: Señora Bassline – Drum Machine Ballet (126 BPM)"
    );

    let b = rig("id-bench", "BENCH: iPhone 12", on(30));
    b.api.dj_update(Some(np(1, 10, "A", "B")), true);
    assert_eq!(
        b.api.state.dj_command(&message("twitch", "!id")).await,
        Err(castwright_core::dj::Quiet::NotADjStream)
    );
}

/// Records what the radio outputs were told about the CDJs (#857).
#[derive(Default)]
struct Tracks(Mutex<Vec<Option<String>>>);

impl crate::radio::Radio for Tracks {
    fn list(&self) -> Vec<Value> {
        vec![]
    }
    fn status(&self, id: &str) -> Result<Value, crate::radio::RadioError> {
        Err(crate::radio::RadioError::NotFound(id.into()))
    }
    fn start(&self, id: &str) -> Result<Value, crate::radio::RadioError> {
        self.status(id)
    }
    fn stop(&self, id: &str) -> Result<Value, crate::radio::RadioError> {
        self.status(id)
    }
    fn push_metadata(&self, id: &str, _: &str) -> Result<Value, crate::radio::RadioError> {
        self.status(id)
    }
    fn listeners(&self, id: &str) -> Result<Value, crate::radio::RadioError> {
        self.status(id)
    }
    fn dj_track(&self, line: Option<&str>) {
        self.0.lock().unwrap().push(line.map(str::to_string));
    }
}

#[tokio::test]
async fn radios_hear_each_new_track_once_as_artist_hyphen_title() {
    let r = rig("radio", "DJ set", on(30));
    let radios = Arc::new(Tracks::default());
    r.api.set_radio(radios.clone());
    r.api.dj_update(
        Some(np(1, 10, "Drum Machine Ballet", "Señora Bassline")),
        true,
    );
    // The same track again (once a second, as the listener does): nothing new.
    r.api.dj_update(
        Some(np(1, 10, "Drum Machine Ballet", "Señora Bassline")),
        true,
    );
    let mut unknown = np(2, 20, "x", "y");
    unknown.title = None;
    r.api.dj_update(Some(unknown), true);
    r.api.dj_update(None, false);
    assert_eq!(
        *radios.0.lock().unwrap(),
        [
            Some("Señora Bassline - Drum Machine Ballet".to_string()),
            None,
            None
        ]
    );
}

/// A radio that follows the CDJs (or not), switched on and off by the test (#857). Its
/// `watch` callback is kept so the test can say "my status changed", as the engine's does.
#[derive(Default)]
struct CdjRadio {
    running: std::sync::atomic::AtomicBool,
    tracks: Mutex<Vec<Option<String>>>,
    notify: Mutex<Option<crate::radio::Notify>>,
}

impl CdjRadio {
    fn set(&self, on: bool) {
        self.running.store(on, std::sync::atomic::Ordering::SeqCst);
        if let Some(n) = self.notify.lock().unwrap().as_ref() {
            n(json!({"id": "night", "state": if on { "live" } else { "disconnected" }}));
        }
    }
}

impl crate::radio::Radio for CdjRadio {
    fn list(&self) -> Vec<Value> {
        vec![]
    }
    fn status(&self, id: &str) -> Result<Value, crate::radio::RadioError> {
        Err(crate::radio::RadioError::NotFound(id.into()))
    }
    fn start(&self, id: &str) -> Result<Value, crate::radio::RadioError> {
        self.status(id)
    }
    fn stop(&self, id: &str) -> Result<Value, crate::radio::RadioError> {
        self.status(id)
    }
    fn push_metadata(&self, id: &str, _: &str) -> Result<Value, crate::radio::RadioError> {
        self.status(id)
    }
    fn listeners(&self, id: &str) -> Result<Value, crate::radio::RadioError> {
        self.status(id)
    }
    fn watch(&self, notify: crate::radio::Notify) {
        *self.notify.lock().unwrap() = Some(notify);
    }
    fn dj_track(&self, line: Option<&str>) {
        self.tracks.lock().unwrap().push(line.map(str::to_string));
    }
    fn follows_cdj(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn with_radio(r: &Rig) -> Arc<CdjRadio> {
    let radio = Arc::new(CdjRadio::default());
    r.api.set_radio(radio.clone());
    radio
}

#[tokio::test]
async fn a_cdj_radio_runs_the_listener_with_no_stream() {
    let r = rig("radio-only", "", on(0));
    let radio = with_radio(&r);
    assert!(!r.api.dj_should_run().await, "nothing needs it yet");

    radio.set(true);
    assert!(r.api.dj_should_run().await, "a radio-only show runs it");
    r.api.dj_update(
        Some(np(1, 10, "Drum Machine Ballet", "Señora Bassline")),
        true,
    );
    assert_eq!(
        *radio.tracks.lock().unwrap(),
        [Some("Señora Bassline - Drum Machine Ballet".to_string())],
        "the track reaches the radio"
    );
    assert_eq!(r.data.on_air("dj.playing"), Some(json!(true)));

    radio.set(false);
    assert!(
        !r.api.dj_should_run().await,
        "the radio stopped: so does the listener"
    );
}

#[tokio::test]
async fn a_radio_change_wakes_the_listener() {
    let r = rig("radio-wake", "", on(0));
    let radio = with_radio(&r);
    let waiting = tokio::time::timeout(std::time::Duration::from_millis(100), r.api.dj_wake());
    assert!(waiting.await.is_err(), "nothing changed yet");
    radio.set(true);
    tokio::time::timeout(std::time::Duration::from_secs(1), r.api.dj_wake())
        .await
        .expect("the radio's start wakes it");
}

#[tokio::test]
async fn a_dj_stream_and_a_cdj_radio_share_one_listener() {
    let r = rig("radio-and-stream", "DJ set: garage", on(0));
    let radio = with_radio(&r);
    let session = r.events.lock().unwrap().open_session(now_ms()).unwrap().id;
    radio.set(true);
    assert!(r.api.dj_should_run().await);

    // Both need it; the stream still keeps its tracklist.
    r.api.dj_update(Some(np(1, 10, "A", "X")), true);
    assert_eq!(r.store.list(session).unwrap().len(), 1);

    // The radio stops: the stream still needs it.
    radio.set(false);
    assert!(r.api.dj_should_run().await, "kept for the stream");

    // The radio again, and the stream ends: kept for the radio, and no tracklist now.
    radio.set(true);
    r.events.lock().unwrap().close_session(now_ms()).unwrap();
    assert!(r.api.dj_should_run().await, "kept for the radio");
    r.api.dj_update(Some(np(2, 20, "B", "Y")), true);
    assert_eq!(
        r.store.list(session).unwrap().len(),
        1,
        "no stream, no tracklist"
    );
    assert_eq!(
        radio
            .tracks
            .lock()
            .unwrap()
            .last()
            .cloned()
            .flatten()
            .as_deref(),
        Some("Y - B")
    );

    radio.set(false);
    assert!(!r.api.dj_should_run().await, "neither needs it");
}

#[tokio::test]
async fn a_cdj_radio_beside_a_non_dj_stream_keeps_no_tracklist() {
    let r = rig("radio-not-dj", "Friday repair night", on(0));
    let radio = with_radio(&r);
    let session = r.events.lock().unwrap().open_session(now_ms()).unwrap().id;
    assert!(
        !r.api.dj_should_run().await,
        "not a DJ stream, no CDJ radio: unchanged"
    );

    radio.set(true);
    assert!(r.api.dj_should_run().await, "the radio runs it");
    r.api.dj_update(Some(np(1, 10, "A", "X")), true);
    r.api.dj_update(Some(np(1, 10, "A", "X")), true);
    assert!(
        r.store.list(session).unwrap().is_empty(),
        "a repair stream's recap gets no DJ chapters"
    );
    assert_eq!(radio.tracks.lock().unwrap().len(), 1);
    // `!id` still follows the stream's title, not the radio.
    assert_eq!(
        r.api.state.dj_command(&message("twitch", "!id")).await,
        Err(castwright_core::dj::Quiet::NotADjStream)
    );
}

#[tokio::test]
async fn a_cdj_radio_needs_dj_enabled() {
    let r = rig("radio-dj-off", "", DjConfig::default());
    let radio = with_radio(&r);
    radio.set(true);
    assert!(
        !r.api.dj_should_run().await,
        "[dj] off: never touches the network"
    );
}
