// SPDX-License-Identifier: AGPL-3.0-or-later
//! Sources in their own processes: the engine binary started as a source host, frames back
//! through the socket, and what happens when the host dies.
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use castwright_core::model::{AudioPolicy, Id, Source, SourceKind};
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::MediaCaps;
use castwright_media::host::HostUnit;
use gstreamer as gst;

fn engine() -> PathBuf {
    env!("CARGO_BIN_EXE_castwright-engine").into()
}

fn source(kind: SourceKind) -> Source {
    Source {
        id: Id::new("bars"),
        name: "Bars".into(),
        kind,
        audio: AudioPolicy::Use,
        volume: 1.0,
        mute: false,
        offset_ms: 0,
        video_delay_ms: 0,
        fallback: None,
        profiles: Vec::new(),
        extra: Default::default(),
    }
}

fn bars() -> HostUnit {
    let s = source(SourceKind::TestPattern {
        pattern: "smpte".into(),
        width: 320,
        height: 240,
        fps: 30,
    });
    HostUnit::new(
        s,
        MediaCaps::default(),
        engine(),
        vec!["source-host".into()],
    )
}

/// Poll until `done` says yes or `secs` pass; the last health seen.
fn wait(unit: &mut HostUnit, secs: u64, done: impl Fn(&UnitHealth) -> bool) -> UnitHealth {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        let h = unit.health();
        if done(&h) || Instant::now() > end {
            return h;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn live(h: &UnitHealth) -> bool {
    matches!(h, UnitHealth::Live { fps: Some(f) } if *f > 20.0)
}

fn frame_ptr(unit: &HostUnit) -> Option<usize> {
    let mb = unit.mailbox();
    let s = mb.lock().unwrap();
    s.as_ref()
        .and_then(|s| s.buffer().map(|b| b.as_ptr() as usize))
}

#[test]
fn frames_from_a_source_host_reach_the_mailbox_as_they_were() {
    gst::init().unwrap();
    let mut unit = bars();
    unit.start().unwrap();
    let h = wait(&mut unit, 15, live);
    assert!(live(&h), "the host never went live: {h:?}");
    let sample = unit.mailbox().lock().unwrap().clone().expect("a frame");
    let caps = sample.caps().unwrap();
    let info = gstreamer_video::VideoInfo::from_caps(caps).unwrap();
    assert_eq!(
        (info.format(), info.width(), info.height()),
        (gstreamer_video::VideoFormat::Nv12, 320, 240)
    );
    let buf = sample.buffer_owned().unwrap();
    let frame = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(buf.as_ref(), &info)
        .expect("the frame maps with its own layout");
    // SMPTE bars: the top row runs from white-ish through to blue, so its luma varies.
    let y = frame.plane_data(0).unwrap();
    let row = &y[..320];
    assert!(row.iter().max().unwrap() - row.iter().min().unwrap() > 100);
    drop(frame);
    drop(sample);
    unit.stop();
    assert!(unit.mailbox().lock().unwrap().is_none());
}

#[test]
fn a_source_host_drops_frames_while_the_engine_holds_its_ring_and_resumes_when_let_go() {
    gst::init().unwrap();
    let mut unit = bars();
    unit.start().unwrap();
    assert!(live(&wait(&mut unit, 15, live)));
    // Hold three frames; with the mailbox's, that's every ring slot.
    let mut held = Vec::new();
    while held.len() < 3 {
        if let Some(s) = unit.mailbox().lock().unwrap().clone()
            && !held
                .iter()
                .any(|h: &gst::Sample| h.buffer().unwrap().as_ptr() == s.buffer().unwrap().as_ptr())
        {
            held.push(s);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // Frames already on their way still land: wait for the latest to hold still for 300 ms.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let stuck = loop {
        let before = frame_ptr(&unit);
        std::thread::sleep(Duration::from_millis(300));
        if frame_ptr(&unit) == before {
            break before;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "frames kept coming with every slot held"
        );
    };
    drop(held);
    // The mailbox's own frame is still held; releasing ours frees three slots.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while frame_ptr(&unit) == stuck {
        assert!(
            std::time::Instant::now() < deadline,
            "frames didn't resume once let go"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(live(&unit.health()));
}

#[test]
fn a_killed_source_host_fails_fast_keeps_its_last_frame_and_restarts() {
    gst::init().unwrap();
    let mut unit = bars();
    unit.start().unwrap();
    assert!(live(&wait(&mut unit, 15, live)));
    let pid = unit.pid().unwrap() as i32;
    let before = frame_ptr(&unit);
    assert!(before.is_some());
    let killed = Instant::now();
    std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    let h = wait(&mut unit, 3, |h| matches!(h, UnitHealth::Failed(_)));
    assert!(
        matches!(&h, UnitHealth::Failed(why) if why.contains("killed")),
        "{h:?}"
    );
    assert!(killed.elapsed() < Duration::from_secs(3));
    // The last frame stays, still readable, until the unit is restarted.
    let last = unit
        .mailbox()
        .lock()
        .unwrap()
        .clone()
        .expect("the last frame");
    assert!(last.buffer().unwrap().map_readable().is_ok());
    drop(last);
    unit.start().unwrap();
    assert!(
        live(&wait(&mut unit, 15, live)),
        "no frames after a restart"
    );
    assert_ne!(unit.pid(), Some(pid as u32));
}

#[test]
fn a_source_that_fails_in_its_host_says_why() {
    gst::init().unwrap();
    let s = source(SourceKind::V4l2 {
        device: "/dev/castwright-no-such-camera".into(),
        format: None,
        width: Some(640),
        height: Some(480),
        fps: Some(30),
        controls: Default::default(),
    });
    let mut unit = HostUnit::new(
        s,
        MediaCaps::default(),
        engine(),
        vec!["source-host".into()],
    );
    // A pipeline that won't play fails at start inside the host.
    let _ = unit.start();
    let h = wait(&mut unit, 10, |h| matches!(h, UnitHealth::Failed(_)));
    let UnitHealth::Failed(why) = h else {
        panic!("still {h:?}")
    };
    assert!(
        !why.contains("process"),
        "the host's own reason, not how it ended: {why}"
    );
}

#[test]
fn a_host_outlives_the_thread_that_started_it() {
    gst::init().unwrap();
    // The supervisor starts units from threads that end; the host must keep running.
    let mut unit = std::thread::spawn(|| {
        let mut unit = bars();
        unit.start().unwrap();
        unit
    })
    .join()
    .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let h = wait(&mut unit, 15, live);
    assert!(live(&h), "{h:?}");
}

#[test]
fn a_hosted_audio_file_plays_into_the_mixers_channel() {
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;
    gst::init().unwrap();
    // A second of a 440 Hz tone.
    let dir = std::env::temp_dir().join(format!("cw-host-audio-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("tone.wav");
    let make = gst::parse::launch(&format!(
        "audiotestsrc num-buffers=50 freq=440 volume=0.5 ! audio/x-raw,rate=48000,channels=2 ! wavenc ! filesink location={}",
        wav.display()
    ))
    .unwrap();
    make.set_state(gst::State::Playing).unwrap();
    make.bus()
        .unwrap()
        .timed_pop_filtered(gst::ClockTime::from_seconds(10), &[gst::MessageType::Eos])
        .expect("the tone was written");
    make.set_state(gst::State::Null).unwrap();

    let mut s = source(SourceKind::Media {
        path: wav.clone(),
        looping: true,
    });
    s.id = Id::new("tone");
    let mut unit = HostUnit::new(
        s,
        MediaCaps::default(),
        engine(),
        vec!["source-host".into()],
    );
    // What the mixer would read.
    let listen = gst::parse::launch(&format!(
        "interaudiosrc channel={} ! {} ! appsink name=out sync=false",
        castwright_media::audio_channel("tone"),
        castwright_media::MIX_CAPS
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    listen.set_state(gst::State::Playing).unwrap();
    unit.start().unwrap();
    let out = listen
        .by_name("out")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    let mut loudest = 0f32;
    while Instant::now() < end && loudest < 0.2 {
        if let Some(sample) = out.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
            let map = sample.buffer().unwrap().map_readable().unwrap();
            for c in map.as_chunks::<4>().0 {
                loudest = loudest.max(f32::from_le_bytes(*c).abs());
            }
        }
    }
    listen.set_state(gst::State::Null).unwrap();
    unit.stop();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        loudest > 0.2,
        "the mixer's channel stayed quiet (peak {loudest})"
    );
}

/// Start `unit`; how long its first frame takes to reach the mailbox, and how many different
/// frames it shows in the second after that.
fn first_frame_and_rate(mut unit: HostUnit) -> (Duration, usize) {
    let started = Instant::now();
    unit.start().unwrap();
    let end = started + Duration::from_secs(15);
    while frame_ptr(&unit).is_none() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    let first = started.elapsed();
    assert!(frame_ptr(&unit).is_some(), "no frame in 15 s");
    std::thread::sleep(Duration::from_millis(500));
    // Count changes of frame, not distinct buffers: a freed copy's memory can come back.
    let mut changes = 0;
    let mut last = frame_ptr(&unit);
    let end = Instant::now() + Duration::from_secs(1);
    while Instant::now() < end {
        let now = frame_ptr(&unit);
        if now != last {
            changes += 1;
            last = now;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    unit.stop();
    (first, changes)
}

fn bars_delayed(ms: u32) -> HostUnit {
    let mut s = source(SourceKind::TestPattern {
        pattern: "smpte".into(),
        width: 320,
        height: 240,
        fps: 30,
    });
    s.video_delay_ms = ms;
    HostUnit::new(
        s,
        MediaCaps::default(),
        engine(),
        vec!["source-host".into()],
    )
}

#[test]
fn a_video_delay_shows_frames_that_much_later_at_full_rate() {
    gst::init().unwrap();
    let (plain, _) = first_frame_and_rate(bars());
    let (late, rate) = first_frame_and_rate(bars_delayed(1000));
    let extra = late.saturating_sub(plain);
    assert!(
        (Duration::from_millis(600)..Duration::from_millis(1600)).contains(&extra),
        "1 s of delay added {extra:?} (first frame plain {plain:?}, delayed {late:?})"
    );
    // Held frames are copies, each a new buffer, and the host's ring never runs dry.
    assert!(
        rate >= 20,
        "only {rate} frames shown in a second while delayed"
    );
}
