// SPDX-License-Identifier: AGPL-3.0-or-later
//! Fixtures and tests for viewer points (#684).

use super::*;
use crate::chat::{Kind as ChatKind, User as ChatUser};
use crate::stream_events::{Platform as EvPlatform, User};
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "cw-points-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        Self(d)
    }

    fn ledger(&self) -> PathBuf {
        ledger_path(&self.0)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const MIN: u64 = 60_000;
const T0: u64 = 1_800_000_000_000;

fn on() -> PointsConfig {
    PointsConfig {
        enabled: true,
        ..PointsConfig::default()
    }
}

fn open(d: &TempDir) -> Points {
    Points::open(d.ledger(), on(), Rates::new([("EUR".to_string(), 1.10)])).unwrap()
}

fn tw(id: &str) -> Wallet {
    Wallet::new(Platform::Twitch, id)
}

fn yt(id: &str) -> Wallet {
    Wallet::new(Platform::Youtube, id)
}

/// A chat line from `name` (id `id-<name>`), with roles.
fn chat(platform: Platform, name: &str, text: &str, roles: &[&str]) -> ChatMessage {
    ChatMessage {
        id: format!("m-{name}-{text}"),
        at: "2026-12-20T20:00:00Z".into(),
        platform,
        channel: "iammrcupp".into(),
        user: ChatUser {
            id: format!("id-{name}"),
            display: name.into(),
            login: Some(name.to_lowercase()),
            color: None,
            roles: roles.iter().map(|r| r.to_string()).collect(),
        },
        parts: vec![Part::Text { text: text.into() }],
        kind: ChatKind::Chat,
        provider: "duplexchat".into(),
    }
}

fn say(p: &mut Points, name: &str, text: &str, now: u64) -> Option<String> {
    p.on_chat(&chat(Platform::Twitch, name, text, &[]), now)
        .unwrap()
        .map(|r| r.text)
}

fn modsay(p: &mut Points, name: &str, text: &str, now: u64) -> Option<String> {
    p.on_chat(&chat(Platform::Twitch, name, text, &["moderator"]), now)
        .unwrap()
        .map(|r| r.text)
}

fn event(
    platform: EvPlatform,
    kind: Kind,
    pid: &str,
    who: &str,
    amount: Option<Amount>,
) -> StreamEvent {
    StreamEvent {
        id: 0,
        platform_id: Some(pid.into()),
        at: "2026-12-20T20:00:00Z".into(),
        platform,
        kind,
        user: User {
            id: Some(format!("id-{who}")),
            login: Some(who.to_lowercase()),
            display: who.into(),
            anonymous: false,
        },
        amount,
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

/// Gives `w` a starting balance through a moderator's `!setpoints`-like entry.
fn seed(p: &mut Points, w: &Wallet, name: &str, n: u64) {
    p.learn(
        w,
        Name {
            display: name.into(),
            login: Some(name.to_lowercase()),
        },
    )
    .unwrap();
    let e = p.entry(w, n as i64, Reason::Import, "test", T0);
    p.change(vec![e]).unwrap();
}

// ---- config ---------------------------------------------------------------------------

#[test]
fn points_are_off_by_default_and_off_means_nothing_earns() {
    let (c, problems) = PointsConfig::from_config(&toml::Table::new());
    assert!(!c.enabled && problems.is_empty());
    let d = TempDir::new();
    let mut p = Points::open(d.ledger(), c, Rates::default()).unwrap();
    assert_eq!(say(&mut p, "Viewer", "!points", T0), None);
    p.tick(T0, true).unwrap();
    assert_eq!(p.tick(T0 + MIN, true).unwrap(), 0);
    let follow = event(EvPlatform::Twitch, Kind::Follow, "f1", "Viewer", None);
    assert_eq!(p.on_event(&follow, T0).unwrap(), None);
    assert!(!d.ledger().exists(), "nothing written while off");
}

#[test]
fn the_config_section_parses_and_a_bad_one_is_a_problem() {
    let t: toml::Table = r#"
        [points]
        enabled = true
        name = "bolts"
        per_minute = 5
        follow = 25
        "#
    .parse()
    .unwrap();
    let (c, problems) = PointsConfig::from_config(&t);
    assert!(problems.is_empty(), "{problems:?}");
    assert!(c.enabled);
    assert_eq!((c.name.as_str(), c.per_minute, c.follow), ("bolts", 5, 25));
    assert_eq!(c.sub, PointsConfig::default().sub);

    for bad in [
        "[points]\nenabled = true\nper_mintue = 5\n",
        "[points]\nenabled = true\nchat_window_minutes = 0\n",
        "[points]\nenabled = true\nname = \"\"\n",
        "[points]\nenabled = true\nfollow = -1\n",
    ] {
        let (c, problems) = PointsConfig::from_config(&bad.parse().unwrap());
        assert!(!c.enabled, "{bad}");
        assert_eq!(problems.len(), 1, "{bad}");
    }
}

// ---- per-minute rule ------------------------------------------------------------------

#[test]
fn chatters_earn_each_minute_live_while_they_chatted_recently() {
    let d = TempDir::new();
    let mut p = open(&d);
    // Go live; the first minute is due a minute later.
    assert_eq!(p.tick(T0, true).unwrap(), 0);
    say(&mut p, "Alice", "hi", T0 + 1_000);
    say(&mut p, "Bob", "hey", T0 + 2_000);
    assert_eq!(p.tick(T0 + 30_000, true).unwrap(), 0, "not a minute yet");
    assert_eq!(p.tick(T0 + MIN, true).unwrap(), 2);
    assert_eq!(p.balance(&tw("id-Alice")), 10);
    assert_eq!(p.balance(&tw("id-Bob")), 10);
    // Alice keeps chatting; Bob goes quiet. Ten minutes on Bob's out of the window.
    for m in 2..=12 {
        say(&mut p, "Alice", "still here", T0 + m * MIN - 1);
        p.tick(T0 + m * MIN, true).unwrap();
    }
    assert_eq!(p.balance(&tw("id-Alice")), 120);
    // Bob chatted at T0+2s: paid at minutes 1 to 10 (window is 10 minutes, inclusive).
    assert_eq!(p.balance(&tw("id-Bob")), 100);
}

#[test]
fn nobody_earns_off_air_or_for_missed_minutes_and_the_broadcaster_never_does() {
    let d = TempDir::new();
    let mut p = open(&d);
    p.on_chat(
        &chat(
            Platform::Twitch,
            "IamMrCupp",
            "hello chat",
            &["broadcaster"],
        ),
        T0,
    )
    .unwrap();
    say(&mut p, "Alice", "hi", T0);
    assert_eq!(p.tick(T0 + MIN, false).unwrap(), 0, "off air");
    p.tick(T0 + MIN, true).unwrap();
    // A stall: five minutes pass between ticks. One minute is paid, not five.
    assert_eq!(p.tick(T0 + 6 * MIN, true).unwrap(), 1);
    assert_eq!(p.balance(&tw("id-Alice")), 10);
    assert_eq!(p.balance(&tw("id-IamMrCupp")), 0);
    // Going off air and back starts the minute over.
    p.tick(T0 + 7 * MIN, false).unwrap();
    say(&mut p, "Alice", "back", T0 + 8 * MIN);
    assert_eq!(p.tick(T0 + 8 * MIN, true).unwrap(), 0);
    assert_eq!(p.tick(T0 + 9 * MIN, true).unwrap(), 1);
    assert_eq!(p.balance(&tw("id-Alice")), 20);
}

#[test]
fn a_minute_is_one_line_and_replays_to_the_same_balances() {
    let d = TempDir::new();
    let mut p = open(&d);
    p.tick(T0, true).unwrap();
    for n in ["A", "B", "C"] {
        say(&mut p, n, "hi", T0);
    }
    p.tick(T0 + MIN, true).unwrap();
    let text = std::fs::read_to_string(d.ledger()).unwrap();
    assert_eq!(
        text.lines()
            .filter(|l| l.contains("\"t\":\"watch\""))
            .count(),
        1
    );
    let ids: Vec<u64> = p.ledger(None, None, 100).iter().map(|e| e.id).collect();
    assert_eq!(ids, vec![1, 2, 3]);
    drop(p);
    let p = open(&d);
    assert_eq!(p.replay().entries, 3);
    assert_eq!(p.balance(&tw("id-B")), 10);
    assert_eq!(p.find(Platform::Twitch, "@c"), Some(tw("id-C")));
}

// ---- bonuses --------------------------------------------------------------------------

#[test]
fn bonuses_follow_the_config() {
    let d = TempDir::new();
    let mut p = open(&d);
    let cases = [
        (
            event(EvPlatform::Twitch, Kind::Follow, "e1", "F", None),
            Reason::Follow,
            50,
        ),
        (
            event(
                EvPlatform::Twitch,
                Kind::Sub,
                "e2",
                "S",
                Some(Amount::Subs {
                    count: 1,
                    tier: None,
                }),
            ),
            Reason::Sub,
            500,
        ),
        (
            event(EvPlatform::Youtube, Kind::Member, "e3", "M", None),
            Reason::Sub,
            500,
        ),
        (
            event(
                EvPlatform::Twitch,
                Kind::Gift,
                "e4",
                "G",
                Some(Amount::Subs {
                    count: 5,
                    tier: None,
                }),
            ),
            Reason::Gift,
            1250,
        ),
        (
            event(
                EvPlatform::Twitch,
                Kind::Cheer,
                "e5",
                "C",
                Some(Amount::Bits { bits: 250 }),
            ),
            Reason::Cheer,
            250,
        ),
        (
            event(
                EvPlatform::Youtube,
                Kind::SuperChat,
                "e6",
                "SC",
                Some(Amount::Money {
                    micros: 5_000_000,
                    currency: "USD".into(),
                }),
            ),
            Reason::SuperChat,
            500,
        ),
        (
            event(
                EvPlatform::Youtube,
                Kind::SuperSticker,
                "e7",
                "EU",
                Some(Amount::Money {
                    micros: 10_000_000,
                    currency: "EUR".into(),
                }),
            ),
            Reason::SuperChat,
            1100,
        ),
        (
            event(
                EvPlatform::Twitch,
                Kind::Raid,
                "e8",
                "R",
                Some(Amount::Viewers { viewers: 42 }),
            ),
            Reason::Raid,
            242,
        ),
    ];
    for (e, reason, n) in cases {
        let got = p
            .on_event(&e, T0)
            .unwrap()
            .unwrap_or_else(|| panic!("{e:?}"));
        assert_eq!((got.reason, got.delta), (reason, n), "{:?}", e.kind);
        assert_eq!(got.by, "engine");
    }
    assert_eq!(p.balance(&yt("id-EU")), 1100);
    assert_eq!(p.name(&tw("id-G")).unwrap().display, "G");
}

#[test]
fn what_earns_nothing() {
    let d = TempDir::new();
    let mut p = open(&d);
    let base = || event(EvPlatform::Twitch, Kind::Follow, "x", "V", None);
    let mut test = base();
    test.test = true;
    let mut refund = base();
    refund.refund = true;
    let mut gifted = event(EvPlatform::Twitch, Kind::Sub, "g", "R", None);
    gifted.gifted = true;
    let mut anon = base();
    anon.user.anonymous = true;
    let mut external = base();
    external.platform = EvPlatform::External;
    let mut no_id = base();
    no_id.user.id = None;
    let unknown_currency = event(
        EvPlatform::Youtube,
        Kind::SuperChat,
        "y",
        "V",
        Some(Amount::Money {
            micros: 1_000_000,
            currency: "JPY".into(),
        }),
    );
    let redemption = event(EvPlatform::Twitch, Kind::Redemption, "r", "V", None);
    for e in [
        test,
        refund,
        gifted,
        anon,
        external,
        no_id,
        unknown_currency,
        redemption,
    ] {
        assert_eq!(p.on_event(&e, T0).unwrap(), None, "{e:?}");
    }
    assert!(p.ledger(None, None, 10).is_empty());
}

#[test]
fn a_redelivered_event_pays_once_even_after_a_restart() {
    let d = TempDir::new();
    let mut p = open(&d);
    let sub = event(EvPlatform::Twitch, Kind::Sub, "msg-1", "S", None);
    assert!(p.on_event(&sub, T0).unwrap().is_some());
    assert_eq!(p.on_event(&sub, T0 + 5).unwrap(), None);
    drop(p);
    let mut p = open(&d);
    assert_eq!(p.on_event(&sub, T0 + 10).unwrap(), None);
    assert_eq!(p.balance(&tw("id-S")), 500);
    // The same id on the other platform is another event.
    let mut yt_sub = sub.clone();
    yt_sub.platform = EvPlatform::Youtube;
    assert!(p.on_event(&yt_sub, T0).unwrap().is_some());
}

// ---- commands -------------------------------------------------------------------------

#[test]
fn points_command_answers_with_the_balance() {
    let d = TempDir::new();
    let mut p = open(&d);
    seed(&mut p, &tw("id-Alice"), "Alice", 1234);
    assert_eq!(
        say(&mut p, "Alice", "!points", T0).as_deref(),
        Some("@Alice has 1,234 points.")
    );
    assert_eq!(
        say(&mut p, "Bob", "!points @alice", T0).as_deref(),
        Some("@Alice has 1,234 points.")
    );
    assert_eq!(
        say(&mut p, "Carol", "!POINTS nobody", T0).as_deref(),
        Some("@Carol: I don't know @nobody yet.")
    );
    assert_eq!(say(&mut p, "Dan", "points please", T0), None);
    assert_eq!(say(&mut p, "Dan", "!pointsss", T0), None);
}

#[test]
fn replies_go_to_the_platform_the_command_came_from_and_wallets_stay_apart() {
    let d = TempDir::new();
    let mut p = open(&d);
    seed(&mut p, &tw("id-Alice"), "Alice", 10);
    let r = p
        .on_chat(&chat(Platform::Youtube, "Alice", "!points", &[]), T0)
        .unwrap()
        .unwrap();
    assert_eq!(r.platform, Platform::Youtube);
    assert_eq!(
        r.text, "@Alice has 0 points.",
        "YouTube Alice isn't Twitch Alice"
    );
}

#[test]
fn commands_have_a_per_user_cooldown_that_mods_skip() {
    let d = TempDir::new();
    let mut p = open(&d);
    assert!(say(&mut p, "Alice", "!points", T0).is_some());
    assert_eq!(say(&mut p, "Alice", "!points", T0 + 10_000), None);
    assert!(
        say(&mut p, "Bob", "!points", T0 + 10_000).is_some(),
        "per user"
    );
    assert!(say(&mut p, "Alice", "!points", T0 + 30_000).is_some());
    assert!(modsay(&mut p, "Mod", "!points", T0).is_some());
    assert!(modsay(&mut p, "Mod", "!points", T0 + 1).is_some());
}

#[test]
fn give_moves_points_in_one_line_and_checks_everything() {
    let d = TempDir::new();
    let mut p = open(&d);
    seed(&mut p, &tw("id-Alice"), "Alice", 100);
    seed(&mut p, &tw("id-Bob"), "Bob", 0);
    let lines_before = std::fs::read_to_string(d.ledger()).unwrap().lines().count();
    assert_eq!(
        say(&mut p, "Alice", "!give @bob 40", T0).as_deref(),
        Some("@Alice gave 40 points to @Bob.")
    );
    let lines_after = std::fs::read_to_string(d.ledger()).unwrap().lines().count();
    assert_eq!(lines_after, lines_before + 1, "both sides in one line");
    assert_eq!(p.balance(&tw("id-Alice")), 60);
    assert_eq!(p.balance(&tw("id-Bob")), 40);
    let give = p.ledger(None, None, 2);
    assert_eq!(give[0].group, Some(give[0].id));
    assert_eq!(give[1].group, Some(give[0].id));
    assert_eq!(give[0].by, "chat:twitch:id-Alice");

    let t = T0 + 60_000;
    assert_eq!(
        say(&mut p, "Alice", "!give bob 61", t).as_deref(),
        Some("@Alice: you only have 60 points.")
    );
    let t = t + 60_000;
    assert_eq!(
        say(&mut p, "Alice", "!give alice 1", t).as_deref(),
        Some("@Alice: you can't give points to yourself.")
    );
    let t = t + 60_000;
    assert_eq!(
        say(&mut p, "Alice", "!give ghost 1", t).as_deref(),
        Some("@Alice: I don't know @ghost yet.")
    );
    let t = t + 60_000;
    for bad in ["!give bob -5", "!give bob 0", "!give bob lots", "!give"] {
        assert_eq!(
            modsay(&mut p, "Alice", bad, t).as_deref(),
            Some("@Alice: !give <name> <points>"),
            "{bad}"
        );
    }
    assert_eq!(p.balance(&tw("id-Alice")), 60);
    assert_eq!(p.balance(&tw("id-Bob")), 40);
}

#[test]
fn give_can_be_turned_off() {
    let d = TempDir::new();
    let mut p = Points::open(
        d.ledger(),
        PointsConfig {
            give: false,
            ..on()
        },
        Rates::default(),
    )
    .unwrap();
    seed(&mut p, &tw("id-Alice"), "Alice", 100);
    seed(&mut p, &tw("id-Bob"), "Bob", 0);
    assert_eq!(say(&mut p, "Alice", "!give bob 1", T0), None);
    assert_eq!(p.balance(&tw("id-Bob")), 0);
}

#[test]
fn only_mods_and_the_broadcaster_add_and_set() {
    let d = TempDir::new();
    let mut p = open(&d);
    seed(&mut p, &tw("id-Alice"), "Alice", 100);
    assert_eq!(say(&mut p, "Alice", "!addpoints alice 1000", T0), None);
    assert_eq!(say(&mut p, "Bob", "!setpoints alice 0", T0), None);
    assert_eq!(p.balance(&tw("id-Alice")), 100);

    assert_eq!(
        modsay(&mut p, "Mod", "!addpoints @Alice 1,000", T0).as_deref(),
        Some("@Alice now has 1,100 points.")
    );
    assert_eq!(
        modsay(&mut p, "Mod", "!addpoints alice -100", T0).as_deref(),
        Some("@Alice now has 1,000 points.")
    );
    assert_eq!(
        modsay(&mut p, "Mod", "!addpoints alice -5000", T0).as_deref(),
        Some("@Mod: @Alice only has 1,000 points.")
    );
    let r = p
        .on_chat(
            &chat(
                Platform::Twitch,
                "IamMrCupp",
                "!setpoints alice 7",
                &["broadcaster"],
            ),
            T0,
        )
        .unwrap()
        .unwrap();
    assert_eq!(r.text, "@Alice now has 7 points.");
    assert_eq!(
        modsay(&mut p, "Mod", "!setpoints alice -1", T0).as_deref(),
        Some("@Mod: !setpoints <name> <points>")
    );
    let last = p.ledger(None, None, 1).remove(0);
    assert_eq!(
        (last.reason, last.delta, last.balance),
        (Reason::Set, -993, 7)
    );
    assert_eq!(last.by, "chat:twitch:id-IamMrCupp");
}

#[test]
fn the_unit_name_comes_from_the_config() {
    let d = TempDir::new();
    let mut p = Points::open(
        d.ledger(),
        PointsConfig {
            name: "bolts".into(),
            ..on()
        },
        Rates::default(),
    )
    .unwrap();
    assert_eq!(
        say(&mut p, "Alice", "!points", T0).as_deref(),
        Some("@Alice has 0 bolts.")
    );
}

// ---- spending -------------------------------------------------------------------------

#[test]
fn spend_is_atomic_and_refuses_a_short_balance() {
    let d = TempDir::new();
    let mut p = open(&d);
    let w = tw("id-Alice");
    seed(&mut p, &w, "Alice", 100);
    let s = p
        .spend(&w, 30, "plugin:spritewright", Some("hat".into()), None, T0)
        .unwrap();
    assert_eq!((s.balance, s.entry.delta, s.duplicate), (70, -30, false));
    assert_eq!(s.entry.reason, Reason::Spend);
    assert_eq!(s.entry.note.as_deref(), Some("hat"));
    match p.spend(&w, 71, "plugin:spritewright", None, None, T0) {
        Err(PointsError::Insufficient { balance: 70 }) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(p.balance(&w), 70, "a refused spend changes nothing");
    assert_eq!(p.ledger(Some(&w), None, 10).len(), 2);
    // A wallet nobody's seen has nothing.
    assert!(matches!(
        p.spend(&yt("ghost"), 1, "plugin:x", None, None, T0),
        Err(PointsError::Insufficient { balance: 0 })
    ));
    for (n, note, r) in [
        (0, None, None),
        (MAX_AMOUNT + 1, None, None),
        (1, Some("x".repeat(MAX_NOTE + 1)), None),
        (1, None, Some("")),
    ] {
        assert!(
            matches!(
                p.spend(&w, n, "plugin:x", note, r, T0),
                Err(PointsError::Invalid(_))
            ),
            "{n}"
        );
    }
}

#[test]
fn a_spend_retried_with_its_ref_is_charged_once() {
    let d = TempDir::new();
    let mut p = open(&d);
    let w = tw("id-Alice");
    seed(&mut p, &w, "Alice", 100);
    let a = p
        .spend(&w, 40, "plugin:shop", None, Some("order-1"), T0)
        .unwrap();
    let b = p
        .spend(&w, 40, "plugin:shop", None, Some("order-1"), T0)
        .unwrap();
    assert!(!a.duplicate && b.duplicate);
    assert_eq!(a.entry, b.entry);
    assert_eq!(p.balance(&w), 60);
    // Another plugin's ref of the same name is its own.
    let c = p
        .spend(&w, 10, "plugin:other", None, Some("order-1"), T0)
        .unwrap();
    assert!(!c.duplicate);
    drop(p);
    let mut p = open(&d);
    let again = p
        .spend(&w, 40, "plugin:shop", None, Some("order-1"), T0)
        .unwrap();
    assert!(again.duplicate, "remembered across a restart");
    assert_eq!(p.balance(&w), 50);
}

#[test]
fn concurrent_spends_never_overdraw() {
    let d = TempDir::new();
    let p = std::sync::Arc::new(std::sync::Mutex::new(open(&d)));
    let w = tw("id-Alice");
    seed(&mut p.lock().unwrap(), &w, "Alice", 100);
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let p = p.clone();
            let w = w.clone();
            std::thread::spawn(move || {
                (0..5)
                    .filter(|_| {
                        p.lock()
                            .unwrap()
                            .spend(&w, 3, &format!("plugin:p{i}"), None, None, T0)
                            .is_ok()
                    })
                    .count()
            })
        })
        .collect();
    let ok: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(ok, 33, "100 / 3 spends fit");
    assert_eq!(p.lock().unwrap().balance(&w), 1);
}

// ---- rollback -------------------------------------------------------------------------

#[test]
fn a_rollback_undoes_an_entry_once() {
    let d = TempDir::new();
    let mut p = open(&d);
    let sub = event(EvPlatform::Twitch, Kind::Sub, "s1", "S", None);
    let e = p.on_event(&sub, T0).unwrap().unwrap();
    let back = p.rollback(e.id, "api", T0 + 1).unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(
        (
            back[0].reason,
            back[0].delta,
            back[0].balance,
            back[0].undoes
        ),
        (Reason::Rollback, -500, 0, Some(e.id))
    );
    assert!(matches!(
        p.rollback(e.id, "api", T0),
        Err(PointsError::AlreadyRolledBack(id)) if id == e.id
    ));
    assert!(matches!(
        p.rollback(back[0].id, "api", T0),
        Err(PointsError::IsRollback(_))
    ));
    assert!(matches!(
        p.rollback(999, "api", T0),
        Err(PointsError::NoEntry(999))
    ));
    // The event still counts as paid: no second bonus.
    assert_eq!(p.on_event(&sub, T0).unwrap(), None);
    drop(p);
    let mut p = open(&d);
    assert!(matches!(
        p.rollback(e.id, "api", T0),
        Err(PointsError::AlreadyRolledBack(_))
    ));
}

#[test]
fn rolling_back_a_give_undoes_both_sides_and_a_spent_bonus_clamps_at_zero() {
    let d = TempDir::new();
    let mut p = open(&d);
    seed(&mut p, &tw("id-Alice"), "Alice", 100);
    seed(&mut p, &tw("id-Bob"), "Bob", 0);
    let give = p
        .transfer(
            &tw("id-Alice"),
            &tw("id-Bob"),
            40,
            "chat:twitch:id-Alice",
            T0,
        )
        .unwrap();
    // Rolling back by the receiver's entry takes the whole give.
    let back = p.rollback(give[1].id, "api", T0).unwrap();
    assert_eq!(back.len(), 2);
    assert_eq!(p.balance(&tw("id-Alice")), 100);
    assert_eq!(p.balance(&tw("id-Bob")), 0);
    assert!(matches!(
        p.rollback(give[0].id, "api", T0),
        Err(PointsError::AlreadyRolledBack(_))
    ));

    // Bob gets a bonus and spends most of it; the rollback takes what's left.
    let follow = event(EvPlatform::Twitch, Kind::Follow, "f", "Bob", None);
    let bonus = p.on_event(&follow, T0).unwrap().unwrap();
    p.spend(&tw("id-Bob"), 45, "plugin:shop", None, None, T0)
        .unwrap();
    let back = p.rollback(bonus.id, "api", T0).unwrap();
    assert_eq!((back[0].delta, back[0].balance), (-5, 0));
}

// ---- export / import ------------------------------------------------------------------

fn busy(p: &mut Points) {
    p.tick(T0, true).unwrap();
    say(p, "Alice", "hi", T0);
    say(p, "Bob", "hey", T0);
    p.tick(T0 + MIN, true).unwrap();
    p.on_event(
        &event(EvPlatform::Twitch, Kind::Follow, "f", "Alice", None),
        T0,
    )
    .unwrap();
    p.on_chat(&chat(Platform::Youtube, "Yuki", "hi", &[]), T0)
        .unwrap();
    p.on_event(
        &event(EvPlatform::Youtube, Kind::Member, "m", "Yuki", None),
        T0,
    )
    .unwrap();
    p.transfer(
        &tw("id-Alice"),
        &tw("id-Bob"),
        20,
        "chat:twitch:id-Alice",
        T0,
    )
    .unwrap();
    p.spend(
        &yt("id-Yuki"),
        100,
        "plugin:shop",
        Some("hat".into()),
        Some("o1"),
        T0,
    )
    .unwrap();
    let id = p.ledger(None, None, 100)[0].id;
    p.rollback(id, "api", T0).unwrap();
}

#[test]
fn export_and_import_round_trip() {
    let d = TempDir::new();
    let mut p = open(&d);
    busy(&mut p);
    let x = p.export();
    assert_eq!(x.version, 1);
    assert!(x.balances.iter().any(|r| r.name.as_deref() == Some("Yuki")));
    let json = serde_json::to_string(&x).unwrap();

    let d2 = TempDir::new();
    let mut q = open(&d2);
    // Something already there is replaced, and kept beside it.
    seed(&mut q, &tw("id-Old"), "Old", 5);
    let r = q
        .import(serde_json::from_str(&json).unwrap(), "api", T0)
        .unwrap();
    assert_eq!(r.mode, "replace");
    assert!(r.backup.as_ref().is_some_and(|b| b.exists()));
    assert_eq!(q.export(), x);
    assert_eq!(q.balance(&tw("id-Old")), 0);
    // The imported ledger keeps its rules: the ref, the rollback, the paid event.
    assert!(
        q.spend(&yt("id-Yuki"), 100, "plugin:shop", None, Some("o1"), T0)
            .unwrap()
            .duplicate
    );
    assert!(matches!(
        q.rollback(1, "api", T0),
        Err(PointsError::AlreadyRolledBack(1))
    ));
    assert_eq!(
        q.on_event(
            &event(EvPlatform::Twitch, Kind::Follow, "f", "Alice", None),
            T0
        )
        .unwrap(),
        None
    );
    // And it's on disk, not only in memory.
    drop(q);
    let q = open(&d2);
    assert_eq!(q.export(), x);
}

#[test]
fn an_import_whose_balances_disagree_with_its_ledger_is_refused() {
    let d = TempDir::new();
    let mut p = open(&d);
    busy(&mut p);
    let mut x = p.export();
    x.balances[0].balance += 1;
    let before = p.export();
    assert!(matches!(
        p.import(x, "api", T0),
        Err(PointsError::Invalid(_))
    ));
    assert_eq!(p.export(), before, "nothing changed");
    let mut x = p.export();
    x.ledger.swap(0, 1);
    assert!(matches!(
        p.import(x, "api", T0),
        Err(PointsError::Invalid(_))
    ));
    let x = Export {
        version: 2,
        ..Export::default()
    };
    assert!(matches!(
        p.import(x, "api", T0),
        Err(PointsError::Invalid(_))
    ));
}

#[test]
fn importing_balances_alone_sets_them_with_import_entries() {
    let d = TempDir::new();
    let mut p = open(&d);
    seed(&mut p, &tw("id-Alice"), "Alice", 100);
    let x: Export = serde_json::from_value(serde_json::json!({
        "balances": [
            { "platform": "twitch", "user_id": "id-Alice", "balance": 250 },
            { "platform": "youtube", "user_id": "UCnew", "name": "New", "balance": 75 },
            { "platform": "twitch", "user_id": "id-Same", "balance": 0 }
        ]
    }))
    .unwrap();
    let r = p.import(x, "api", T0).unwrap();
    assert_eq!((r.mode, r.wallets, r.entries), ("balances", 3, 2));
    assert_eq!(p.balance(&tw("id-Alice")), 250);
    assert_eq!(p.balance(&yt("UCnew")), 75);
    assert_eq!(p.find(Platform::Youtube, "new"), Some(yt("UCnew")));
    let last = p.ledger(None, None, 2);
    assert!(
        last.iter()
            .all(|e| e.reason == Reason::Import && e.by == "api")
    );
    assert_eq!(last[0].delta, 150, "the change, not the balance");
    assert_eq!(p.ledger(None, None, 100).len(), 3, "the old ledger stays");
}

#[test]
fn a_torn_last_line_is_skipped_and_the_rest_replays() {
    let d = TempDir::new();
    let mut p = open(&d);
    seed(&mut p, &tw("id-Alice"), "Alice", 100);
    drop(p);
    let mut f = OpenOptions::new().append(true).open(d.ledger()).unwrap();
    f.write_all(b"{\"t\":\"change\",\"entries\":[{\"id\":9")
        .unwrap();
    drop(f);
    let mut p = open(&d);
    assert_eq!(p.replay().skipped_lines, 1);
    assert_eq!(p.balance(&tw("id-Alice")), 100);
    p.spend(&tw("id-Alice"), 1, "plugin:x", None, None, T0)
        .unwrap();
    drop(p);
    let p = open(&d);
    assert_eq!(p.replay().skipped_lines, 1);
    assert_eq!(p.balance(&tw("id-Alice")), 99);
}

#[test]
fn leaderboard_and_ledger_queries() {
    let d = TempDir::new();
    let mut p = open(&d);
    seed(&mut p, &tw("id-A"), "A", 30);
    seed(&mut p, &yt("id-B"), "B", 50);
    seed(&mut p, &tw("id-C"), "C", 10);
    p.learn(
        &tw("id-Z"),
        Name {
            display: "Z".into(),
            login: None,
        },
    )
    .unwrap();
    let names = |rows: Vec<Row>| {
        rows.into_iter()
            .map(|r| r.name.unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(p.leaderboard(None, 10)), ["B", "A", "C"]);
    assert_eq!(names(p.leaderboard(Some(Platform::Twitch), 1)), ["A"]);
    assert_eq!(
        p.balances().len(),
        4,
        "a named wallet with nothing is still listed"
    );
    assert_eq!(p.ledger(Some(&tw("id-A")), None, 10).len(), 1);
    assert_eq!(p.ledger(None, Some(2), 10).len(), 1);
    assert_eq!(
        p.ledger(None, None, 2)
            .iter()
            .map(|e| e.id)
            .collect::<Vec<_>>(),
        [2, 3]
    );
    assert_eq!(grouped(0), "0");
    assert_eq!(grouped(1_000), "1,000");
    assert_eq!(grouped(12_345_678), "12,345,678");
}
