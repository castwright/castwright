// SPDX-License-Identifier: AGPL-3.0-or-later
//! VOD chapters after a stop that kept the broadcast (#688), from timeline fixtures: one per
//! case, each a stream with a mid-stream stop and restart. The chapter text is checked per
//! platform and per VOD.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use castwright_core::recap::{
    Basis, Gap, Inputs, Point, Recap, Recaps, Rules, Source, Timeline, Vod, VodInputs, VodPosition,
    VodRules, split,
};
use castwright_core::stream_events::{Platform, Store};

/// A 20 s stop; the go-live after it reuses the YouTube broadcast.
const SAME: u64 = 1765100000000;
/// A 5 min stop; the old YouTube broadcast was ended, so the go-live made a new one.
const NEW: u64 = 1765200000000;
/// A 5 min stop; the YouTube broadcast kept and reused (its id read once, before the stop).
const LONG: u64 = 1765300000000;

struct TempDir(PathBuf);
impl TempDir {
    /// Unique per call: tests run in parallel and read the same fixtures.
    fn new(name: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d =
            std::env::temp_dir().join(format!("cw-recap-vods-{name}-{}-{n}", std::process::id()));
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

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/recap")
}

/// The fixture timeline for stream `session`, read back the way the engine reads it.
fn timeline(session: u64) -> Timeline {
    let dir = TempDir::new(&session.to_string());
    let recaps = Recaps::open(dir.0.join("recaps")).unwrap();
    let name = format!("{session}.timeline.jsonl");
    std::fs::copy(fixtures().join(&name), recaps.dir().join(&name)).unwrap();
    recaps.timeline(session)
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

fn marker(session: u64, at_s: u64, title: &str) -> Point {
    Point {
        at_ms: session + at_s * 1000,
        title: title.into(),
        source: Source::Marker,
    }
}

fn vods(session: u64, markers: &[Point], vod_rules: &VodRules, twitch: &[VodPosition]) -> Vec<Vod> {
    let t = timeline(session);
    let rules = Rules::default();
    let mut points = t.scene_points(&scene_names(), &rules);
    points.extend(markers.iter().cloned());
    split(VodInputs {
        timeline: &t,
        started_ms: t.started_ms().unwrap(),
        end_ms: t.ended_ms().unwrap(),
        points: &points,
        rules: &rules,
        vod_rules,
        twitch_positions: twitch,
    })
}

fn of(v: &[Vod], platform: Platform) -> Vec<&Vod> {
    v.iter().filter(|v| v.platform == platform).collect()
}

#[test]
fn a_short_stop_keeps_one_vod_each_youtube_counting_the_gap_and_twitch_cutting_it() {
    let found = [marker(SAME, 30 * 60, "Found the bad cap")];
    let v = vods(SAME, &found, &VodRules::default(), &[]);

    let yt = of(&v, Platform::Youtube);
    assert_eq!(yt.len(), 1);
    assert_eq!(yt[0].video_ids, ["yt-one"]);
    assert_eq!(
        yt[0].text,
        "0:00 Bench\n10:00 Scope\n30:00 Found the bad cap\n40:00 Outro"
    );
    assert!(yt[0].youtube_ok);
    assert_eq!(yt[0].duration_secs, 45 * 60);
    assert_eq!(yt[0].gaps.len(), 1);
    assert_eq!(
        (
            yt[0].gaps[0].counted,
            yt[0].gaps[0].basis,
            yt[0].gaps[0].off_secs
        ),
        (Gap::Kept, Basis::Assumed, 20)
    );
    assert!(
        yt[0].chapter_notes.iter().any(|n| n.contains("20:20")),
        "{:?}",
        yt[0].chapter_notes
    );

    // Twitch's VOD holds only what was streamed: everything after the restart is 20 s earlier.
    let tw = of(&v, Platform::Twitch);
    assert_eq!(tw.len(), 1);
    assert_eq!(
        tw[0].text,
        "0:00 Bench\n10:00 Scope\n29:40 Found the bad cap\n39:40 Outro"
    );
    assert_eq!(tw[0].duration_secs, 45 * 60 - 20);
    assert_eq!(tw[0].gaps[0].counted, Gap::Cut);
}

#[test]
fn youtube_gaps_cut_moves_youtube_chapters_after_the_restart() {
    let found = [marker(SAME, 30 * 60, "Found the bad cap")];
    let rules = VodRules {
        youtube_gaps: Gap::Cut,
        ..VodRules::default()
    };
    let v = vods(SAME, &found, &rules, &[]);
    assert_eq!(
        of(&v, Platform::Youtube)[0].text,
        "0:00 Bench\n10:00 Scope\n29:40 Found the bad cap\n39:40 Outro"
    );
}

#[test]
fn a_twitch_marker_position_says_the_gap_was_kept() {
    let found = [marker(SAME, 30 * 60, "Found the bad cap")];
    // Twitch put the marker at 30:00 in its VOD: wall time, so the gap is in it.
    let pos = [VodPosition {
        at_ms: SAME + 30 * 60 * 1000,
        position_s: 30 * 60,
    }];
    let v = vods(SAME, &found, &VodRules::default(), &pos);
    let tw = of(&v, Platform::Twitch);
    assert_eq!(tw.len(), 1);
    assert_eq!(
        tw[0].text,
        "0:00 Bench\n10:00 Scope\n30:00 Found the bad cap\n40:00 Outro"
    );
    assert_eq!(
        (tw[0].gaps[0].counted, tw[0].gaps[0].basis),
        (Gap::Kept, Basis::Measured)
    );
}

#[test]
fn a_new_broadcast_after_the_stop_gets_its_own_chapters_from_zero() {
    let smoke = [marker(NEW, 40 * 60, "Smoke test")];
    let v = vods(NEW, &smoke, &VodRules::default(), &[]);

    let yt = of(&v, Platform::Youtube);
    assert_eq!(yt.len(), 2);
    assert_eq!((yt[0].part, yt[1].part), (1, 2));
    assert_eq!(yt[0].video_ids, ["yt-first"]);
    assert_eq!(yt[0].text, "0:00 Bench\n10:00 Scope\n15:00 Overhead");
    assert_eq!(yt[0].duration_secs, 20 * 60);
    // The scene switched to while off air is superseded by the one the go-live recorded.
    assert_eq!(yt[1].video_ids, ["yt-second"]);
    assert_eq!(yt[1].started_ms, NEW + 25 * 60 * 1000);
    assert_eq!(
        yt[1].text,
        "0:00 Bench\n10:00 Scope\n15:00 Smoke test\n20:00 Outro"
    );
    // YouTube's rules hold for each list on its own.
    assert!(
        yt.iter()
            .all(|v| v.youtube_ok && v.chapters[0].at_secs == 0)
    );
    assert!(yt.iter().all(|v| v.gaps.is_empty()));

    // Five minutes is past Twitch's reconnect window: a new Twitch VOD too.
    let tw = of(&v, Platform::Twitch);
    assert_eq!(tw.len(), 2);
    assert_eq!(tw[0].text, yt[0].text);
    assert_eq!(tw[1].text, yt[1].text);
    assert!(tw[1].chapter_notes[0].contains("VOD 2 of 2"));
}

#[test]
fn a_long_stop_on_a_kept_broadcast_is_one_youtube_vod_and_two_twitch_ones() {
    let cap = [marker(LONG, 30 * 60, "Cap swap")];
    let v = vods(LONG, &cap, &VodRules::default(), &[]);

    let yt = of(&v, Platform::Youtube);
    assert_eq!(yt.len(), 1);
    assert_eq!(yt[0].video_ids, ["yt-kept"]);
    assert_eq!(
        yt[0].text,
        "0:00 Bench\n10:00 Scope\n25:00 Bench\n30:00 Cap swap\n35:00 Outro"
    );
    // The VOD ends at the last stop, not at the end that came a minute later.
    assert_eq!(yt[0].duration_secs, 40 * 60);

    // No marker position from Twitch, and longer than `twitch_new_vod_secs`: assumed new.
    let tw = of(&v, Platform::Twitch);
    assert_eq!(tw.len(), 2);
    assert_eq!(tw[0].text, "0:00 Bench\n10:00 Scope");
    assert_eq!(tw[1].text, "0:00 Bench\n5:00 Cap swap\n10:00 Outro");
    // Two chapters isn't enough for YouTube's rules, and the list says so.
    assert!(!tw[0].youtube_ok);
    assert!(tw[0].chapter_notes.iter().any(|n| n.contains("at least 3")));
}

#[test]
fn twitch_marker_positions_say_whether_a_long_stop_split_the_vod() {
    let cap = [marker(LONG, 30 * 60, "Cap swap")];
    let at_ms = LONG + 30 * 60 * 1000;

    // 25:00 into one VOD: 20 min before the stop and 5 after the restart, the gap cut.
    let same = vods(
        LONG,
        &cap,
        &VodRules::default(),
        &[VodPosition {
            at_ms,
            position_s: 25 * 60,
        }],
    );
    let tw = of(&same, Platform::Twitch);
    assert_eq!(tw.len(), 1);
    assert_eq!(
        tw[0].text,
        "0:00 Bench\n10:00 Scope\n20:00 Bench\n25:00 Cap swap\n30:00 Outro"
    );
    assert_eq!(
        (tw[0].gaps[0].counted, tw[0].gaps[0].basis),
        (Gap::Cut, Basis::Measured)
    );

    // 5:02: Twitch started a new VOD at the restart, whatever the rule says.
    let rules = VodRules {
        twitch_new_vod_secs: 3600,
        ..VodRules::default()
    };
    let split_vod = vods(
        LONG,
        &cap,
        &rules,
        &[VodPosition {
            at_ms,
            position_s: 5 * 60 + 2,
        }],
    );
    assert_eq!(of(&split_vod, Platform::Twitch).len(), 2);

    // Without a position, a long enough threshold keeps one VOD with the gap cut.
    let assumed = vods(LONG, &cap, &rules, &[]);
    let tw = of(&assumed, Platform::Twitch);
    assert_eq!(tw.len(), 1);
    assert_eq!(
        (tw[0].gaps[0].counted, tw[0].gaps[0].basis),
        (Gap::Cut, Basis::Assumed)
    );
}

#[test]
fn the_vod_rules_come_from_the_config() {
    let (r, problems) = VodRules::from_config(
        &toml::from_str(
            "[recap]\nyoutube_gaps = \"cut\"\ntwitch_gaps = \"kept\"\ntwitch_new_vod_secs = 120",
        )
        .unwrap(),
    );
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(
        r,
        VodRules {
            youtube_gaps: Gap::Cut,
            twitch_gaps: Gap::Kept,
            twitch_new_vod_secs: 120,
        }
    );
    let (r, problems) = VodRules::from_config(
        &toml::from_str("[recap]\nyoutube_gaps = \"new\"\ntwitch_new_vod_secs = -1").unwrap(),
    );
    assert_eq!(r, VodRules::default());
    assert_eq!(problems.len(), 2, "{problems:?}");
}

#[test]
fn a_recap_with_two_youtube_vods_posts_each_its_own_chapters() {
    let dir = TempDir::new("compose");
    let events = dir.0.join("events");
    std::fs::create_dir_all(&events).unwrap();
    let name = "1765051200000.jsonl";
    std::fs::copy(fixtures().join(name), events.join(name)).unwrap();
    let store = Store::open(events).unwrap();
    let t = timeline(NEW);
    let names = scene_names();
    let r = Recap::compose(
        Inputs {
            session: store.session().unwrap(),
            timeline: &t,
            goals: Vec::new(),
            markers: vec![marker(NEW, 40 * 60, "Smoke test")],
            tracks: Vec::new(),
            chatters: None,
            scene_names: &names,
            rules: &Rules::default(),
            now_ms: 0,
            vod_rules: &VodRules::default(),
            twitch_positions: Vec::new(),
        },
        None,
    );
    assert_eq!(r.youtube_videos, ["yt-first", "yt-second"]);
    assert_eq!(r.vods.len(), 4);
    // The recap's own chapters and the YouTube draft are the first VOD's.
    assert_eq!(r.drafts.youtube, "0:00 Bench\n10:00 Scope\n15:00 Overhead");
    assert!(r.youtube_ok);
    assert_eq!(r.youtube_text_for("yt-first").unwrap(), r.drafts.youtube);
    assert_eq!(
        r.youtube_text_for("yt-second").unwrap(),
        "0:00 Bench\n10:00 Scope\n15:00 Smoke test\n20:00 Outro"
    );
    // A video the recap doesn't know gets the draft.
    assert_eq!(r.youtube_text_for("other").unwrap(), r.drafts.youtube);
}
