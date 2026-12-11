// SPDX-License-Identifier: AGPL-3.0-or-later
//! Camera controls on a real camera (castwright/castwright#439). Runs only with
//! `CASTWRIGHT_TEST_CAMERA=/dev/videoN`, a UVC camera with automatic white balance that
//! nothing else is streaming from. Puts the camera's values back after.
//!
//! ```text
//! CASTWRIGHT_TEST_CAMERA=/dev/video6 cargo test -p castwright-media --test v4l2_controls_live
//! ```

use std::collections::BTreeMap;

use castwright_media::v4l2_controls::{Controls, V4l2Ctl, apply, list};

/// One camera, two tests: they take turns, or each undoes the other's changes mid-run.
static CAMERA: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn value(c: &[castwright_core::device_controls::Control], id: &str) -> Option<i64> {
    c.iter().find(|c| c.id == id).and_then(|c| c.value)
}

#[test]
fn modes_free_their_values_through_v4l2_ctl() {
    modes_free_their_values(&V4l2Ctl);
}

/// The same through the kernel's own ioctls (castwright/castwright#439): no `v4l2-ctl`.
#[cfg(target_os = "linux")]
#[test]
fn modes_free_their_values_natively() {
    modes_free_their_values(&castwright_media::v4l2_native::Native);
}

fn modes_free_their_values(ctl: &dyn Controls) {
    let _turn = CAMERA
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(dev) = std::env::var_os("CASTWRIGHT_TEST_CAMERA") else {
        eprintln!("CASTWRIGHT_TEST_CAMERA isn't set; skipping");
        return;
    };
    let dev = dev.to_string_lossy().into_owned();
    let before = list(ctl, &dev).unwrap();
    let ids = [
        "white_balance_automatic",
        "white_balance_temperature",
        "brightness",
    ];
    let original: BTreeMap<String, i64> = ids
        .iter()
        .filter_map(|id| Some((id.to_string(), value(&before, id)?)))
        .collect();
    assert_eq!(original.len(), 3, "the camera needs {ids:?}: {before:#?}");

    // Manual white balance in the same call as the temperature it frees.
    let manual = BTreeMap::from([
        ("white_balance_temperature".to_string(), 4000),
        ("white_balance_automatic".to_string(), 0),
        ("brightness".to_string(), 120),
    ]);
    let a = apply(ctl, &dev, &manual, true).unwrap();
    assert_eq!(a.skipped, [], "{a:#?}");
    assert_eq!(value(&a.controls, "white_balance_temperature"), Some(4000));
    assert_eq!(value(&a.controls, "brightness"), Some(120));

    // Back to automatic: the temperature is inactive again, so it's skipped, not forced.
    let auto = BTreeMap::from([
        ("white_balance_automatic".to_string(), 1),
        ("white_balance_temperature".to_string(), 4500),
    ]);
    let b = apply(ctl, &dev, &auto, true).unwrap();
    let skipped: Vec<_> = b.skipped.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(skipped, ["white_balance_temperature"], "{b:#?}");

    // Strict refuses a value out of range and touches nothing.
    let bad = BTreeMap::from([("brightness".to_string(), 9999)]);
    assert!(apply(ctl, &dev, &bad, true).is_err());
    assert_eq!(value(&list(ctl, &dev).unwrap(), "brightness"), Some(120));

    // Put it back: manual first so the original temperature takes, then the original mode.
    let mut restore = original.clone();
    restore.insert("white_balance_automatic".into(), 0);
    apply(ctl, &dev, &restore, false).unwrap();
    let r = apply(ctl, &dev, &original, false).unwrap();
    for (id, v) in &original {
        if id != "white_balance_temperature" || original["white_balance_automatic"] == 0 {
            assert_eq!(value(&r.controls, id), Some(*v), "{id} wasn't put back");
        }
    }
}
