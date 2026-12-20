// SPDX-License-Identifier: AGPL-3.0-or-later
//! The Patreon roster reader (#689) against a fake Patreon API on loopback: a campaign, two
//! pages of members, a refused token that's refreshed, and one that can't be. Nothing here
//! talks to patreon.com: the reader only gets the fake's URL and made-up tokens.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::credits::Roster;
use castwright_engine::patreon::{Config, Credentials, PatreonRoster, fetch_roster};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct World {
    /// The access token the fake takes.
    good: String,
    /// The refresh token it swaps for `fresh`.
    refresh: Option<(String, String)>,
    /// Every request's method and target.
    seen: Vec<String>,
}

type Shared = Arc<Mutex<World>>;

fn page_one() -> Value {
    json!({
        "data": [
            {"type": "member", "id": "m1", "attributes": {"full_name": "Amy", "patron_status": "active_patron"},
             "relationships": {"currently_entitled_tiers": {"data": [{"type": "tier", "id": "t2"}]}}},
            {"type": "member", "id": "m2", "attributes": {"full_name": "Bo", "patron_status": "declined_patron"},
             "relationships": {"currently_entitled_tiers": {"data": [{"type": "tier", "id": "t1"}]}}},
            {"type": "member", "id": "m3", "attributes": {"full_name": "zed", "patron_status": "active_patron"},
             "relationships": {"currently_entitled_tiers": {"data": [{"type": "tier", "id": "t1"}]}}}
        ],
        "included": [
            {"type": "tier", "id": "t1", "attributes": {"title": "Bench Buddy", "amount_cents": 500}},
            {"type": "tier", "id": "t2", "attributes": {"title": "Solder Sponsor", "amount_cents": 2500}}
        ],
        "meta": {"pagination": {"cursors": {"next": "c/2+=="}, "total": 5}}
    })
}

fn page_two() -> Value {
    json!({
        "data": [
            {"type": "member", "id": "m4", "attributes": {"full_name": "Cal", "patron_status": "former_patron"}},
            {"type": "member", "id": "m5", "attributes": {"full_name": "Bea", "patron_status": "active_patron"},
             "relationships": {"currently_entitled_tiers": {"data": [{"type": "tier", "id": "t1"}]}}}
        ],
        "included": [
            {"type": "tier", "id": "t1", "attributes": {"title": "Bench Buddy", "amount_cents": 500}}
        ],
        "meta": {"pagination": {"cursors": {"next": null}, "total": 5}}
    })
}

/// A stand-in for Patreon's API v2.
fn fake(world: Shared) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let (head, body) = common::read_request(&mut c);
            let first = head.lines().next().unwrap_or_default().to_string();
            let mut parts = first.split(' ');
            let method = parts.next().unwrap_or_default().to_string();
            let target = parts.next().unwrap_or_default().to_string();
            let path = target.split('?').next().unwrap_or_default().to_string();
            let lower = head.to_lowercase();
            assert!(lower.contains("user-agent: castwright-engine/"), "{head}");
            let (status, out) = {
                let mut w = world.lock().unwrap();
                w.seen.push(format!("{method} {target}"));
                let authed = lower.contains(&format!("authorization: bearer {}", w.good));
                match (method.as_str(), path.as_str()) {
                    ("POST", "/api/oauth2/token") => match &w.refresh {
                        Some((rt, fresh))
                            if body.contains(&format!("refresh_token={rt}"))
                                && body.contains("grant_type=refresh_token")
                                && body.contains("client_id=cid")
                                && body.contains("client_secret=csecret") =>
                        {
                            let fresh = fresh.clone();
                            w.good = fresh.clone();
                            (
                                200,
                                json!({"access_token": fresh, "refresh_token": "rt-2",
                                       "expires_in": 2_678_400, "token_type": "Bearer"}),
                            )
                        }
                        _ => (400, json!({"error": "invalid_grant"})),
                    },
                    _ if !authed => (401, json!({"errors": [{"code": 1, "status": "401"}]})),
                    ("GET", "/api/oauth2/v2/campaigns") => {
                        (200, json!({"data": [{"type": "campaign", "id": "4242"}]}))
                    }
                    ("GET", "/api/oauth2/v2/campaigns/4242/members") => {
                        assert!(
                            target.contains("include=currently_entitled_tiers"),
                            "{target}"
                        );
                        assert!(target.contains("page%5Bcount%5D=1000"), "{target}");
                        if target.contains("page%5Bcursor%5D=c%2F2%2B%3D%3D") {
                            (200, page_two())
                        } else {
                            assert!(!target.contains("cursor"), "{target}");
                            (200, page_one())
                        }
                    }
                    _ => (404, json!({"errors": []})),
                }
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

fn tiers(r: &Roster) -> Vec<(Option<String>, Vec<String>)> {
    r.tiers
        .iter()
        .map(|t| (t.title.clone(), t.names.clone()))
        .collect()
}

fn expected() -> Vec<(Option<String>, Vec<String>)> {
    vec![
        (Some("Solder Sponsor".into()), vec!["Amy".into()]),
        (Some("Bench Buddy".into()), vec!["Bea".into(), "zed".into()]),
    ]
}

fn fast(base: &str) -> Config {
    Config {
        base_url: base.into(),
        every: Duration::from_secs(3600),
        retry: Duration::from_millis(50),
        recheck: Duration::from_millis(50),
    }
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn every_page_of_active_patrons_comes_back_by_tier() {
    let world: Shared = Arc::new(Mutex::new(World {
        good: "tok".into(),
        ..World::default()
    }));
    let base = fake(world.clone());
    let r = fetch_roster(&base, "tok").unwrap();
    assert_eq!(tiers(&r), expected());
    assert_eq!(
        world.lock().unwrap().seen.len(),
        3,
        "campaign and two pages"
    );
    assert_eq!(
        fetch_roster(&base, "nope"),
        Err(castwright_engine::patreon::FetchError::Refused)
    );
}

fn creds(access: &str, refreshable: bool) -> Credentials {
    if refreshable {
        Credentials::new(access, "rt-1", "cid", "csecret").unwrap()
    } else {
        Credentials::new(access, "", "", "").unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_token_is_refreshed_stored_and_read_with() {
    let world: Shared = Arc::new(Mutex::new(World {
        good: "never-this".into(),
        refresh: Some(("rt-1".into(), "fresh-tok".into())),
        ..World::default()
    }));
    let base = fake(world.clone());
    let kept: Arc<Mutex<Option<Credentials>>> = Arc::new(Mutex::new(Some(creds("old", true))));
    let rosters: Arc<Mutex<Vec<Roster>>> = Arc::default();
    let reader = PatreonRoster::new();
    let (k1, k2, got) = (kept.clone(), kept.clone(), rosters.clone());
    let task = reader.spawn(
        fast(&base),
        Arc::new(move || Ok(k1.lock().unwrap().clone())),
        Arc::new(move |c| {
            *k2.lock().unwrap() = Some(c.clone());
            Ok(())
        }),
        Arc::new(move |r| got.lock().unwrap().push(r)),
    );
    let r2 = rosters.clone();
    tokio::task::spawn_blocking(move || wait_for("a roster", || !r2.lock().unwrap().is_empty()))
        .await
        .unwrap();
    assert_eq!(tiers(&rosters.lock().unwrap()[0]), expected());
    let stored = kept.lock().unwrap().clone().unwrap();
    assert_eq!(stored.access_token, "fresh-tok");
    assert_eq!(stored.refresh_token.as_deref(), Some("rt-2"));
    assert_eq!(stored.client_id.as_deref(), Some("cid"));
    let s = reader.status();
    assert_eq!((s.state, s.patrons, s.tiers), ("ok", 3, 2));
    assert!(s.fetched_at_ms.is_some());
    let shown = reader.status_json().to_string();
    for secret in ["fresh-tok", "rt-", "csecret", "Amy"] {
        assert!(!shown.contains(secret), "{shown}");
    }
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_token_waits_for_a_new_one_and_none_waits_for_a_login() {
    let world: Shared = Arc::new(Mutex::new(World {
        good: "new-tok".into(),
        ..World::default()
    }));
    let base = fake(world.clone());
    let kept: Arc<Mutex<Option<Credentials>>> = Arc::default();
    let rosters: Arc<Mutex<Vec<Roster>>> = Arc::default();
    let reader = PatreonRoster::new();
    let (k1, got) = (kept.clone(), rosters.clone());
    let task = reader.spawn(
        fast(&base),
        Arc::new(move || Ok(k1.lock().unwrap().clone())),
        Arc::new(|_| panic!("nothing to refresh")),
        Arc::new(move |r| got.lock().unwrap().push(r)),
    );

    let r = reader.clone();
    tokio::task::spawn_blocking(move || wait_for("no-token", || r.status().state == "no-token"))
        .await
        .unwrap();
    assert!(world.lock().unwrap().seen.is_empty());

    *kept.lock().unwrap() = Some(creds("old-tok", false));
    let r = reader.clone();
    tokio::task::spawn_blocking(move || wait_for("refused", || r.status().state == "refused"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        world.lock().unwrap().seen.len(),
        1,
        "a refused token isn't tried again: {:?}",
        world.lock().unwrap().seen
    );
    assert!(rosters.lock().unwrap().is_empty());

    *kept.lock().unwrap() = Some(creds("new-tok", false));
    let r2 = rosters.clone();
    tokio::task::spawn_blocking(move || wait_for("a roster", || !r2.lock().unwrap().is_empty()))
        .await
        .unwrap();
    assert_eq!(reader.status().state, "ok");
    task.abort();
}
