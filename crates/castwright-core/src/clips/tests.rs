// SPDX-License-Identifier: AGPL-3.0-or-later
//! Fixtures and tests for clips around markers (#687).

use super::*;
use crate::markers::Source;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "cw-clips-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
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

/// Go-live at 1_700_000_000_000 ms.
const LIVE: u64 = 1_700_000_000_000;
const HOUR: u64 = 3_600_000;

fn marker(id: u64, offset_ms: u64, note: Option<&str>) -> Marker {
    Marker {
        id,
        stream: LIVE,
        offset_ms,
        at_ms: LIVE + offset_ms,
        by: "deck".into(),
        source: Source::Deck,
        platform: None,
        note: note.map(str::to_string),
        twitch: None,
    }
}

/// Probes from a table of file name → (duration, size); renders by writing the job's name
/// into the output and remembering the job.
#[derive(Default)]
struct Fake {
    files: BTreeMap<String, (u64, u32, u32)>,
    jobs: RefCell<Vec<RenderJob>>,
    fail_vertical: bool,
    /// Renders that start stop the cut once this many have finished: the render sees `stop`
    /// turn true mid-way, as the stream going live would.
    live_after: Option<usize>,
    stop_now: std::cell::Cell<bool>,
}

impl Renderer for Fake {
    fn probe(&self, path: &Path) -> Result<Probe, String> {
        let name = path.file_name().unwrap().to_str().unwrap();
        let (duration_ms, width, height) = *self
            .files
            .get(name)
            .ok_or_else(|| format!("can't read {name}"))?;
        Ok(Probe {
            duration_ms,
            width,
            height,
        })
    }

    fn render(&self, job: &RenderJob, stop: &dyn Fn() -> bool) -> Result<(), String> {
        // Half a file, then the stream goes live.
        std::fs::write(&job.out, b"cl").map_err(|e| e.to_string())?;
        if self.live_after == Some(self.jobs.borrow().len()) {
            self.stop_now.set(true);
        }
        if stop() {
            return Err("stopped".into());
        }
        if self.fail_vertical && job.vertical.is_some() {
            return Err("no encoder".into());
        }
        std::fs::write(&job.out, b"clip").map_err(|e| e.to_string())?;
        self.jobs.borrow_mut().push(job.clone());
        Ok(())
    }
}

#[test]
fn config_reads_from_toml_with_defaults() {
    let c: ClipsConfig = toml::from_str(
        r#"
        before_s = 20
        after_s = 5
        auto = false
        [[vertical]]
        scene = "bench"
        regions = [{ x = 0, y = 0, w = 1280, h = 720 }, { x = 1280, y = 0, w = 640, h = 360 }]
        [[vertical]]
        regions = [{ x = 420, y = 0, w = 1080, h = 1080 }]
        "#,
    )
    .unwrap();
    assert_eq!((c.before_ms(), c.after_ms()), (20_000, 5_000));
    assert!(!c.auto_enabled());
    assert_eq!(c.layout_for(Some("bench")).unwrap().regions.len(), 2);
    assert_eq!(c.layout_for(Some("other")).unwrap().regions.len(), 1);
    assert_eq!(c.layout_for(None).unwrap().regions.len(), 1);

    let d = ClipsConfig::default();
    assert!(d.is_empty() && d.auto_enabled());
    assert_eq!((d.before_ms(), d.after_ms()), (30_000, 15_000));
    assert!(d.layout_for(Some("bench")).is_none());
    // A typo in a region is an error, not a silent zero.
    assert!(
        toml::from_str::<ClipsConfig>("[[vertical]]\nregions = [{ x = 0, y = 0, w = 1, hh = 2 }]")
            .is_err()
    );
}

#[test]
fn the_config_is_checked_against_the_canvas_and_scenes() {
    let bench = Id::new("bench");
    let scenes = [&bench];
    let ok: ClipsConfig = toml::from_str(
        "[[vertical]]\nscene = \"bench\"\nregions = [{ x = 0, y = 0, w = 1920, h = 1080 }]",
    )
    .unwrap();
    assert!(ok.problems((1920, 1080), &scenes).is_empty());

    let bad: ClipsConfig = toml::from_str(
        r#"
        before_s = 301
        [[vertical]]
        scene = "nope"
        regions = [{ x = 1000, y = 0, w = 1000, h = 100 }, { x = 0, y = 0, w = 8, h = 8 }]
        [[vertical]]
        regions = []
        [[vertical]]
        regions = [{ x = 0, y = 0, w = 0, h = 100 }]
        "#,
    )
    .unwrap();
    let p = bad.problems((1920, 1080), &scenes);
    let has = |s: &str| p.iter().any(|x| x.contains(s));
    assert!(has("before_s is at most 300"), "{p:?}");
    assert!(has("unknown scene `nope`"), "{p:?}");
    assert!(has("runs off the 1920×1080 canvas"), "{p:?}");
    assert!(has("smaller than 16×16"), "{p:?}");
    assert!(has("needs 1 to 4 regions"), "{p:?}");
    assert!(
        has("only one [[clips.vertical]] may leave out `scene`"),
        "{p:?}"
    );
    assert!(has("zero width or height"), "{p:?}");

    let zero = ClipsConfig {
        before_s: Some(0),
        after_s: Some(0),
        ..Default::default()
    };
    assert!(zero.problems((1920, 1080), &[])[0].contains("can't both be 0"));
}

#[test]
fn the_config_section_is_validated_with_the_rest() {
    let text = r#"
schema_version = 1
[canvas]
width = 1280
height = 720
fps = 30
[clips]
after_s = 400
"#;
    let err = crate::config::Config::from_toml(text)
        .unwrap_err()
        .to_string();
    assert!(err.contains("[clips] after_s is at most 300"), "{err}");
}

#[test]
fn a_window_sits_around_the_marker_and_never_wraps() {
    let w = Window::around(LIVE + 60_000, 30_000, 15_000);
    assert_eq!((w.from_ms, w.to_ms), (LIVE + 30_000, LIVE + 75_000));
    assert_eq!(w.len_ms(), 45_000);
    assert_eq!(Window::around(10, 30_000, 5).from_ms, 0);
}

#[test]
fn recording_names_are_recognised() {
    assert_eq!(
        parse_recording_name("castwright-20261220-193000-001.mkv"),
        Some(("castwright-20261220-193000", 1))
    );
    assert_eq!(
        parse_recording_name("castwright-20261220-193000-001.mp4"),
        None
    );
    assert_eq!(
        parse_recording_name("castwright-20261220-193000.json"),
        None
    );
    assert_eq!(parse_recording_name("other-20261220-193000-001.mkv"), None);
    assert_eq!(parse_recording_name("castwright-x-.mkv"), None);
    assert_eq!(sidecar_name("castwright-1"), "castwright-1.json");
}

fn segs() -> Vec<Segment> {
    // A recording that started 5 s after go-live, in two files, then a second recording
    // later on.
    let mut s = lay_out(
        LIVE + 5_000,
        &[("a-000.mkv".into(), HOUR), ("a-001.mkv".into(), 600_000)],
    );
    s.extend(lay_out(LIVE + 2 * HOUR, &[("b-000.mkv".into(), 60_000)]));
    s
}

#[test]
fn files_lie_end_to_end() {
    let s = segs();
    assert_eq!(s[1].start_ms, LIVE + 5_000 + HOUR);
    assert_eq!(s[1].end_ms(), LIVE + 5_000 + HOUR + 600_000);
}

#[test]
fn a_pause_splits_its_file_and_moves_the_rest_later() {
    // Paused 10 min into the first file for 2 min, and again for 1 min right at the end of
    // it (the file boundary).
    let pauses = [
        Pause {
            at_ms: LIVE + 600_000,
            for_ms: 120_000,
        },
        Pause {
            at_ms: LIVE + 120_000 + HOUR,
            for_ms: 60_000,
        },
    ];
    let s = lay_out_paused(
        LIVE,
        &[("a-000.mkv".into(), HOUR), ("a-001.mkv".into(), 600_000)],
        &pauses,
    );
    let got: Vec<_> = s
        .iter()
        .map(|g| {
            (
                g.path.to_str().unwrap(),
                g.start_ms - LIVE,
                g.duration_ms,
                g.offset_ms,
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("a-000.mkv", 0, 600_000, 0),
            ("a-000.mkv", 720_000, HOUR - 600_000, 600_000),
            ("a-001.mkv", HOUR + 180_000, 600_000, 0),
        ]
    );
    // A marker after the first pause lands that far into the file, not 2 min later.
    let at = LIVE + 900_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(one(&c), ("a-000.mkv", 750_000, 795_000));
    assert!(!c.clamped);
    // One whose window starts inside the pause is cut short at its end.
    let at = LIVE + 730_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(one(&c), ("a-000.mkv", 600_000, 625_000));
    assert!(c.clamped);
    // A pause right at the boundary between two files: the next file isn't joined across
    // the gap; the clip stops at the first file's end.
    let at = LIVE + 120_000 + HOUR - 5_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(one(&c), ("a-000.mkv", HOUR - 35_000, HOUR));
    assert!(c.clamped);
    // No pauses: the same as lay_out.
    assert_eq!(
        lay_out_paused(LIVE, &[("x.mkv".into(), 5)], &[]),
        lay_out(LIVE, &[("x.mkv".into(), 5)])
    );
}

#[test]
fn a_cut_comes_from_the_file_holding_the_marker() {
    let s = segs();
    let at = LIVE + 600_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(one(&c), ("a-000.mkv", 565_000, 610_000));
    assert!(!c.clamped);

    // Into the second file: its own clock.
    let at = LIVE + 5_000 + HOUR + 60_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(one(&c), ("a-001.mkv", 30_000, 75_000));
}

#[test]
fn a_window_past_a_files_edge_is_clamped() {
    let s = segs();
    // 10 s after go-live: the recording started at 5 s.
    let at = LIVE + 10_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(one(&c), ("a-000.mkv", 0, 20_000));
    assert!(c.clamped);
    assert_eq!(c.covers.from_ms, LIVE + 5_000);

    // The end of the last file is an edge too.
    let at = LIVE + 5_000 + HOUR + 595_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(one(&c), ("a-001.mkv", 565_000, 600_000));
    assert!(c.clamped);
}

#[test]
fn a_window_across_a_split_is_cut_from_both_files() {
    let s = segs();
    // 2 s before the hour split: 32 s of the first file, then 13 s of the next.
    let at = LIVE + 5_000 + HOUR - 2_000;
    let w = Window::around(at, 30_000, 15_000);
    let c = locate(&s, w, at).unwrap();
    let got: Vec<_> = c
        .pieces
        .iter()
        .map(|p| (p.source.to_str().unwrap(), p.in_ms, p.out_ms))
        .collect();
    assert_eq!(
        got,
        [("a-000.mkv", HOUR - 32_000, HOUR), ("a-001.mkv", 0, 13_000)]
    );
    assert!(!c.clamped);
    assert_eq!(c.covers, w);
    assert_eq!(c.len_ms(), w.len_ms());

    // The marker just after the split: the same join, from the other side.
    let at = LIVE + 5_000 + HOUR + 1_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(c.pieces.len(), 2);
    assert_eq!(c.pieces[0].in_ms, HOUR - 29_000);
    assert_eq!(c.pieces[1].out_ms, 16_000);
    assert!(!c.clamped);
}

#[test]
fn a_window_across_a_restart_stops_at_the_gap() {
    // The recording failed and was started again 3 s later: a new recording, with its own
    // sidecar and prefix. The 3 s between them was never recorded.
    let mut s = lay_out(
        LIVE,
        &[("castwright-20261220-190000-000.mkv".into(), 600_000)],
    );
    s.extend(lay_out(
        LIVE + 603_000,
        &[("castwright-20261220-191003-000.mkv".into(), 600_000)],
    ));
    // The marker in the first recording, 5 s before it stopped.
    let at = LIVE + 595_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(
        one(&c),
        ("castwright-20261220-190000-000.mkv", 565_000, 600_000)
    );
    assert!(c.clamped);
    assert_eq!(c.covers.to_ms, LIVE + 600_000);
    // In the gap itself: the side holding more of the window.
    let at = LIVE + 601_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(
        one(&c),
        ("castwright-20261220-190000-000.mkv", 571_000, 600_000)
    );
    assert!(c.clamped);

    // Two recordings whose wall times happen to meet exactly are still two recordings: a
    // stop and a start always lose something, so they're never joined.
    let mut s = lay_out(LIVE, &[("castwright-a-000.mkv".into(), 600_000)]);
    s.extend(lay_out(
        LIVE + 600_000,
        &[("castwright-b-000.mkv".into(), 600_000)],
    ));
    let at = LIVE + 595_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(c.pieces.len(), 1);
    assert!(c.clamped);
    // Nor are the same names in two folders (two recording outputs).
    let mut s = lay_out(LIVE, &[("x/castwright-a-000.mkv".into(), 600_000)]);
    s.extend(lay_out(
        LIVE + 600_000,
        &[("y/castwright-a-001.mkv".into(), 600_000)],
    ));
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(c.pieces.len(), 1);
}

#[test]
fn a_window_across_three_files_takes_all_three() {
    // Short files, so a 45 s window crosses two splits.
    let s = lay_out(
        LIVE,
        &[
            ("castwright-a-000.mkv".into(), 20_000),
            ("castwright-a-001.mkv".into(), 20_000),
            ("castwright-a-002.mkv".into(), 20_000),
        ],
    );
    let at = LIVE + 40_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    let got: Vec<_> = c.pieces.iter().map(|p| (p.in_ms, p.out_ms)).collect();
    assert_eq!(got, [(10_000, 20_000), (0, 20_000), (0, 15_000)]);
    assert!(!c.clamped);
}

#[test]
fn a_split_and_a_pause_in_one_window() {
    // Split at 1 h, then paused 5 s into the second file for a minute: the window joins the
    // split and stops at the pause.
    let s = lay_out_paused(
        LIVE,
        &[
            ("castwright-a-000.mkv".into(), HOUR),
            ("castwright-a-001.mkv".into(), HOUR),
        ],
        &[Pause {
            at_ms: LIVE + HOUR + 5_000,
            for_ms: 60_000,
        }],
    );
    let at = LIVE + HOUR;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    let got: Vec<_> = c
        .pieces
        .iter()
        .map(|p| (p.source.to_str().unwrap(), p.in_ms, p.out_ms))
        .collect();
    assert_eq!(
        got,
        [
            ("castwright-a-000.mkv", HOUR - 30_000, HOUR),
            ("castwright-a-001.mkv", 0, 5_000)
        ]
    );
    assert!(c.clamped);
    assert_eq!(c.covers.to_ms, LIVE + HOUR + 5_000);
    assert_eq!(c.len_ms(), c.covers.len_ms());
}

/// A cut that's one piece, as (file, in, out).
fn one(c: &Cut) -> (&str, u64, u64) {
    assert_eq!(c.pieces.len(), 1, "{c:?}");
    let p = &c.pieces[0];
    (p.source.to_str().unwrap(), p.in_ms, p.out_ms)
}

#[test]
fn a_marker_outside_every_recording_takes_the_best_overlap_or_nothing() {
    let s = segs();
    // In the gap, but its window reaches into the second recording.
    let at = LIVE + 2 * HOUR - 10_000;
    let c = locate(&s, Window::around(at, 30_000, 15_000), at).unwrap();
    assert_eq!(one(&c), ("b-000.mkv", 0, 5_000));
    // Nothing near it.
    let at = LIVE + 10 * HOUR;
    assert!(locate(&s, Window::around(at, 30_000, 15_000), at).is_none());
    // Less than a second of overlap isn't a clip.
    let at = LIVE + 2 * HOUR - 14_500;
    assert!(locate(&s, Window::around(at, 30_000, 15_000), at).is_none());
}

#[test]
fn the_scene_comes_from_the_timeline() {
    let marks = vec![
        Mark::Live {
            at_ms: LIVE,
            scene: Some("intro".into()),
        },
        Mark::Scene {
            at_ms: LIVE + 60_000,
            scene: "bench".into(),
            auto: true,
        },
        Mark::Off {
            at_ms: LIVE + 120_000,
        },
        Mark::Live {
            at_ms: LIVE + 180_000,
            scene: None,
        },
        Mark::Scene {
            at_ms: LIVE + 240_000,
            scene: "scope".into(),
            auto: false,
        },
    ];
    assert_eq!(scene_at(&marks, LIVE - 1), None);
    assert_eq!(scene_at(&marks, LIVE + 59_999).as_deref(), Some("intro"));
    assert_eq!(scene_at(&marks, LIVE + 60_000).as_deref(), Some("bench"));
    // A go-live without a scene keeps the last one.
    assert_eq!(scene_at(&marks, LIVE + 200_000).as_deref(), Some("bench"));
    assert_eq!(scene_at(&marks, LIVE + 999_000).as_deref(), Some("scope"));
}

fn region(x: u32, y: u32, w: u32, h: u32) -> Region {
    Region { x, y, w, h }
}

#[test]
fn two_regions_stack_into_the_vertical_frame_without_stretching() {
    // The scope (left two thirds) on top, the face cam (top-right corner) below.
    let p = place(
        &[region(0, 0, 1280, 720), region(1280, 0, 640, 360)],
        (1920, 1080),
        (1920, 1080),
        VERTICAL,
    );
    assert_eq!(p.len(), 2);
    // Both are 16:9, so each gets half the height…
    assert_eq!((p[0].out_y, p[0].out_h), (0, 960));
    assert_eq!((p[1].out_y, p[1].out_h), (960, 960));
    // …and each is cropped around its centre to its slot's 1080:960.
    assert_eq!(
        p[0].crop,
        Rect {
            x: 235,
            y: 0,
            w: 810,
            h: 720
        }
    );
    assert_eq!(
        p[1].crop,
        Rect {
            x: 1397,
            y: 0,
            w: 406,
            h: 360
        }
    );
    for x in &p {
        let slot = 1080.0 / f64::from(x.out_h);
        let crop = f64::from(x.crop.w) / f64::from(x.crop.h);
        assert!((slot - crop).abs() < 0.01, "{x:?}");
    }
}

#[test]
fn regions_scale_from_the_canvas_to_the_recordings_size() {
    // Regions in a 1920×1080 canvas, recorded at 1280×720.
    let p = place(
        &[region(0, 0, 1920, 540), region(0, 540, 1920, 540)],
        (1920, 1080),
        (1280, 720),
        VERTICAL,
    );
    assert_eq!(p[0].crop.y, 0);
    assert_eq!(p[1].crop.y, 360);
    assert!(
        p.iter()
            .all(|x| x.crop.h == 360 && x.crop.x + x.crop.w <= 1280)
    );
    assert_eq!(p[0].out_h + p[1].out_h, 1920);
}

#[test]
fn slots_fill_the_output_exactly_and_stay_even() {
    let p = place(
        &[
            region(0, 0, 1000, 333),
            region(10, 10, 333, 1000),
            region(0, 0, 777, 555),
        ],
        (1920, 1080),
        (1920, 1080),
        VERTICAL,
    );
    let total: u32 = p.iter().map(|x| x.out_h).sum();
    assert_eq!(total, 1920);
    let mut y = 0;
    for x in &p {
        assert_eq!(x.out_y, y);
        y += x.out_h;
        assert_eq!(x.crop.w % 2, 0);
        assert_eq!(x.crop.h % 2, 0);
        assert!(x.crop.x + x.crop.w <= 1920 && x.crop.y + x.crop.h <= 1080);
    }
    // A tall region (1000 high) takes the most room.
    assert!(p[1].out_h > p[0].out_h && p[1].out_h > p[2].out_h);
    // One region fills the frame.
    let one = place(
        &[region(420, 0, 1080, 1080)],
        (1920, 1080),
        (1920, 1080),
        VERTICAL,
    );
    assert_eq!((one[0].out_y, one[0].out_h), (0, 1920));
    assert_eq!(
        one[0].crop,
        Rect {
            x: 656,
            y: 0,
            w: 608,
            h: 1080
        }
    );
    assert!(place(&[], (1920, 1080), (1920, 1080), VERTICAL).is_empty());
}

#[test]
fn decisions_are_checked() {
    let clip = Clip {
        marker: 1,
        at_ms: LIVE,
        offset_ms: 0,
        by: "deck".into(),
        note: None,
        scene: None,
        covers: None,
        marker_in_ms: None,
        duration_ms: 45_000,
        clamped: false,
        file: Some("marker-1.mp4".into()),
        vertical: None,
        error: None,
        decision: None,
        render: None,
        cut_ms: 0,
    };
    let keep = decide(&clip, Action::Keep, None, None, 7).unwrap();
    assert_eq!(
        (keep.action, keep.in_ms, keep.at_ms),
        (Action::Keep, None, 7)
    );
    assert!(decide(&clip, Action::Drop, Some(1), None, 7).is_err());
    let t = decide(&clip, Action::Trim, Some(5_000), Some(20_000), 7).unwrap();
    assert_eq!((t.in_ms, t.out_ms), (Some(5_000), Some(20_000)));
    // Defaults to the clip's ends.
    let t = decide(&clip, Action::Trim, Some(5_000), None, 7).unwrap();
    assert_eq!(t.out_ms, Some(45_000));
    assert!(decide(&clip, Action::Trim, Some(0), Some(46_000), 7).is_err());
    assert!(decide(&clip, Action::Trim, Some(10_000), Some(10_500), 7).is_err());
    assert!(decide(&clip, Action::Trim, Some(10_000), Some(5_000), 7).is_err());
    let none = Clip { file: None, ..clip };
    assert!(decide(&none, Action::Trim, None, None, 7).is_err());
}

/// A recording folder: `castwright-a` (sidecar, two files) and `castwright-b` (no sidecar).
fn recording_fixture(dir: &Path, with_sidecar: bool) -> Fake {
    let a0 = "castwright-20261220-190000-000.mkv";
    let a1 = "castwright-20261220-190000-001.mkv";
    for f in [a0, a1, "notes.txt", "castwright-20261220-190000-002.mp4"] {
        std::fs::write(dir.join(f), b"").unwrap();
    }
    if with_sidecar {
        std::fs::write(
            dir.join("castwright-20261220-190000.json"),
            serde_json::to_vec(&Sidecar {
                started_ms: LIVE + 5_000,
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
    }
    let mut f = Fake::default();
    f.files.insert(a0.into(), (HOUR, 1920, 1080));
    f.files.insert(a1.into(), (600_000, 1920, 1080));
    f
}

#[test]
fn recordings_are_found_and_laid_on_wall_time() {
    let d = TempDir::new();
    let fake = recording_fixture(&d.0, true);
    let span = Window::around(LIVE + 60_000, 30_000, 15_000);
    let s = recordings(std::slice::from_ref(&d.0), span, &fake);
    assert_eq!(s.len(), 2, "{s:?}");
    assert_eq!(s[0].start_ms, LIVE + 5_000);
    assert_eq!(s[1].start_ms, LIVE + 5_000 + HOUR);
    assert!(s[1].path.ends_with("castwright-20261220-190000-001.mkv"));
    // A span after the recording was last written isn't probed at all.
    let later = Window {
        from_ms: u64::MAX - 10,
        to_ms: u64::MAX,
    };
    assert!(recordings(std::slice::from_ref(&d.0), later, &fake).is_empty());
    // A missing folder is no recordings.
    assert!(recordings(&[d.0.join("nope")], span, &fake).is_empty());
}

#[test]
fn a_recording_without_a_sidecar_starts_at_its_first_files_mtime_less_its_length() {
    let d = TempDir::new();
    let fake = recording_fixture(&d.0, false);
    let mtime = mtime_ms(&d.0.join("castwright-20261220-190000-000.mkv")).unwrap();
    let span = Window {
        from_ms: 0,
        to_ms: u64::MAX,
    };
    let s = recordings(std::slice::from_ref(&d.0), span, &fake);
    assert_eq!(s[0].start_ms, mtime - HOUR);
}

fn inputs<'a>(
    markers: &'a [Marker],
    marks: &'a [Mark],
    config: &'a ClipsConfig,
    dirs: &'a [PathBuf],
    store: &'a ClipStore,
) -> CutInputs<'a> {
    CutInputs {
        stream: LIVE,
        markers,
        marks,
        config,
        canvas: (1920, 1080),
        recording_dirs: dirs,
        store,
        which: Which::All,
        now_ms: LIVE + 9 * HOUR,
    }
}

#[test]
fn a_stream_is_cut_around_each_marker_with_verticals_by_scene() {
    let d = TempDir::new();
    let rec = d.0.join("rec");
    std::fs::create_dir_all(&rec).unwrap();
    let fake = recording_fixture(&rec, true);
    let store = ClipStore::new(d.0.join("clips"));
    let markers = [
        marker(1, 60_000, Some("first smoke")),
        marker(2, 300_000, None),
        marker(3, 9 * HOUR, Some("after the recording")),
    ];
    let marks = [
        Mark::Live {
            at_ms: LIVE,
            scene: Some("intro".into()),
        },
        Mark::Scene {
            at_ms: LIVE + 200_000,
            scene: "bench".into(),
            auto: false,
        },
    ];
    let config: ClipsConfig = toml::from_str(
        "[[vertical]]\nscene = \"bench\"\nregions = [{ x = 0, y = 0, w = 1280, h = 720 }, { x = 1280, y = 0, w = 640, h = 360 }]",
    )
    .unwrap();
    let dirs = [rec.clone()];
    let mut heard = Vec::new();
    let out = cut_stream(
        &inputs(&markers, &marks, &config, &dirs, &store),
        &fake,
        &|| false,
        &mut |c| heard.push(c.marker),
    )
    .unwrap();
    assert!(!out.stopped);
    assert_eq!(out.cut, 3);
    let clips = out.clips;
    assert_eq!(heard, [1, 2, 3]);
    assert_eq!(clips.len(), 3);

    let c1 = &clips[0];
    assert_eq!(c1.scene.as_deref(), Some("intro"));
    assert_eq!(c1.note.as_deref(), Some("first smoke"));
    assert_eq!(c1.file.as_deref(), Some("marker-1.mp4"));
    assert_eq!(c1.vertical, None, "intro has no layout");
    assert_eq!(c1.duration_ms, 45_000);
    assert_eq!(c1.marker_in_ms, Some(30_000));
    assert!(c1.error.is_none());

    let c2 = &clips[1];
    assert_eq!(c2.scene.as_deref(), Some("bench"));
    assert_eq!(c2.vertical.as_deref(), Some("marker-2-vertical.mp4"));

    let c3 = &clips[2];
    assert!(c3.file.is_none());
    assert_eq!(c3.error.as_deref(), Some("no recording holds this moment"));

    let jobs = fake.jobs.borrow();
    assert_eq!(jobs.len(), 3, "two clips and one vertical");
    // Marker 2 is 295 s into the file (the recording started 5 s in): 265..310 s.
    let j = &jobs[1];
    assert_eq!(j.pieces.len(), 1);
    assert!(
        j.pieces[0]
            .source
            .ends_with("castwright-20261220-190000-000.mkv")
    );
    assert_eq!((j.pieces[0].in_ms, j.pieces[0].out_ms), (265_000, 310_000));
    assert!(j.out.to_str().unwrap().ends_with("marker-2.mp4.part"));
    let v = jobs[2].vertical.as_ref().unwrap();
    assert_eq!(v.size, VERTICAL);
    assert_eq!(v.placements.len(), 2);
    drop(jobs);

    // The files are in place under their own names, with the index beside them.
    let sd = store.stream_dir(LIVE);
    assert!(sd.join("marker-1.mp4").is_file());
    assert!(sd.join("marker-2-vertical.mp4").is_file());
    assert!(!sd.join("marker-1.mp4.part").exists());
    assert_eq!(store.list(LIVE), clips);
    assert_eq!(store.streams(), vec![LIVE]);
}

#[test]
fn cutting_again_keeps_decisions_and_can_take_one_marker() {
    let d = TempDir::new();
    let rec = d.0.join("rec");
    std::fs::create_dir_all(&rec).unwrap();
    let fake = recording_fixture(&rec, true);
    let store = ClipStore::new(d.0.join("clips"));
    let markers = [marker(1, 60_000, None), marker(2, 120_000, None)];
    let config = ClipsConfig::default();
    let dirs = [rec.clone()];
    let mut clips = cut_stream(
        &inputs(&markers, &[], &config, &dirs, &store),
        &fake,
        &|| false,
        &mut |_| {},
    )
    .unwrap()
    .clips;
    clips[0].decision = Some(decide(&clips[0], Action::Drop, None, None, 1).unwrap());
    store.save(LIVE, &clips).unwrap();

    let longer = ClipsConfig {
        before_s: Some(10),
        ..Default::default()
    };
    let again = cut_stream(
        &CutInputs {
            which: Which::One(1),
            ..inputs(&markers, &[], &longer, &dirs, &store)
        },
        &fake,
        &|| false,
        &mut |_| {},
    )
    .unwrap()
    .clips;
    assert_eq!(again.len(), 2);
    assert_eq!(again[0].duration_ms, 25_000, "re-cut with the new window");
    assert_eq!(again[0].decision.as_ref().unwrap().action, Action::Drop);
    assert_eq!(again[1], clips[1], "marker 2 untouched");
    assert_eq!(fake.jobs.borrow().len(), 3);
}

#[test]
fn a_failed_vertical_keeps_the_clip_and_says_why() {
    let d = TempDir::new();
    let rec = d.0.join("rec");
    std::fs::create_dir_all(&rec).unwrap();
    let mut fake = recording_fixture(&rec, true);
    fake.fail_vertical = true;
    let store = ClipStore::new(d.0.join("clips"));
    let markers = [marker(1, 60_000, None)];
    let config: ClipsConfig =
        toml::from_str("[[vertical]]\nregions = [{ x = 0, y = 0, w = 608, h = 1080 }]").unwrap();
    let dirs = [rec.clone()];
    let clips = cut_stream(
        &inputs(&markers, &[], &config, &dirs, &store),
        &fake,
        &|| false,
        &mut |_| {},
    )
    .unwrap()
    .clips;
    assert_eq!(clips[0].file.as_deref(), Some("marker-1.mp4"));
    assert_eq!(clips[0].vertical, None);
    assert!(clips[0].error.as_deref().unwrap().contains("no encoder"));
    assert!(
        !store
            .stream_dir(LIVE)
            .join("marker-1-vertical.mp4.part")
            .exists()
    );
}

#[test]
fn only_indexed_clip_files_are_served() {
    let d = TempDir::new();
    let store = ClipStore::new(&d.0);
    assert!(store.list(LIVE).is_empty());
    let clip = Clip {
        marker: 1,
        at_ms: LIVE,
        offset_ms: 0,
        by: "deck".into(),
        note: None,
        scene: None,
        covers: None,
        marker_in_ms: None,
        duration_ms: 1,
        clamped: false,
        file: Some("marker-1.mp4".into()),
        vertical: Some("marker-1-vertical.mp4".into()),
        error: None,
        decision: None,
        render: None,
        cut_ms: 0,
    };
    store.save(LIVE, &[clip]).unwrap();
    assert!(store.file(LIVE, "marker-1.mp4").is_some());
    assert!(store.file(LIVE, "marker-1-vertical.mp4").is_some());
    assert!(store.file(LIVE, "clips.json").is_none());
    assert!(store.file(LIVE, "../secret").is_none());
    assert!(store.file(LIVE + 1, "marker-1.mp4").is_none());
    // A torn index reads as empty, not an error.
    std::fs::write(store.stream_dir(LIVE).join(INDEX), b"{\"stream\":").unwrap();
    assert!(store.list(LIVE).is_empty());
}

#[test]
fn auto_delay_has_a_default_and_a_limit() {
    let d = ClipsConfig::default();
    assert_eq!(d.auto_delay(), std::time::Duration::from_secs(120));
    let c: ClipsConfig = toml::from_str("auto_delay_s = 0").unwrap();
    assert_eq!(c.auto_delay(), std::time::Duration::ZERO);
    assert!(c.problems((1920, 1080), &[]).is_empty());
    let long = ClipsConfig {
        auto_delay_s: Some(3601),
        ..Default::default()
    };
    assert!(long.problems((1920, 1080), &[])[0].contains("auto_delay_s is at most 3600"));
}

fn three_markers() -> [Marker; 3] {
    [
        marker(1, 60_000, None),
        marker(2, 120_000, None),
        marker(3, 180_000, None),
    ]
}

#[test]
fn a_stop_between_clips_keeps_the_finished_ones() {
    let d = TempDir::new();
    let rec = d.0.join("rec");
    std::fs::create_dir_all(&rec).unwrap();
    let fake = recording_fixture(&rec, true);
    let store = ClipStore::new(d.0.join("clips"));
    let markers = three_markers();
    let config = ClipsConfig::default();
    let dirs = [rec.clone()];
    let done = std::cell::Cell::new(0);
    let out = cut_stream(
        &inputs(&markers, &[], &config, &dirs, &store),
        &fake,
        &|| done.get() >= 1,
        &mut |_| done.set(done.get() + 1),
    )
    .unwrap();
    assert!(out.stopped);
    assert_eq!(out.cut, 1);
    assert_eq!(
        store.list(LIVE).len(),
        1,
        "only the finished clip is indexed"
    );
    assert_eq!(
        fake.jobs.borrow().len(),
        1,
        "nothing started after the stop"
    );

    // What's missing gets cut next time, and only that.
    let out = cut_stream(
        &CutInputs {
            which: Which::Missing,
            ..inputs(&markers, &[], &config, &dirs, &store)
        },
        &fake,
        &|| false,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!((out.cut, out.stopped, out.clips.len()), (2, false, 3));
    assert_eq!(fake.jobs.borrow().len(), 3);
    // Nothing missing: nothing cut, nothing probed.
    let out = cut_stream(
        &CutInputs {
            which: Which::Missing,
            ..inputs(&markers, &[], &config, &dirs, &store)
        },
        &fake,
        &|| false,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!((out.cut, out.clips.len()), (0, 3));
}

#[test]
fn a_stop_mid_clip_removes_its_parts_and_leaves_its_old_clip_alone() {
    let d = TempDir::new();
    let rec = d.0.join("rec");
    std::fs::create_dir_all(&rec).unwrap();
    let mut fake = recording_fixture(&rec, true);
    let store = ClipStore::new(d.0.join("clips"));
    let markers = three_markers();
    // Every scene has a vertical layout: two renders per clip.
    let config: ClipsConfig =
        toml::from_str("[[vertical]]\nregions = [{ x = 0, y = 0, w = 608, h = 1080 }]").unwrap();
    let dirs = [rec.clone()];
    let mut first = cut_stream(
        &inputs(&markers, &[], &config, &dirs, &store),
        &fake,
        &|| false,
        &mut |_| {},
    )
    .unwrap()
    .clips;
    first[1].decision = Some(decide(&first[1], Action::Keep, None, None, 1).unwrap());
    store.save(LIVE, &first).unwrap();
    fake.jobs.borrow_mut().clear();

    // Cut again; the stream goes live during marker 2's vertical render (the 4th render:
    // 1 flat, 1 vertical, 2 flat, then 2 vertical).
    fake.live_after = Some(3);
    let longer = ClipsConfig {
        before_s: Some(10),
        ..config.clone()
    };
    let out = cut_stream(
        &inputs(&markers, &[], &longer, &dirs, &store),
        &fake,
        &|| fake.stop_now.get(),
        &mut |_| {},
    )
    .unwrap();
    assert!(out.stopped);
    assert_eq!(out.cut, 1);
    let now = store.list(LIVE);
    assert_eq!(now[0].duration_ms, 25_000, "marker 1 re-cut");
    assert_eq!(now[1], first[1], "marker 2 as it was, decision and all");
    assert_eq!(now[2], first[2]);
    let sd = store.stream_dir(LIVE);
    let parts: Vec<_> = std::fs::read_dir(&sd)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
        .collect();
    assert!(parts.is_empty(), "{parts:?}");
    // Marker 2's finished files are still the old ones, whole.
    assert_eq!(std::fs::read(sd.join("marker-2.mp4")).unwrap(), b"clip");
    assert_eq!(
        std::fs::read(sd.join("marker-2-vertical.mp4")).unwrap(),
        b"clip"
    );
}

// ---------- rendering a trim ----------

/// Marker 1 at a minute in, cut with a vertical layout for every scene: 30 s before and 15 s
/// after, so the clip is 25..70 s into the first recording file (it started 5 s in).
fn cut_for_trim(d: &TempDir) -> (Fake, ClipStore, ClipsConfig, PathBuf) {
    let rec = d.0.join("rec");
    std::fs::create_dir_all(&rec).unwrap();
    let fake = recording_fixture(&rec, true);
    let store = ClipStore::new(d.0.join("clips"));
    let config: ClipsConfig =
        toml::from_str("[[vertical]]\nregions = [{ x = 0, y = 0, w = 608, h = 1080 }]").unwrap();
    let markers = [marker(1, 60_000, None)];
    let dirs = [rec.clone()];
    cut_stream(
        &inputs(&markers, &[], &config, &dirs, &store),
        &fake,
        &|| false,
        &mut |_| {},
    )
    .unwrap();
    fake.jobs.borrow_mut().clear();
    (fake, store, config, rec)
}

fn trim(clip: &Clip, a: u64, b: u64, at: u64) -> Decision {
    decide(clip, Action::Trim, Some(a), Some(b), at).unwrap()
}

/// Saves a decision on marker 1 the way the API does.
fn apply(store: &ClipStore, d: impl FnOnce(&Clip) -> Decision) -> Clip {
    let mut clips = store.list(LIVE);
    let dir = store.stream_dir(LIVE);
    let d = d(&clips[0]);
    apply_decision(&dir, &mut clips[0], d);
    store.save(LIVE, &clips).unwrap();
    clips.remove(0)
}

/// Claims, renders and settles marker 1's trim; what `render_trim` came to.
fn run_trim(
    store: &ClipStore,
    config: &ClipsConfig,
    rec: &Path,
    fake: &Fake,
    stop: &dyn Fn() -> bool,
    heard: &RefCell<Vec<u8>>,
) -> Trimmed {
    let mut clips = store.list(LIVE);
    assert_eq!(next_trim(&clips), Some(1));
    start_trim(&mut clips[0], 1);
    store.save(LIVE, &clips).unwrap();
    let dir = store.stream_dir(LIVE);
    let dirs = [rec.to_path_buf()];
    let t = render_trim(
        &TrimInputs {
            config,
            canvas: (1920, 1080),
            recording_dirs: &dirs,
            dir: &dir,
        },
        &clips[0],
        fake,
        stop,
        &|p| heard.borrow_mut().push(p),
    );
    let mut clips = store.list(LIVE);
    settle_trim(&dir, &mut clips[0], t.clone(), 2);
    store.save(LIVE, &clips).unwrap();
    t
}

fn parts_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".part"))
        .collect()
}

#[test]
fn a_kept_trim_is_cut_again_from_the_recording_into_its_own_files() {
    let d = TempDir::new();
    let (fake, store, config, rec) = cut_for_trim(&d);
    let c = apply(&store, |c| trim(c, 5_000, 25_000, 7));
    let r = c.render.as_ref().unwrap();
    assert_eq!(r.state, RenderState::Queued);
    assert_eq!((r.in_ms, r.out_ms, r.at_ms), (5_000, 25_000, 7));

    let heard = RefCell::new(Vec::new());
    let t = run_trim(&store, &config, &rec, &fake, &|| false, &heard);
    assert!(matches!(t, Trimmed::Parts(_)), "{t:?}");
    let jobs = fake.jobs.borrow();
    assert_eq!(jobs.len(), 2, "landscape and vertical");
    for j in jobs.iter() {
        assert_eq!(j.pieces.len(), 1, "{j:?}");
        let p = &j.pieces[0];
        assert!(
            p.source.ends_with("castwright-20261220-190000-000.mkv"),
            "{j:?}"
        );
        // 25 s into the file is the clip's start; the trim is 5..25 s of the clip.
        assert_eq!((p.in_ms, p.out_ms), (30_000, 50_000));
    }
    assert!(jobs[0].vertical.is_none());
    assert_eq!(jobs[1].vertical.as_ref().unwrap().size, VERTICAL);
    assert!(jobs[1].out.ends_with("marker-1-vertical-trim.mp4.part"));
    drop(jobs);

    let c = &store.list(LIVE)[0];
    let r = c.render.as_ref().unwrap();
    assert_eq!(r.state, RenderState::Ready);
    assert_eq!(r.file.as_deref(), Some("marker-1-trim.mp4"));
    assert_eq!(r.vertical.as_deref(), Some("marker-1-vertical-trim.mp4"));
    assert_eq!(r.from, Some(RenderFrom::Recording));
    assert!(r.error.is_none());
    let sd = store.stream_dir(LIVE);
    assert_eq!(
        std::fs::read(sd.join("marker-1-trim.mp4")).unwrap(),
        b"clip"
    );
    assert!(sd.join("marker-1-vertical-trim.mp4").is_file());
    assert!(parts_in(&sd).is_empty());
    // The originals stay, and both trims are served.
    assert!(sd.join("marker-1.mp4").is_file());
    assert!(store.file(LIVE, "marker-1-trim.mp4").is_some());
    assert!(store.file(LIVE, "marker-1-vertical-trim.mp4").is_some());
    // Progress runs 0 to 100 without going back.
    let h = heard.borrow();
    assert_eq!((h.first(), h.last()), (Some(&0), Some(&100)));
    assert!(h.windows(2).all(|w| w[0] <= w[1]), "{h:?}");
    // Nothing left to render.
    assert_eq!(next_trim(&store.list(LIVE)), None);
}

#[test]
fn the_same_trim_again_is_left_alone_and_a_new_one_replaces_the_files() {
    let d = TempDir::new();
    let (fake, store, config, rec) = cut_for_trim(&d);
    apply(&store, |c| trim(c, 5_000, 25_000, 7));
    let heard = RefCell::new(Vec::new());
    run_trim(&store, &config, &rec, &fake, &|| false, &heard);

    let c = apply(&store, |c| trim(c, 5_000, 25_000, 8));
    assert_eq!(c.render.as_ref().unwrap().state, RenderState::Ready);
    assert_eq!(next_trim(&store.list(LIVE)), None, "no second render");

    // A new trim: queued, and the old files stay whole until the new ones replace them.
    let c = apply(&store, |c| trim(c, 10_000, 40_000, 9));
    let r = c.render.as_ref().unwrap();
    assert_eq!((r.state, r.file.as_deref()), (RenderState::Queued, None));
    let sd = store.stream_dir(LIVE);
    assert_eq!(
        std::fs::read(sd.join("marker-1-trim.mp4")).unwrap(),
        b"clip"
    );
    fake.jobs.borrow_mut().clear();
    run_trim(&store, &config, &rec, &fake, &|| false, &heard);
    assert_eq!(
        (
            fake.jobs.borrow()[0].pieces[0].in_ms,
            fake.jobs.borrow()[0].pieces[0].out_ms
        ),
        (35_000, 65_000)
    );
    let r = store.list(LIVE)[0].render.clone().unwrap();
    assert_eq!(
        (r.state, r.in_ms, r.out_ms),
        (RenderState::Ready, 10_000, 40_000)
    );
    assert!(parts_in(&sd).is_empty());

    // Keep (the whole clip) takes the trimmed files away; so would drop.
    let c = apply(&store, |c| decide(c, Action::Keep, None, None, 10).unwrap());
    assert!(c.render.is_none());
    assert!(!sd.join("marker-1-trim.mp4").exists());
    assert!(!sd.join("marker-1-vertical-trim.mp4").exists());
    assert!(sd.join("marker-1.mp4").is_file(), "the clip itself stays");
}

#[test]
fn without_the_recording_the_cut_clip_is_re_encoded() {
    let d = TempDir::new();
    let (fake, store, config, rec) = cut_for_trim(&d);
    apply(&store, |c| trim(c, 5_000, 25_000, 7));
    // The recording was moved off the machine.
    std::fs::remove_dir_all(&rec).unwrap();
    let heard = RefCell::new(Vec::new());
    run_trim(&store, &config, &rec, &fake, &|| false, &heard);
    let sd = store.stream_dir(LIVE);
    let jobs = fake.jobs.borrow();
    assert_eq!(jobs[0].pieces[0].source, sd.join("marker-1.mp4"));
    assert_eq!(jobs[1].pieces[0].source, sd.join("marker-1-vertical.mp4"));
    for j in jobs.iter() {
        assert_eq!(j.pieces.len(), 1);
        assert_eq!((j.pieces[0].in_ms, j.pieces[0].out_ms), (5_000, 25_000));
        assert!(
            j.vertical.is_none(),
            "the vertical clip is already vertical"
        );
    }
    let r = store.list(LIVE)[0].render.clone().unwrap();
    assert_eq!(
        (r.state, r.from),
        (RenderState::Ready, Some(RenderFrom::Clip))
    );
}

#[test]
fn a_trim_the_recording_holds_only_part_of_comes_from_the_clip() {
    let d = TempDir::new();
    let (fake, store, config, rec) = cut_for_trim(&d);
    apply(&store, |c| trim(c, 5_000, 25_000, 7));
    // The recording now seems to start mid-trim (say its sidecar was rewritten): the
    // recording can't hold all of it, so it isn't cut from there short.
    std::fs::write(
        rec.join("castwright-20261220-190000.json"),
        serde_json::to_vec(&Sidecar {
            started_ms: LIVE + 45_000,
            pauses: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();
    let heard = RefCell::new(Vec::new());
    run_trim(&store, &config, &rec, &fake, &|| false, &heard);
    let jobs = fake.jobs.borrow();
    assert!(
        jobs[0].pieces[0].source.ends_with("marker-1.mp4"),
        "{:?}",
        jobs[0]
    );
}

#[test]
fn going_live_mid_trim_queues_it_again_and_leaves_the_old_files() {
    let d = TempDir::new();
    let (mut fake, store, config, rec) = cut_for_trim(&d);
    apply(&store, |c| trim(c, 5_000, 25_000, 7));
    let heard = RefCell::new(Vec::new());
    run_trim(&store, &config, &rec, &fake, &|| false, &heard);
    apply(&store, |c| trim(c, 10_000, 40_000, 9));
    fake.jobs.borrow_mut().clear();
    // Live during the vertical render, after the landscape one finished.
    fake.live_after = Some(1);
    let t = run_trim(
        &store,
        &config,
        &rec,
        &fake,
        &|| fake.stop_now.get(),
        &heard,
    );
    assert_eq!(
        t,
        Trimmed::Stopped {
            in_ms: 10_000,
            out_ms: 40_000
        }
    );
    let sd = store.stream_dir(LIVE);
    assert!(parts_in(&sd).is_empty(), "{:?}", parts_in(&sd));
    let c = &store.list(LIVE)[0];
    let r = c.render.as_ref().unwrap();
    assert_eq!((r.state, r.in_ms), (RenderState::Queued, 10_000));
    // The first trim's files are whole, untouched by the stopped render.
    assert_eq!(
        std::fs::read(sd.join("marker-1-trim.mp4")).unwrap(),
        b"clip"
    );
    assert_eq!(
        std::fs::read(sd.join("marker-1-vertical-trim.mp4")).unwrap(),
        b"clip"
    );
    assert_eq!(
        next_trim(&store.list(LIVE)),
        Some(1),
        "rendered after the stream"
    );
    // Told before it starts: nothing renders at all.
    fake.jobs.borrow_mut().clear();
    let t = run_trim(&store, &config, &rec, &fake, &|| true, &heard);
    assert!(matches!(t, Trimmed::Stopped { .. }));
    assert!(fake.jobs.borrow().is_empty());
}

#[test]
fn a_render_the_review_moved_on_from_is_thrown_away() {
    let d = TempDir::new();
    let (fake, store, config, rec) = cut_for_trim(&d);
    apply(&store, |c| trim(c, 5_000, 25_000, 7));
    let mut clips = store.list(LIVE);
    start_trim(&mut clips[0], 1);
    let sd = store.stream_dir(LIVE);
    let dirs = [rec.clone()];
    let t = render_trim(
        &TrimInputs {
            config: &config,
            canvas: (1920, 1080),
            recording_dirs: &dirs,
            dir: &sd,
        },
        &clips[0],
        &fake,
        &|| false,
        &|_| {},
    );
    assert_eq!(parts_in(&sd).len(), 2);
    // Dropped while it rendered.
    store.save(LIVE, &clips).unwrap();
    let mut now = apply(&store, |c| decide(c, Action::Drop, None, None, 8).unwrap());
    assert!(!settle_trim(&sd, &mut now, t, 9));
    assert!(now.render.is_none());
    assert!(parts_in(&sd).is_empty());
    assert!(!sd.join("marker-1-trim.mp4").exists());
}

#[test]
fn a_failed_trim_says_why_and_saving_it_again_retries() {
    let d = TempDir::new();
    let (mut fake, store, config, rec) = cut_for_trim(&d);
    apply(&store, |c| trim(c, 5_000, 40_000, 7));
    // Cut again shorter: the trim no longer fits, and the re-cut queues it again.
    let shorter = ClipsConfig {
        before_s: Some(10),
        ..config.clone()
    };
    let markers = [marker(1, 60_000, None)];
    let dirs = [rec.clone()];
    let clips = cut_stream(
        &inputs(&markers, &[], &shorter, &dirs, &store),
        &fake,
        &|| false,
        &mut |_| {},
    )
    .unwrap()
    .clips;
    assert_eq!(clips[0].render.as_ref().unwrap().state, RenderState::Queued);
    fake.jobs.borrow_mut().clear();
    let heard = RefCell::new(Vec::new());
    let t = run_trim(&store, &shorter, &rec, &fake, &|| false, &heard);
    assert!(matches!(t, Trimmed::Failed { .. }), "{t:?}");
    assert!(fake.jobs.borrow().is_empty());
    let r = store.list(LIVE)[0].render.clone().unwrap();
    assert_eq!(r.state, RenderState::Failed);
    assert!(r.error.unwrap().contains("doesn't fit"));
    assert_eq!(
        next_trim(&store.list(LIVE)),
        None,
        "failed isn't retried by itself"
    );

    // A trim that fits; the vertical fails but the landscape one is ready, and says so.
    fake.fail_vertical = true;
    let c = apply(&store, |c| trim(c, 0, 20_000, 10));
    assert_eq!(c.render.as_ref().unwrap().state, RenderState::Queued);
    run_trim(&store, &shorter, &rec, &fake, &|| false, &heard);
    let r = store.list(LIVE)[0].render.clone().unwrap();
    assert_eq!(r.state, RenderState::Ready);
    assert_eq!(r.file.as_deref(), Some("marker-1-trim.mp4"));
    assert_eq!(r.vertical, None);
    assert!(r.error.unwrap().contains("no encoder"));
    assert!(parts_in(&store.stream_dir(LIVE)).is_empty());
}

#[test]
fn the_index_reads_without_a_render_and_writes_one_only_when_trimmed() {
    let d = TempDir::new();
    let (_fake, store, _config, _rec) = cut_for_trim(&d);
    let raw = std::fs::read_to_string(store.stream_dir(LIVE).join(INDEX)).unwrap();
    assert!(!raw.contains("\"render\""), "{raw}");
    apply(&store, |c| trim(c, 5_000, 25_000, 7));
    let raw = std::fs::read_to_string(store.stream_dir(LIVE).join(INDEX)).unwrap();
    assert!(raw.contains("\"state\": \"queued\""), "{raw}");
}

#[test]
fn a_clip_and_its_trim_across_the_hour_split_come_from_both_files() {
    let d = TempDir::new();
    let rec = d.0.join("rec");
    std::fs::create_dir_all(&rec).unwrap();
    let fake = recording_fixture(&rec, true);
    let store = ClipStore::new(d.0.join("clips"));
    let config: ClipsConfig =
        toml::from_str("[[vertical]]\nregions = [{ x = 0, y = 0, w = 608, h = 1080 }]").unwrap();
    // The recording started 5 s after go-live; its first file ends an hour later. The marker
    // is 10 s before that: 30 s before it is the first file, 15 s after reaches 5 s into the
    // second.
    let markers = [marker(1, 5_000 + HOUR - 10_000, None)];
    let dirs = [rec.clone()];
    let clips = cut_stream(
        &inputs(&markers, &[], &config, &dirs, &store),
        &fake,
        &|| false,
        &mut |_| {},
    )
    .unwrap()
    .clips;
    let c = &clips[0];
    assert!(c.error.is_none(), "{:?}", c.error);
    assert!(!c.clamped);
    assert_eq!(c.duration_ms, 45_000);
    assert_eq!(c.marker_in_ms, Some(30_000));
    assert_eq!(
        c.covers,
        Some(Window::around(LIVE + 5_000 + HOUR - 10_000, 30_000, 15_000))
    );
    let piece = |j: &RenderJob| -> Vec<(String, u64, u64)> {
        j.pieces
            .iter()
            .map(|p| {
                let name = p.source.file_name().unwrap().to_string_lossy().into_owned();
                (name, p.in_ms, p.out_ms)
            })
            .collect()
    };
    let want = |a: u64, b: u64| {
        vec![
            ("castwright-20261220-190000-000.mkv".to_string(), a, HOUR),
            ("castwright-20261220-190000-001.mkv".to_string(), 0, b),
        ]
    };
    {
        let jobs = fake.jobs.borrow();
        assert_eq!(jobs.len(), 2, "landscape and vertical");
        for j in jobs.iter() {
            assert_eq!(piece(j), want(HOUR - 40_000, 5_000));
            assert_eq!(j.len_ms(), 45_000);
        }
    }
    fake.jobs.borrow_mut().clear();

    // A trim of 20..42 s of the clip still crosses the split: cut again from both files.
    apply(&store, |c| trim(c, 20_000, 42_000, 7));
    let heard = RefCell::new(Vec::new());
    let t = run_trim(&store, &config, &rec, &fake, &|| false, &heard);
    assert!(matches!(t, Trimmed::Parts(_)), "{t:?}");
    {
        let jobs = fake.jobs.borrow();
        assert_eq!(jobs.len(), 2);
        for j in jobs.iter() {
            assert_eq!(piece(j), want(HOUR - 20_000, 2_000));
        }
    }
    let r = store.list(LIVE)[0].render.clone().unwrap();
    assert_eq!(
        (r.state, r.from),
        (RenderState::Ready, Some(RenderFrom::Recording))
    );
}
