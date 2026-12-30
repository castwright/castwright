// SPDX-License-Identifier: AGPL-3.0-or-later
//! The mixer against two fake audio sources sending on their inter-pipeline channels.
#![cfg(feature = "gst")]

use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::mixer::{
    AudioFilter, BusSpec, Ducking, MONITOR_BUS, MixerControl, MixerUnit, MonitorMode, SendPoint,
    Strip,
};
use castwright_media::{MIX_CAPS, audio_channel, bus_channel};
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

/// Program's readers find the one running mixer, so tests that run one take turns.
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

/// Whether `f` comes true. Every level these tests wait for arrives within a few hundred ms
/// on a quiet machine; the deadline is for a starved CI runner, not a bound being tested.
fn wait(mut f: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(10) {
        if f() {
            return true;
        }
        sleep(Duration::from_millis(50));
    }
    false
}

/// Whether `f` stays true for all of `dur`. Only for ceilings that hold whatever the timing
/// (a strip that isn't in a mix can't push its level up), never for a level that has to
/// arrive in time.
fn holds(dur: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < dur {
        if !f() {
            return false;
        }
        sleep(Duration::from_millis(20));
    }
    true
}

/// Whether `f` comes true and then stays true for all of `dur`, within the time [`wait`]
/// gives. For a level that has to change and stay changed: a stalled process empties the meters
/// for a moment, so one look that says "silent" may only mean nothing was heard, with the
/// late audio still to come (#556).
fn settles(dur: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(10) {
        if holds(dur, &mut f) {
            return true;
        }
        sleep(Duration::from_millis(50));
    }
    false
}

/// The loudest buffer Program's mix has put out since `from`, at the mixer itself.
fn program_peak_since(peaks: &std::sync::Mutex<Vec<f32>>, from: usize) -> f32 {
    let p = peaks.lock().unwrap();
    p[from.min(p.len())..].iter().copied().fold(0.0, f32::max)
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

    // Listen to the finished mix on a channel of its own, as an encoder does.
    let tap = castwright_media::program_tap::ProgramTap::open();
    let out = gst::parse::launch(&format!(
        "interaudiosrc channel={} ! {MIX_CAPS} ! appsink name=out max-buffers=4 drop=true sync=false",
        tap.channel()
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
        wait(|| matches!(mixer.health(), UnitHealth::Live { .. })),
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
        wait(|| matches!(mixer.health(), UnitHealth::Live { .. })),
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

/// That Program kept playing the mic after `from`: it went on producing buffers, and a loud
/// one came after the event. A stalled mixer or a strip cut off for good fails one of the two.
/// Nothing here judges how fast: a starved CI runner only takes longer.
fn assert_program_kept_playing(peaks: &std::sync::Mutex<Vec<f32>>, from: usize, what: &str) {
    assert_kept_playing_above(peaks, from, what, 0.3);
}

/// [`assert_program_kept_playing`] for a source whose level is `floor` and above.
fn assert_kept_playing_above(
    peaks: &std::sync::Mutex<Vec<f32>>,
    from: usize,
    what: &str,
    floor: f32,
) {
    let count = || peaks.lock().unwrap().len().saturating_sub(from);
    assert!(
        wait(|| count() >= 100),
        "{what}: Program stalled after {} buffers",
        count()
    );
    let loud_from = from + count();
    assert!(
        wait(|| program_peak_since(peaks, loud_from) > floor),
        "{what}: the mic is gone from Program"
    );
    let p = peaks.lock().unwrap();
    let quiet = p[from..].iter().filter(|&&v| v < floor).count();
    eprintln!("{what}: {} buffers, {quiet} quiet", p.len() - from);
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
    let program = record_program(&mixer);
    let from = program.lock().unwrap().len();
    let bus = || bus_peak(&ctl, "b-phones");

    // Measured by the mixer's own meters, never through a listener. The pitches drift in and
    // out of phase, so the bus's peak climbs past either strip alone (0.2, -14 dBFS) once they
    // line up. With the alerts (0.5) not sent to it, it can never get near -6 dBFS.
    assert!(wait(|| bus() > -12.0), "mic + music: {:?}", ctl.buses());
    assert!(
        holds(Duration::from_secs(1), || bus() < -6.5),
        "no alerts on the bus: {:?}",
        ctl.buses()
    );
    // Program has the alerts too, so it gets past the alerts alone.
    assert!(
        wait(|| program_peak_since(&program, from) > 0.6),
        "Program carries all three: {}",
        program_peak_since(&program, from)
    );

    // Both muted: the mic's post-fader send goes quiet, the music's pre-fader one doesn't.
    ctl.set("b-music", None, Some(true), None).unwrap();
    ctl.set("b-mic", None, Some(true), None).unwrap();
    assert!(
        wait(|| (bus() - -14.0).abs() < 1.5),
        "pre-fader music only: {:?}",
        ctl.buses()
    );
    assert!(
        holds(Duration::from_secs(1), || bus() < -12.0),
        "no mic on the bus once it's muted: {:?}",
        ctl.buses()
    );

    // Moved to post-fader on air: muted, so the bus goes quiet and stays quiet.
    ctl.set_send("b-music", "b-phones", Some(SendPoint::Post))
        .unwrap();
    assert!(
        settles(Duration::from_millis(500), || bus() == f64::NEG_INFINITY),
        "post-fader follows the mute: {:?}",
        ctl.buses()
    );

    assert!(
        wait(|| matches!(mixer.health(), UnitHealth::Live { .. })),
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
    assert_program_kept_playing(&program, from, "buses changing");
    let hi = program.lock().unwrap()[from..]
        .iter()
        .copied()
        .fold(0.0, f32::max);
    assert!(hi < 0.6, "and no doubled signal: {hi}");
    assert!(ctl.buses().is_empty());
    assert!(
        wait(|| matches!(mixer.health(), UnitHealth::Live { .. })),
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
    assert_program_kept_playing(&program, from, "headphones unplugged");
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

    // Quiet again: back to the fader level once the hold and release are over.
    mic_level.set_property("volume", 0.0f64);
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
        wait(|| matches!(mixer.health(), UnitHealth::Live { .. })),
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
    // A ceiling: the gate starts shut and room noise never opens it.
    assert!(
        holds(Duration::from_millis(800), || peak(&ctl, "f-mic")
            == f64::NEG_INFINITY),
        "the gate shuts room noise: {:?}",
        ctl.status()
    );
    assert_eq!(status(&ctl, "f-mic").gate_open, Some(false), "reads shut");

    // Talking opens it.
    mic_level.set_property("volume", 0.3f64);
    assert!(wait(|| peak(&ctl, "f-mic") > -11.0), "{:?}", ctl.status());
    assert_eq!(status(&ctl, "f-mic").gate_open, Some(true), "reads open");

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
    let dropped = status(&ctl, "f-mic").filters_dropped;
    assert_eq!(dropped.is_empty(), rnnoise, "{dropped:?}");
    // RNNoise reshapes a pure sine, so only check the strip still has sound.
    assert_kept_playing_above(&program, from, "chain relinked", 0.005);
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
    ctl.set_filters("f-mic", Some(Vec::new()), None).unwrap();
    assert!(
        wait(|| (peak(&ctl, "f-mic") - -50.5).abs() < 1.0),
        "raw room noise: {:?}",
        ctl.status()
    );
    assert_eq!(status(&ctl, "f-mic").gate_open, None, "no gate, no reading");
    assert_kept_playing_above(&program, from, "chain turned off", 0.002);
    assert!(
        wait(|| matches!(mixer.health(), UnitHealth::Live { .. })),
        "{:?}",
        mixer.health()
    );
    mixer.stop();
}

#[test]
fn monitor_modes_put_strips_in_the_headphones_on_stream_or_both() {
    let _turn = program_turn();
    let Some(mic) = fake_source_at("m-mic", 0.05, 440.0) else {
        return;
    };
    let Some(music) = fake_source_at("m-music", 0.1, 553.3) else {
        return;
    };
    let Some(tone) = fake_source_at("m-tone", 0.6, 661.7) else {
        return;
    };
    let _sources = [Stops(mic), Stops(music), Stops(tone)];
    let ctl = Arc::new(
        MixerControl::new(vec![
            Strip::new("m-mic"),
            Strip::new("m-music").with_monitor_mode(MonitorMode::MonitorAndOutput),
            Strip::new("m-tone").with_monitor_mode(MonitorMode::MonitorOnly),
        ])
        .with_buses(vec![BusSpec::new(MONITOR_BUS)]),
    );
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let program = record_program(&mixer);
    let phones = || bus_peak(&ctl, MONITOR_BUS);
    let from = program.lock().unwrap().len();

    // Measured by the mixer's own meters. The tone is in the headphones only: they get past
    // the music alone (0.1) to the tone's 0.6, while Program (mic 0.05 + music 0.1) can never
    // get near it.
    assert!(
        wait(|| phones() > -6.0),
        "tone + music in the headphones: {:?}",
        ctl.buses()
    );
    assert!(
        wait(|| program_peak_since(&program, from) > 0.1),
        "mic + music on Program"
    );
    assert!(
        holds(Duration::from_secs(1), || program_peak_since(
            &program, from
        ) < 0.3),
        "no tone on Program: {}",
        program_peak_since(&program, from)
    );

    // Everything but the mic out of the headphones: they go quiet and stay quiet, so the mic
    // (always `off`) is never in them. The tone comes back to Program.
    ctl.set_monitor_mode("m-music", MonitorMode::Off).unwrap();
    ctl.set_monitor_mode("m-tone", MonitorMode::Off).unwrap();
    let from = program.lock().unwrap().len();
    assert!(
        settles(Duration::from_secs(1), || phones() == f64::NEG_INFINITY),
        "the mic stays out of the headphones: {:?}",
        ctl.buses()
    );
    assert!(
        wait(|| program_peak_since(&program, from) > 0.55),
        "the tone is back on Program: {}",
        program_peak_since(&program, from)
    );
    assert_eq!(
        status(&ctl, "m-tone").strip.monitor_mode(),
        MonitorMode::Off
    );

    // The master: muted, the headphones go quiet; Program doesn't notice.
    ctl.set_monitor_mode("m-music", MonitorMode::MonitorAndOutput)
        .unwrap();
    assert!(wait(|| phones() > -23.0), "{:?}", ctl.buses());
    ctl.set_bus(MONITOR_BUS, None, Some(true)).unwrap();
    assert!(wait(|| phones() == f64::NEG_INFINITY), "{:?}", ctl.buses());
    assert!(wait(|| peak(&ctl, "m-music") > -21.0), "{:?}", ctl.status());
    mixer.stop();
}

#[test]
fn a_cue_plays_in_the_headphones_only() {
    let _turn = program_turn();
    let Some(mic) = fake_source_at("c-mic", 0.05, 440.0) else {
        return;
    };
    let _sources = [Stops(mic)];
    let ctl = Arc::new(
        MixerControl::new(vec![Strip::new("c-mic")]).with_buses(vec![BusSpec::new(MONITOR_BUS)]),
    );
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let program = record_program(&mixer);
    let phones = || bus_peak(&ctl, MONITOR_BUS);
    assert!(!ctl.cue("nowhere"), "no such bus");
    assert!(
        settles(Duration::from_millis(500), || phones() == f64::NEG_INFINITY),
        "nothing in the headphones yet: {:?}",
        ctl.buses()
    );
    let from = program.lock().unwrap().len();
    assert!(ctl.cue(MONITOR_BUS));
    // The cue peaks at 0.2 (-14 dBFS) in the headphones, then they go quiet again.
    assert!(wait(|| phones() > -16.0), "{:?}", ctl.buses());
    assert!(
        settles(Duration::from_millis(500), || phones() == f64::NEG_INFINITY),
        "the cue ends: {:?}",
        ctl.buses()
    );
    // Program had the mic all along and never the cue: the mic is 0.05.
    assert!(
        program_peak_since(&program, from) > 0.04,
        "the mic on Program"
    );
    assert!(
        program_peak_since(&program, from) < 0.1,
        "no cue on Program: {}",
        program_peak_since(&program, from)
    );
    // Muted headphones don't get one.
    ctl.set_bus(MONITOR_BUS, None, Some(true)).unwrap();
    assert!(!ctl.cue(MONITOR_BUS), "muted");
    assert!(
        holds(Duration::from_millis(600), || phones() == f64::NEG_INFINITY),
        "{:?}",
        ctl.buses()
    );
    mixer.stop();
}

#[test]
fn buses_coming_and_going_never_take_the_mix_out_of_playing() {
    let _turn = program_turn();
    let Some(mic) = fake_source("p-mic", 0.5) else {
        return;
    };
    let _mic = Stops(mic);
    let ctl = Arc::new(
        MixerControl::new(vec![Strip::new("p-mic")]).with_buses(vec![
            BusSpec::new("p-phones").with_send("p-mic", SendPoint::Post),
        ]),
    );
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let pipeline = mixer
        .element("mix")
        .and_then(|m| m.parent())
        .and_downcast::<gst::Pipeline>()
        .unwrap();
    // Checked without waiting: a pipeline that's anywhere else, even on its way back to
    // PLAYING, is one that will set every element's state again from its own thread, racing
    // whatever is being added or torn down at the time.
    let playing = || {
        pipeline.state(gst::ClockTime::ZERO)
            == (
                Ok(gst::StateChangeSuccess::Success),
                gst::State::Playing,
                gst::State::VoidPending,
            )
    };
    assert!(
        playing(),
        "once started: {:?}",
        pipeline.state(gst::ClockTime::ZERO)
    );
    for _ in 0..3 {
        ctl.replace_buses(vec![
            BusSpec::new("p-phones").with_send("p-mic", SendPoint::Post),
            BusSpec::new("p-guest").with_send("p-mic", SendPoint::Pre),
        ])
        .unwrap();
        assert!(
            playing(),
            "a bus added: {:?}",
            pipeline.state(gst::ClockTime::ZERO)
        );
        assert!(
            wait(|| bus_peak(&ctl, "p-guest") > -7.0),
            "the new bus mixes: {:?}",
            ctl.buses()
        );
        ctl.replace_buses(vec![BusSpec::new("p-phones")]).unwrap();
        assert!(
            playing(),
            "a bus removed: {:?}",
            pipeline.state(gst::ClockTime::ZERO)
        );
    }
    assert!(
        holds(Duration::from_millis(500), playing),
        "{:?}",
        pipeline.state(gst::ClockTime::ZERO)
    );
    mixer.stop();
}

/// How much of `freq` Hz is in the left channel of interleaved stereo at 48 kHz: the
/// amplitude a sine at that pitch would have (Goertzel).
fn tone_level(samples: &[f32], freq: f64) -> f64 {
    let left: Vec<f64> = samples.iter().step_by(2).map(|&s| f64::from(s)).collect();
    let w = 2.0 * std::f64::consts::PI * freq / 48_000.0;
    let (mut s1, mut s2) = (0.0, 0.0);
    for x in &left {
        let s0 = x + 2.0 * w.cos() * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2;
    2.0 * power.sqrt() / left.len() as f64
}

/// [`tone_level`] in the middling 50 ms of `samples`: how loud a tone plays, whatever its phase
/// does. A starved machine loses or pads a 25 ms `interaudiosrc` period now and then. Each slip
/// turns a 661.7 Hz tone half a cycle over, so measured across a whole second it cancels itself,
/// while 440 Hz moves by whole cycles and doesn't show it (#556).
fn steady_tone_level(samples: &[f32], freq: f64) -> f64 {
    let mut blocks: Vec<f64> = samples
        .as_chunks::<{ 2 * 2_400 }>()
        .0
        .iter()
        .map(|b| tone_level(b, freq))
        .collect();
    blocks.sort_by(f64::total_cmp);
    blocks[blocks.len() / 2]
}

/// About a second of what a bus's channel carries, as a bus output would hear it.
fn bus_samples(sink: &gstreamer_app::AppSink) -> Vec<f32> {
    let mut out = Vec::new();
    while out.len() < 2 * 48_000 {
        let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(5)) else {
            break;
        };
        let b = s.buffer().unwrap().map_readable().unwrap();
        out.extend(b.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)));
    }
    out
}

#[test]
fn a_lost_period_does_not_hide_a_steady_tone() {
    // A second of a 0.2 sine that loses one 25 ms period halfway.
    let slipped = |freq: f64| -> Vec<f32> {
        (0..48_000)
            .map(|n| if n < 24_000 { n } else { n + 1_200 })
            .map(|n| 0.2 * (2.0 * std::f64::consts::PI * freq * f64::from(n) / 48_000.0).sin())
            .flat_map(|v| [v as f32; 2])
            .collect()
    };
    let (mic, music) = (slipped(440.0), slipped(661.7));
    assert!(
        tone_level(&music, 661.7) < 0.05,
        "it cancels across a second"
    );
    for (s, freq) in [(&mic, 440.0), (&music, 661.7)] {
        let level = steady_tone_level(s, freq);
        assert!((level - 0.2).abs() < 0.01, "{freq} Hz: {level}");
    }
    assert!(steady_tone_level(&mic, 661.7) < 0.02, "another tone isn't");
}

#[test]
fn the_guest_send_carries_the_mic_and_music_and_never_the_guest() {
    use castwright_media::guest::GUEST_BUS;
    let _turn = program_turn();
    let Some(mic) = fake_source_at("x-mic", 0.2, 440.0) else {
        return;
    };
    let Some(music) = fake_source_at("x-music", 0.2, 661.7) else {
        return;
    };
    // The guest on Discord, loud: anything of it in their send is an echo.
    let Some(discord) = fake_source_at("x-discord", 0.5, 553.3) else {
        return;
    };
    let _sources = [Stops(mic), Stops(music), Stops(discord)];
    let ctl = Arc::new(
        MixerControl::new(vec![
            Strip::new("x-mic"),
            Strip::new("x-music"),
            Strip::new("x-discord").with_monitor_mode(MonitorMode::MonitorAndOutput),
        ])
        .with_buses(vec![
            BusSpec::new(GUEST_BUS)
                .with_send("x-mic", SendPoint::Post)
                .with_send("x-music", SendPoint::Post),
            BusSpec::new(MONITOR_BUS),
        ]),
    );
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let program = record_program(&mixer);
    let from = program.lock().unwrap().len();
    let guest = || bus_peak(&ctl, GUEST_BUS);

    // The meters: mic and music line up past either alone (-14 dBFS); the guest's 0.5 would
    // take it near -6.
    assert!(wait(|| guest() > -12.0), "mic + music: {:?}", ctl.buses());
    assert!(
        holds(Duration::from_secs(1), || guest() < -6.5),
        "no guest in their own send: {:?}",
        ctl.buses()
    );
    // Program and the headphones have the guest.
    assert!(
        wait(|| program_peak_since(&program, from) > 0.6),
        "Program carries the guest: {}",
        program_peak_since(&program, from)
    );
    assert!(
        wait(|| bus_peak(&ctl, MONITOR_BUS) > -7.0),
        "so do the headphones: {:?}",
        ctl.buses()
    );

    // The samples, as Discord would get them: the mic's pitch and the music's, none of the
    // guest's.
    let (_out, sink) = listen(&bus_channel(GUEST_BUS));
    let _ = bus_samples(&sink); // past the listener's start
    // The guest must be absent from every second of it. The mic and the music must each show
    // up at full level in some second: a starved machine can drop a fake source's buffers
    // for a while, which only lowers that second's average.
    let (mut m, mut mu) = (0.0f64, 0.0f64);
    for second in 0..10 {
        let s = bus_samples(&sink);
        assert!(s.len() >= 48_000, "{} samples", s.len());
        let d = tone_level(&s, 553.3);
        m = m.max(steady_tone_level(&s, 440.0));
        mu = mu.max(steady_tone_level(&s, 661.7));
        eprintln!("guest send, second {second}: mic {m:.3}, music {mu:.3}, guest {d:.4}");
        assert!(d < 0.01, "the guest is in their own send: {d}");
        if m > 0.15 && mu > 0.15 {
            break;
        }
    }
    assert!(m > 0.15 && mu > 0.15, "mic {m}, music {mu}");

    // A strip sent on air (a second mic, say) joins; taken out, it's gone again.
    ctl.set_send("x-discord", GUEST_BUS, Some(SendPoint::Post))
        .unwrap();
    assert!(wait(|| guest() > -6.0), "sent: {:?}", ctl.buses());
    ctl.set_send("x-discord", GUEST_BUS, None).unwrap();
    assert!(
        settles(Duration::from_secs(1), || guest() < -6.5),
        "out, and stays out: {:?}",
        ctl.buses()
    );
    mixer.stop();
}

#[test]
fn the_guest_sends_level_and_mute_leave_program_alone() {
    use castwright_media::guest::GUEST_BUS;
    let _turn = program_turn();
    let Some(mic) = fake_source("y-mic", 0.5) else {
        return;
    };
    let _mic = Stops(mic);
    let ctl = Arc::new(
        MixerControl::new(vec![Strip::new("y-mic")]).with_buses(vec![
            BusSpec::new(GUEST_BUS).with_send("y-mic", SendPoint::Post),
        ]),
    );
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let program = record_program(&mixer);
    let guest = || bus_peak(&ctl, GUEST_BUS);
    assert!(wait(|| (guest() - -6.0).abs() < 1.0), "{:?}", ctl.buses());
    let from = program.lock().unwrap().len();

    // A quarter: 12 dB down. Program stays where it was.
    let b = ctl.set_bus(GUEST_BUS, Some(0.25), None).unwrap();
    assert_eq!((b.volume, b.mute), (0.25, false));
    assert!(wait(|| (guest() - -18.0).abs() < 1.0), "{:?}", ctl.buses());
    ctl.set_bus(GUEST_BUS, None, Some(true)).unwrap();
    assert!(
        settles(Duration::from_millis(500), || guest() == f64::NEG_INFINITY),
        "{:?}",
        ctl.buses()
    );
    assert_kept_playing_above(&program, from, "guest send muted", 0.45);
    let hi = program_peak_since(&program, from);
    assert!(hi < 0.55, "Program untouched by the guest's level: {hi}");

    // Back on, at the level it was left at.
    ctl.set_bus(GUEST_BUS, None, Some(false)).unwrap();
    assert!(wait(|| (guest() - -18.0).abs() < 1.0), "{:?}", ctl.buses());
    mixer.stop();
}

/// A virtual mic that's there until the test says it's gone.
#[derive(Clone, Default)]
struct FakeMic(Arc<std::sync::atomic::AtomicBool>);

impl castwright_media::guest::VirtualMic for FakeMic {
    fn create(&mut self) -> Result<(), String> {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn alive(&mut self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn remove(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn the_guest_unit_failing_never_touches_program() {
    use castwright_media::guest::{GUEST_BUS, GuestUnit};
    use castwright_media::pipeline::PipelineUnit;
    let _turn = program_turn();
    let Some(mic) = fake_source("z-mic", 0.5) else {
        return;
    };
    let _mic = Stops(mic);
    let ctl = Arc::new(
        MixerControl::new(vec![Strip::new("z-mic")]).with_buses(vec![
            BusSpec::new(GUEST_BUS).with_send("z-mic", SendPoint::Post),
        ]),
    );
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let program = record_program(&mixer);
    assert!(wait(|| peak(&ctl, "z-mic") > -7.0), "{:?}", ctl.status());
    sleep(Duration::from_millis(300));
    let from = program.lock().unwrap().len();

    // The guest's unit as the engine runs it, with a sink that stands in for PipeWire's.
    let mic = FakeMic::default();
    let player = || {
        Box::new(PipelineUnit::new(
            format!(
                "interaudiosrc channel={} ! audioconvert ! identity name=cw-tap silent=true ! fakesink async=false",
                bus_channel(GUEST_BUS)
            ),
            Duration::from_secs(2),
        ))
    };
    for round in 0..5 {
        let mut unit = GuestUnit::new(Box::new(mic.clone()), player());
        unit.start().unwrap();
        assert!(
            wait(|| matches!(unit.health(), UnitHealth::Live { .. })),
            "round {round}: {:?}",
            unit.health()
        );
        // Discord quits, or pw-loopback is killed: the unit fails, and is stopped and
        // started again, as the supervisor does.
        mic.0.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(unit.health(), UnitHealth::Failed(_)));
        unit.stop();
    }
    sleep(Duration::from_millis(500));
    assert_program_kept_playing(&program, from, "guest unit failing");
    assert!(
        wait(|| bus_peak(&ctl, GUEST_BUS) > -7.0),
        "the guest bus still mixes: {:?}",
        ctl.buses()
    );
    assert!(
        wait(|| matches!(mixer.health(), UnitHealth::Live { .. })),
        "{:?}",
        mixer.health()
    );
    mixer.stop();
}

/// A queue's fill in a strip's bin, in ms, if the strip and the queue are there.
fn strip_queue_ms(mixer: &MixerUnit, source: &str, queue: &str) -> Option<u64> {
    let bin = mixer
        .element(&format!("strip-{source}"))?
        .downcast::<gst::Bin>()
        .ok()?;
    let ns: u64 = bin.by_name(queue)?.property("current-level-time");
    Some(ns / 1_000_000)
}

/// #824: Program falling behind real time (a CPU spike, an encoder pushing back) never takes
/// the post-fader sends with it, and it drops its own late audio instead of piling it up.
///
/// When it did, the bus went silent and the strip backed up for as long as Program was behind.
/// So this counts how many of its looks find that, not the worst one: a runner that stalls for
/// a moment silences the bus and bunches up the strip's audio too, for a few looks after it
/// (#904). Looks are counted rather than timed, since a stalled process takes none.
#[test]
fn a_starved_program_never_holds_up_post_fader_sends() {
    /// About 3 s of them.
    const LOOKS: u32 = 150;
    let _turn = program_turn();
    let Some(mic) = fake_source("p-mic", 0.5) else {
        return;
    };
    let _mic = Stops(mic);
    let ctl = Arc::new(
        MixerControl::new(vec![Strip::new("p-mic")]).with_buses(vec![
            BusSpec::new("p-phones").with_send("p-mic", SendPoint::Post),
        ]),
    );
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    // Starved: Program's own thread takes 30 ms over each 10 ms buffer, a third of real time.
    // Behind, it records how far its output trails the clock.
    let starve = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lag_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let tap = mixer.element("cw-tap").unwrap();
    let (s, lag) = (starve.clone(), lag_ms.clone());
    let element = tap.clone();
    tap.static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if s.load(std::sync::atomic::Ordering::Relaxed) {
                sleep(Duration::from_millis(30));
            }
            if let Some(pts) = info.buffer().and_then(|b| b.pts())
                && let Some(now) = element.current_running_time()
            {
                lag.store(
                    now.saturating_sub(pts).mseconds(),
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            gst::PadProbeReturn::Ok
        });
    let program = record_program(&mixer);
    let bus = || bus_peak(&ctl, "p-phones");
    assert!(wait(|| bus() > -7.0), "{:?}", ctl.buses());
    assert!(wait(|| peak(&ctl, "p-mic") > -7.0), "{:?}", ctl.status());
    // On time, Program's queue passes each buffer straight through: no added latency.
    let mut steady_max = 0;
    holds(Duration::from_secs(1), || {
        steady_max = steady_max.max(strip_queue_ms(&mixer, "p-mic", "q-program").unwrap());
        true
    });
    eprintln!("on time: Program's queue up to {steady_max} ms");

    starve.store(true, std::sync::atomic::Ordering::Relaxed);
    let (mut delay_max, mut program_max) = (0, None::<u64>);
    let (mut silent, mut backed_up) = (0, 0);
    for _ in 0..LOOKS {
        let delay = strip_queue_ms(&mixer, "p-mic", "delay").unwrap();
        delay_max = delay_max.max(delay);
        backed_up += u32::from(delay >= 100);
        if let Some(q) = strip_queue_ms(&mixer, "p-mic", "q-program") {
            program_max = Some(program_max.unwrap_or(0).max(q));
        }
        silent += u32::from(bus() <= -7.0);
        sleep(Duration::from_millis(20));
    }
    let behind = lag_ms.load(std::sync::atomic::Ordering::Relaxed);
    starve.store(false, std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "starved: Program {behind} ms behind, bus silent {silent} of {LOOKS} looks, delay queue \
         backed up {backed_up} (to {delay_max} ms), Program's queue up to {program_max:?} ms"
    );
    assert!(
        silent < LOOKS / 3,
        "the post-fader bus lost the mic while Program starved, {silent} of {LOOKS} looks: {:?}",
        ctl.buses()
    );
    assert!(behind > 500, "Program really fell behind: {behind} ms");
    // The strip itself kept time: nothing backed up behind Program.
    assert!(
        backed_up < LOOKS / 3,
        "the strip's delay line stayed backed up, {backed_up} of {LOOKS} looks: {delay_max} ms"
    );
    // What Program couldn't play in time it dropped, a queue's worth at most.
    let program_max = program_max.expect("Program reads through its own queue");
    assert!(program_max <= 250, "Program piled up {program_max} ms");

    // Fed again, it catches up and plays the mic on time, and the bus never noticed.
    let from = program.lock().unwrap().len();
    assert!(
        wait(|| lag_ms.load(std::sync::atomic::Ordering::Relaxed) < 100),
        "Program caught up: {} ms behind",
        lag_ms.load(std::sync::atomic::Ordering::Relaxed)
    );
    assert_program_kept_playing(&program, from, "after starving");
    assert!(wait(|| bus() > -7.0), "{:?}", ctl.buses());
    assert!(
        wait(|| matches!(mixer.health(), UnitHealth::Live { .. })),
        "{:?}",
        mixer.health()
    );
    mixer.stop();
}

/// Talking into a muted mic (#874): a muted strip still shows its level before the mute, a
/// modulated tone on it raises the warning and the same on an unmuted strip doesn't, and
/// Program never hears the muted one.
#[test]
fn a_muted_strip_is_metered_before_its_mute_and_talking_into_it_raises() {
    use castwright_core::muted_talking::{Change, Detector, Settings};
    let _turn = program_turn();
    // Loud on the muted strip, quiet (but well over -40 dBFS) on the open one, so Program's
    // level says which it's hearing.
    let Some(muted_src) = fake_source_at("tm-muted", 0.3, 300.0) else {
        return;
    };
    let Some(open_src) = fake_source_at("tm-open", 0.05, 500.0) else {
        return;
    };
    let (muted_src, open_src) = (Stops(muted_src), Stops(open_src));
    // Syllables and pauses: 300 ms on, 150 ms near silence, like someone talking.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let talker = {
        let stop = stop.clone();
        let srcs = [
            (muted_src.0.by_name("src").unwrap(), 0.3),
            (open_src.0.by_name("src").unwrap(), 0.05),
        ];
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                for (s, v) in &srcs {
                    s.set_property("volume", *v);
                }
                sleep(Duration::from_millis(300));
                for (s, v) in &srcs {
                    s.set_property("volume", *v / 300.0);
                }
                sleep(Duration::from_millis(150));
            }
        })
    };
    let mut muted = Strip::new("tm-muted");
    muted.mute = true;
    let ctl = Arc::new(MixerControl::new(vec![muted, Strip::new("tm-open")]));
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let program = record_program(&mixer);

    let mut detectors = [
        Detector::new(Settings::default()),
        Detector::new(Settings::default()),
    ];
    let (mut raised, mut open_raised) = (None, false);
    let mut loudest_pre = f64::NEG_INFINITY;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(12) && raised.is_none() {
        sleep(Duration::from_millis(100));
        let at = t0.elapsed();
        for l in ctl.take_pre_fader() {
            let i = usize::from(l.source == "tm-open");
            if i == 0 {
                loudest_pre = loudest_pre.max(l.peak_db);
            }
            if detectors[i].feed(at, l.peak_db, l.muted, true) == Some(Change::Raised) {
                if i == 0 {
                    raised = Some(at);
                } else {
                    open_raised = true;
                }
            }
        }
    }
    // Some more talking on the open strip, to be sure it never raises.
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        sleep(Duration::from_millis(100));
        for l in ctl.take_pre_fader() {
            if l.source == "tm-open" {
                open_raised |= detectors[1].feed(t0.elapsed(), l.peak_db, l.muted, true)
                    == Some(Change::Raised);
            }
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    talker.join().unwrap();

    assert!(
        (loudest_pre - -10.5).abs() < 1.5,
        "the muted strip is metered before its mute: {loudest_pre:.1} dB"
    );
    assert!(
        raised.is_some(),
        "talking into the muted strip raises: {:?}",
        ctl.status()
    );
    assert!(!open_raised, "talking into an open mic never raises");
    assert!(
        wait(|| peak(&ctl, "tm-open") > -30.0),
        "the open strip plays: {:?}",
        ctl.status()
    );
    assert_eq!(
        peak(&ctl, "tm-muted"),
        f64::NEG_INFINITY,
        "its post-mute meter is silent"
    );
    let heard = program_peak_since(&program, 0);
    assert!(
        heard > 0.02 && heard < 0.1,
        "Program hears the open strip (0.05) and never the muted one (0.3): {heard}"
    );
    mixer.stop();
}
