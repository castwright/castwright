// SPDX-License-Identifier: AGPL-3.0-or-later
//! The recap (#688) from fixture files: a stream's events as the store keeps them on disk,
//! and its timeline. Totals, names and the rules they follow; chapters from the scene
//! changes and markers; the drafts; and a saved recap read back.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use castwright_core::recap::{
    BLOCK_END, BLOCK_START, Edits, Inputs, Mark, Point, Recap, Recaps, Rules, Source, Summary,
    VodRules, parse_chapters, set_block,
};
use castwright_core::stream_events::{Platform, Store};

const SESSION: u64 = 1765051200000;

struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("cw-recap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/recap")
        .join(name)
}

/// The fixture stream, replayed by a store as on an engine start (still open: no close line).
fn store(dir: &TempDir) -> Store {
    let events = dir.0.join("events");
    std::fs::create_dir_all(&events).unwrap();
    let name = format!("{SESSION}.jsonl");
    std::fs::copy(fixture(&name), events.join(&name)).unwrap();
    Store::open(events).unwrap()
}

fn names(n: &[castwright_core::credits::Name]) -> Vec<&str> {
    n.iter().map(|n| n.display.as_str()).collect()
}

#[test]
fn totals_and_names_from_the_event_fixture() {
    let dir = TempDir::new("totals");
    let store = store(&dir);
    let s = Summary::of(store.session().unwrap());

    // A redelivered follow counts once; a test follow never.
    assert_eq!(s.followers.count, 2);
    assert_eq!(names(&s.followers.names), ["Pat", "Sam"]);
    // A gifted sub is the gifter's, not a new sub; a Patreon pledge is a patron.
    assert_eq!(s.subs.count, 2);
    assert_eq!(names(&s.subs.names), ["Pat", "Ana"]);
    assert_eq!(s.patrons.count, 1);
    assert_eq!(names(&s.patrons.names), ["Lee"]);
    let gifters: Vec<(&str, u64)> = s
        .gifters
        .iter()
        .map(|g| (g.display.as_str(), g.count))
        .collect();
    assert_eq!(gifters, [("Kai", 3), ("Anonymous", 2)]);
    assert_eq!(s.cheers.bits, 500);
    assert_eq!(names(&s.cheers.names), ["Sam"]);
    assert_eq!(s.raiders.len(), 1);
    assert_eq!(
        (s.raiders[0].from.as_str(), s.raiders[0].viewers),
        ("FixItFelix", 34)
    );

    // Tips by platform. A removed user's money stays (it was real), their name goes; a
    // refund and a merch purchase aren't tips.
    let platforms: Vec<Platform> = s.tips.iter().map(|t| t.platform).collect();
    assert_eq!(platforms, [Platform::Youtube, Platform::External]);
    let yt = &s.tips[0];
    assert_eq!(yt.count, 2);
    assert_eq!(yt.money.get("USD"), Some(&7_000_000));
    assert_eq!(names(&yt.names), ["Bo"]);
    let ext = &s.tips[1];
    assert_eq!(ext.count, 1);
    assert_eq!(ext.money.get("CAD"), Some(&10_000_000));
    assert_eq!(names(&ext.names), ["Dee"]);
}

fn timeline(dir: &TempDir) -> (Recaps, castwright_core::recap::Timeline) {
    let recaps = Recaps::open(dir.0.join("recaps")).unwrap();
    let name = format!("{SESSION}.timeline.jsonl");
    std::fs::copy(fixture(&name), recaps.dir().join(&name)).unwrap();
    let t = recaps.timeline(SESSION);
    (recaps, t)
}

fn scene_names() -> BTreeMap<String, String> {
    [
        ("starting", "Starting soon"),
        ("bench", "Bench"),
        ("overhead", "Overhead"),
        ("scope", "Scope"),
        ("outro", "Outro"),
    ]
    .into_iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect()
}

#[test]
fn a_recap_from_the_fixtures_has_youtube_ready_chapters_and_drafts() {
    let dir = TempDir::new("compose");
    let store = store(&dir);
    let (recaps, t) = timeline(&dir);
    let names = scene_names();
    let rules = Rules::default();
    let marker = Point {
        // 1:00:00 into the VOD.
        at_ms: 1765051205000 + 3_600_000,
        title: "Found the bad cap".into(),
        source: Source::Marker,
    };
    let r = Recap::compose(
        Inputs {
            session: store.session().unwrap(),
            timeline: &t,
            goals: Vec::new(),
            markers: vec![marker],
            tracks: Vec::new(),
            scene_names: &names,
            rules: &rules,
            now_ms: 0,
            vod_rules: &VodRules::default(),
            twitch_positions: Vec::new(),
        },
        None,
    );
    assert!(!r.live);
    assert_eq!(r.duration_secs, 5095);
    assert_eq!(r.youtube_videos, ["vod123"]);
    assert_eq!(r.not_recorded, ["top_chatters"]);
    assert!(r.youtube_ok, "{:?}", r.chapter_notes);
    // Starting soon (85 s) stays; the auto switches are camera work; the 20 s overhead hop
    // folds into the bench; the marker is its own chapter.
    assert_eq!(
        r.drafts.youtube,
        "0:00 Starting soon\n1:25 Bench\n34:55 Scope\n1:00:00 Found the bad cap\n1:19:55 Outro"
    );
    parse_chapters(&r.drafts.youtube).expect("YouTube takes it");
    assert!(r.drafts.twitch.chars().count() <= castwright_core::recap::TWITCH_MAX);
    assert!(r.drafts.twitch.starts_with("Stream recap: 1h 24m live"));
    assert!(r.drafts.twitch.contains("raided by FixItFelix (34)"));
    assert!(r.drafts.discord.contains("Tips on YouTube: 7.00 USD — Bo"));
    assert!(
        r.drafts
            .discord
            .contains("**Chapters**\n0:00 Starting soon")
    );

    // Saved, edited and read back; the edit survives a recompose.
    recaps.save(&r).unwrap();
    let mut saved = recaps.load(SESSION).unwrap();
    assert_eq!(saved, r);
    let generated = saved.generated();
    saved.edit(
        Edits {
            twitch: Some("GG, thanks all".into()),
            ..Edits::default()
        },
        &[],
        generated.clone(),
    );
    assert_eq!(saved.drafts.twitch, "GG, thanks all");
    assert_eq!(saved.edits.names(), ["twitch"]);
    let again = Recap::compose(
        Inputs {
            session: store.session().unwrap(),
            timeline: &t,
            goals: Vec::new(),
            markers: Vec::new(),
            tracks: Vec::new(),
            scene_names: &names,
            rules: &rules,
            now_ms: 0,
            vod_rules: &VodRules::default(),
            twitch_positions: Vec::new(),
        },
        Some(&saved),
    );
    assert_eq!(again.drafts.twitch, "GG, thanks all");
    saved.edit(Edits::default(), &["twitch".into()], generated.clone());
    assert_eq!(saved.drafts.twitch, generated.twitch);
    assert_eq!(recaps.list().len(), 1);
}

#[test]
fn the_youtube_draft_round_trips_through_a_description() {
    let dir = TempDir::new("block");
    let store = store(&dir);
    let (_recaps, t) = timeline(&dir);
    let names = scene_names();
    let r = Recap::compose(
        Inputs {
            session: store.session().unwrap(),
            timeline: &t,
            goals: Vec::new(),
            markers: Vec::new(),
            tracks: Vec::new(),
            scene_names: &names,
            rules: &Rules::default(),
            now_ms: 0,
            vod_rules: &VodRules::default(),
            twitch_positions: Vec::new(),
        },
        None,
    );
    let desc = "Restoring a Marantz 2230.\n\nParts list in the pinned comment.";
    let with = set_block(desc, Some(&r.drafts.youtube)).unwrap();
    assert!(with.contains(&format!("{BLOCK_START}\n0:00 Starting soon")));
    assert!(with.ends_with(BLOCK_END));
    assert_eq!(set_block(&with, Some(&r.drafts.youtube)).unwrap(), with);
    assert_eq!(set_block(&with, None).unwrap(), desc);
}

#[test]
fn a_live_recap_runs_to_now_and_a_go_live_after_a_stop_continues() {
    let dir = TempDir::new("live");
    let store = store(&dir);
    let recaps = Recaps::open(dir.0.join("recaps")).unwrap();
    for m in [
        Mark::Live {
            at_ms: SESSION,
            scene: Some("bench".into()),
        },
        Mark::Off {
            at_ms: SESSION + 60_000,
        },
        Mark::Live {
            at_ms: SESSION + 120_000,
            scene: Some("scope".into()),
        },
    ] {
        recaps.mark(SESSION, &m).unwrap();
    }
    let t = recaps.timeline(SESSION);
    let r = Recap::compose(
        Inputs {
            session: store.session().unwrap(),
            timeline: &t,
            goals: Vec::new(),
            markers: Vec::new(),
            tracks: Vec::new(),
            scene_names: &scene_names(),
            rules: &Rules::default(),
            now_ms: SESSION + 600_000,
            vod_rules: &VodRules::default(),
            twitch_positions: Vec::new(),
        },
        None,
    );
    assert!(r.live);
    assert_eq!(r.started_ms, SESSION);
    assert_eq!(r.duration_secs, 600);
    let titles: Vec<&str> = r.chapters.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles, ["Bench", "Scope"]);
    assert!(!r.youtube_ok);
    assert!(r.drafts.youtube.is_empty());
}
