// SPDX-License-Identifier: AGPL-3.0-or-later
//! The mixer against two fake audio sources sending on their inter-pipeline channels.
#![cfg(feature = "gst")]

use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::mixer::{MixerControl, MixerUnit, Strip};
use castwright_media::{MIX_CAPS, PROGRAM_AUDIO_CHANNEL, audio_channel};
use gstreamer as gst;
use gstreamer::prelude::*;

/// A sine at `volume` sending on source `id`'s channel, like a mic would.
fn fake_source(id: &str, volume: f64) -> Option<gst::Pipeline> {
    gst::init().ok()?;
    if gst::ElementFactory::find("interaudiosink").is_none() {
        eprintln!("skipping: GStreamer's inter plugin isn't installed");
        return None;
    }
    let p = gst::parse::launch(&format!(
        "audiotestsrc is-live=true wave=sine volume={volume} ! {MIX_CAPS} ! interaudiosink channel={}",
        audio_channel(id)
    ))
    .ok()?
    .downcast::<gst::Pipeline>()
    .ok()?;
    p.set_state(gst::State::Playing).ok()?;
    Some(p)
}

fn peak(ctl: &MixerControl, id: &str) -> f64 {
    ctl.status()
        .into_iter()
        .find(|s| s.strip.source == id)
        .unwrap()
        .peak_db
}

fn wait(mut f: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        if f() {
            return true;
        }
        sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn strips_meter_mute_and_survive_a_dead_source() {
    let Some(mic) = fake_source("t-mic", 0.5) else {
        return;
    };
    let Some(music) = fake_source("t-music", 0.1) else {
        return;
    };
    let ctl = Arc::new(MixerControl::new(vec![
        Strip::new("t-mic"),
        Strip::new("t-music"),
    ]));
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();

    // Listen to the finished mix on the program channel.
    let out = gst::parse::launch(&format!(
        "interaudiosrc channel={PROGRAM_AUDIO_CHANNEL} ! {MIX_CAPS} ! appsink name=out max-buffers=4 drop=true sync=false"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    out.set_state(gst::State::Playing).unwrap();
    let sink = out
        .by_name("out")
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();

    assert!(
        wait(|| peak(&ctl, "t-mic") > -7.0 && peak(&ctl, "t-music") > -21.0),
        "{:?}",
        ctl.status()
    );
    eprintln!(
        "levels: mic {:.1} dB, music {:.1} dB",
        peak(&ctl, "t-mic"),
        peak(&ctl, "t-music")
    );
    assert!(
        (peak(&ctl, "t-mic") - -6.0).abs() < 0.5,
        "a 0.5 sine peaks at -6 dBFS"
    );

    let mut heard = 0.0f32;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while heard <= 0.3 && std::time::Instant::now() < until {
        if let Some(s) = sink.try_pull_sample(gst::ClockTime::from_mseconds(200))
            && let Some(map) = s.buffer().and_then(|b| b.map_readable().ok())
        {
            heard = heard.max(castwright_media::mixer::peak_f32(&map));
        }
    }
    assert!(heard > 0.3, "the mix reaches the program channel: {heard}");

    ctl.set("t-mic", None, Some(true), None).unwrap();
    assert!(
        wait(|| peak(&ctl, "t-mic") == f64::NEG_INFINITY),
        "muted strip is silent"
    );

    music.set_state(gst::State::Null).unwrap();
    assert!(
        wait(|| peak(&ctl, "t-music") == f64::NEG_INFINITY),
        "dead source → silent strip"
    );
    sleep(Duration::from_millis(600));
    assert!(
        matches!(mixer.health(), UnitHealth::Live { .. }),
        "the mix keeps running: {:?}",
        mixer.health()
    );

    mixer.stop();
    out.set_state(gst::State::Null).unwrap();
    mic.set_state(gst::State::Null).unwrap();
}

#[test]
fn strips_join_and_leave_a_running_mix() {
    let Some(mic) = fake_source("j-mic", 0.5) else {
        return;
    };
    let Some(music) = fake_source("j-music", 0.25) else {
        return;
    };
    let ctl = Arc::new(MixerControl::new(vec![Strip::new("j-mic")]));
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    assert!(wait(|| peak(&ctl, "j-mic") > -7.0), "{:?}", ctl.status());
    ctl.set("j-mic", Some(0.5), None, None).unwrap();

    // Added while it runs: heard at once, and the mic keeps its settings and keeps playing.
    ctl.replace_strips(vec![Strip::new("j-mic"), Strip::new("j-music")])
        .unwrap();
    assert!(
        wait(|| peak(&ctl, "j-music") > -13.0),
        "the new strip meters: {:?}",
        ctl.status()
    );
    assert_eq!(ctl.status()[0].strip.volume, 0.5);
    assert!(wait(|| peak(&ctl, "j-mic") > -13.0), "{:?}", ctl.status());

    // Removed while it runs: gone, and the music plays on.
    ctl.replace_strips(vec![Strip::new("j-music")]).unwrap();
    assert_eq!(ctl.status().len(), 1);
    sleep(Duration::from_millis(400));
    assert!(wait(|| peak(&ctl, "j-music") > -13.0), "{:?}", ctl.status());
    assert!(
        matches!(mixer.health(), UnitHealth::Live { .. }),
        "the mix keeps running: {:?}",
        mixer.health()
    );

    mixer.stop();
    mic.set_state(gst::State::Null).unwrap();
    music.set_state(gst::State::Null).unwrap();
}
