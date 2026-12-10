// SPDX-License-Identifier: AGPL-3.0-or-later
//! Media file, image and colour sources against fixtures this test generates with GStreamer.
#![cfg(feature = "gst")]

use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::model::{AudioPolicy, Id, Source, SourceKind};
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::{MediaCaps, source_unit};
use gstreamer as gst;
use gstreamer::prelude::*;

fn source(kind: SourceKind) -> Source {
    Source {
        fallback: None,
        id: Id::new("f"),
        name: "f".into(),
        kind,
        audio: AudioPolicy::Use,
        volume: 1.0,
        profiles: Vec::new(),
        extra: Default::default(),
    }
}

/// Run a gst-launch description to EOS; returns false if an element is missing.
fn render(desc: &str) -> bool {
    gst::init().unwrap();
    let Ok(p) = gst::parse::launch(desc) else {
        return false;
    };
    p.set_state(gst::State::Playing).unwrap();
    let bus = p.bus().unwrap();
    let ok = matches!(
        bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error]
        )
        .map(|m| m.type_()),
        Some(gst::MessageType::Eos)
    );
    p.set_state(gst::State::Null).unwrap();
    ok
}

fn fixtures() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cw-media-fixtures-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn health_after(unit: &mut dyn Unit, secs: f32) -> UnitHealth {
    let t0 = Instant::now();
    let mut h = unit.health();
    while t0.elapsed().as_secs_f32() < secs {
        sleep(Duration::from_millis(200));
        h = unit.health();
        if matches!(h, UnitHealth::Failed(_)) {
            break;
        }
    }
    h
}

fn run(kind: SourceKind, secs: f32) -> UnitHealth {
    let mut u = source_unit(&source(kind), MediaCaps::detect()).expect("supported kind");
    u.start().unwrap();
    let h = health_after(u.as_mut(), secs);
    u.stop();
    h
}

/// The lowest rate a 30 fps source may report. macOS CI runners are slow, shared VMs.
const MIN_FPS: f32 = if cfg!(target_os = "macos") {
    10.0
} else {
    25.0
};

/// Start `kind` and poll until it's live at about 30 fps, giving up after 8 s: the rate is
/// measured over a window, so the first readings can sit low while it starts.
fn live_at_rate(kind: SourceKind) -> UnitHealth {
    let mut u = source_unit(&source(kind), MediaCaps::detect()).expect("supported kind");
    u.start().unwrap();
    let t0 = Instant::now();
    let h = loop {
        let h = u.health();
        let done = matches!(h, UnitHealth::Live { fps: Some(f) } if (MIN_FPS..=35.0).contains(&f))
            || matches!(h, UnitHealth::Failed(_))
            || t0.elapsed() > Duration::from_secs(8);
        if done {
            break h;
        }
        sleep(Duration::from_millis(200));
    };
    u.stop();
    h
}

fn need(path: &Path, desc: &str) -> bool {
    path.exists() || render(desc) || {
        eprintln!("skipping: couldn't render fixture {}", path.display());
        false
    }
}

#[test]
fn image_with_alpha_goes_live() {
    let png = fixtures().join("logo.png");
    if !need(
        &png,
        &format!(
            "videotestsrc num-buffers=1 pattern=ball ! video/x-raw,format=RGBA,width=160,height=160 ! pngenc ! filesink location={}",
            png.display()
        ),
    ) {
        return;
    }
    let h = live_at_rate(SourceKind::Image { path: png });
    eprintln!("image: {h:?}");
    assert!(
        matches!(h, UnitHealth::Live { fps: Some(f) } if (MIN_FPS..=35.0).contains(&f)),
        "{h:?}"
    );
}

#[test]
fn colour_goes_live() {
    gst::init().unwrap();
    let h = run(
        SourceKind::Color {
            color: "#20406080".into(),
        },
        1.5,
    );
    assert!(matches!(h, UnitHealth::Live { .. }), "{h:?}");
}

#[test]
fn looping_audio_keeps_playing_past_its_end() {
    let wav = fixtures().join("music.wav");
    if !need(
        &wav,
        &format!(
            "audiotestsrc num-buffers=86 samplesperbuffer=1024 ! audio/x-raw,rate=44100,channels=2 ! wavenc ! filesink location={}",
            wav.display()
        ),
    ) {
        return;
    }
    // A 2 s file, watched for 4.5 s: it must loop, not end.
    let h = run(
        SourceKind::Media {
            path: wav,
            looping: true,
        },
        4.5,
    );
    eprintln!("looping wav after 4.5 s: {h:?}");
    assert!(matches!(h, UnitHealth::Live { .. }), "{h:?}");
}

#[test]
fn non_looping_video_ends() {
    let mp4 = fixtures().join("intro.mp4");
    let have = |e: &str| {
        gst::init().unwrap();
        gst::ElementFactory::find(e).is_some()
    };
    let enc = if have("vah264enc") {
        "vapostproc ! vah264enc"
    } else if have("x264enc") {
        "x264enc"
    } else {
        return;
    };
    if !need(
        &mp4,
        &format!(
            "videotestsrc num-buffers=60 ! video/x-raw,format=NV12,width=320,height=180,framerate=30/1 ! {enc} ! h264parse ! mp4mux ! filesink location={}",
            mp4.display()
        ),
    ) {
        return;
    }
    let mut u = source_unit(
        &source(SourceKind::Media {
            path: mp4,
            looping: false,
        }),
        MediaCaps::detect(),
    )
    .unwrap();
    u.start().unwrap();
    let live = health_after(u.as_mut(), 1.0);
    assert!(
        matches!(live, UnitHealth::Live { .. }),
        "plays first: {live:?}"
    );
    let end = health_after(u.as_mut(), 3.0);
    eprintln!("non-looping mp4 after its 2 s: {end:?}");
    assert_eq!(end, UnitHealth::Failed("stream ended".into()));
    u.stop();
}
