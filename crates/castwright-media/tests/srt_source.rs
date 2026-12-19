// SPDX-License-Identifier: AGPL-3.0-or-later
//! The SRT camera source against a local HEVC sender standing in for the Mevo. Skips itself
//! where GStreamer lacks the SRT plugin or an HEVC encoder (e.g. CI runners).
#![cfg(feature = "gst")]

use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::model::{AudioPolicy, Codec, Id, Source, SourceKind};
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::{MediaCaps, source_unit};
use gstreamer as gst;
use gstreamer::prelude::*;

/// A local SRT listener sending HEVC test video in MPEG-TS, like the Mevo does.
fn sender(port: u16) -> Option<gst::Pipeline> {
    gst::init().ok()?;
    let have = |e: &str| gst::ElementFactory::find(e).is_some();
    if !have("srtsink") || !have("srtsrc") || !have("mpegtsmux") {
        eprintln!("skipping: GStreamer SRT/MPEG-TS plugins not installed");
        return None;
    }
    let enc = if have("vah265enc") {
        "vapostproc ! vah265enc"
    } else if have("x265enc") {
        "x265enc speed-preset=ultrafast tune=zerolatency"
    } else {
        eprintln!("skipping: no HEVC encoder");
        return None;
    };
    let desc = format!(
        "videotestsrc is-live=true ! video/x-raw,format=NV12,width=640,height=360,framerate=30/1 ! {enc} \
         ! h265parse config-interval=-1 ! mpegtsmux ! srtsink uri=srt://:{port}?mode=listener wait-for-connection=false"
    );
    let p = gst::parse::launch(&desc)
        .ok()?
        .downcast::<gst::Pipeline>()
        .ok()?;
    p.set_state(gst::State::Playing).ok()?;
    Some(p)
}

fn srt_source(port: u16) -> Source {
    Source {
        fallback: None,
        id: Id::new("mevo"),
        name: "Mevo stand-in".into(),
        kind: SourceKind::Srt {
            uri: format!("srt://127.0.0.1:{port}"),
            codec: Codec::Hevc,
            latency_ms: 120,
            stall_timeout_s: 1,
            camera: None,
            controls: Default::default(),
        },
        audio: AudioPolicy::Drop,
        volume: 1.0,
        mute: false,
        offset_ms: 0,
        video_delay_ms: 0,
        profiles: Vec::new(),
        extra: Default::default(),
    }
}

/// The lowest rate a 30 fps camera may report. macOS CI runners are slow, shared VMs.
const MIN_FPS: f32 = if cfg!(target_os = "macos") {
    10.0
} else {
    20.0
};

fn wait_for(unit: &mut dyn Unit, secs: u64, want: impl Fn(&UnitHealth) -> bool) -> UnitHealth {
    let t0 = Instant::now();
    loop {
        let h = unit.health();
        if want(&h) || t0.elapsed() > Duration::from_secs(secs) {
            return h;
        }
        sleep(Duration::from_millis(200));
    }
}

#[test]
fn srt_camera_goes_live_stalls_and_recovers() {
    let port = 47_201;
    let Some(tx) = sender(port) else { return };
    let mut unit = source_unit(&srt_source(port), MediaCaps::detect()).unwrap();
    unit.start().unwrap();

    // The rate is measured over a window: poll until it settles in range, not just live.
    let h = wait_for(
        unit.as_mut(),
        10,
        |h| matches!(h, UnitHealth::Live { fps: Some(f) } if (MIN_FPS..=35.0).contains(f)),
    );
    let UnitHealth::Live { fps: Some(fps) } = h else {
        panic!("never went live: {h:?}")
    };
    eprintln!("live at {fps:.1} fps");
    assert!((MIN_FPS..=35.0).contains(&fps), "fps {fps}");

    // The camera stops sending (like the Mevo's known failure): the source must say so.
    tx.set_state(gst::State::Null).unwrap();
    let h = wait_for(unit.as_mut(), 6, |h| !matches!(h, UnitHealth::Live { .. }));
    eprintln!("after the sender died: {h:?}");
    assert!(
        matches!(h, UnitHealth::Stalled | UnitHealth::Failed(_)),
        "{h:?}"
    );

    // The camera comes back; the supervisor's restart (stop + start) reconnects.
    let tx = sender(port).unwrap();
    unit.stop();
    unit.start().unwrap();
    let h = wait_for(unit.as_mut(), 10, |h| {
        matches!(h, UnitHealth::Live { fps: Some(_) })
    });
    eprintln!("after restart: {h:?}");
    assert!(matches!(h, UnitHealth::Live { .. }), "{h:?}");
    unit.stop();
    tx.set_state(gst::State::Null).unwrap();
}
