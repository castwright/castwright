// SPDX-License-Identifier: AGPL-3.0-or-later
//! Viewer points through the API (#684): chat and stream events in, replies out, the calls and
//! their scopes. Local fakes only: nothing here reaches a platform.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use castwright_core::goals::Rates;
use castwright_core::plugins::{Providers, Registry};
use castwright_core::points::{Points, PointsConfig, Wallet};
use castwright_core::stream_events::{self as ev, StreamEvent};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::auth::Role;
use crate::scopes::Scopes;
use crate::{Api, Controls, Live};

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "cw-api-points-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        Self(d)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Always on air.
struct OnAir;

impl Live for OnAir {
    fn live_since(&self) -> Option<SystemTime> {
        Some(SystemTime::UNIX_EPOCH)
    }
    fn set_live(&self, _: bool, _: bool) -> Result<(), String> {
        Ok(())
    }
}

struct Rig {
    api: Api,
    _dir: TempDir,
}

fn rig(config: PointsConfig) -> Rig {
    rig_in(TempDir::new(), config)
}

/// The engine over `dir`: what an engine start finds there (a restart, when it's been used).
fn rig_in(dir: TempDir, config: PointsConfig) -> Rig {
    rig_with(dir, config, None)
}

/// A config file whose text a test may change while the engine runs.
struct FakeEditor(Mutex<String>);

impl crate::Editor for FakeEditor {
    fn state(&self) -> crate::EditState {
        crate::EditState {
            seq: 0,
            can_undo: false,
            can_redo: false,
        }
    }
    fn config(&self) -> castwright_core::Config {
        let recap = self.0.lock().unwrap();
        castwright_core::Config::from_toml(&format!("schema_version = 1\n[recap]\n{recap}\n"))
            .unwrap()
    }
    fn apply(&self, _: castwright_core::edit::Op) -> Result<castwright_core::edit::Change, String> {
        Err("read-only".into())
    }
    fn undo(&self) -> Result<castwright_core::edit::Change, String> {
        Err("read-only".into())
    }
    fn redo(&self) -> Result<castwright_core::edit::Change, String> {
        Err("read-only".into())
    }
}

fn recap_settings(s: &str) -> Arc<FakeEditor> {
    Arc::new(FakeEditor(Mutex::new(s.into())))
}

fn rig_with(dir: TempDir, config: PointsConfig, editor: Option<Arc<FakeEditor>>) -> Rig {
    let points = Points::open(
        castwright_core::points::ledger_path(&dir.0),
        config,
        Rates::default(),
    )
    .unwrap();
    let mut store = ev::Store::open(dir.0.join("events")).unwrap();
    // A restart finds the session still open and carries on with it.
    store.open_session(1_000).unwrap();
    let api = Api::new(
        Arc::new(|| json!({})),
        Controls {
            plugins: Some(Arc::new(Mutex::new(Registry::new(
                None,
                Default::default(),
                Providers::default(),
            )))),
            live: Some(Arc::new(OnAir)),
            stream_events: Some(Arc::new(Mutex::new(store))),
            points: Some(Arc::new(Mutex::new(points))),
            editor: editor.map(|e| e as Arc<dyn crate::Editor>),
            ..Default::default()
        },
    );
    Rig { api, _dir: dir }
}

fn on() -> PointsConfig {
    PointsConfig {
        enabled: true,
        ..PointsConfig::default()
    }
}

fn role(id: &str, scopes: &[&str]) -> Role {
    Role::token(
        crate::tokens::Found {
            id: id.into(),
            hash: "h".into(),
            scopes: Scopes::of(scopes.iter().copied()),
        },
        false,
    )
}

async fn rpc(api: &Api, role: &Role, method: &str, params: Value) -> Value {
    api.state
        .handle(
            &json!({"id": 1, "method": method, "params": params}).to_string(),
            true,
            role,
        )
        .await
}

async fn say(api: &Api, platform: &str, user: &str, text: &str, roles: &[&str]) {
    static N: AtomicU32 = AtomicU32::new(0);
    let line = json!({
        "id": format!("m{}", N.fetch_add(1, Ordering::Relaxed)), "at": "2026-12-20T20:00:00Z",
        "platform": platform, "channel": "c",
        "user": {"id": format!("id-{user}"), "display": user, "login": user.to_lowercase(),
                 "roles": roles},
        "parts": [{"type": "text", "text": text}], "kind": "chat"
    });
    let dx = role("duplexchat", &["chat:publish"]);
    let r = rpc(
        api,
        &dx,
        "chat.publish",
        json!({"event": "chat.message", "data": line}),
    )
    .await;
    assert_eq!(r["result"]["accepted"], true, "{r}");
}

fn said(api: &Api) -> Vec<(String, String)> {
    api.state
        .points_said
        .lock()
        .unwrap()
        .iter()
        .map(|r| (r.platform.as_str().to_owned(), r.text.clone()))
        .collect()
}

fn seed(api: &Api, platform: &str, user: &str, n: u64) {
    let x = serde_json::from_value(json!({"balances": [
        {"platform": platform, "user_id": format!("id-{user}"), "name": user,
         "login": user.to_lowercase(), "balance": n}
    ]}))
    .unwrap();
    api.state
        .points
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .import(x, "test", 0)
        .unwrap();
}

fn follow(pid: &str, user: &str) -> StreamEvent {
    StreamEvent {
        id: 0,
        platform_id: Some(pid.into()),
        at: "2026-12-20T20:00:00Z".into(),
        platform: ev::Platform::Twitch,
        kind: ev::Kind::Follow,
        user: ev::User {
            id: Some(format!("id-{user}")),
            login: Some(user.to_lowercase()),
            display: user.into(),
            anonymous: false,
        },
        amount: None,
        usd_cents: None,
        message: None,
        gifter_total: None,
        gifted: false,
        gift_platform_id: None,
        gift_of: None,
        reward: None,
        test: false,
        ack: false,
        hidden: false,
        message_removed: false,
        refund: false,
    }
}

#[tokio::test]
async fn chat_commands_answer_on_the_platform_they_came_from() {
    let r = rig(on());
    seed(&r.api, "twitch", "Alice", 1500);
    say(&r.api, "twitch", "Alice", "!points", &[]).await;
    say(&r.api, "youtube", "Yuki", "!points", &[]).await;
    say(&r.api, "twitch", "Bob", "just chatting", &[]).await;
    assert_eq!(
        said(&r.api),
        [
            ("twitch".into(), "@Alice has 1,500 points.".into()),
            ("youtube".into(), "@Yuki has 0 points.".into()),
        ]
    );
    // Alice is on her cooldown now; Carol isn't.
    seed(&r.api, "twitch", "Carol", 800);
    say(&r.api, "twitch", "Alice", "!give bob 500", &[]).await;
    say(&r.api, "twitch", "Carol", "!give bob 500", &[]).await;
    assert_eq!(said(&r.api)[2].1, "@Carol gave 500 points to @Bob.");
    assert_eq!(said(&r.api).len(), 3);
    let bob = rpc(
        &r.api,
        &Role::admin(),
        "points.get",
        json!({"platform": "twitch", "user_id": "id-Bob"}),
    )
    .await;
    assert_eq!(bob["result"]["balance"], 500, "{bob}");
    assert_eq!(bob["result"]["name"], "Bob");
}

#[tokio::test]
async fn off_means_chat_goes_by_untouched() {
    let r = rig(PointsConfig::default());
    say(&r.api, "twitch", "Alice", "!points", &[]).await;
    assert!(said(&r.api).is_empty());
}

#[tokio::test]
async fn stream_events_pay_their_bonus_once() {
    let r = rig(on());
    let got = r.api.record_stream_event(follow("f-1", "Fen")).unwrap();
    assert!(got.get("event").is_some(), "{got}");
    // EventSub redelivers it: the store says duplicate, and nothing more is paid.
    let again = r.api.record_stream_event(follow("f-1", "Fen")).unwrap();
    assert_eq!(again["duplicate"], true);
    // The store forgot it (a new session), but the ledger didn't.
    {
        let mut store = r.api.state.stream_events.as_ref().unwrap().lock().unwrap();
        store.close_session(2_000).unwrap();
        store.open_session(3_000).unwrap();
    }
    r.api.record_stream_event(follow("f-1", "Fen")).unwrap();
    let fen = rpc(
        &r.api,
        &Role::admin(),
        "points.get",
        json!({"platform": "twitch", "user_id": "id-Fen"}),
    )
    .await;
    assert_eq!(fen["result"]["balance"], 50, "{fen}");
    // A test event never pays.
    let t = rpc(
        &r.api,
        &Role::admin(),
        "stream-events.test",
        json!({"kind": "raid", "platform": "twitch"}),
    )
    .await;
    assert!(t["result"].is_object(), "{t}");
    let ledger = rpc(&r.api, &Role::admin(), "points.ledger", json!({})).await;
    assert_eq!(ledger["result"]["entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn the_tick_pays_chatters_while_live() {
    let r = rig(on());
    say(&r.api, "twitch", "Alice", "hello", &[]).await;
    let points = r.api.state.points.as_ref().unwrap().clone();
    // The API's tick uses the clock; drive the store's own minute by hand.
    let now = super::now_ms();
    points.lock().unwrap().tick(now, true).unwrap();
    assert_eq!(points.lock().unwrap().tick(now + 60_000, true).unwrap(), 1);
    r.api.points_tick();
    assert_eq!(
        points.lock().unwrap().balance(&Wallet::new(
            castwright_core::chat::Platform::Twitch,
            "id-Alice"
        )),
        10
    );
}

#[tokio::test]
async fn who_chatted_is_saved_without_text_and_points_pick_it_up_after_a_restart() {
    let r = rig(on());
    say(&r.api, "twitch", "Alice", "the secret word is xyzzy", &[]).await;
    say(&r.api, "twitch", "Alice", "plugh", &[]).await;
    say(&r.api, "youtube", "Yuki", "hello from YouTube", &[]).await;
    say(
        &r.api,
        "twitch",
        "Nightbot",
        "join the discord",
        &["moderator"],
    )
    .await;
    // Nothing's on disk until the timer runs: no write per message.
    let file = r._dir.0.join("events/recaps/1000.chatters.json");
    assert!(!file.exists());
    r.api.chatters_tick();
    let on_disk = std::fs::read_to_string(&file).unwrap();
    for never in ["xyzzy", "plugh", "hello from", "discord"] {
        assert!(!on_disk.contains(never), "{never}: {on_disk}");
    }
    // The live recap names them, the bot left out.
    let got = rpc(
        &r.api,
        &Role::admin(),
        "recaps.get",
        json!({"session": 1000}),
    )
    .await;
    assert_eq!(
        got["result"]["recap"]["summary"]["top_chatters"],
        json!([
            {"platform": "twitch", "display": "Alice", "messages": 2},
            {"platform": "youtube", "display": "Yuki", "messages": 1},
        ]),
        "{got}"
    );
    assert_eq!(got["result"]["recap"]["not_recorded"], json!([]));

    // The engine restarts mid-stream.
    let Rig { api, _dir: dir } = r;
    drop(api);
    let r = rig_in(dir, on());
    let points = r.api.state.points.as_ref().unwrap().clone();
    // The engine's first tick: who chatted comes back, and the minute starts now.
    r.api.points_tick();
    let now = super::now_ms();
    assert_eq!(
        points.lock().unwrap().tick(now + 60_000, true).unwrap(),
        3,
        "Alice, Yuki and the bot (points pay bots as before)"
    );
    // New messages add to the saved counts.
    say(&r.api, "twitch", "Alice", "back again", &[]).await;
    r.api.chatters_tick();
    let got = rpc(
        &r.api,
        &Role::admin(),
        "recaps.get",
        json!({"session": 1000}),
    )
    .await;
    assert_eq!(
        got["result"]["recap"]["summary"]["top_chatters"][0]["messages"],
        3
    );
}

async fn top_chatters(api: &Api) -> Value {
    let got = rpc(api, &Role::admin(), "recaps.get", json!({"session": 1000})).await;
    got["result"]["recap"]["summary"]["top_chatters"].clone()
}

#[tokio::test]
async fn with_counting_off_nobody_is_written_down_and_points_still_pay() {
    let r = rig_with(
        TempDir::new(),
        on(),
        Some(recap_settings("count_chatters = false")),
    );
    say(&r.api, "twitch", "Alice", "hello", &[]).await;
    r.api.chatters_tick();
    let file = r._dir.0.join("events/recaps/1000.chatters.json");
    assert!(!file.exists());
    assert_eq!(top_chatters(&r.api).await, json!([]));
    // Points follow chat themselves; only a restart needs the counts.
    let points = r.api.state.points.as_ref().unwrap().clone();
    let now = super::now_ms();
    points.lock().unwrap().tick(now, true).unwrap();
    assert_eq!(points.lock().unwrap().tick(now + 60_000, true).unwrap(), 1);

    let Rig { api, _dir: dir } = r;
    drop(api);
    let r = rig_with(dir, on(), Some(recap_settings("count_chatters = false")));
    let points = r.api.state.points.as_ref().unwrap().clone();
    r.api.points_tick();
    assert_eq!(
        points.lock().unwrap().tick(now + 60_000, true).unwrap(),
        0,
        "nothing says who chatted before the restart"
    );
}

#[tokio::test]
async fn turning_counting_off_mid_stream_writes_nothing_more() {
    let settings = recap_settings("");
    let r = rig_with(TempDir::new(), on(), Some(settings.clone()));
    let file = r._dir.0.join("events/recaps/1000.chatters.json");
    say(&r.api, "twitch", "Alice", "hello", &[]).await;
    r.api.chatters_tick();
    let before = std::fs::read_to_string(&file).unwrap();
    say(&r.api, "twitch", "Bob", "hi", &[]).await;
    *settings.0.lock().unwrap() = "count_chatters = false".into();
    // The end of the stream saves without a sync first: Bob isn't written there either.
    r.api.state.chatters_save(Some(1000));
    say(&r.api, "twitch", "Carol", "hey", &[]).await;
    r.api.chatters_tick();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    assert_eq!(top_chatters(&r.api).await, json!([]));
}

#[tokio::test]
async fn old_streams_counts_go_after_the_days_you_set() {
    const DAY: u64 = 24 * 60 * 60 * 1000;
    let settings = recap_settings("");
    let r = rig_with(TempDir::new(), on(), Some(settings.clone()));
    let recaps = r._dir.0.join("events/recaps");
    let now = super::now_ms();
    let file = |age: u64| recaps.join(format!("{}.chatters.json", now - age));
    let (old, recent) = (file(31 * DAY), file(29 * DAY));
    let open = recaps.join("1000.chatters.json");
    for f in [&old, &recent, &open] {
        std::fs::write(f, "{}").unwrap();
    }
    r.api.state.chatters_prune(now);
    assert!(old.exists(), "kept for good unless you say otherwise");
    *settings.0.lock().unwrap() = "keep_chatters_days = 30".into();
    r.api.chatters_tick();
    assert!(!old.exists());
    assert!(recent.exists());
    assert!(open.exists(), "never the open stream's");
    // Looked for once an hour, not on every tick.
    std::fs::write(&old, "{}").unwrap();
    r.api.state.chatters_prune(now + 60_000);
    assert!(old.exists());
    r.api.state.chatters_prune(now + 2 * 60 * 60 * 1000);
    assert!(!old.exists());
}

#[tokio::test]
async fn plugins_spend_with_their_scope_and_never_overdraw() {
    let r = rig(on());
    seed(&r.api, "youtube", "Yuki", 100);
    let shop = role("spritewright", &["points:read", "points:spend"]);
    let reader = role("viewer-panel", &["points:read"]);
    let spend = |amount: u64, r#ref: &str| {
        json!({"platform": "youtube", "user_id": "id-Yuki", "amount": amount,
               "note": "party hat", "ref": r#ref})
    };
    let got = rpc(&r.api, &shop, "points.spend", spend(60, "o-1")).await;
    assert_eq!(got["result"]["balance"], 40, "{got}");
    assert_eq!(got["result"]["entry"]["by"], "token:spritewright");
    assert_eq!(got["result"]["entry"]["reason"], "spend");
    // A retry after a timeout: the same ref, charged once.
    let again = rpc(&r.api, &shop, "points.spend", spend(60, "o-1")).await;
    assert_eq!(again["result"]["duplicate"], true, "{again}");
    assert_eq!(again["result"]["balance"], 40);
    let short = rpc(&r.api, &shop, "points.spend", spend(60, "o-2")).await;
    assert_eq!(short["error"]["code"], 409, "{short}");
    assert_eq!(short["error"]["data"]["balance"], 40);
    let bad = rpc(&r.api, &shop, "points.spend", spend(0, "o-3")).await;
    assert_eq!(bad["error"]["code"], 400, "{bad}");

    let no = rpc(&r.api, &reader, "points.spend", spend(1, "o-4")).await;
    assert_eq!(no["error"]["code"], 403, "{no}");
    let yes = rpc(
        &r.api,
        &reader,
        "points.get",
        json!({"platform": "youtube", "user_id": "id-Yuki"}),
    )
    .await;
    assert_eq!(yes["result"]["balance"], 40, "{yes}");
    for m in [
        "points.ledger",
        "points.rollback",
        "points.export",
        "points.import",
    ] {
        let r = rpc(&r.api, &shop, m, json!({})).await;
        assert_eq!(r["error"]["code"], 403, "{m}: {r}");
    }
}

#[tokio::test]
async fn the_overlay_token_reads_the_leaderboard_and_nothing_else() {
    let r = rig(on());
    seed(&r.api, "twitch", "Alice", 30);
    seed(&r.api, "youtube", "Yuki", 50);
    let overlay = Role::overlay(false);
    let board = rpc(&r.api, &overlay, "points.leaderboard", json!({"limit": 1})).await;
    assert_eq!(board["result"]["leaderboard"][0]["name"], "Yuki", "{board}");
    assert_eq!(board["result"]["leaderboard"].as_array().unwrap().len(), 1);
    let tw = rpc(
        &r.api,
        &overlay,
        "points.leaderboard",
        json!({"platform": "twitch"}),
    )
    .await;
    assert_eq!(tw["result"]["leaderboard"][0]["name"], "Alice", "{tw}");
    for m in ["points.get", "points.balances", "points.spend"] {
        let got = rpc(&r.api, &overlay, m, json!({})).await;
        assert_eq!(got["error"]["code"], 403, "{m}: {got}");
    }
}

#[tokio::test]
async fn rollback_ledger_and_export_import_over_http() {
    let r = rig(on());
    seed(&r.api, "twitch", "Alice", 100);
    say(
        &r.api,
        "twitch",
        "Mod",
        "!addpoints alice 25",
        &["moderator"],
    )
    .await;
    let app = r.api.router();
    let get = |uri: &str| Request::get(uri).body(Body::empty()).unwrap();
    let post = |uri: &str, body: Value| {
        Request::post(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let json_of = |res: axum::response::Response| async move {
        let status = res.status();
        let bytes = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };

    let (status, ledger) = json_of(
        app.clone()
            .oneshot(get("/points/ledger?platform=twitch&user_id=id-Alice"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ledger}");
    let entries = ledger["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1]["reason"], "add");
    assert_eq!(entries[1]["by"], "chat:twitch:id-Mod");
    let add = entries[1]["id"].as_u64().unwrap();

    let (status, back) = json_of(
        app.clone()
            .oneshot(post("/points/rollback", json!({"id": add})))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{back}");
    assert_eq!(back["entries"][0]["delta"], -25);
    assert_eq!(back["entries"][0]["by"], "api");
    let (status, _) = json_of(
        app.clone()
            .oneshot(post("/points/rollback", json!({"id": add})))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, alice) = json_of(
        app.clone()
            .oneshot(get("/points/balances/twitch/id-Alice"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!((status, &alice["balance"]), (StatusCode::OK, &json!(100)));

    let (_, export) = json_of(app.clone().oneshot(get("/points/export")).await.unwrap()).await;
    assert_eq!(export["version"], 1);
    assert_eq!(export["ledger"].as_array().unwrap().len(), 3);

    let other = rig(on());
    let app2 = other.api.router();
    let (status, imported) = json_of(
        app2.clone()
            .oneshot(post("/points/import", export.clone()))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!(imported["mode"], "replace");
    let (_, export2) = json_of(app2.clone().oneshot(get("/points/export")).await.unwrap()).await;
    assert_eq!(export2, export);
    let (_, board) = json_of(
        app2.clone()
            .oneshot(get("/points/leaderboard?limit=5"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(board["leaderboard"][0]["balance"], 100, "{board}");
}

#[tokio::test]
async fn an_engine_without_points_says_so() {
    let api = Api::new(Arc::new(|| json!({})), Controls::default());
    let r = rpc(
        &api,
        &Role::admin(),
        "points.get",
        json!({"platform": "twitch", "user_id": "x"}),
    )
    .await;
    assert_eq!(r["error"]["code"], 404, "{r}");
    api.points_tick();
}

/// The code in the last `!link` reply.
fn last_code(api: &Api) -> String {
    let (_, text) = said(api)
        .into_iter()
        .rev()
        .find(|(_, t)| t.contains("type !link ") && !t.contains("confirm"))
        .expect("a code reply");
    text.split("!link ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_chat_link_answers_on_both_platforms_and_plugins_see_one_wallet() {
    let r = rig(on());
    seed(&r.api, "twitch", "Alice", 100);
    seed(&r.api, "youtube", "AliceYT", 40);
    say(&r.api, "twitch", "Alice", "!link", &[]).await;
    let code = last_code(&r.api);
    say(&r.api, "youtube", "AliceYT", &format!("!link {code}"), &[]).await;
    say(&r.api, "twitch", "Alice", "!link confirm", &[]).await;
    let out = said(&r.api);
    let platforms: Vec<&str> = out.iter().map(|(p, _)| p.as_str()).collect();
    // The code; the claim's answer and Twitch's prompt; the confirm on both sides.
    assert_eq!(
        platforms,
        ["twitch", "youtube", "twitch", "twitch", "youtube"],
        "{out:?}"
    );
    assert!(out[3].1.contains("One wallet, 140 points."), "{out:?}");

    // A plugin reading or spending with the YouTube id gets the shared wallet.
    let plugin = role("spritewright", &["points:read", "points:spend"]);
    let got = rpc(
        &r.api,
        &plugin,
        "points.get",
        json!({"platform": "youtube", "user_id": "id-AliceYT"}),
    )
    .await;
    assert_eq!(got["result"]["balance"], 140, "{got}");
    assert_eq!(got["result"]["linked"]["user_id"], "id-Alice", "{got}");
    let spent = rpc(
        &r.api,
        &plugin,
        "points.spend",
        json!({"platform": "youtube", "user_id": "id-AliceYT", "amount": 40}),
    )
    .await;
    assert_eq!(spent["result"]["balance"], 100, "{spent}");
    assert_eq!(spent["result"]["entry"]["wallet"]["platform"], "twitch");

    // The overlay's board: one row, with the unit's name.
    let board = rpc(
        &r.api,
        &Role::overlay(false),
        "points.leaderboard",
        json!({"platform": "youtube"}),
    )
    .await;
    assert_eq!(board["result"]["name"], "points");
    let rows = board["result"]["leaderboard"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{board}");
    assert_eq!(rows[0]["user_id"], "id-Alice");
    assert_eq!(rows[0]["linked"]["platform"], "youtube");
}

#[tokio::test]
async fn linking_by_hand_is_admin_and_says_why_it_cant() {
    let r = rig(on());
    seed(&r.api, "twitch", "Alice", 10);
    seed(&r.api, "youtube", "AliceYT", 5);
    let pair = json!({
        "a": {"platform": "youtube", "user_id": "id-AliceYT"},
        "b": {"platform": "twitch", "user_id": "id-Alice"}
    });
    for who in [
        role("spritewright", &["points:read", "points:spend"]),
        Role::overlay(false),
    ] {
        for (m, p) in [
            ("points.link", pair.clone()),
            ("points.links", json!({})),
            (
                "points.unlink",
                json!({"platform": "twitch", "user_id": "id-Alice"}),
            ),
        ] {
            let got = rpc(&r.api, &who, m, p).await;
            assert_eq!(got["error"]["code"], 403, "{m}: {got}");
        }
    }

    let admin = Role::admin();
    let linked = rpc(&r.api, &admin, "points.link", pair.clone()).await;
    assert_eq!(linked["result"]["entries"][1]["balance"], 15, "{linked}");
    assert_eq!(linked["result"]["entries"][0]["reason"], "link");
    let again = rpc(&r.api, &admin, "points.link", pair).await;
    assert_eq!(again["error"]["code"], 409, "{again}");

    let app = r.api.router();
    let res = app
        .clone()
        .oneshot(Request::get("/points/links").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = http_body_util::BodyExt::collect(res.into_body())
        .await
        .unwrap()
        .to_bytes();
    let links: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(links["links"][0]["home"]["user_id"], "id-Alice", "{links}");
    assert_eq!(links["links"][0]["other"]["user_id"], "id-AliceYT");

    let unlink = |body: Value| {
        Request::post("/points/unlink")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let res = app
        .clone()
        .oneshot(unlink(
            json!({"platform": "youtube", "user_id": "id-AliceYT"}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = app
        .clone()
        .oneshot(unlink(
            json!({"platform": "youtube", "user_id": "id-AliceYT"}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT, "not linked any more");
    let p = r.api.state.points.as_ref().unwrap().lock().unwrap();
    assert_eq!(
        p.balance(&Wallet::new(
            castwright_core::chat::Platform::Twitch,
            "id-Alice"
        )),
        15
    );
    assert_eq!(
        p.balance(&Wallet::new(
            castwright_core::chat::Platform::Youtube,
            "id-AliceYT"
        )),
        0
    );
}

fn award(user: &str, amount: u64, r#ref: Option<&str>) -> Value {
    let mut p = json!({"platform": "twitch", "user_id": format!("id-{user}"), "amount": amount,
                       "reason": "won the slime race"});
    if let Some(r) = r#ref {
        p["ref"] = json!(r);
    }
    p
}

#[tokio::test]
async fn plugins_award_with_their_own_scope_inside_the_caps() {
    let r = rig(PointsConfig {
        award_max: 100,
        award_per_hour: 250,
        ..on()
    });
    seed(&r.api, "twitch", "Alice", 10);
    let game = role("spritewright", &["points:read", "points:award"]);
    let got = rpc(
        &r.api,
        &game,
        "points.award",
        award("Alice", 100, Some("r1")),
    )
    .await;
    assert_eq!(got["result"]["balance"], 110, "{got}");
    assert_eq!(got["result"]["entry"]["reason"], "award");
    assert_eq!(got["result"]["entry"]["by"], "token:spritewright");
    assert_eq!(got["result"]["entry"]["note"], "won the slime race");
    let again = rpc(
        &r.api,
        &game,
        "points.award",
        award("Alice", 100, Some("r1")),
    )
    .await;
    assert_eq!(again["result"]["duplicate"], true, "{again}");

    // Someone new gets a wallet.
    let new = rpc(&r.api, &game, "points.award", award("Newbie", 100, None)).await;
    assert_eq!(new["result"]["balance"], 100, "{new}");

    // Per call, then the rolling hour.
    let big = rpc(&r.api, &game, "points.award", award("Alice", 101, None)).await;
    assert_eq!(big["error"]["code"], 400, "{big}");
    for zero in [json!(0), json!(-5)] {
        let mut p = award("Alice", 1, None);
        p["amount"] = zero;
        let bad = rpc(&r.api, &game, "points.award", p).await;
        assert_eq!(bad["error"]["code"], 400, "{bad}");
    }
    let mut no_reason = award("Alice", 1, None);
    no_reason.as_object_mut().unwrap().remove("reason");
    let bad = rpc(&r.api, &game, "points.award", no_reason).await;
    assert_eq!(bad["error"]["code"], 400, "{bad}");
    let over = rpc(&r.api, &game, "points.award", award("Alice", 100, None)).await;
    assert_eq!(over["error"]["code"], 429, "{over}");
    assert_eq!(over["error"]["data"]["left"], 50, "{over}");
    assert_eq!(over["error"]["data"]["cap"], 250);
    assert!(
        over["error"]["message"]
            .as_str()
            .unwrap()
            .contains("over the award cap"),
        "{over}"
    );

    // Spending and reading don't award; awarding doesn't spend.
    for who in [
        role("shop", &["points:read", "points:spend"]),
        Role::overlay(false),
    ] {
        let no = rpc(&r.api, &who, "points.award", award("Alice", 1, None)).await;
        assert_eq!(no["error"]["code"], 403, "{no}");
    }
    let no = rpc(
        &r.api,
        &game,
        "points.spend",
        json!({"platform": "twitch", "user_id": "id-Alice", "amount": 1}),
    )
    .await;
    assert_eq!(no["error"]["code"], 403, "{no}");
}

#[tokio::test]
async fn an_award_to_a_linked_account_lands_home_and_rolls_back_over_http() {
    let r = rig(on());
    seed(&r.api, "twitch", "Alice", 100);
    seed(&r.api, "youtube", "AliceYT", 40);
    let admin = Role::admin();
    let pair = json!({
        "a": {"platform": "youtube", "user_id": "id-AliceYT"},
        "b": {"platform": "twitch", "user_id": "id-Alice"}
    });
    rpc(&r.api, &admin, "points.link", pair).await;

    let app = r.api.router();
    let post = |uri: &str, body: Value| {
        Request::post(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let json_of = |res: axum::response::Response| async move {
        let status = res.status();
        let bytes = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    let (status, got) = json_of(
        app.clone()
            .oneshot(post(
                "/points/award",
                json!({"platform": "youtube", "user_id": "id-AliceYT", "amount": 60,
                       "reason": "quest: the lost capacitor"}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["result"], Value::Null, "HTTP answers the result itself");
    assert_eq!(got["balance"], 200, "{got}");
    assert_eq!(got["entry"]["wallet"]["platform"], "twitch");
    assert_eq!(got["entry"]["by"], "api");
    let id = got["entry"]["id"].as_u64().unwrap();

    let (status, back) = json_of(
        app.clone()
            .oneshot(post("/points/rollback", json!({"id": id})))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{back}");
    assert_eq!(back["entries"][0]["delta"], -60);
    assert_eq!(back["entries"][0]["undoes"], id);
    let p = r.api.state.points.as_ref().unwrap().lock().unwrap();
    assert_eq!(
        p.balance(&Wallet::new(
            castwright_core::chat::Platform::Youtube,
            "id-AliceYT"
        )),
        140
    );
}

#[tokio::test]
async fn awards_are_refused_while_points_are_off() {
    let r = rig(PointsConfig::default());
    let game = role("spritewright", &["points:award"]);
    let got = rpc(&r.api, &game, "points.award", award("Alice", 10, None)).await;
    assert_eq!(got["error"]["code"], 409, "{got}");
    assert!(
        got["error"]["message"]
            .as_str()
            .unwrap()
            .contains("points are off"),
        "{got}"
    );
}
