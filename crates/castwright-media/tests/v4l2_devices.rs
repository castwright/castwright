// SPDX-License-Identifier: AGPL-3.0-or-later
//! Real-device tests. Each runs only when its device is named in the environment, so CI (no
//! cameras) skips them and the bench runs them:
//!
//! ```sh
//! CW_TEST_V4L2_RAW=/dev/video10 CW_TEST_V4L2_MJPEG=/dev/video0 cargo test -p castwright-media --features gst
//! ```
#![cfg(feature = "gst")]

use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::model::{AudioPolicy, Id, Source, SourceKind, V4l2Format};
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::{MediaCaps, source_unit};

fn device(var: &str) -> Option<String> {
    let d = std::env::var(var).ok();
    if d.is_none() {
        eprintln!("skipping: set {var} to a V4L2 device to run this test");
    }
    d
}

fn v4l2(device: String, format: Option<V4l2Format>, size: Option<(u32, u32, u32)>) -> Source {
    Source {
        fallback: None,
        id: Id::new("cam"),
        name: "cam".into(),
        kind: SourceKind::V4l2 {
            device,
            format,
            width: size.map(|s| s.0),
            height: size.map(|s| s.1),
            fps: size.map(|s| s.2),
            controls: Default::default(),
        },
        audio: AudioPolicy::Use,
        volume: 1.0,
        mute: false,
        offset_ms: 0,
        video_delay_ms: 0,
        profiles: Vec::new(),
        extra: Default::default(),
    }
}

/// Poll until the unit reports a measured fps, or give up after 8 s.
fn live_fps(unit: &mut dyn Unit) -> f32 {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(8) {
        match unit.health() {
            UnitHealth::Live { fps: Some(f) } => return f,
            UnitHealth::Failed(e) => panic!("unit failed: {e}"),
            _ => sleep(Duration::from_millis(250)),
        }
    }
    panic!("never went live with a measured fps");
}

#[test]
fn raw_loopback_feed_goes_live() {
    let Some(dev) = device("CW_TEST_V4L2_RAW") else {
        return;
    };
    let mut u = source_unit(&v4l2(dev, None, None), MediaCaps::detect()).unwrap();
    u.start().unwrap();
    let fps = live_fps(u.as_mut());
    eprintln!("raw feed live at {fps:.1} fps");
    assert!(fps > 5.0, "fps {fps}");
    u.stop();
}

#[test]
fn mjpeg_camera_goes_live_at_its_rate() {
    let Some(dev) = device("CW_TEST_V4L2_MJPEG") else {
        return;
    };
    let mut u = source_unit(
        &v4l2(dev, Some(V4l2Format::Mjpeg), Some((1280, 720, 30))),
        MediaCaps::detect(),
    )
    .unwrap();
    u.start().unwrap();
    let fps = live_fps(u.as_mut());
    eprintln!(
        "MJPEG camera live at {fps:.1} fps (VA JPEG: {})",
        MediaCaps::detect().va_jpeg
    );
    assert!((20.0..=35.0).contains(&fps), "fps {fps}");
    u.stop();
}

#[test]
fn a_missing_device_fails_instead_of_hanging() {
    if std::env::var("CW_TEST_V4L2_RAW").is_err() {
        eprintln!("skipping: needs a machine with GStreamer's v4l2 plugin (set CW_TEST_V4L2_RAW)");
        return;
    }
    let mut u = source_unit(
        &v4l2("/dev/video99".into(), None, None),
        MediaCaps::detect(),
    )
    .unwrap();
    let started = u.start();
    let t0 = Instant::now();
    let failed = started.is_err()
        || loop {
            match u.health() {
                UnitHealth::Failed(_) => break true,
                _ if t0.elapsed() > Duration::from_secs(5) => break false,
                _ => sleep(Duration::from_millis(100)),
            }
        };
    assert!(
        failed,
        "a missing device must fail so the supervisor can back off and retry"
    );
}
