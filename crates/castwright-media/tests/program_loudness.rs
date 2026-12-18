// SPDX-License-Identifier: AGPL-3.0-or-later
//! Program's master section (#609) on a running mixer: a quiet mic and a music bed come out
//! at the loudness target with no true peak over the ceiling, quiet or loud.
#![cfg(feature = "gst")]

use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::unit::Unit;
use castwright_media::dynamics::{LoudnessMeter, TruePeak, lin_to_db};
use castwright_media::mixer::{MixerControl, MixerUnit, ProgramAudio, Strip};
use castwright_media::{MIX_CAPS, audio_channel};
use gstreamer as gst;
use gstreamer::prelude::*;

/// A test signal sending on source `id`'s channel, like a mic or a music player would.
fn fake_source(id: &str, wave: &str, volume: f64) -> Option<gst::Pipeline> {
    gst::init().ok()?;
    if gst::ElementFactory::find("interaudiosink").is_none() {
        eprintln!("skipping: GStreamer's inter plugin isn't installed");
        return None;
    }
    let p = gst::parse::launch(&format!(
        "audiotestsrc name=src is-live=true wave={wave} freq=440 volume={volume} ! {MIX_CAPS} ! interaudiosink channel={}",
        audio_channel(id)
    ))
    .ok()?
    .downcast::<gst::Pipeline>()
    .ok()?;
    p.set_state(gst::State::Playing).ok()?;
    Some(p)
}

/// Every mixer sends Program on the same channel, so the tests take turns.
static PROGRAM: Mutex<()> = Mutex::new(());

fn program_turn() -> std::sync::MutexGuard<'static, ()> {
    PROGRAM.lock().unwrap_or_else(|e| e.into_inner())
}

/// Record every frame Program puts out, at the mixer, after the master section.
fn record_program(mixer: &MixerUnit) -> Arc<Mutex<Vec<[f32; 2]>>> {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let pad = mixer.element("cw-tap").unwrap().static_pad("src").unwrap();
    let f = frames.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(map) = info.buffer().and_then(|b| b.map_readable().ok()) {
            let mut f = f.lock().unwrap();
            for frame in map.as_chunks::<8>().0 {
                let (s, _) = frame.as_chunks::<4>();
                f.push([f32::from_le_bytes(s[0]), f32::from_le_bytes(s[1])]);
            }
        }
        gst::PadProbeReturn::Ok
    });
    frames
}

/// Wait until `secs` more of Program have played (by frames, so a slow runner only waits
/// longer), then measure that stretch: its loudness, LUFS, and true peak, dBTP.
fn measure_next(frames: &Mutex<Vec<[f32; 2]>>, secs: f64) -> (f64, f64) {
    let from = frames.lock().unwrap().len();
    let want = (secs * 48_000.0) as usize;
    let t0 = Instant::now();
    // A few frames past the end too, so the true peak reads the real audio either side rather
    // than a cut to silence, which would ring.
    let pad = 2 * TruePeak::DELAY;
    while frames.lock().unwrap().len() < from + want + pad {
        assert!(
            t0.elapsed() < Duration::from_secs_f64(secs * 3.0 + 10.0),
            "Program stopped playing"
        );
        sleep(Duration::from_millis(50));
    }
    let f = frames.lock().unwrap();
    let stretch = &f[from..from + want];
    let mut m = LoudnessMeter::new();
    // A loudness over the whole stretch: the mean of its 100 ms blocks.
    let mut sum = 0.0;
    let mut blocks = 0;
    for s in stretch {
        if m.push(s[0], s[1]) {
            sum += m.last_block().unwrap();
            blocks += 1;
        }
    }
    let lufs = -0.691 + 10.0 * (sum / f64::from(blocks)).log10();
    let mut tp = TruePeak::new();
    let peak = f[from.saturating_sub(pad)..from + want + pad]
        .iter()
        .map(|s| tp.push(s[0], s[1]))
        .skip(pad)
        .fold(0.0, f64::max);
    (lufs, lin_to_db(peak))
}

#[test]
fn a_quiet_mic_and_a_bed_come_out_at_the_target_with_no_overs() {
    let _turn = program_turn();
    let Some(mic) = fake_source("pl-mic", "sine", 0.03) else {
        return;
    };
    // Pink noise: a bed with real peaks, 10+ dB over its loudness, for the limiter to catch.
    let Some(bed) = fake_source("pl-bed", "pink-noise", 0.02) else {
        return;
    };
    let ctl = Arc::new(
        MixerControl::new(vec![Strip::new("pl-mic"), Strip::new("pl-bed")]).with_program(
            ProgramAudio {
                loudness: true,
                // The fastest it goes, so the test doesn't wait a minute; the default's 20 s
                // is the same arithmetic, covered in the unit tests.
                speed_s: 1.0,
                ..Default::default()
            },
        ),
    );
    assert!(
        ctl.program().settings.limiter_on(),
        "loudness brings the limiter"
    );
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let frames = record_program(&mixer);

    // Quiet: well under the target, so it has to boost.
    let (before, _) = measure_next(&frames, 0.5);
    eprintln!("quiet, at first: {before:.1} LUFS");
    measure_next(&frames, 6.0);
    let (lufs, tp) = measure_next(&frames, 3.0);
    let status = ctl.program();
    eprintln!("quiet, settled: {lufs:.1} LUFS, {tp:.2} dBTP, {status:?}");
    assert!(
        before < -20.0,
        "the test signal should start quiet: {before}"
    );
    assert!(
        (lufs + 14.0).abs() <= 1.0,
        "quiet program at {lufs:.1} LUFS"
    );
    assert!(tp <= -1.0, "quiet program peaked at {tp:.2} dBTP");
    assert!(status.meter.auto_gain_db > 5.0, "{status:?}");
    assert!(
        (status.meter.short_term_lufs + 14.0).abs() <= 1.0,
        "the meter it reports: {status:?}"
    );

    // The bed jumps 45 dB, far over the target and over full scale: the limiter holds the
    // ceiling through the jump, then the loudness control brings it down to the target.
    bed.by_name("src").unwrap().set_property("volume", 0.9f64);
    ctl.set("pl-bed", Some(4.0), None, None).unwrap();
    let (_, jump_tp) = measure_next(&frames, 3.0);
    let (lufs, tp) = measure_next(&frames, 3.0);
    let status = ctl.program();
    eprintln!(
        "loud: {jump_tp:.2} dBTP through the jump; settled {lufs:.1} LUFS, {tp:.2} dBTP, {status:?}"
    );
    assert!(jump_tp <= -1.0, "the jump peaked at {jump_tp:.2} dBTP");
    assert!((lufs + 14.0).abs() <= 1.0, "loud program at {lufs:.1} LUFS");
    assert!(tp <= -1.0, "loud program peaked at {tp:.2} dBTP");
    assert!(status.meter.auto_gain_db < 0.0, "{status:?}");

    mixer.stop();
    mic.set_state(gst::State::Null).unwrap();
    bed.set_state(gst::State::Null).unwrap();
}

#[test]
fn master_gain_alone_brings_the_limiter_and_off_means_untouched() {
    let _turn = program_turn();
    let Some(tone) = fake_source("pg-tone", "sine", 0.5) else {
        return;
    };
    let ctl = Arc::new(MixerControl::new(vec![Strip::new("pg-tone")]));
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let frames = record_program(&mixer);

    // Nothing on: the mix goes out as it is, -6 dBFS.
    measure_next(&frames, 0.3);
    let from = frames.lock().unwrap().len();
    measure_next(&frames, 1.0);
    let peak = frames.lock().unwrap()[from..]
        .iter()
        .map(|f| f[0].abs().max(f[1].abs()))
        .fold(0.0, f32::max);
    assert!(
        (lin_to_db(peak.into()) - lin_to_db(0.5)).abs() < 0.1,
        "untouched: {peak}"
    );
    assert_eq!(ctl.program().meter.limiter_db, 0.0);

    // +20 dB on a -6 dBFS tone is +14 dBFS: the limiter holds it at the ceiling, 15 dB down.
    let s = ctl.set_program(ProgramAudio {
        gain_db: 20.0,
        ..Default::default()
    });
    assert!(s.settings.limiter_on());
    measure_next(&frames, 0.3);
    let (_, tp) = measure_next(&frames, 1.0);
    eprintln!("gain +20: {tp:.2} dBTP, {:?}", ctl.program());
    assert!(
        tp <= -1.0 && tp > -1.5,
        "limited to the ceiling: {tp:.2} dBTP"
    );
    let limiting = ctl.program().meter.limiter_db;
    assert!((limiting + 15.1).abs() < 0.3, "{limiting}");

    mixer.stop();
    tone.set_state(gst::State::Null).unwrap();
}

#[test]
fn a_compressor_on_a_strip_brings_a_loud_tone_down_by_its_ratio() {
    let _turn = program_turn();
    let Some(tone) = fake_source("pc-mic", "sine", 0.5) else {
        return;
    };
    let ctl = Arc::new(MixerControl::new(vec![Strip::new("pc-mic").with_filters(
        vec![castwright_media::mixer::AudioFilter::Compressor {
            threshold_db: -20.0,
            ratio: 4.0,
            attack_ms: 5,
            release_ms: 100,
            makeup_db: 0.0,
        }],
    )]));
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let frames = record_program(&mixer);
    measure_next(&frames, 0.5);
    let from = frames.lock().unwrap().len();
    measure_next(&frames, 1.0);
    let peak = frames.lock().unwrap()[from..]
        .iter()
        .map(|f| f[0].abs())
        .fold(0.0, f32::max);
    // -6 dBFS in, 14 dB over the threshold, 3/4 of that off: about -16.5 dBFS out. The
    // detector eases off between a sine's peaks, so they come out a dB or so over that.
    let db = lin_to_db(peak.into());
    eprintln!("compressed: {db:.1} dBFS");
    assert!(db < -15.0 && db > -19.0, "{db:.1} dBFS");
    let strip = ctl.status().into_iter().next().unwrap();
    assert!(
        strip.filters_dropped.is_empty(),
        "{:?}",
        strip.filters_dropped
    );

    mixer.stop();
    tone.set_state(gst::State::Null).unwrap();
}
