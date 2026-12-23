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
        .into_iter()
        .next()
        .map(|r| r.text)
}

fn modsay(p: &mut Points, name: &str, text: &str, now: u64) -> Option<String> {
    p.on_chat(&chat(Platform::Twitch, name, text, &["moderator"]), now)
        .unwrap()
        .into_iter()
        .next()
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
fn who_chatted_comes_back_after_a_restart_and_downtime_never_pays() {
    use crate::chatters::Chatters;
    let d = TempDir::new();
    let mut counts = Chatters::new(T0);
    let mut p = open(&d);
    p.tick(T0, true).unwrap();
    // What the API does with every message: the chatter counts, then points.
    let mut heard = |p: &mut Points, m: ChatMessage, at: u64| {
        counts.record(&m, at);
        p.on_chat(&m, at).unwrap();
    };
    heard(
        &mut p,
        chat(Platform::Twitch, "Alice", "hi", &[]),
        T0 + 1_000,
    );
    heard(
        &mut p,
        chat(Platform::Twitch, "Bob", "hey", &[]),
        T0 + 2_000,
    );
    heard(
        &mut p,
        chat(Platform::Twitch, "IamMrCupp", "welcome", &["broadcaster"]),
        T0 + 3_000,
    );
    assert_eq!(p.tick(T0 + MIN, true).unwrap(), 2);
    // Alice talks once more at 5:00; Bob is quiet from 0:02.
    heard(
        &mut p,
        chat(Platform::Twitch, "Alice", "brb", &[]),
        T0 + 5 * MIN,
    );
    for m in 2..=5 {
        p.tick(T0 + m * MIN, true).unwrap();
    }
    let watch_lines = |p: &Points| {
        p.ledger(None, None, 10_000)
            .iter()
            .filter(|e| e.reason == Reason::Watch)
            .count()
    };
    let paid_before = watch_lines(&p);
    assert_eq!(p.balance(&tw("id-Alice")), 50);
    assert_eq!(p.balance(&tw("id-Bob")), 50);
    // The engine dies at 5:30 and is back at 9:30, with the counts it saved.
    drop(p);
    let saved = Chatters::from_bytes(&counts.to_bytes()).unwrap();
    let back = T0 + 9 * MIN + 30_000;
    let mut p = open(&d);
    assert_eq!(p.balance(&tw("id-Alice")), 50, "the ledger replays");
    // Without the restore nobody earns: who chatted was memory only.
    let mut forgetful = open(&TempDir::new());
    forgetful.tick(back, true).unwrap();
    assert_eq!(forgetful.tick(back + MIN, true).unwrap(), 0);
    p.restore_chatters(saved.iter().map(|c| {
        (
            Wallet::new(c.platform, &c.user_id),
            c.last_ms,
            c.broadcaster,
        )
    }));
    // The first tick after the start only sets the minute: the four minutes down pay nothing.
    assert_eq!(p.tick(back, true).unwrap(), 0);
    assert_eq!(watch_lines(&p), paid_before, "no catch-up for the downtime");
    // 10:30: Alice (last chatted 5:00) is in the window; Bob (0:02) is out, because the
    // downtime counted against his window; the broadcaster never earns.
    assert_eq!(p.tick(back + MIN, true).unwrap(), 1);
    assert_eq!(p.balance(&tw("id-Alice")), 60);
    assert_eq!(p.balance(&tw("id-Bob")), 50);
    assert_eq!(p.balance(&tw("id-IamMrCupp")), 0);
    assert_eq!(watch_lines(&p), paid_before + 1);
    // A newer message seen live wins over an older restored time.
    p.on_chat(&chat(Platform::Twitch, "Bob", "back", &[]), back + MIN + 1)
        .unwrap();
    p.restore_chatters([(tw("id-Bob"), T0, false)]);
    assert_eq!(p.tick(back + 2 * MIN, true).unwrap(), 2);
}

#[test]
fn restoring_chatters_does_nothing_while_points_are_off() {
    let d = TempDir::new();
    let mut p = Points::open(d.ledger(), PointsConfig::default(), Rates::default()).unwrap();
    p.restore_chatters([(tw("id-Alice"), T0, false)]);
    assert!(p.seen.is_empty());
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
        .remove(0);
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
        .remove(0);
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

// ---- linking --------------------------------------------------------------------------

/// Every reply to one chat line, as (platform, text).
fn said(
    p: &mut Points,
    platform: Platform,
    name: &str,
    text: &str,
    now: u64,
) -> Vec<(Platform, String)> {
    p.on_chat(&chat(platform, name, text, &[]), now)
        .unwrap()
        .into_iter()
        .map(|r| (r.platform, r.text))
        .collect()
}

/// The code out of a `!link` reply: the word after "!link ".
fn code_in(reply: &str) -> String {
    reply
        .split("!link ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .expect("a code in the reply")
        .to_owned()
}

/// Alice on Twitch with 100, AliceYT on YouTube with 40, linked through chat at T0.
fn linked_alice(d: &TempDir) -> Points {
    let mut p = open(d);
    seed(&mut p, &tw("id-Alice"), "Alice", 100);
    seed(&mut p, &yt("id-AliceYT"), "AliceYT", 40);
    let r = said(&mut p, Platform::Twitch, "Alice", "!link", T0);
    let code = code_in(&r[0].1);
    said(
        &mut p,
        Platform::Youtube,
        "AliceYT",
        &format!("!link {code}"),
        T0 + 10_000,
    );
    let r = said(
        &mut p,
        Platform::Twitch,
        "Alice",
        "!link confirm",
        T0 + 20_000,
    );
    assert!(r[0].1.contains("linked with @AliceYT on YouTube"), "{r:?}");
    p
}

#[test]
fn a_link_takes_a_code_from_one_platform_and_a_confirm_back_on_the_first() {
    let d = TempDir::new();
    let mut p = open(&d);
    seed(&mut p, &tw("id-Alice"), "Alice", 100);
    seed(&mut p, &yt("id-AliceYT"), "AliceYT", 40);

    let r = said(&mut p, Platform::Twitch, "Alice", "!link", T0);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].0, Platform::Twitch);
    assert!(
        r[0].1.contains("in YouTube chat within 5 minutes"),
        "{}",
        r[0].1
    );
    let code = code_in(&r[0].1);
    assert_eq!(code.len(), CODE_LEN);
    assert!(code.bytes().all(|b| CODE_ALPHABET.contains(&b)), "{code}");

    // The claim, in lower case: answered on YouTube, and Twitch is asked to confirm.
    let r = said(
        &mut p,
        Platform::Youtube,
        "AliceYT",
        &format!("!link {}", code.to_lowercase()),
        T0 + 10_000,
    );
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!(r[0].0, Platform::Youtube);
    assert!(
        r[0].1.contains("!link confirm in Twitch chat"),
        "{}",
        r[0].1
    );
    assert_eq!(r[1].0, Platform::Twitch);
    assert!(
        r[1].1
            .starts_with("@Alice: @AliceYT on YouTube wants to share your wallet"),
        "{}",
        r[1].1
    );
    assert_eq!(
        p.linked_to(&tw("id-Alice")),
        None,
        "nothing links before the confirm"
    );

    // The confirm lands inside Alice's command cooldown and still counts.
    let r = said(
        &mut p,
        Platform::Twitch,
        "Alice",
        "!link confirm",
        T0 + 20_000,
    );
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!(
        r[0],
        (
            Platform::Twitch,
            "@Alice: linked with @AliceYT on YouTube. One wallet, 140 points.".into()
        )
    );
    assert_eq!(r[1].0, Platform::Youtube);
    assert_eq!(p.linked_to(&tw("id-Alice")), Some(&yt("id-AliceYT")));
    assert_eq!(p.linked_to(&yt("id-AliceYT")), Some(&tw("id-Alice")));
}

#[test]
fn a_link_merges_balances_into_the_twitch_side_in_one_audited_change() {
    let d = TempDir::new();
    let p = linked_alice(&d);
    assert_eq!(p.balance(&tw("id-Alice")), 140);
    assert_eq!(
        p.balance(&yt("id-AliceYT")),
        140,
        "either account sees the wallet"
    );
    assert_eq!(p.home(&yt("id-AliceYT")), tw("id-Alice"));
    // Raw, the points sit on Twitch and the YouTube row is empty but says where they went.
    let rows = p.balances();
    let ytrow = rows.iter().find(|r| r.user_id == "id-AliceYT").unwrap();
    assert_eq!(ytrow.balance, 0);
    assert_eq!(ytrow.linked.as_ref().unwrap().user_id, "id-Alice");
    // Two entries, one group, each naming the other side.
    let link: Vec<Entry> = p
        .ledger(None, None, 100)
        .into_iter()
        .filter(|e| e.reason == Reason::Link)
        .collect();
    assert_eq!(link.len(), 2);
    assert_eq!(
        (link[0].wallet.clone(), link[0].delta),
        (yt("id-AliceYT"), -40)
    );
    assert_eq!(
        (link[1].wallet.clone(), link[1].delta),
        (tw("id-Alice"), 40)
    );
    assert_eq!(link[0].group, link[1].group);
    assert_eq!(link[0].link, Some(tw("id-Alice")));
    assert_eq!(link[1].link, Some(yt("id-AliceYT")));
    assert_eq!(link[0].by, "chat:twitch:id-Alice");

    // The link survives a restart: it's in the ledger, not memory.
    drop(p);
    let p = open(&d);
    assert_eq!(p.linked_to(&yt("id-AliceYT")), Some(&tw("id-Alice")));
    assert_eq!(p.balance(&yt("id-AliceYT")), 140);
}

#[test]
fn earning_giving_and_spending_resolve_through_a_link() {
    let d = TempDir::new();
    let mut p = linked_alice(&d);
    seed(&mut p, &yt("id-Bob"), "Bob", 0);
    let now = T0 + 10 * MIN;

    // A YouTube membership pays into the shared wallet.
    p.on_event(
        &event(EvPlatform::Youtube, Kind::Member, "m1", "AliceYT", None),
        now,
    )
    .unwrap();
    assert_eq!(p.balance(&tw("id-Alice")), 640);
    assert_eq!(
        p.balances()
            .iter()
            .find(|r| r.user_id == "id-AliceYT")
            .unwrap()
            .balance,
        0
    );

    // `!points` on YouTube is the shared balance; `!give` from YouTube spends it.
    assert_eq!(
        said(&mut p, Platform::Youtube, "AliceYT", "!points", now),
        vec![(Platform::Youtube, "@AliceYT has 640 points.".into())]
    );
    said(
        &mut p,
        Platform::Youtube,
        "AliceYT",
        "!give bob 40",
        now + MIN,
    );
    assert_eq!(p.balance(&tw("id-Alice")), 600);
    assert_eq!(p.balance(&yt("id-Bob")), 40);

    // Giving to your own other account is giving to yourself.
    seed(&mut p, &tw("id-Carol"), "Carol", 0);
    let r = said(
        &mut p,
        Platform::Youtube,
        "AliceYT",
        "!give alice 5",
        now + 2 * MIN,
    );
    assert!(
        r[0].1.contains("I don't know @alice"),
        "names are per platform: {r:?}"
    );
    let r = p.transfer(&yt("id-AliceYT"), &tw("id-Alice"), 5, "test", now);
    assert!(matches!(r, Err(PointsError::Invalid(_))), "{r:?}");

    // A plugin spending against the YouTube id takes from the shared wallet.
    let s = p
        .spend(
            &yt("id-AliceYT"),
            100,
            "plugin:spritewright",
            None,
            None,
            now,
        )
        .unwrap();
    assert_eq!(s.balance, 500);
    assert_eq!(s.entry.wallet, tw("id-Alice"));
    assert!(matches!(
        p.spend(
            &yt("id-AliceYT"),
            501,
            "plugin:spritewright",
            None,
            None,
            now
        ),
        Err(PointsError::Insufficient { balance: 500 })
    ));

    // A mod's `!addpoints` on YouTube lands on the shared wallet too.
    p.on_chat(
        &chat(
            Platform::Youtube,
            "Mod",
            "!addpoints aliceyt 10",
            &["moderator"],
        ),
        now,
    )
    .unwrap();
    assert_eq!(p.balance(&tw("id-Alice")), 510);
}

#[test]
fn a_linked_viewer_chatting_on_both_platforms_is_paid_one_minute_not_two() {
    let d = TempDir::new();
    let mut p = linked_alice(&d);
    let start = T0 + 10 * MIN;
    p.tick(start, true).unwrap();
    said(&mut p, Platform::Twitch, "Alice", "hi", start + 1_000);
    said(&mut p, Platform::Youtube, "AliceYT", "hi", start + 2_000);
    assert_eq!(p.tick(start + MIN, true).unwrap(), 1);
    assert_eq!(p.balance(&tw("id-Alice")), 150);
}

#[test]
fn a_link_code_runs_out_and_so_does_its_confirm() {
    let d = TempDir::new();
    let mut p = open(&d);
    let r = said(&mut p, Platform::Twitch, "Alice", "!link", T0);
    let code = code_in(&r[0].1);
    // Five minutes and a millisecond later, the code's gone.
    let r = said(
        &mut p,
        Platform::Youtube,
        "AliceYT",
        &format!("!link {code}"),
        T0 + 5 * MIN + 1,
    );
    assert!(r[0].1.contains("isn't one I know, or it ran out"), "{r:?}");
    assert_eq!(r.len(), 1, "nothing goes to Twitch");

    // A fresh code, claimed in time, but the confirm comes too late.
    let r = said(&mut p, Platform::Twitch, "Alice", "!link", T0 + 6 * MIN);
    let code = code_in(&r[0].1);
    said(
        &mut p,
        Platform::Youtube,
        "AliceYT",
        &format!("!link {code}"),
        T0 + 7 * MIN,
    );
    let r = said(
        &mut p,
        Platform::Twitch,
        "Alice",
        "!link confirm",
        T0 + 12 * MIN + 1,
    );
    assert!(r[0].1.contains("no link to confirm"), "{r:?}");
    assert_eq!(p.linked_to(&tw("id-Alice")), None);
    assert!(
        p.ledger(None, None, 100)
            .iter()
            .all(|e| e.reason != Reason::Link),
        "nothing written"
    );
}

#[test]
fn a_wrong_code_a_same_platform_code_and_a_second_claim_are_refused() {
    let d = TempDir::new();
    let mut p = open(&d);
    let r = said(&mut p, Platform::Twitch, "Alice", "!link", T0);
    let code = code_in(&r[0].1);

    // 0 and O aren't in the alphabet, so this is never a real code.
    let r = said(
        &mut p,
        Platform::Youtube,
        "Mallory",
        "!link 0O0O0O",
        T0 + 1_000,
    );
    assert!(r[0].1.contains("isn't one I know"), "{r:?}");

    // The code typed back on Twitch, by anyone, does nothing.
    let r = said(
        &mut p,
        Platform::Twitch,
        "Bob",
        &format!("!link {code}"),
        T0 + 1_000,
    );
    assert!(r[0].1.contains("in YouTube chat, not here"), "{r:?}");

    // First claim wins; a second account can't take it over.
    said(
        &mut p,
        Platform::Youtube,
        "AliceYT",
        &format!("!link {code}"),
        T0 + 2_000,
    );
    let r = said(
        &mut p,
        Platform::Youtube,
        "Mallory",
        &format!("!link {code}"),
        T0 + 40_000,
    );
    assert!(r[0].1.contains("used already"), "{r:?}");
    assert_eq!(r.len(), 1);

    // Only the asker can confirm: Bob's confirm finds nothing of his.
    let r = said(
        &mut p,
        Platform::Twitch,
        "Bob",
        "!link confirm",
        T0 + 40_000,
    );
    assert!(r[0].1.contains("no link to confirm"), "{r:?}");
    said(
        &mut p,
        Platform::Twitch,
        "Alice",
        "!link confirm",
        T0 + 3_000,
    );
    assert_eq!(p.linked_to(&tw("id-Alice")), Some(&yt("id-AliceYT")));
    assert_eq!(p.linked_to(&yt("id-Mallory")), None);
}

#[test]
fn an_account_links_once_until_it_unlinks() {
    let d = TempDir::new();
    let mut p = linked_alice(&d);
    let later = T0 + 10 * MIN;
    // Either side asking again is told it's linked.
    let r = said(&mut p, Platform::Twitch, "Alice", "!link", later);
    assert!(
        r[0].1.contains("already linked to @AliceYT on YouTube"),
        "{r:?}"
    );
    let r = said(&mut p, Platform::Youtube, "AliceYT", "!link", later);
    assert!(
        r[0].1.contains("already linked to @Alice on Twitch"),
        "{r:?}"
    );
    // A YouTube account claiming a code from a Twitch account that's linked: refused.
    seed(&mut p, &yt("id-Carol"), "Carol", 5);
    let r = p.link(&tw("id-Alice"), &yt("id-Carol"), "api", later);
    assert!(matches!(r, Err(PointsError::Link(_))), "{r:?}");
    let r = p.link(&tw("id-Bob"), &tw("id-Alice"), "api", later);
    assert!(
        matches!(r, Err(PointsError::Invalid(_))),
        "same platform: {r:?}"
    );
    assert_eq!(
        p.balance(&yt("id-Carol")),
        5,
        "a refused link moves nothing"
    );

    // `!unlink` from YouTube: the points stay on Twitch, YouTube starts over.
    let r = said(&mut p, Platform::Youtube, "AliceYT", "!unlink", later + MIN);
    assert!(r[0].1.contains("unlinked from @Alice on Twitch"), "{r:?}");
    assert_eq!(p.balance(&tw("id-Alice")), 140);
    assert_eq!(p.balance(&yt("id-AliceYT")), 0);
    let un: Vec<Entry> = p
        .ledger(None, None, 100)
        .into_iter()
        .filter(|e| e.reason == Reason::Unlink)
        .collect();
    assert_eq!(un.len(), 2);
    assert!(un.iter().all(|e| e.delta == 0));
    // A YouTube bonus now pays YouTube again.
    p.on_event(
        &event(EvPlatform::Youtube, Kind::Member, "m2", "AliceYT", None),
        later + 2 * MIN,
    )
    .unwrap();
    assert_eq!(p.balance(&yt("id-AliceYT")), 500);
    assert_eq!(p.balance(&tw("id-Alice")), 140);

    // Now the YouTube account can link with someone else.
    p.link(&tw("id-Carol2"), &yt("id-AliceYT"), "api", later + 3 * MIN)
        .unwrap();
    assert_eq!(p.balance(&tw("id-Carol2")), 500);
}

#[test]
fn only_mods_unlink_someone_else_and_link_can_be_turned_off() {
    let d = TempDir::new();
    let mut p = linked_alice(&d);
    let later = T0 + 10 * MIN;
    assert!(said(&mut p, Platform::Twitch, "Bob", "!unlink alice", later).is_empty());
    assert!(p.linked_to(&tw("id-Alice")).is_some());
    assert_eq!(
        modsay(&mut p, "Mod", "!unlink alice", later).as_deref(),
        Some("@Mod: @Alice is unlinked from @AliceYT on YouTube.")
    );
    assert!(p.linked_to(&tw("id-Alice")).is_none());
    assert_eq!(
        modsay(&mut p, "Mod", "!unlink alice", later + 1).as_deref(),
        Some("@Mod: @Alice isn't linked to another account.")
    );

    let d2 = TempDir::new();
    let mut off = Points::open(
        d2.ledger(),
        PointsConfig {
            enabled: true,
            link: false,
            ..PointsConfig::default()
        },
        Rates::default(),
    )
    .unwrap();
    assert!(said(&mut off, Platform::Twitch, "Alice", "!link", T0).is_empty());
}

#[test]
fn rolling_back_a_link_splits_the_wallet_as_it_came_in_and_ends_it() {
    let d = TempDir::new();
    let mut p = linked_alice(&d);
    let link_id = p
        .ledger(None, None, 100)
        .into_iter()
        .find(|e| e.reason == Reason::Link)
        .unwrap()
        .id;
    let r = p.rollback(link_id, "api", T0 + MIN).unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(p.balance(&tw("id-Alice")), 100);
    assert_eq!(p.balance(&yt("id-AliceYT")), 40);
    assert_eq!(p.linked_to(&tw("id-Alice")), None);
    assert_eq!(p.linked_to(&yt("id-AliceYT")), None);
    assert!(matches!(
        p.rollback(link_id, "api", T0 + MIN),
        Err(PointsError::AlreadyRolledBack(_))
    ));
    // And it stays split after a restart.
    drop(p);
    let p = open(&d);
    assert_eq!(p.linked_to(&yt("id-AliceYT")), None);
    assert_eq!(p.balance(&yt("id-AliceYT")), 40);
}

#[test]
fn rolling_back_a_link_after_spending_never_makes_points() {
    let d = TempDir::new();
    let mut p = linked_alice(&d);
    p.spend(&tw("id-Alice"), 120, "plugin:x", None, None, T0 + MIN)
        .unwrap();
    let link_id = p
        .ledger(None, None, 100)
        .into_iter()
        .find(|e| e.reason == Reason::Link)
        .unwrap()
        .id;
    let r = p.rollback(link_id, "api", T0 + 2 * MIN).unwrap();
    // 20 left; YouTube brought 40, gets back the 20 there is.
    assert_eq!(r[0].delta, -20);
    assert_eq!(r[1].delta, 20);
    assert_eq!(
        p.balance(&tw("id-Alice")) + p.balance(&yt("id-AliceYT")),
        20
    );
}

#[test]
fn an_ended_link_and_an_unlink_dont_roll_back_but_older_entries_follow_the_link() {
    let d = TempDir::new();
    let mut p = open(&d);
    p.on_event(
        &event(EvPlatform::Youtube, Kind::Member, "m1", "AliceYT", None),
        T0,
    )
    .unwrap();
    let bonus = p.ledger(None, None, 1)[0].id;
    seed(&mut p, &tw("id-Alice"), "Alice", 100);
    p.link(&tw("id-Alice"), &yt("id-AliceYT"), "api", T0)
        .unwrap();
    assert_eq!(p.balance(&tw("id-Alice")), 600);
    // A YouTube bonus from before the link comes back out of the shared wallet.
    let r = p.rollback(bonus, "api", T0 + MIN).unwrap();
    assert_eq!(r[0].wallet, tw("id-Alice"));
    assert_eq!(p.balance(&tw("id-Alice")), 100);

    let link_id = p
        .ledger(None, None, 100)
        .into_iter()
        .find(|e| e.reason == Reason::Link)
        .unwrap()
        .id;
    let un = p.unlink(&tw("id-Alice"), "api", T0 + 2 * MIN).unwrap();
    assert!(matches!(
        p.rollback(un[0].id, "api", T0 + 3 * MIN),
        Err(PointsError::Invalid(_))
    ));
    assert!(matches!(
        p.rollback(link_id, "api", T0 + 3 * MIN),
        Err(PointsError::Link(_))
    ));
    // Linking again makes a new link; the old link entry still can't roll back.
    p.link(&tw("id-Alice"), &yt("id-AliceYT"), "api", T0 + 4 * MIN)
        .unwrap();
    assert!(matches!(
        p.rollback(link_id, "api", T0 + 5 * MIN),
        Err(PointsError::Link(_))
    ));
}

#[test]
fn links_export_and_import_with_the_ledger() {
    let d = TempDir::new();
    let p = linked_alice(&d);
    let x = p.export();
    assert_eq!(p.links().len(), 1);
    let d2 = TempDir::new();
    let mut q = open(&d2);
    q.import(x, "api", T0).unwrap();
    assert_eq!(q.linked_to(&yt("id-AliceYT")), Some(&tw("id-Alice")));
    assert_eq!(q.balance(&yt("id-AliceYT")), 140);
    let l = &q.links()[0];
    assert_eq!(
        (l.home.user_id.as_str(), l.other.user_id.as_str()),
        ("id-Alice", "id-AliceYT")
    );
    assert_eq!(l.home.balance, 140);

    // A balances-only import skips the YouTube side's row: its points are on Twitch.
    let mut balances = q.export();
    balances.ledger.clear();
    for r in &mut balances.balances {
        r.balance = 7;
    }
    q.import(balances, "api", T0 + 1).unwrap();
    assert_eq!(q.balance(&tw("id-Alice")), 7);
}

// ---- leaderboard ----------------------------------------------------------------------

#[test]
fn the_leaderboard_orders_by_balance_then_platform_then_id_and_shows_a_link_once() {
    let d = TempDir::new();
    let mut p = open(&d);
    seed(&mut p, &tw("b"), "Bee", 50);
    seed(&mut p, &yt("a"), "Ay", 50);
    seed(&mut p, &tw("a"), "Tay", 50);
    seed(&mut p, &yt("big"), "Big", 300);
    seed(&mut p, &tw("zero"), "Zero", 0);
    // A linked pair: no Twitch name known, so it shows the YouTube one.
    seed(&mut p, &yt("linked-yt"), "Both", 100);
    p.link(&tw("linked-tw"), &yt("linked-yt"), "api", T0)
        .unwrap();
    seed(&mut p, &tw("linked-tw"), "", 20);

    let board = p.leaderboard(None, 10);
    let ids: Vec<(&str, u64)> = board
        .iter()
        .map(|r| (r.user_id.as_str(), r.balance))
        .collect();
    assert_eq!(
        ids,
        vec![
            ("big", 300),
            ("linked-tw", 120),
            ("a", 50), // twitch before youtube on a tie
            ("b", 50),
            ("a", 50),
        ]
    );
    assert_eq!(board[2].platform, Platform::Twitch);
    assert_eq!(board[4].platform, Platform::Youtube);
    assert_eq!(board[1].name.as_deref(), Some("Both"));
    assert_eq!(board[1].linked.as_ref().unwrap().user_id, "linked-yt");
    assert!(
        board
            .iter()
            .all(|r| r.user_id != "linked-yt" && r.user_id != "zero"),
        "the YouTube side and empty wallets stay off"
    );

    // Limit, and a per-platform board that counts a link as on both.
    assert_eq!(p.leaderboard(None, 2).len(), 2);
    let yt_board: Vec<String> = p
        .leaderboard(Some(Platform::Youtube), 10)
        .into_iter()
        .map(|r| r.user_id)
        .collect();
    assert_eq!(yt_board, vec!["big", "linked-tw", "a"]);
    let tw_board: Vec<String> = p
        .leaderboard(Some(Platform::Twitch), 10)
        .into_iter()
        .map(|r| r.user_id)
        .collect();
    assert_eq!(tw_board, vec!["linked-tw", "a", "b"]);
}

// ---- plugin awards --------------------------------------------------------------------

const GAME: &str = "plugin:spritewright";

#[test]
fn an_award_lands_in_the_ledger_with_the_plugin_and_its_reason() {
    let d = TempDir::new();
    let mut p = open(&d);
    seed(&mut p, &tw("id-Alice"), "Alice", 100);
    let a = p
        .award(&tw("id-Alice"), 250, GAME, "won the slime race", None, T0)
        .unwrap();
    assert!(!a.duplicate);
    assert_eq!(a.balance, 350);
    assert_eq!(a.entry.reason, Reason::Award);
    assert_eq!(a.entry.delta, 250);
    assert_eq!(a.entry.by, GAME);
    assert_eq!(a.entry.note.as_deref(), Some("won the slime race"));
    assert_eq!(p.balance(&tw("id-Alice")), 350);
    // It replays to the same balance.
    drop(p);
    let p = open(&d);
    assert_eq!(p.balance(&tw("id-Alice")), 350);
    assert_eq!(p.ledger(None, None, 1)[0].reason, Reason::Award);
}

#[test]
fn an_award_to_someone_new_makes_their_wallet() {
    let d = TempDir::new();
    let mut p = open(&d);
    assert_eq!(p.balances().len(), 0);
    let a = p
        .award(&yt("UCnew"), 40, GAME, "first quest", None, T0)
        .unwrap();
    assert_eq!(a.balance, 40);
    assert_eq!(p.balance(&yt("UCnew")), 40);
    assert_eq!(p.balances().len(), 1);
    // A later bonus lands in the same wallet.
    let follow = event(EvPlatform::Youtube, Kind::Follow, "yf1", "Newbie", None);
    let mut follow = follow;
    follow.user.id = Some("UCnew".into());
    p.on_event(&follow, T0 + 1).unwrap();
    assert_eq!(p.balance(&yt("UCnew")), 40 + PointsConfig::default().follow);
}

#[test]
fn an_award_to_a_linked_youtube_account_lands_in_the_home_wallet() {
    let d = TempDir::new();
    let mut p = linked_alice(&d);
    let a = p
        .award(&yt("id-AliceYT"), 60, GAME, "quest reward", None, T0 + MIN)
        .unwrap();
    assert_eq!(a.entry.wallet, tw("id-Alice"));
    assert_eq!(a.balance, 200);
    assert_eq!(p.balance(&yt("id-AliceYT")), 200);
    assert_eq!(
        p.book.balance(&yt("id-AliceYT")),
        0,
        "nothing on the YouTube side"
    );
}

#[test]
fn zero_negative_and_over_the_per_call_cap_are_refused() {
    let d = TempDir::new();
    let mut p = open(&d);
    let w = tw("id-Alice");
    let max = PointsConfig::default().award_max;
    for n in [0, max + 1, MAX_AMOUNT] {
        assert!(
            matches!(
                p.award(&w, n, GAME, "x", None, T0),
                Err(PointsError::Invalid(m)) if m.contains("award_max")
            ),
            "{n}"
        );
    }
    assert!(matches!(
        p.award(&w, 10, GAME, "  ", None, T0),
        Err(PointsError::Invalid(m)) if m.contains("reason")
    ));
    assert!(matches!(
        p.award(&w, 10, GAME, &"x".repeat(MAX_NOTE + 1), None, T0),
        Err(PointsError::Invalid(_))
    ));
    assert!(matches!(
        p.award(&tw(""), 10, GAME, "x", None, T0),
        Err(PointsError::Invalid(_))
    ));
    // Exactly the cap is fine.
    assert_eq!(p.award(&w, max, GAME, "x", None, T0).unwrap().balance, max);
    assert_eq!(
        p.ledger(None, None, 100).len(),
        1,
        "only the good one landed"
    );
}

#[test]
fn the_rolling_hourly_cap_is_per_plugin_and_ages_out() {
    let d = TempDir::new();
    let mut p = Points::open(
        d.ledger(),
        PointsConfig {
            award_max: 100,
            award_per_hour: 250,
            ..on()
        },
        Rates::default(),
    )
    .unwrap();
    let w = tw("id-Alice");
    p.award(&w, 100, GAME, "a", None, T0).unwrap();
    p.award(&w, 100, GAME, "b", None, T0 + 10 * MIN).unwrap();
    match p.award(&yt("UCbob"), 100, GAME, "c", None, T0 + 20 * MIN) {
        Err(PointsError::Cap {
            used: 200,
            cap: 250,
            left: 50,
            retry_in_ms,
            ..
        }) => assert_eq!(retry_in_ms, 40 * MIN),
        other => panic!("{other:?}"),
    }
    // What's left still goes out.
    p.award(&w, 50, GAME, "d", None, T0 + 20 * MIN).unwrap();
    assert!(matches!(
        p.award(&w, 1, GAME, "e", None, T0 + 30 * MIN),
        Err(PointsError::Cap { left: 0, .. })
    ));
    // Another plugin has its own cap.
    p.award(&w, 100, "plugin:questwright", "quest", None, T0 + 30 * MIN)
        .unwrap();
    // A rolled-back award still counts: the cap is about what the plugin tried to print.
    let last = p.ledger(None, None, 1)[0].id;
    p.rollback(last, "api", T0 + 31 * MIN).unwrap();
    assert_eq!(p.awarded("plugin:questwright", T0 + 31 * MIN).0, 100);
    // An hour after the first award, it's out of the window.
    let e = p
        .award(&w, 100, GAME, "f", None, T0 + 60 * MIN + 1)
        .unwrap();
    assert_eq!(e.balance, 100 + 100 + 50 + 100 + 100 - 100);
    // And it survives a restart: the cap is read from the ledger.
    drop(p);
    let mut p = Points::open(
        d.ledger(),
        PointsConfig {
            award_max: 100,
            award_per_hour: 250,
            ..on()
        },
        Rates::default(),
    )
    .unwrap();
    assert!(matches!(
        p.award(&w, 100, GAME, "g", None, T0 + 60 * MIN + 2),
        Err(PointsError::Cap { used: 250, .. })
    ));
}

#[test]
fn awards_are_off_while_points_are_or_a_cap_is_zero() {
    let d = TempDir::new();
    let mut p = Points::open(d.ledger(), PointsConfig::default(), Rates::default()).unwrap();
    assert!(matches!(
        p.award(&tw("id-Alice"), 10, GAME, "x", None, T0),
        Err(PointsError::Off(_))
    ));
    assert!(!d.ledger().exists(), "nothing written while off");
    for c in [
        PointsConfig {
            award_max: 0,
            ..on()
        },
        PointsConfig {
            award_per_hour: 0,
            ..on()
        },
    ] {
        let d = TempDir::new();
        let mut p = Points::open(d.ledger(), c, Rates::default()).unwrap();
        assert!(matches!(
            p.award(&tw("id-Alice"), 10, GAME, "x", None, T0),
            Err(PointsError::Off(m)) if m.contains("awards are off")
        ));
    }
    let t: toml::Table = "[points]\nenabled = true\naward_max = 50\naward_per_hour = 500\n"
        .parse()
        .unwrap();
    let (c, problems) = PointsConfig::from_config(&t);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!((c.award_max, c.award_per_hour), (50, 500));
    let (c, problems) = PointsConfig::from_config(
        &"[points]\nenabled = true\naward_max = 2000000\n"
            .parse()
            .unwrap(),
    );
    assert!(!c.enabled && problems.len() == 1);
}

#[test]
fn an_award_retried_with_its_ref_pays_once() {
    let d = TempDir::new();
    let mut p = open(&d);
    let w = tw("id-Alice");
    let a = p
        .award(&w, 30, GAME, "round 4", Some("round-4"), T0)
        .unwrap();
    let b = p
        .award(&w, 30, GAME, "round 4", Some("round-4"), T0 + 1)
        .unwrap();
    assert!(b.duplicate);
    assert_eq!((b.entry.id, b.balance), (a.entry.id, 30));
    assert_eq!(
        a.entry.key.as_deref(),
        Some("award:plugin:spritewright:round-4")
    );
    // The same ref from another plugin is its own award.
    let c = p
        .award(&w, 30, "plugin:questwright", "q", Some("round-4"), T0 + 2)
        .unwrap();
    assert!(!c.duplicate);
    assert_eq!(p.balance(&w), 60);
}

#[test]
fn an_award_rolls_back_once_and_never_below_zero() {
    let d = TempDir::new();
    let mut p = open(&d);
    let w = tw("id-Alice");
    let a = p.award(&w, 500, GAME, "bug", None, T0).unwrap();
    p.spend(&w, 200, "plugin:shop", None, None, T0 + 1).unwrap();
    let back = p.rollback(a.entry.id, "api", T0 + 2).unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].undoes, Some(a.entry.id));
    assert_eq!(back[0].delta, -300, "only what's left comes back");
    assert_eq!(p.balance(&w), 0);
    assert!(matches!(
        p.rollback(a.entry.id, "api", T0 + 3),
        Err(PointsError::AlreadyRolledBack(_))
    ));

    // Linked: an award to the YouTube side rolls back out of the shared wallet.
    let d = TempDir::new();
    let mut p = linked_alice(&d);
    let a = p
        .award(&yt("id-AliceYT"), 70, GAME, "quest", None, T0 + MIN)
        .unwrap();
    assert_eq!(p.balance(&tw("id-Alice")), 210);
    let back = p.rollback(a.entry.id, "api", T0 + 2 * MIN).unwrap();
    assert_eq!(back[0].wallet, tw("id-Alice"));
    assert_eq!(p.balance(&tw("id-Alice")), 140);
}
