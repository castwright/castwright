// SPDX-License-Identifier: AGPL-3.0-or-later
use super::*;

fn extra(s: &str) -> toml::Table {
    toml::from_str(s).unwrap()
}

fn dest(site: Site) -> Destination {
    Destination {
        id: "d".into(),
        site,
        enabled: true,
        privacy: site.default_privacy(),
        title: "{title}".into(),
        description: "{chapters}".into(),
        tags: Vec::new(),
        audio_only: site.audio_only(),
        trim: Trim::Stream,
    }
}

#[test]
fn destinations_take_their_sites_defaults() {
    let (d, problems) = destinations(&extra(
        r#"
        [[upload]]
        id = "yt"
        site = "youtube"

        [[upload]]
        id = "sc"
        site = "soundcloud"
        privacy = "public"
        tags = ["dj set", " ", "house"]

        [[upload]]
        id = "mc"
        site = "mixcloud"
        enabled = false
        title = "{title} – {date}"
        "#,
    ));
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(d.len(), 3);
    assert_eq!(d[0].privacy, Privacy::Private);
    assert!(!d[0].audio_only && d[0].enabled);
    assert_eq!(d[0].title, "{title} ({date})");
    assert_eq!(d[0].description, "{chapters}");
    assert_eq!(d[1].privacy, Privacy::Public);
    assert!(d[1].audio_only);
    assert_eq!(d[1].tags, ["dj set", "house"]);
    assert_eq!(d[2].privacy, Privacy::Unlisted);
    assert!(!d[2].enabled);
}

#[test]
fn bad_destinations_are_left_out_and_said_why() {
    let (d, problems) = destinations(&extra(
        r#"
        [[upload]]
        id = "a"
        site = "vimeo"

        [[upload]]
        id = "b"
        site = "soundcloud"
        privacy = "unlisted"

        [[upload]]
        id = "c"
        site = "youtube"
        audio_only = true

        [[upload]]
        id = "d"
        site = "mixcloud"
        description = "{chapters} {nope}"

        [[upload]]
        id = "ok"
        site = "youtube"

        [[upload]]
        id = "ok"
        site = "youtube"

        [[upload]]
        id = "e"
        site = "mixcloud"
        tags = ["1", "2", "3", "4", "5", "6"]

        [[upload]]
        id = "f"
        site = "youtube"
        colour = "red"
        "#,
    ));
    assert_eq!(d.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["ok"]);
    let all = problems.join("\n");
    assert!(all.contains("not `vimeo`"), "{all}");
    assert!(
        all.contains("soundcloud takes privacy public or private, not `unlisted`"),
        "{all}"
    );
    assert!(all.contains("audio_only can't be true"), "{all}");
    assert!(all.contains("no placeholder `{nope}`"), "{all}");
    assert!(all.contains("another [[upload]] has this id"), "{all}");
    assert!(all.contains("at most 5 tags"), "{all}");
    assert!(all.contains("colour"), "{all}");
    assert_eq!(problems.len(), 7, "{problems:#?}");
}

#[test]
fn templates_fill_known_placeholders_and_keep_escaped_braces() {
    let f = Fill {
        title: "Friday set".into(),
        date: "2026-12-20".into(),
        ..Default::default()
    };
    assert_eq!(
        fill("{title} ({date}) {{live}}", &f),
        "Friday set (2026-12-20) {live}"
    );
    assert_eq!(fill("{duration}", &f), "");
    assert!(check_template("{title").is_err());
    assert!(check_template("a } b").is_err());
    assert!(check_template("{TITLE}").is_err());
    assert!(check_template("{{}}").is_ok());
}

#[test]
fn youtube_limits_are_applied_after_filling() {
    let m = fit(
        Site::Youtube,
        Meta {
            title: format!("<b>{}</b>", "x".repeat(200)),
            description: format!("{}\n{}", "a".repeat(4990), "b".repeat(100)),
            tags: vec![
                "x".repeat(300),
                "y y".repeat(70),
                "<bad>".into(),
                "z".repeat(10),
            ],
        },
    );
    assert_eq!(m.title.chars().count(), 100);
    assert!(m.title.starts_with("‹b›"));
    // Cut at the last whole line.
    assert_eq!(m.description, "a".repeat(4990));
    // 300 + (1 + 210 + 2) = 513 > 500: the second goes, the third is refused, the last fits.
    assert_eq!(m.tags, vec!["x".repeat(300), "z".repeat(10)]);
    let mc = fit(
        Site::Mixcloud,
        Meta {
            title: "t".into(),
            description: "word ".repeat(400),
            tags: (0..8).map(|i| i.to_string()).collect(),
        },
    );
    assert!(mc.description.chars().count() <= 1000);
    assert_eq!(mc.tags.len(), 5);
}

fn seg(path: &str, start_ms: u64, duration_ms: u64, offset_ms: u64) -> Segment {
    Segment {
        path: PathBuf::from(path),
        start_ms,
        duration_ms,
        offset_ms,
    }
}

const H: u64 = 3_600_000;

#[test]
fn the_files_holding_the_stream_go_up_whole_and_in_order() {
    // An older recording, then this stream's: two hour files, the second paused 60 s in.
    let segments = vec![
        seg("/r/castwright-20261219-180000-000.mkv", 0, H, 0),
        seg("/r/castwright-20261220-190000-000.mkv", 10 * H, H, 0),
        seg("/r/castwright-20261220-190000-001.mkv", 11 * H, 60_000, 0),
        seg(
            "/r/castwright-20261220-190000-001.mkv",
            11 * H + 120_000,
            1_000_000,
            60_000,
        ),
    ];
    let r = Recording::covering(&segments, 10 * H + 5 * 60_000, 11 * H + 500_000).unwrap();
    assert_eq!(
        r.files,
        [
            PathBuf::from("/r/castwright-20261220-190000-000.mkv"),
            PathBuf::from("/r/castwright-20261220-190000-001.mkv"),
        ]
    );
    assert_eq!(r.start_ms(), 10 * H);
    assert_eq!(r.len_ms(), H + 60_000 + 1_000_000);
    assert_eq!(r.offset_ms(10 * H + 1000), Some(1000));
    // In the pause: what comes after it.
    assert_eq!(r.offset_ms(11 * H + 90_000), Some(H + 60_000));
    assert_eq!(r.offset_ms(11 * H + 130_000), Some(H + 70_000));
    assert_eq!(r.offset_ms(20 * H), None);
    assert!(Recording::covering(&segments, 5 * H, 6 * H).is_none());
}

#[test]
fn chapters_and_tracks_are_timed_in_the_upload() {
    let rec = Recording {
        files: vec![PathBuf::from("/r/castwright-20261220-190000-000.mkv")],
        // The recording started two minutes before the stream.
        stretches: vec![Stretch {
            start_ms: 1_000_000,
            duration_ms: H,
        }],
        cut: None,
    };
    let info = StreamInfo {
        title: Some("Friday <set>".into()),
        chapters: vec![
            Mark {
                at_ms: 1_120_000,
                title: "Intro".into(),
            },
            Mark {
                at_ms: 1_720_000,
                title: "Bench".into(),
            },
        ],
        tracks: vec![
            Track {
                at_ms: 900_000,
                artist: Some("A".into()),
                title: Some("One".into()),
            },
            Track {
                at_ms: 1_300_000,
                artist: None,
                title: Some("Two".into()),
            },
        ],
    };
    let mut d = dest(Site::Youtube);
    d.title = "{title} {date} {time}".into();
    d.description = "{chapters}\n\n{tracklist}\n{duration}".into();
    let r = render(&d, &info, Some(&rec), 1_120_000);
    assert_eq!(r.meta.title, "Friday ‹set› 2026-12-20 19:00");
    assert_eq!(
        r.meta.description,
        "0:00 Start\n2:00 Intro\n12:00 Bench\n\n0:00 A – One\n5:00 Two\n1h"
    );
    assert_eq!(
        r.sections,
        [
            Section::Track {
                start_secs: 0,
                artist: Some("A".into()),
                song: "One".into()
            },
            Section::Track {
                start_secs: 300,
                artist: None,
                song: "Two".into()
            },
        ]
    );
    // No tracklist: Mixcloud gets the chapters; a first chapter under 10 s moves to 0:00.
    let rec2 = Recording {
        stretches: vec![Stretch {
            start_ms: 1_115_000,
            duration_ms: H,
        }],
        ..rec
    };
    let no_tracks = StreamInfo {
        tracks: Vec::new(),
        title: None,
        ..info
    };
    let r = render(&dest(Site::Mixcloud), &no_tracks, Some(&rec2), 1_120_000);
    assert_eq!(r.meta.title, "Stream");
    assert_eq!(
        r.sections[0],
        Section::Chapter {
            start_secs: 0,
            title: "Intro".into()
        }
    );
}

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!(
            "cw-core-uploads-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_queue_survives_a_restart_and_puts_interrupted_jobs_back_in_line() {
    let dir = Dir::new("restart");
    let path = dir.0.join("uploads/queue.json");
    let mut q = Queue::open(&path);
    let yt = dest(Site::Youtube);
    let a = q
        .add(&yt, 7, (100, 200), StreamInfo::default(), 1000)
        .unwrap()
        .id;
    // Once per stream and destination.
    assert_eq!(
        q.add(&yt, 7, (100, 200), StreamInfo::default(), 1000)
            .unwrap_err()
            .id,
        a
    );
    let mut sc = dest(Site::Soundcloud);
    sc.id = "sc".into();
    let b = q
        .add(&sc, 7, (100, 200), StreamInfo::default(), 1000)
        .unwrap()
        .id;
    {
        let j = q.get_mut(a).unwrap();
        j.state = State::Uploading;
        j.resume = Some("https://upload.example/session".into());
        j.progress = Progress { sent: 5, total: 10 };
    }
    q.get_mut(b).unwrap().state = State::Done;
    q.save().unwrap();

    let q = Queue::open(&path);
    let j = q.get(a).unwrap();
    assert_eq!(j.state, State::Queued);
    assert_eq!(j.resume.as_deref(), Some("https://upload.example/session"));
    assert_eq!(j.progress.sent, 5);
    assert_eq!(q.get(b).unwrap().state, State::Done);
    assert_eq!(q.next(0, |_| false), Some(a));
    assert_eq!(q.next(0, |j| j.id == a), None);
    // The resume URI is never shown.
    let v = j.view();
    assert!(v.get("resume").is_none());
    assert_eq!(v["resumable"], true);
}

#[test]
fn an_unreadable_queue_is_set_aside() {
    let dir = Dir::new("bad");
    let path = dir.0.join("queue.json");
    std::fs::write(&path, b"{not json").unwrap();
    let q = Queue::open(&path);
    assert!(q.jobs().is_empty());
    assert!(path.with_extension("bad").exists());
}

#[test]
fn retries_wait_their_turn_and_ended_jobs_are_pruned() {
    let dir = Dir::new("prune");
    let mut q = Queue::open(dir.0.join("q.json"));
    let a = q
        .add(&dest(Site::Youtube), 1, (0, 1), StreamInfo::default(), 10)
        .unwrap()
        .id;
    q.get_mut(a).unwrap().not_before_ms = Some(500);
    assert_eq!(q.next(499, |_| false), None);
    assert_eq!(q.next(500, |_| false), Some(a));
    let j = q.get_mut(a).unwrap();
    j.state = State::Done;
    j.updated_ms = 20;
    assert_eq!(q.prune(21), 1);
    assert!(q.jobs().is_empty());
}

#[test]
fn audio_jobs_of_a_stream_share_one_file() {
    let dir = Dir::new("media");
    let mut q = Queue::open(dir.0.join("q.json"));
    let sc = q
        .add(&dest(Site::Soundcloud), 9, (0, 1), StreamInfo::default(), 0)
        .unwrap()
        .id;
    let mut mc = dest(Site::Mixcloud);
    mc.id = "mc".into();
    let m = q.add(&mc, 9, (0, 1), StreamInfo::default(), 0).unwrap().id;
    let name = q.get(sc).unwrap().media_name();
    assert_eq!(name, "9-audio-stream.m4a");
    assert_eq!(q.get(m).unwrap().media_name(), name);
    assert!(q.media_needed(&name, sc));
    q.get_mut(m).unwrap().state = State::Done;
    assert!(!q.media_needed(&name, sc));
}

#[test]
fn the_recordings_local_start_comes_from_its_name() {
    assert_eq!(
        local_start(Path::new("/x/castwright-20261220-193012-002.mkv")),
        Some(("2026-12-20".into(), "19:30".into()))
    );
    assert_eq!(local_start(Path::new("/x/other.mkv")), None);
    assert_eq!(duration(5_000), "5s");
    assert_eq!(duration(65 * 60_000), "1h 5m");
}

#[test]
fn trim_is_stream_unless_told_otherwise() {
    let (d, problems) = destinations(&extra(
        r#"
        [[upload]]
        id = "yt"
        site = "youtube"

        [[upload]]
        id = "sc"
        site = "soundcloud"
        trim = "none"

        [[upload]]
        id = "mc"
        site = "mixcloud"
        trim = "all"
        "#,
    ));
    assert_eq!(d.len(), 2);
    assert_eq!(d[0].trim, Trim::Stream);
    assert_eq!(d[1].trim, Trim::None);
    assert_eq!(problems, ["upload `mc`: trim is stream or none, not `all`"]);
    // A job saved before trim existed still reads, and trims.
    let mut v = serde_json::to_value(&d[0]).unwrap();
    v.as_object_mut().unwrap().remove("trim");
    let old: Destination = serde_json::from_value(v).unwrap();
    assert_eq!(old.trim, Trim::Stream);
}

/// A recording that started 10 min before going live and ran 10 min past the end, split
/// into hour files: the stream is 19:10 to 20:50 on a recording from 19:00 to 21:00.
fn pre_and_post_roll() -> (Recording, u64, u64) {
    let segments = vec![
        seg("/r/castwright-20261220-190000-000.mkv", 10 * H, H, 0),
        seg("/r/castwright-20261220-190000-001.mkv", 11 * H, H, 0),
    ];
    let (from, to) = (10 * H + 600_000, 12 * H - 600_000);
    (Recording::covering(&segments, from, to).unwrap(), from, to)
}

#[test]
fn a_trimmed_upload_holds_the_stream_alone() {
    let (whole, from, to) = pre_and_post_roll();
    assert_eq!(whole.len_ms(), 2 * H);
    let r = whole.clone().trimmed(from, to);
    // Both files are still read; only the stream's part goes up.
    assert_eq!(r.files, whole.files);
    assert_eq!(
        r.cut,
        Some(Cut {
            in_ms: 600_000,
            out_ms: 2 * H - 600_000
        })
    );
    assert_eq!(r.start_ms(), from);
    assert_eq!(r.len_ms(), to - from);
    assert_eq!(
        r.uploaded(),
        [
            Stretch {
                start_ms: from,
                duration_ms: H - 600_000
            },
            Stretch {
                start_ms: 11 * H,
                duration_ms: H - 600_000
            },
        ]
    );
    assert_eq!(r.offset_ms(from), Some(0));
    assert_eq!(
        r.offset_ms(from - 1000),
        Some(0),
        "pre-roll moves to the start"
    );
    assert_eq!(r.offset_ms(to), None, "post-roll isn't in it");
    // A window that holds all of it cuts nothing.
    assert_eq!(whole.clone().trimmed(0, 20 * H).cut, None);
    // The video cut starts at a keyframe 1.5 s early: everything moves by that much.
    let k = r.clone().starting_at(600_000 - 1500);
    assert_eq!(k.start_ms(), from - 1500);
    assert_eq!(k.len_ms(), to - from + 1500);
    assert_eq!(k.offset_ms(from), Some(1500));
}

#[test]
fn chapters_are_timed_in_the_trimmed_file() {
    let (whole, from, to) = pre_and_post_roll();
    let info = StreamInfo {
        title: None,
        chapters: vec![
            Mark {
                at_ms: from,
                title: "Live".into(),
            },
            Mark {
                at_ms: from + 30 * 60_000,
                title: "Bench".into(),
            },
            Mark {
                at_ms: 11 * H + 60_000,
                title: "Second hour".into(),
            },
        ],
        tracks: vec![Track {
            at_ms: from - 60_000,
            artist: Some("A".into()),
            title: Some("Before".into()),
        }],
    };
    let d = dest(Site::Youtube);
    let untrimmed = whole.chapter_lines(&info);
    assert_eq!(untrimmed[1], (600, "Live".into()));
    let r = whole.trimmed(from, to);
    assert_eq!(
        r.chapter_lines(&info),
        [
            (0, "Live".into()),
            (30 * 60, "Bench".into()),
            (51 * 60, "Second hour".into())
        ]
    );
    // A track playing before go-live starts the trimmed file.
    assert_eq!(r.track_lines(&info)[0].0, 0);
    let text = render(&d, &info, Some(&r), from).meta.description;
    assert_eq!(text, "0:00 Live\n30:00 Bench\n51:00 Second hour");
    // From a keyframe 2 s early, every line is 2 s later; the first under 10 s is 0:00.
    let k = r.starting_at(600_000 - 2000);
    assert_eq!(
        k.chapter_lines(&info),
        [
            (0, "Live".into()),
            (30 * 60 + 2, "Bench".into()),
            (51 * 60 + 2, "Second hour".into())
        ]
    );
    assert_eq!(duration(k.len_ms()), "1h 40m");
}

#[test]
fn a_paused_recording_is_trimmed_around_its_pause() {
    // 19:00 to 19:30, paused 10 min, then 19:40 to 20:10; the stream is 19:20 to 20:00.
    let segments = vec![
        seg("/r/castwright-20261220-190000-000.mkv", 10 * H, H / 2, 0),
        seg(
            "/r/castwright-20261220-190000-000.mkv",
            10 * H + 40 * 60_000,
            H / 2,
            H / 2,
        ),
    ];
    let (from, to) = (10 * H + 20 * 60_000, 11 * H);
    let r = Recording::covering(&segments, from, to)
        .unwrap()
        .trimmed(from, to);
    assert_eq!(
        r.cut,
        Some(Cut {
            in_ms: 20 * 60_000,
            out_ms: 50 * 60_000
        })
    );
    assert_eq!(r.len_ms(), 30 * 60_000);
    assert_eq!(r.offset_ms(10 * H + 35 * 60_000), Some(10 * 60_000));
}

#[test]
fn only_a_recording_with_its_sidecar_is_timed() {
    let dir = Dir::new("timed");
    let a = dir.0.join("castwright-20261220-190000-000.mkv");
    let b = dir.0.join("castwright-20261221-190000-000.mkv");
    std::fs::write(&a, b"x").unwrap();
    std::fs::write(&b, b"x").unwrap();
    std::fs::write(
        dir.0
            .join(crate::clips::sidecar_name("castwright-20261220-190000")),
        serde_json::to_vec(&crate::clips::Sidecar {
            started_ms: 1,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    assert!(timed(std::slice::from_ref(&a)));
    assert!(!timed(std::slice::from_ref(&b)));
    assert!(!timed(&[a, b]));
    assert!(!timed(&[]));
}

#[test]
fn a_trimmed_upload_has_its_own_made_file() {
    let mut j = {
        let dir = Dir::new("names");
        let mut q = Queue::open(dir.0.join("q.json"));
        let id = q
            .add(&dest(Site::Youtube), 4, (0, 1), StreamInfo::default(), 0)
            .unwrap()
            .id;
        q.get(id).unwrap().clone()
    };
    assert_eq!(j.media_name(), "4-video-stream.mkv");
    let (whole, from, to) = pre_and_post_roll();
    j.recording = Some(whole.clone());
    assert_eq!(
        j.media_name(),
        "4-video.mkv",
        "found but not cut: no timing"
    );
    j.recording = Some(Recording {
        files: whole.files[..1].to_vec(),
        stretches: whole.stretches[..1].to_vec(),
        cut: None,
    });
    assert!(!j.needs_media(), "one whole file goes up as it is");
    j.recording = Some(whole.trimmed(from, to));
    assert!(j.needs_media());
    assert_eq!(j.media_name(), "4-video-stream.mkv");
    j.destination.trim = Trim::None;
    j.recording = None;
    assert_eq!(j.media_name(), "4-video.mkv");
}

#[test]
fn a_failed_or_cancelled_job_is_replaced_but_not_a_live_or_done_one() {
    let dir = Dir::new("replace");
    let mut q = Queue::open(dir.0.join("q.json"));
    let mut yt = dest(Site::Youtube);
    let a = q
        .add(&yt, 7, (100, 200), StreamInfo::default(), 0)
        .unwrap()
        .id;
    for s in [
        State::Queued,
        State::Preparing,
        State::Uploading,
        State::Done,
    ] {
        q.get_mut(a).unwrap().state = s;
        let e = q
            .add(&yt, 7, (100, 200), StreamInfo::default(), 0)
            .unwrap_err();
        assert_eq!((e.id, e.state), (a, s));
    }
    for s in [State::Failed, State::Cancelled] {
        let old = q.jobs().last().unwrap().id;
        {
            let j = q.get_mut(old).unwrap();
            j.state = s;
            j.resume = Some("https://upload.example/old".into());
        }
        // The config was fixed in between: the new job has it.
        yt.privacy = Privacy::Unlisted;
        let added = q.add(&yt, 7, (100, 200), StreamInfo::default(), 5).unwrap();
        assert_eq!(added.replaced.len(), 1);
        assert_eq!(added.replaced[0].id, old);
        assert_eq!(q.jobs().len(), 1);
        let j = q.get(added.id).unwrap();
        assert!(added.id > old);
        assert_eq!(j.state, State::Queued);
        assert_eq!(j.destination.privacy, Privacy::Unlisted);
        assert_eq!(j.resume, None);
    }
    // Another stream, or another destination, is its own job.
    let mut sc = dest(Site::Soundcloud);
    sc.id = "sc".into();
    assert!(q.add(&sc, 7, (100, 200), StreamInfo::default(), 0).is_ok());
    assert!(q.add(&yt, 8, (100, 200), StreamInfo::default(), 0).is_ok());
    assert_eq!(q.jobs().len(), 3);
}

#[test]
fn what_counts_as_the_same_upload() {
    let a = dest(Site::Youtube);
    let mut b = a.clone();
    b.enabled = false;
    assert!(a.same_upload(&b), "enabled only decides what's queued");
    for change in [
        |d: &mut Destination| d.privacy = Privacy::Public,
        |d: &mut Destination| d.title = "{date}".into(),
        |d: &mut Destination| d.description = "".into(),
        |d: &mut Destination| d.tags = vec!["live".into()],
        |d: &mut Destination| d.trim = Trim::None,
    ] {
        let mut c = a.clone();
        change(&mut c);
        assert!(!a.same_upload(&c), "{c:?}");
    }
}

#[test]
fn a_restart_forgets_what_the_old_config_made() {
    let dir = Dir::new("restartjob");
    let mut q = Queue::open(dir.0.join("q.json"));
    let yt = dest(Site::Youtube);
    let id = q
        .add(&yt, 7, (100, 200), StreamInfo::default(), 0)
        .unwrap()
        .id;
    let (whole, ..) = pre_and_post_roll();
    let j = q.get_mut(id).unwrap();
    j.recording = Some(whole);
    j.file = Some("/r/uploads/7-video.mkv".into());
    j.resume = Some("https://upload.example/s".into());
    j.progress = Progress { sent: 5, total: 9 };
    j.note = Some(UNTIMED_NOTE.into());
    let mut fixed = yt.clone();
    fixed.title = "Fixed {date}".into();
    j.restart(&fixed);
    assert_eq!(j.destination, fixed);
    assert!(j.recording.is_none() && j.file.is_none() && j.resume.is_none());
    assert!(j.note.is_none());
    assert_eq!(j.progress, Progress::default());
    assert!(j.meta.title.starts_with("Fixed "), "{}", j.meta.title);
}
