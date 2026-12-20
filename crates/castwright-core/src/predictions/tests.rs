// SPDX-License-Identifier: AGPL-3.0-or-later
//! Fixtures and tests for "Will it live?" (#686): payout and refund math, bets, settling once,
//! auto-resolving from the job, and coming back after a restart.

use super::*;
use crate::chat::{Part, User};
use crate::goals::Rates;
use crate::points::{Export, PointsConfig, Row};
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "cw-predictions-{}-{}",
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

const T0: u64 = 1_800_000_000_000;

fn tw(id: &str) -> Wallet {
    Wallet::new(Platform::Twitch, format!("id-{id}"))
}

fn yt(id: &str) -> Wallet {
    Wallet::new(Platform::Youtube, format!("id-{id}"))
}

fn points(d: &TempDir, enabled: bool) -> Points {
    Points::open(
        points::ledger_path(&d.0),
        PointsConfig {
            enabled,
            ..PointsConfig::default()
        },
        Rates::default(),
    )
    .unwrap()
}

/// Gives each `(wallet, name, balance)` its balance.
fn seed(p: &mut Points, wallets: &[(&Wallet, &str, u64)]) {
    let balances = wallets
        .iter()
        .map(|(w, name, b)| Row {
            platform: w.platform,
            user_id: w.user_id.clone(),
            name: Some(name.to_string()),
            login: None,
            balance: *b,
            linked: None,
        })
        .collect();
    p.import(
        Export {
            version: 1,
            balances,
            ledger: Vec::new(),
        },
        "test",
        T0,
    )
    .unwrap();
}

fn predictions(d: &TempDir, points: &Points) -> Predictions {
    let (p, warning) =
        Predictions::load(Some(state_path(&d.0)), PredictionConfig::default(), points);
    assert_eq!(warning, None);
    p
}

fn job(id: &str, status: Option<JobStatus>) -> Job {
    Job {
        id: Some(id.into()),
        device: "iPhone 12".into(),
        board_id: None,
        fault: None,
        status,
        status_raw: None,
        status_label: None,
    }
}

fn chat(w: &Wallet, name: &str, text: &str, roles: &[&str]) -> ChatMessage {
    ChatMessage {
        id: format!("m-{name}-{text}"),
        at: "2026-12-20T20:00:00Z".into(),
        platform: w.platform,
        channel: "c".into(),
        user: User {
            id: w.user_id.clone(),
            display: name.into(),
            login: None,
            color: None,
            roles: roles.iter().map(|r| r.to_string()).collect(),
        },
        parts: vec![Part::Text { text: text.into() }],
        kind: Kind::Chat,
        provider: "dx".into(),
    }
}

/// `!bet …` from `name`; the reply's text.
fn bet(preds: &mut Predictions, pts: &mut Points, w: &Wallet, name: &str, text: &str) -> String {
    let (say, _) = preds
        .on_chat(pts, &chat(w, name, text, &[]), T0 + 1)
        .unwrap();
    say.map(|s| s.text).unwrap_or_default()
}

// ---- the math -----------------------------------------------------------------------------

#[test]
fn payouts_match_the_fixtures_and_always_add_up_to_the_pot() {
    let cases: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/payouts.json")).unwrap();
    for c in cases.as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let bets: Vec<Bet> = c["bets"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, b)| Bet {
                wallet: tw(b[0].as_str().unwrap()),
                side: Side::parse(b[1].as_str().unwrap()).unwrap(),
                amount: b[2].as_u64().unwrap(),
                name: None,
                first_ms: T0 + i as u64,
            })
            .collect();
        let outcome = Side::parse(c["outcome"].as_str().unwrap()).unwrap();
        let want: Vec<(Wallet, u64)> = c["paid"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (tw(p[0].as_str().unwrap()), p[1].as_u64().unwrap()))
            .collect();
        let got = payouts(&bets, outcome);
        assert_eq!(got, want, "{name}");
        let pot: u64 = bets.iter().map(|b| b.amount).sum();
        assert_eq!(got.iter().map(|(_, a)| a).sum::<u64>(), pot, "{name}");
        assert_eq!(
            refunds(&bets).iter().map(|(_, a)| a).sum::<u64>(),
            pot,
            "{name}"
        );
    }
}

#[test]
fn payouts_add_up_for_awkward_pots() {
    // Primes and lopsided stakes: the pot comes back exactly, and nobody gets less than
    // their own stake.
    let amounts = [1u64, 2, 3, 5, 7, 11, 13, 9973, 104_729, 1_299_709];
    for split in 1..amounts.len() {
        let bets: Vec<Bet> = amounts
            .iter()
            .enumerate()
            .map(|(i, a)| Bet {
                wallet: tw(&i.to_string()),
                side: if i < split { Side::Yes } else { Side::No },
                amount: *a,
                name: None,
                first_ms: T0,
            })
            .collect();
        for outcome in [Side::Yes, Side::No] {
            let got = payouts(&bets, outcome);
            assert_eq!(
                got.iter().map(|(_, a)| a).sum::<u64>(),
                amounts.iter().sum::<u64>()
            );
            for (w, a) in &got {
                let b = bets.iter().find(|b| &b.wallet == w).unwrap();
                assert!(*a >= b.amount);
            }
        }
    }
}

// ---- a whole prediction ------------------------------------------------------------------

#[test]
fn bets_go_through_the_ledger_and_winners_are_paid_once() {
    let d = TempDir::new();
    let mut pts = points(&d, true);
    let (a, b, c) = (tw("a"), yt("b"), tw("c"));
    seed(&mut pts, &[(&a, "A", 1000), (&b, "B", 1000), (&c, "C", 50)]);
    let mut preds = predictions(&d, &pts);
    let job = job("42", Some(JobStatus::Diagnosing));
    let opened = preds.open(&pts, None, Some(&job), T0).unwrap();
    assert_eq!(opened.prediction.question, "Will it live?");
    assert_eq!(opened.prediction.job_id.as_deref(), Some("42"));
    assert_eq!(
        opened.say[0].text,
        "Will it live? iPhone 12 — !bet yes <points> or !bet no <points>"
    );
    assert_eq!(opened.say[0].platform, None, "both platforms");

    assert_eq!(
        bet(&mut preds, &mut pts, &a, "A", "!bet yes 100"),
        "@A 100 points on yes. Pot: 100."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &a, "A", "!bet yes 50"),
        "@A 150 points on yes. Pot: 150."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &a, "A", "!bet no 50"),
        "@A you're on yes already: one side per viewer."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &b, "B", "!BET no 300"),
        "@B 300 points on no. Pot: 450."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &c, "C", "!bet no 100"),
        "@C you only have 50 points."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &c, "C", "!bet no 5"),
        "@C a bet is 10 to 10,000 points."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &c, "C", "!bet no all"),
        "@C 50 points on no. Pot: 500."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &c, "C", "!bet maybe 5"),
        "@C Will it live? yes 150 (1) · no 350 (2) — !bet yes|no <points>"
    );
    assert_eq!(
        (pts.balance(&a), pts.balance(&b), pts.balance(&c)),
        (850, 700, 0)
    );
    // Every stake is a `bet` entry.
    let bets: Vec<_> = pts
        .ledger(None, None, 100)
        .into_iter()
        .filter(|e| e.reason == Reason::Bet)
        .collect();
    assert_eq!(bets.len(), 4);

    let closed = preds.close(T0 + 10).unwrap();
    assert_eq!(closed.say[0].text, "Bets are closed: yes 150 · no 350.");
    assert_eq!(
        bet(&mut preds, &mut pts, &b, "B", "!bet no 10"),
        "@B bets are closed."
    );

    // Resolved yes: A takes the lot, 500.
    let done = preds.resolve(&mut pts, Side::Yes, "api", T0 + 20).unwrap();
    assert_eq!(done.prediction.state, State::Resolved);
    assert_eq!(done.say[0].text, "It lived! 1 viewer split 500 points.");
    assert_eq!(
        (pts.balance(&a), pts.balance(&b), pts.balance(&c)),
        (1350, 700, 0)
    );
    assert_eq!(done.prediction.paid[0].amount, 500);
    assert_eq!(done.prediction.paid[0].name.as_deref(), Some("A"));
    // It's over: no prediction going, and it's in `recent`.
    assert!(preds.current().is_none());
    assert_eq!(preds.recent()[0].id, done.prediction.id);
    assert!(matches!(
        preds.resolve(&mut pts, Side::No, "api", T0 + 30),
        Err(PredictionError::Conflict(_))
    ));
    assert_eq!(pts.balance(&a), 1350, "paid once");
    // Points in = points out.
    assert_eq!(pts.balance(&a) + pts.balance(&b) + pts.balance(&c), 2050);
}

#[test]
fn cancelling_refunds_every_stake() {
    let d = TempDir::new();
    let mut pts = points(&d, true);
    let (a, b) = (tw("a"), yt("b"));
    seed(&mut pts, &[(&a, "A", 500), (&b, "B", 500)]);
    let mut preds = predictions(&d, &pts);
    preds
        .open(&pts, Some("Does it boot?".into()), None, T0)
        .unwrap();
    bet(&mut preds, &mut pts, &a, "A", "!bet yes 120");
    bet(&mut preds, &mut pts, &b, "B", "!bet no 333");
    let done = preds.cancel(&mut pts, "api", T0 + 5).unwrap();
    assert_eq!(done.prediction.state, State::Cancelled);
    assert_eq!(
        done.say[0].text,
        "Prediction cancelled: every stake went back."
    );
    assert_eq!((pts.balance(&a), pts.balance(&b)), (500, 500));
    let refunds: Vec<_> = pts
        .ledger(None, None, 100)
        .into_iter()
        .filter(|e| e.reason == Reason::Refund)
        .collect();
    assert_eq!(refunds.len(), 2);
    assert_eq!(refunds[0].group, refunds[1].group, "one change");
}

#[test]
fn nobody_calling_it_refunds_and_says_so() {
    let d = TempDir::new();
    let mut pts = points(&d, true);
    let a = tw("a");
    seed(&mut pts, &[(&a, "A", 500)]);
    let mut preds = predictions(&d, &pts);
    preds.open(&pts, None, None, T0).unwrap();
    bet(&mut preds, &mut pts, &a, "A", "!bet yes 200");
    let done = preds.resolve(&mut pts, Side::No, "api", T0 + 5).unwrap();
    assert_eq!(
        done.say[0].text,
        "It's dead. Nobody called it, so every stake went back."
    );
    assert_eq!(pts.balance(&a), 500);
    assert_eq!(done.prediction.outcome, Some(Side::No));
}

#[test]
fn the_job_resolves_its_own_prediction_and_no_other() {
    let d = TempDir::new();
    let mut pts = points(&d, true);
    let (a, b) = (tw("a"), yt("b"));
    seed(&mut pts, &[(&a, "A", 500), (&b, "B", 500)]);
    let mut preds = predictions(&d, &pts);
    preds
        .open(
            &pts,
            None,
            Some(&job("42", Some(JobStatus::Diagnosing))),
            T0,
        )
        .unwrap();
    bet(&mut preds, &mut pts, &a, "A", "!bet yes 100");
    bet(&mut preds, &mut pts, &b, "B", "!bet no 100");
    // Another job fixed, the same job still waiting: nothing.
    for j in [
        job("41", Some(JobStatus::Fixed)),
        job("42", Some(JobStatus::WaitingOnParts)),
        job("42", None),
    ] {
        assert_eq!(preds.on_job(&mut pts, Some(&j), T0 + 1).unwrap(), None);
    }
    assert_eq!(preds.on_job(&mut pts, None, T0 + 1).unwrap(), None);
    // Dead: no wins.
    let done = preds
        .on_job(&mut pts, Some(&job("42", Some(JobStatus::Dead))), T0 + 2)
        .unwrap()
        .unwrap();
    assert_eq!(done.prediction.outcome, Some(Side::No));
    assert_eq!(done.prediction.settled_by.as_deref(), Some("job"));
    assert_eq!((pts.balance(&a), pts.balance(&b)), (400, 600));

    // Opened with no job on the bench: only by hand.
    preds.open(&pts, None, None, T0 + 10).unwrap();
    assert_eq!(
        preds
            .on_job(&mut pts, Some(&job("42", Some(JobStatus::Fixed))), T0 + 11)
            .unwrap(),
        None
    );
    // And `auto_resolve = false` leaves even its own job alone.
    preds.cancel(&mut pts, "api", T0 + 12).unwrap();
    let (mut manual, _) = Predictions::load(
        None,
        PredictionConfig {
            auto_resolve: false,
            ..PredictionConfig::default()
        },
        &pts,
    );
    manual
        .open(&pts, None, Some(&job("43", None)), T0 + 13)
        .unwrap();
    assert_eq!(
        manual
            .on_job(&mut pts, Some(&job("43", Some(JobStatus::Fixed))), T0 + 14)
            .unwrap(),
        None
    );
}

#[test]
fn a_restart_rebuilds_the_bets_from_the_ledger() {
    let d = TempDir::new();
    let (a, b) = (tw("a"), yt("b"));
    let id = {
        let mut pts = points(&d, true);
        seed(&mut pts, &[(&a, "A", 500), (&b, "B", 500)]);
        let mut preds = predictions(&d, &pts);
        let p = preds.open(&pts, None, Some(&job("42", None)), T0).unwrap();
        bet(&mut preds, &mut pts, &a, "A", "!bet yes 100");
        bet(&mut preds, &mut pts, &a, "A", "!bet yes 25");
        bet(&mut preds, &mut pts, &b, "B", "!bet no 300");
        p.prediction.id
    };
    let mut pts = points(&d, true);
    let mut preds = predictions(&d, &pts);
    let p = preds.current().unwrap();
    assert_eq!(p.id, id);
    assert_eq!((p.total(Side::Yes), p.total(Side::No)), (125, 300));
    assert_eq!(p.bets[0].name.as_deref(), Some("A"));
    // Bets go on after the restart, and the payout is right.
    bet(&mut preds, &mut pts, &a, "A", "!bet yes 75");
    preds.resolve(&mut pts, Side::Yes, "api", T0 + 9).unwrap();
    assert_eq!((pts.balance(&a), pts.balance(&b)), (800, 200));
}

#[test]
fn a_settlement_the_file_missed_is_taken_from_the_ledger() {
    let d = TempDir::new();
    let (a, b) = (tw("a"), yt("b"));
    let mut pts = points(&d, true);
    seed(&mut pts, &[(&a, "A", 500), (&b, "B", 500)]);
    let mut preds = predictions(&d, &pts);
    preds.open(&pts, None, None, T0).unwrap();
    bet(&mut preds, &mut pts, &a, "A", "!bet yes 100");
    bet(&mut preds, &mut pts, &b, "B", "!bet no 100");
    // Keep the file as it was before settling, to play a crash between the two writes.
    let file = std::fs::read(state_path(&d.0)).unwrap();
    preds.resolve(&mut pts, Side::Yes, "api", T0 + 5).unwrap();
    std::fs::write(state_path(&d.0), file).unwrap();
    drop((preds, pts));

    let mut pts = points(&d, true);
    let mut preds = predictions(&d, &pts);
    assert!(preds.current().is_none(), "settled from the ledger");
    assert_eq!(preds.recent()[0].outcome, Some(Side::Yes));
    assert_eq!((pts.balance(&a), pts.balance(&b)), (600, 400));
    // And a new one can open.
    preds.open(&pts, None, None, T0 + 10).unwrap();
    assert!(preds.cancel(&mut pts, "api", T0 + 11).is_ok());
    assert_eq!((pts.balance(&a), pts.balance(&b)), (600, 400));
}

#[test]
fn the_rules_on_opening_and_betting() {
    let d = TempDir::new();
    let mut off = points(&d, false);
    let mut preds = predictions(&d, &off);
    assert!(matches!(
        preds.open(&off, None, None, T0),
        Err(PredictionError::Conflict(_))
    ));
    let a = tw("a");
    assert_eq!(
        preds
            .on_chat(&mut off, &chat(&a, "A", "!bet yes 10", &[]), T0)
            .unwrap(),
        (None, false),
        "points off: !bet is just chat"
    );
    drop(off);

    let mut pts = points(&d, true);
    let mut preds = predictions(&d, &pts);
    let host = tw("host");
    seed(&mut pts, &[(&a, "A", 50_000), (&host, "Host", 500)]);
    assert_eq!(
        bet(&mut preds, &mut pts, &a, "A", "!bet yes 10"),
        "@A there's no prediction going."
    );
    assert!(matches!(
        preds.open(&pts, Some("x".repeat(61)), None, T0),
        Err(PredictionError::Invalid(_))
    ));
    preds.open(&pts, None, None, T0).unwrap();
    assert!(matches!(
        preds.open(&pts, None, None, T0),
        Err(PredictionError::Conflict(_))
    ));
    // The most one viewer may stake, across bets.
    assert_eq!(
        bet(&mut preds, &mut pts, &a, "A", "!bet yes 9,990"),
        "@A 9,990 points on yes. Pot: 9,990."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &a, "A", "!bet yes 11"),
        "@A a bet is 10 to 10 points."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &a, "A", "!bet yes all"),
        "@A 10,000 points on yes. Pot: 10,000."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &a, "A", "!bet yes 10"),
        "@A that's the most one viewer may stake (10,000)."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &a, "A", "!bet yes lots"),
        "@A !bet yes|no <points>"
    );
    // The broadcaster doesn't bet.
    let (say, changed) = preds
        .on_chat(
            &mut pts,
            &chat(&host, "Host", "!bet no 100", &["broadcaster"]),
            T0,
        )
        .unwrap();
    assert_eq!((say, changed), (None, false));
    assert_eq!(pts.balance(&host), 500);
    // Other chat isn't a bet.
    assert_eq!(bet(&mut preds, &mut pts, &a, "A", "bet yes 10"), "");
}

#[test]
fn a_linked_viewer_bets_and_wins_from_one_wallet() {
    let d = TempDir::new();
    let mut pts = points(&d, true);
    let (a, a_yt, b) = (tw("a"), yt("a"), tw("b"));
    seed(
        &mut pts,
        &[(&a, "A", 1000), (&a_yt, "A", 0), (&b, "B", 1000)],
    );
    pts.link(&a, &a_yt, "test", T0).unwrap();
    let mut preds = predictions(&d, &pts);
    preds
        .open(
            &pts,
            None,
            Some(&job("42", Some(JobStatus::Diagnosing))),
            T0,
        )
        .unwrap();
    // From YouTube, the bet comes off the one (Twitch) wallet; from Twitch it's the same
    // viewer, so it adds to that side.
    assert_eq!(
        bet(&mut preds, &mut pts, &a_yt, "A", "!bet yes 100"),
        "@A 100 points on yes. Pot: 100."
    );
    assert_eq!(
        bet(&mut preds, &mut pts, &a, "A", "!bet yes 50"),
        "@A 150 points on yes. Pot: 150."
    );
    assert_eq!(pts.balance(&a), 850);
    assert_eq!(pts.balance(&a_yt), 850);
    assert_eq!(
        bet(&mut preds, &mut pts, &b, "B", "!bet no 150"),
        "@B 150 points on no. Pot: 300."
    );
    preds.resolve(&mut pts, Side::Yes, "test", T0 + 2).unwrap();
    assert_eq!(pts.balance(&a), 1150, "the whole pot to the one wallet");
    assert_eq!(pts.balance(&a_yt), 1150);
}
