// SPDX-License-Identifier: AGPL-3.0-or-later
//! "Will it live?" through the API (#686): admin calls, `!bet` from both platforms, the job
//! settling it, refunds, events and scopes. Local fakes only: nothing reaches a platform.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use castwright_core::data::{DataStore, Whitelist};
use castwright_core::goals::Rates;
use castwright_core::plugins::{Providers, Registry};
use castwright_core::points::{Points, PointsConfig, Reason, Wallet};
use castwright_core::predictions::{PredictionConfig, Predictions};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::auth::Role;
use crate::scopes::Scopes;
use crate::{Api, Controls};

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "cw-api-predictions-{}-{}",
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

struct Rig {
    api: Api,
    data: Arc<DataStore>,
    points: Arc<Mutex<Points>>,
    _dir: TempDir,
}

fn rig(enabled: bool) -> Rig {
    let dir = TempDir::new();
    let points = Points::open(
        castwright_core::points::ledger_path(&dir.0),
        PointsConfig {
            enabled,
            ..PointsConfig::default()
        },
        Rates::default(),
    )
    .unwrap();
    let (preds, _) = Predictions::load(
        Some(castwright_core::predictions::state_path(&dir.0)),
        PredictionConfig::default(),
        &points,
    );
    let points = Arc::new(Mutex::new(points));
    let data = Arc::new(DataStore::new(Whitelist::default()));
    let api = Api::new(
        Arc::new(|| json!({})),
        Controls {
            plugins: Some(Arc::new(Mutex::new(Registry::new(
                None,
                Default::default(),
                Providers::default(),
            )))),
            data: Some(data.clone()),
            points: Some(points.clone()),
            predictions: Some(Arc::new(Mutex::new(preds))),
            ..Default::default()
        },
    );
    Rig {
        api,
        data,
        points,
        _dir: dir,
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

async fn admin(api: &Api, method: &str, params: Value) -> Value {
    let r = rpc(api, &Role::admin(), method, params).await;
    assert!(r["error"].is_null(), "{method}: {r}");
    r["result"].clone()
}

async fn say(api: &Api, platform: &str, user: &str, text: &str) {
    static N: AtomicU32 = AtomicU32::new(0);
    let line = json!({
        "id": format!("m{}", N.fetch_add(1, Ordering::Relaxed)), "at": "2026-12-20T20:00:00Z",
        "platform": platform, "channel": "c",
        "user": {"id": format!("id-{user}"), "display": user},
        "parts": [{"type": "text", "text": text}], "kind": "chat"
    });
    let r = rpc(
        api,
        &role("duplexchat", &["chat:publish"]),
        "chat.publish",
        json!({"event": "chat.message", "data": line}),
    )
    .await;
    assert_eq!(r["result"]["accepted"], true, "{r}");
}

async fn seed(api: &Api, rows: &[(&str, &str, u64)]) {
    let balances: Vec<Value> = rows
        .iter()
        .map(|(platform, user, n)| {
            json!({"platform": platform, "user_id": format!("id-{user}"), "name": user,
                   "balance": n})
        })
        .collect();
    admin(api, "points.import", json!({"balances": balances})).await;
}

fn balance(r: &Rig, platform: castwright_core::chat::Platform, user: &str) -> u64 {
    r.points
        .lock()
        .unwrap()
        .balance(&Wallet::new(platform, format!("id-{user}")))
}

fn said(r: &Rig) -> Vec<(Option<String>, String)> {
    r.api
        .state
        .predictions_said
        .lock()
        .unwrap()
        .iter()
        .map(|s| (s.platform.map(|p| p.as_str().to_owned()), s.text.clone()))
        .collect()
}

fn bench_job(data: &DataStore, id: u64, status: &str) {
    data.set("job.id", json!(id), "benchhud").unwrap();
    data.set("job.device", json!("iPhone 12"), "benchhud")
        .unwrap();
    data.set("job.status", json!(status), "benchhud").unwrap();
}

use castwright_core::chat::Platform::{Twitch, Youtube};

#[tokio::test]
async fn a_whole_prediction_across_both_platforms() {
    let r = rig(true);
    seed(&r.api, &[("twitch", "a", 1000), ("youtube", "b", 1000)]).await;
    bench_job(&r.data, 42, "diagnosing");
    let mut events = r.api.state.events.subscribe();

    let got = admin(&r.api, "predictions.open", json!({})).await;
    let p = &got["prediction"];
    assert_eq!(p["question"], "Will it live?");
    assert_eq!(p["job_id"], "42");
    assert_eq!(p["device"], "iPhone 12");
    assert_eq!(p["state"], "open");

    say(&r.api, "twitch", "a", "!bet yes 300").await;
    say(&r.api, "youtube", "b", "!bet no 100").await;
    assert_eq!(
        (balance(&r, Twitch, "a"), balance(&r, Youtube, "b")),
        (700, 900)
    );

    let got = admin(&r.api, "predictions.get", json!({})).await;
    assert_eq!(got["prediction"]["totals"], json!({"yes": 300, "no": 100}));
    assert_eq!(got["prediction"]["bettors"], json!({"yes": 1, "no": 1}));
    assert_eq!(got["prediction"]["pot"], 400);
    assert_eq!(got["available"], true);
    assert_eq!(got["limits"]["min_bet"], 10);

    admin(&r.api, "predictions.close", json!({})).await;
    say(&r.api, "youtube", "b", "!bet no 100").await;
    let got = admin(&r.api, "predictions.resolve", json!({"outcome": "yes"})).await;
    assert_eq!(got["prediction"]["state"], "resolved");
    assert_eq!(got["prediction"]["outcome"], "yes");
    assert_eq!(got["prediction"]["settled_by"], "api");
    assert_eq!(got["prediction"]["paid"][0]["amount"], 400);
    assert_eq!(
        (balance(&r, Twitch, "a"), balance(&r, Youtube, "b")),
        (1100, 900)
    );

    // Every point moved is in the ledger.
    let ledger = admin(&r.api, "points.ledger", json!({})).await;
    let reasons: Vec<&str> = ledger["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["reason"].as_str())
        .filter(|r| ["bet", "payout", "refund"].contains(r))
        .collect();
    assert_eq!(reasons, ["bet", "bet", "payout"]);

    // Chat heard it on both platforms; replies went to the bettor's own.
    let said = said(&r);
    assert_eq!(
        said[0],
        (
            None,
            "Will it live? iPhone 12 — !bet yes <points> or !bet no <points>".into()
        )
    );
    assert!(said.contains(&(
        Some("twitch".into()),
        "@a 300 points on yes. Pot: 300.".into()
    )));
    assert!(said.contains(&(
        Some("youtube".into()),
        "@b 100 points on no. Pot: 400.".into()
    )));
    assert!(said.contains(&(Some("youtube".into()), "@b bets are closed.".into())));
    assert_eq!(
        said.last().unwrap(),
        &(None, "It lived! 1 viewer split 400 points.".into())
    );

    // A `prediction` event for each change: open, two bets, close, resolve.
    let n = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|e| e.event == "prediction")
        .count();
    assert_eq!(n, 5);

    let got = admin(&r.api, "predictions.get", json!({})).await;
    assert_eq!(got["prediction"], Value::Null);
    assert_eq!(got["recent"][0]["outcome"], "yes");
}

#[tokio::test]
async fn the_job_going_dead_settles_it_and_a_cancel_refunds() {
    let r = rig(true);
    seed(&r.api, &[("twitch", "a", 1000), ("youtube", "b", 1000)]).await;
    bench_job(&r.data, 7, "in_progress");
    admin(
        &r.api,
        "predictions.open",
        json!({"question": "Does it boot?"}),
    )
    .await;
    say(&r.api, "twitch", "a", "!bet yes 200").await;
    say(&r.api, "youtube", "b", "!bet no 50").await;
    // benchhud scraps it: "no" wins, by the job.
    r.data
        .set("job.status", json!("scrapped"), "benchhud")
        .unwrap();
    let mut settled = Value::Null;
    for _ in 0..200 {
        let got = admin(&r.api, "predictions.get", json!({})).await;
        if got["prediction"].is_null() {
            settled = got["recent"][0].clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(settled["outcome"], "no", "{settled}");
    assert_eq!(settled["settled_by"], "job");
    assert_eq!(
        (balance(&r, Twitch, "a"), balance(&r, Youtube, "b")),
        (800, 1200)
    );

    // Another one, cancelled: every stake back, as `refund` entries.
    admin(&r.api, "predictions.open", json!({})).await;
    say(&r.api, "twitch", "a", "!bet no 100").await;
    say(&r.api, "youtube", "b", "!bet yes 100").await;
    let res = r
        .api
        .router()
        .oneshot(
            Request::post("/predictions/cancel")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        (balance(&r, Twitch, "a"), balance(&r, Youtube, "b")),
        (800, 1200)
    );
    let refunds = r
        .points
        .lock()
        .unwrap()
        .ledger(None, None, 100)
        .into_iter()
        .filter(|e| e.reason == Reason::Refund)
        .count();
    assert_eq!(refunds, 2);
}

#[tokio::test]
async fn refusals_and_scopes() {
    let r = rig(false);
    // Points off: nothing to pay in.
    let got = rpc(&r.api, &Role::admin(), "predictions.open", json!({})).await;
    assert_eq!(got["error"]["code"], 409, "{got}");

    let r = rig(true);
    for (method, params) in [
        ("predictions.close", json!({})),
        ("predictions.resolve", json!({"outcome": "yes"})),
        ("predictions.cancel", json!({})),
    ] {
        let got = rpc(&r.api, &Role::admin(), method, params).await;
        assert_eq!(got["error"]["code"], 409, "{method}: {got}");
    }
    let got = rpc(
        &r.api,
        &Role::admin(),
        "predictions.resolve",
        json!({"outcome": "maybe"}),
    )
    .await;
    assert_eq!(got["error"]["code"], 400);
    admin(&r.api, "predictions.open", json!({})).await;
    let got = rpc(&r.api, &Role::admin(), "predictions.open", json!({})).await;
    assert_eq!(got["error"]["code"], 409, "one at a time");

    // The overlay reads it and hears it; `predictions:write` (or admin) runs it.
    let overlay = role("overlay", &["events:read", "data:read"]);
    let got = rpc(&r.api, &overlay, "predictions.get", json!({})).await;
    assert_eq!(got["result"]["prediction"]["state"], "open");
    for m in [
        "predictions.open",
        "predictions.close",
        "predictions.resolve",
        "predictions.cancel",
    ] {
        let got = rpc(&r.api, &overlay, m, json!({})).await;
        assert_eq!(got["error"]["code"], 403, "{m}");
    }
    // A deck token: `predictions:write` runs it, and nothing else.
    let deck = role("deck", &["predictions:write", "events:read"]);
    let got = rpc(&r.api, &deck, "predictions.close", json!({})).await;
    assert_eq!(got["result"]["prediction"]["state"], "closed", "{got}");
    let got = rpc(&r.api, &deck, "predictions.cancel", json!({})).await;
    assert_eq!(got["result"]["prediction"]["state"], "cancelled", "{got}");
    let got = rpc(&r.api, &deck, "predictions.open", json!({})).await;
    assert_eq!(got["result"]["prediction"]["state"], "open", "{got}");
    let got = rpc(
        &r.api,
        &deck,
        "predictions.resolve",
        json!({"outcome": "no"}),
    )
    .await;
    assert_eq!(got["result"]["prediction"]["state"], "resolved", "{got}");
    for m in ["points.import", "polls.start", "program.switch"] {
        let got = rpc(&r.api, &deck, m, json!({})).await;
        assert_eq!(got["error"]["code"], 403, "{m}: {got}");
    }
    let e = crate::Event {
        event: "prediction",
        data: json!({"prediction": null}),
    };
    assert!(crate::ws::for_role(&e, &overlay).is_some());
    assert!(crate::ws::for_role(&e, &role("x", &["state:read"])).is_none());
}

#[tokio::test]
async fn hello_carries_the_prediction_for_events_read() {
    let r = rig(true);
    admin(&r.api, "predictions.open", json!({})).await;
    let full = r.api.state.snapshot();
    assert_eq!(full["predictions"]["prediction"]["state"], "open", "{full}");
    let overlay = r
        .api
        .state
        .snapshot_for(&role("overlay", &["events:read", "data:read"]));
    assert_eq!(overlay["predictions"]["prediction"]["state"], "open");
    assert_eq!(overlay["predictions"]["available"], true);
    let state_only = r.api.state.snapshot_for(&role("x", &["state:read"]));
    assert!(state_only.get("predictions").is_none(), "{state_only}");

    // No predictions on this engine: there, and null.
    let api = Api::new(Arc::new(|| json!({})), Controls::default());
    let v = api.state.snapshot();
    assert!(v.get("predictions").is_some_and(Value::is_null), "{v}");
}
