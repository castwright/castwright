// SPDX-License-Identifier: AGPL-3.0-or-later
//! Camera controls against a real listing: the PIXY on the bench, as `v4l2-ctl 1.32.0`
//! printed it (castwright/castwright#439).

use std::collections::BTreeMap;

use castwright_core::device_controls::{ControlKind, check, parse_v4l2_ctl, split_modes};

const PIXY: &str = include_str!("fixtures/pixy-ctrls.txt");

#[test]
fn reads_the_pixys_controls() {
    let c = parse_v4l2_ctl(PIXY);
    let ids: Vec<&str> = c.iter().map(|c| c.id.as_str()).collect();
    // zoom_continuous (min = max = 0) has nothing to choose, so it's left out.
    assert_eq!(
        ids,
        [
            "brightness",
            "contrast",
            "saturation",
            "hue",
            "white_balance_automatic",
            "gamma",
            "gain",
            "power_line_frequency",
            "white_balance_temperature",
            "sharpness",
            "backlight_compensation",
            "auto_exposure",
            "exposure_time_absolute",
            "pan_absolute",
            "tilt_absolute",
            "focus_absolute",
            "focus_automatic_continuous",
            "zoom_absolute",
        ]
    );
    let by = |id: &str| c.iter().find(|c| c.id == id).unwrap();

    let wb = by("white_balance_temperature");
    assert_eq!(wb.name, "White balance temperature");
    assert_eq!(wb.group, "User Controls");
    assert_eq!(
        wb.kind,
        ControlKind::Int {
            min: 2300,
            max: 7500,
            step: 1
        }
    );
    assert_eq!((wb.default, wb.value), (Some(5000), Some(4800)));

    let ae = by("auto_exposure");
    assert_eq!(ae.group, "Camera Controls");
    assert_eq!(ae.value, Some(1));
    let ControlKind::Menu { options } = &ae.kind else {
        panic!("{ae:?}")
    };
    let labels: Vec<_> = options
        .iter()
        .map(|o| (o.value, o.label.as_str()))
        .collect();
    assert_eq!(labels, [(1, "Manual Mode"), (3, "Aperture Priority Mode")]);

    assert!(by("focus_absolute").inactive);
    assert!(!by("zoom_absolute").inactive);
    assert_eq!(by("white_balance_automatic").kind, ControlKind::Bool);
}

#[test]
fn checks_values() {
    let c = parse_v4l2_ctl(PIXY);
    let ok = BTreeMap::from([
        ("zoom_absolute".to_string(), 120),
        ("auto_exposure".to_string(), 3),
        ("pan_absolute".to_string(), 7200),
    ]);
    check(&c, &ok).unwrap();

    let bad = |id: &str, v: i64| check(&c, &BTreeMap::from([(id.to_string(), v)])).unwrap_err();
    assert!(bad("zoom_absolute", 151).contains("100 to 150"));
    assert!(bad("auto_exposure", 2).contains("1 (Manual Mode)"));
    assert!(bad("pan_absolute", 100).contains("steps of 3600"));
    assert!(bad("white_balance_automatic", 2).contains("on or off"));
    assert!(bad("iris", 1).contains("no control `iris`"));
}

#[test]
fn modes_go_first_in_the_devices_order() {
    let c = parse_v4l2_ctl(PIXY);
    let values = BTreeMap::from([
        ("exposure_time_absolute".to_string(), 400),
        ("auto_exposure".to_string(), 1),
        ("white_balance_temperature".to_string(), 4500),
        ("white_balance_automatic".to_string(), 0),
        ("not_on_this_camera".to_string(), 1),
    ]);
    let (modes, rest) = split_modes(&c, &values);
    assert_eq!(
        modes,
        [
            ("white_balance_automatic".to_string(), 0),
            ("auto_exposure".to_string(), 1)
        ]
    );
    assert_eq!(
        rest,
        [
            ("white_balance_temperature".to_string(), 4500),
            ("exposure_time_absolute".to_string(), 400)
        ]
    );
}

#[test]
fn saved_controls_survive_an_edit_saved_to_the_file() {
    use castwright_core::edit::{Document, Op};
    use castwright_core::model::{Id, SourceKind};

    let dir = std::env::temp_dir().join(format!("cw-controls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bench.toml");
    std::fs::write(&path, include_str!("fixtures/bench.toml")).unwrap();

    let mut doc = Document::open(&path).unwrap();
    let mut pixy = doc.config().source(&Id::new("pixy")).unwrap().clone();
    let SourceKind::V4l2 { controls, .. } = &mut pixy.kind else {
        panic!("pixy is v4l2")
    };
    controls.insert("zoom_absolute".into(), 120);
    controls.insert("auto_exposure".into(), 1);
    let change = doc.apply(Op::SetSource { source: pixy }).unwrap();
    assert_eq!(change.save_error, None);

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("zoom_absolute = 120"), "{text}");
    let back = castwright_core::Config::load(&path).unwrap();
    let saved = back
        .source(&Id::new("pixy"))
        .unwrap()
        .kind
        .controls()
        .unwrap();
    assert_eq!(
        saved,
        &BTreeMap::from([("auto_exposure".into(), 1), ("zoom_absolute".into(), 120)])
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A cheap webcam's quirks: a write-only menu, and a mode whose value isn't one it lists.
#[test]
fn reads_a_quirky_webcam() {
    let c = parse_v4l2_ctl(include_str!("fixtures/yw3609a-ctrls.txt"));
    let by = |id: &str| c.iter().find(|c| c.id == id).unwrap();
    let plf = by("power_line_frequency");
    assert_eq!(plf.value, None, "write-only: its value can't be read");
    assert_eq!(plf.default, Some(1));
    assert!(by("white_balance_temperature").inactive);
    let ae = by("auto_exposure");
    assert_eq!(ae.value, Some(0));
    assert!(ae.check(0).is_err(), "0 isn't a mode it offers");
    assert!(ae.check(1).is_ok());
}

/// A Mevo's SRT source with `camera = "mevo"` keeps controls; a plain SRT stream has none, and
/// a controls-only change to it is a retune, not a restart (castwright/castwright#444).
#[test]
fn a_mevo_source_keeps_controls() {
    use castwright_core::model::{CameraKind, Source, SourceKind};
    let text = r#"
id = "mevo-srt"
name = "Mevo SRT"
kind = "srt"
uri = "srt://192.168.7.33:4201"
camera = "mevo"
controls = { zoom = 150, ev_correction = -6 }
"#;
    let s: Source = toml::from_str(text).unwrap();
    assert!(matches!(
        s.kind,
        SourceKind::Srt {
            camera: Some(CameraKind::Mevo),
            ..
        }
    ));
    assert_eq!(s.kind.controls().unwrap()["zoom"], 150);
    let mut next = s.clone();
    next.kind.controls_mut().unwrap().insert("zoom".into(), 200);
    assert!(s.controls_only_change(&next));

    let plain: Source =
        toml::from_str("id = \"r\"\nname = \"R\"\nkind = \"srt\"\nuri = \"srt://h:1\"\n").unwrap();
    assert!(plain.kind.controls().is_none());
    // Written back out, a plain stream doesn't grow the new keys.
    let out = toml::to_string(&plain).unwrap();
    assert!(
        !out.contains("camera") && !out.contains("controls"),
        "{out}"
    );
}
