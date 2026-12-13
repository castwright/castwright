// SPDX-License-Identifier: AGPL-3.0-or-later
//! The mixer against two fake audio sources sending on their inter-pipeline channels.
#![cfg(feature = "gst")]

use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::mixer::{
    AudioFilter, BusSpec, Ducking, MixerControl, MixerUnit, SendPoint, Strip,
};
use castwright_media::{MIX_CAPS, PROGRAM_AUDIO_CHANNEL, audio_channel, bus_channel};
use gstreamer as gst;
use gstreamer::prelude::*;

/// A sine at `volume` sending on source `id`'s channel, like a mic would.
fn fake_source(id: &str, volume: f64) -> Option<gst::Pipeline> {
    fake_source_at(id, volume, 440.0)
}

/// [`fake_source`] at `freq` Hz. Sources at different pitches drift in and out of phase, so
/// over a second their peaks add up; at one pitch, their phases could cancel.
fn fake_source_at(id: &str, volume: f64, freq: f64) -> Option<gst::Pipeline> {
    gst::init().ok()?;
    if gst::ElementFactory::find("interaudiosink").is_none() {
        eprintln!("skipping: GStreamer's inter plugin isn't installed");
        return None;
    }
    let p = gst::parse::launch(&format!(
        "audiotestsrc name=src is-live=true wave=sine freq={freq} volume={volume} ! {MIX_CAPS} ! interaudiosink channel={}",
        audio_channel(id)
    ))
    .ok()?
    .downcast::<gst::Pipeline>()
    .ok()?;
    p.set_state(gst::State::Playing).ok()?;
    Some(p)
}

/// Every mixer sends Program on the same channel, so tests that listen to it take turns.
static PROGRAM: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn program_turn() -> std::sync::MutexGuard<'static, ()> {
    PROGRAM.lock().unwrap_or_else(|e| e.into_inner())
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
    let _turn = program_turn();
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
        wait(|| (peak(&ctl, "t-mic") - -6.0).abs() < 0.5),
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
    let _turn = program_turn();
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

/// A pipeline that stops when dropped, so a failed test leaves nothing reading or writing a
/// shared channel for the next one.
struct Stops(gst::Pipeline);

impl Drop for Stops {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

/// Listen on an inter channel, as the encoders or a bus's output device would.
fn listen(channel: &str) -> (Stops, gstreamer_app::AppSink) {
    let out = gst::parse::launch(&format!(
        "interaudiosrc channel={channel} ! {MIX_CAPS} ! appsink name=out max-buffers=4 drop=true sync=false"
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
    (Stops(out), sink)
}

/// The quietest and loudest buffer peaks heard over `secs`, while `during` runs once along
/// the way.
fn peaks_over(sink: &gstreamer_app::AppSink, secs: f64, during: impl FnOnce()) -> (f32, f32) {
    let (mut lo, mut hi) = (f32::MAX, 0.0f32);
    let until = Instant::now() + Duration::from_secs_f64(secs);
    let mut during = Some(during);
    let mut n = 0;
    while Instant::now() < until {
        if let Some(s) = sink.try_pull_sample(gst::ClockTime::from_mseconds(200))
            && let Some(map) = s.buffer().and_then(|b| b.map_readable().ok())
        {
            let p = castwright_media::mixer::peak_f32(&map);
            lo = lo.min(p);
            hi = hi.max(p);
            n += 1;
            if n == 5
                && let Some(f) = during.take()
            {
                f();
            }
        }
    }
    (lo, hi)
}

/// Record the peak of every buffer Program's mix puts out, at the mixer itself: a listener on
/// the channel adds its own underruns on a busy machine, which would read as gaps.
fn record_program(mixer: &MixerUnit) -> Arc<std::sync::Mutex<Vec<f32>>> {
    let peaks = Arc::new(std::sync::Mutex::new(Vec::new()));
    let pad = mixer.element("cw-tap").unwrap().static_pad("src").unwrap();
    let p = peaks.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(map) = info.buffer().and_then(|b| b.map_readable().ok()) {
            p.lock()
                .unwrap()
                .push(castwright_media::mixer::peak_f32(&map));
        }
        gst::PadProbeReturn::Ok
    });
    peaks
}

/// That Program didn't stall or drop out after `from`, over `secs` of wall time. Counted in
/// buffers (10 ms each), so a starved CI runner doesn't fail it: a stall leaves buffers
/// missing or a long silent run; a busy machine leaves the odd quiet buffer scattered about.
fn assert_program_kept_playing(
    peaks: &std::sync::Mutex<Vec<f32>>,
    from: usize,
    secs: f64,
    what: &str,
) {
    assert_kept_playing_above(peaks, from, secs, what, 0.3);
}

/// [`assert_program_kept_playing`] for a source that plays at `floor` and above.
fn assert_kept_playing_above(
    peaks: &std::sync::Mutex<Vec<f32>>,
    from: usize,
    secs: f64,
    what: &str,
    floor: f32,
) {
    let p = peaks.lock().unwrap();
    let p = &p[from.min(p.len())..];
    let n = p.len();
    let mut longest = 0;
    let mut run = 0;
    for &v in p {
        run = if v < floor { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let quiet = p.iter().filter(|&&v| v < floor).count();
    eprintln!("{what}: {n} buffers, {quiet} quiet, longest quiet run {longest}");
    // At least half the wall time came out as audio: a stalled mixer makes next to none.
    let expected = (secs * 100.0) as usize;
    assert!(
        n * 2 >= expected,
        "{what}: Program stalled: {n} of ~{expected} buffers"
    );
    // A dropped strip is a run of silence; 500 ms is far past any scheduling hiccup.
    assert!(
        longest < 50,
        "{what}: Program dropped out for {longest} buffers in a row"
    );
    // And it's still carrying the mic at the end.
    assert!(
        p.iter().rev().take(10).any(|&v| v > floor),
        "{what}: the mic is gone from Program"
    );
}

fn bus_peak(ctl: &MixerControl, id: &str) -> f64 {
    ctl.buses()
        .into_iter()
        .find(|b| b.id == id)
        .unwrap()
        .peak_db
}

#[test]
fn a_bus_mixes_only_the_strips_sent_to_it() {
    let _turn = program_turn();
    let Some(a) = fake_source("b-mic", 0.2) else {
        return;
    };
    let Some(b) = fake_source_at("b-music", 0.2, 661.7) else {
        return;
    };
    let Some(c) = fake_source_at("b-alerts", 0.5, 553.3) else {
        return;
    };
    let _sources = [Stops(a), Stops(b), Stops(c)];
    let ctl = Arc::new(
        MixerControl::new(vec![
            Strip::new("b-mic"),
            Strip::new("b-music"),
            Strip::new("b-alerts"),
        ])
        .with_buses(vec![
            BusSpec::new("b-phones")
                .with_send("b-mic", SendPoint::Post)
                .with_send("b-music", SendPoint::Pre),
        ]),
    );
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let (_prog, prog_sink) = listen(PROGRAM_AUDIO_CHANNEL);
    let (_bus, bus_sink) = listen(&bus_channel("b-phones"));

    // The pitches drift in and out of phase, so over a second the peaks nearly add up: mic +
    // music reach past either alone (0.2) but never the alerts' 0.5; Program gets past 0.5.
    assert!(
        wait(|| bus_peak(&ctl, "b-phones") > -12.0),
        "{:?}",
        ctl.buses()
    );
    let (_, bus_hi) = peaks_over(&bus_sink, 1.0, || {});
    assert!((0.25..0.45).contains(&bus_hi), "mic + music only: {bus_hi}");
    let (_, prog_hi) = peaks_over(&prog_sink, 1.0, || {});
    assert!(prog_hi > 0.6, "Program carries all three: {prog_hi}");

    // Muting music: gone from Program, still on the bus, whose send is pre-fader.
    ctl.set("b-music", None, Some(true), None).unwrap();
    ctl.set("b-mic", None, Some(true), None).unwrap();
    sleep(Duration::from_millis(400));
    let (_, bus_hi) = peaks_over(&bus_sink, 1.0, || {});
    assert!(
        (0.15..0.25).contains(&bus_hi),
        "pre-fader music only: {bus_hi}"
    );

    // Moved to post-fader on air: muted, so the bus goes quiet.
    ctl.set_send("b-music", "b-phones", Some(SendPoint::Post))
        .unwrap();
    sleep(Duration::from_millis(400));
    let (_, bus_hi) = peaks_over(&bus_sink, 1.0, || {});
    assert!(bus_hi < 0.01, "post-fader follows the mute: {bus_hi}");

    assert!(
        matches!(mixer.health(), UnitHealth::Live { .. }),
        "{:?}",
        mixer.health()
    );
    mixer.stop();
}

#[test]
fn buses_and_sends_come_and_go_without_a_gap_in_program() {
    let _turn = program_turn();
    let Some(mic) = fake_source("g-mic", 0.5) else {
        return;
    };
    let _mic = Stops(mic);
    let ctl = Arc::new(MixerControl::new(vec![Strip::new("g-mic")]));
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let program = record_program(&mixer);
    assert!(wait(|| peak(&ctl, "g-mic") > -7.0), "{:?}", ctl.status());
    sleep(Duration::from_millis(300));
    let from = program.lock().unwrap().len();

    let t0 = Instant::now();
    for _ in 0..3 {
        ctl.replace_buses(vec![
            BusSpec::new("g-phones").with_send("g-mic", SendPoint::Post),
            BusSpec::new("g-guest"),
        ])
        .unwrap();
        ctl.set_send("g-mic", "g-guest", Some(SendPoint::Pre))
            .unwrap();
        ctl.set_send("g-mic", "g-phones", Some(SendPoint::Pre))
            .unwrap();
        ctl.set_send("g-mic", "g-guest", None).unwrap();
        ctl.replace_buses(Vec::new()).unwrap();
    }
    eprintln!("15 bus and send changes took {:?}", t0.elapsed());
    sleep(Duration::from_secs(1));
    let secs = t0.elapsed().as_secs_f64();
    assert_program_kept_playing(&program, from, secs, "buses changing");
    let hi = program.lock().unwrap()[from..]
        .iter()
        .copied()
        .fold(0.0, f32::max);
    assert!(hi < 0.6, "and no doubled signal: {hi}");
    assert!(ctl.buses().is_empty());
    assert!(
        matches!(mixer.health(), UnitHealth::Live { .. }),
        "{:?}",
        mixer.health()
    );
    mixer.stop();
}

#[test]
fn a_bus_nobody_listens_to_never_holds_up_program() {
    let _turn = program_turn();
    let Some(mic) = fake_source("s-mic", 0.5) else {
        return;
    };
    let _mic = Stops(mic);
    let ctl = Arc::new(
        MixerControl::new(vec![Strip::new("s-mic")]).with_buses(vec![
            BusSpec::new("s-phones").with_send("s-mic", SendPoint::Post),
        ]),
    );
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    // A bus output that comes and goes, like headphones unplugged and plugged back.
    let (bus, _bus_sink) = listen(&bus_channel("s-phones"));
    let program = record_program(&mixer);
    assert!(wait(|| peak(&ctl, "s-mic") > -7.0), "{:?}", ctl.status());
    sleep(Duration::from_millis(300));
    let from = program.lock().unwrap().len();
    bus.0.set_state(gst::State::Null).unwrap();
    sleep(Duration::from_secs(2));
    assert_program_kept_playing(&program, from, 2.0, "headphones unplugged");
    bus.0.set_state(gst::State::Playing).unwrap();
    assert!(
        wait(|| bus_peak(&ctl, "s-phones") > -7.0),
        "{:?}",
        ctl.buses()
    );
    mixer.stop();
}

fn ducked(ctl: &MixerControl, id: &str) -> f64 {
    ctl.status()
        .into_iter()
        .find(|s| s.strip.source == id)
        .unwrap()
        .ducked_db
}

#[test]
fn music_ducks_under_the_mic_and_comes_back() {
    // The envelope's exact timing (attack, hold, release slopes) is unit-tested in sample
    // time, in `mixer::tests`. This checks the pipeline does it, with waits and wide margins
    // rather than wall-clock bounds a slow CI runner can miss.
    let _turn = program_turn();
    let Some(mic) = fake_source("d-mic", 0.0) else {
        return;
    };
    let Some(music) = fake_source_at("d-music", 0.5, 330.0) else {
        return;
    };
    let mic_level = mic.by_name("src").unwrap();
    let (_mic, _music) = (Stops(mic), Stops(music));
    let mut duck = Ducking::new(&["d-mic"]);
    // A long hold, so "still held" holds however late the check runs.
    (
        duck.amount_db,
        duck.attack_ms,
        duck.hold_ms,
        duck.release_ms,
    ) = (12.0, 100, 1500, 300);
    let ctl = Arc::new(MixerControl::new(vec![
        Strip::new("d-mic"),
        Strip::new("d-music").with_ducking(duck),
    ]));
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let music_at = |db: f64| wait(|| (peak(&ctl, "d-music") - db).abs() < 1.5);

    // Mic quiet: the music plays at its fader level (a 0.5 sine, -6 dBFS), not ducked.
    assert!(music_at(-6.0), "{:?}", ctl.status());
    assert_eq!(ducked(&ctl, "d-music"), 0.0);

    // Talking: down 12 dB, and the music meters 12 dB down.
    mic_level.set_property("volume", 0.5f64);
    let t0 = Instant::now();
    assert!(
        wait(|| ducked(&ctl, "d-music") == -12.0),
        "{:?}",
        ctl.status()
    );
    eprintln!("fully ducked after {:?}", t0.elapsed());
    assert!(
        music_at(-18.0),
        "the music meters 12 dB down: {:?}",
        ctl.status()
    );

    // Quiet again: held for a while, then back to the fader level.
    mic_level.set_property("volume", 0.0f64);
    sleep(Duration::from_millis(200));
    assert_eq!(ducked(&ctl, "d-music"), -12.0, "held");
    assert!(
        wait(|| ducked(&ctl, "d-music") == 0.0),
        "{:?}",
        ctl.status()
    );
    assert!(music_at(-6.0), "{:?}", ctl.status());

    // Toggled off on air while talking: back to the fader level, and with ducking off the
    // mic can't move it again.
    mic_level.set_property("volume", 0.5f64);
    assert!(
        wait(|| ducked(&ctl, "d-music") == -12.0),
        "{:?}",
        ctl.status()
    );
    ctl.toggle_ducking("d-music", Some(false)).unwrap();
    assert!(
        wait(|| ducked(&ctl, "d-music") == 0.0),
        "{:?}",
        ctl.status()
    );
    assert!(music_at(-6.0), "{:?}", ctl.status());
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(500) {
        assert_eq!(ducked(&ctl, "d-music"), 0.0, "stays at the fader level");
        sleep(Duration::from_millis(20));
    }

    assert!(
        matches!(mixer.health(), UnitHealth::Live { .. }),
        "{:?}",
        mixer.health()
    );
    mixer.stop();
}

fn status(ctl: &MixerControl, id: &str) -> castwright_media::mixer::StripStatus {
    ctl.status()
        .into_iter()
        .find(|s| s.strip.source == id)
        .unwrap()
}

#[test]
fn the_gate_shuts_room_noise_and_the_chain_changes_on_air() {
    let _turn = program_turn();
    // Room noise at about -50 dBFS on the mic.
    let Some(mic) = fake_source("f-mic", 0.003) else {
        return;
    };
    let mic_level = mic.by_name("src").unwrap();
    let _mic = Stops(mic);
    let gate = AudioFilter::NoiseGate {
        open_db: -30.0,
        close_db: -40.0,
        attack_ms: 5,
        hold_ms: 100,
        release_ms: 50,
    };
    let ctl = Arc::new(MixerControl::new(vec![
        Strip::new("f-mic").with_filters(vec![gate.clone()]),
    ]));
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let program = record_program(&mixer);
    sleep(Duration::from_millis(800));
    assert_eq!(
        peak(&ctl, "f-mic"),
        f64::NEG_INFINITY,
        "the gate shuts room noise"
    );

    // Talking opens it.
    mic_level.set_property("volume", 0.3f64);
    assert!(wait(|| peak(&ctl, "f-mic") > -11.0), "{:?}", ctl.status());

    // Noise suppression added on air: a new chain, relinked between buffers. Without
    // RNNoise installed it's left out and named, and the strip plays on through the gate.
    let rnnoise = gst::ElementFactory::find("audiornnoise").is_some();
    let from = program.lock().unwrap().len();
    ctl.set_filters(
        "f-mic",
        Some(vec![
            AudioFilter::NoiseSuppression {
                voice_threshold: 0.0,
            },
            gate.clone(),
        ]),
        None,
    )
    .unwrap();
    sleep(Duration::from_millis(600));
    let dropped = status(&ctl, "f-mic").filters_dropped;
    assert_eq!(dropped.is_empty(), rnnoise, "{dropped:?}");
    let n = program.lock().unwrap().len() - from;
    assert!(
        n >= 30,
        "Program kept mixing through the relink: {n} of ~60 buffers"
    );
    // RNNoise reshapes a pure sine, so only check the strip still has sound.
    assert!(wait(|| peak(&ctl, "f-mic") > -40.0), "{:?}", ctl.status());

    // Gate settings changed in place: a lower threshold lets the room noise through.
    mic_level.set_property("volume", 0.003f64);
    ctl.set_filters(
        "f-mic",
        Some(vec![AudioFilter::NoiseGate {
            open_db: -60.0,
            close_db: -70.0,
            attack_ms: 5,
            hold_ms: 100,
            release_ms: 50,
        }]),
        Some(vec![AudioFilter::NoiseSuppression {
            voice_threshold: 0.0,
        }]),
    )
    .unwrap();
    assert!(wait(|| peak(&ctl, "f-mic") > -53.0), "{:?}", ctl.status());
    assert_eq!(status(&ctl, "f-mic").strip.filters_off.len(), 1, "kept off");

    // The chain off: unprocessed, and the strip never stops on the way.
    let from = program.lock().unwrap().len();
    let t0 = Instant::now();
    ctl.set_filters("f-mic", Some(Vec::new()), None).unwrap();
    assert!(
        wait(|| (peak(&ctl, "f-mic") - -50.5).abs() < 1.0),
        "raw room noise: {:?}",
        ctl.status()
    );
    sleep(Duration::from_millis(300));
    assert_kept_playing_above(
        &program,
        from,
        t0.elapsed().as_secs_f64(),
        "chain turned off",
        0.002,
    );
    assert!(
        matches!(mixer.health(), UnitHealth::Live { .. }),
        "{:?}",
        mixer.health()
    );
    mixer.stop();
}
