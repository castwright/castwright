// SPDX-License-Identifier: AGPL-3.0-or-later
//! Audio latency through inter-pipeline channels after stalls (#615).
//!
//! Every test sends a tone whose samples carry the time they were captured (clock ms), and
//! reads it on the far side. The latency is how far behind its capture the audio plays: the
//! reader's timestamp (what an encoder stamps it with) minus the capture time in it.
//!
//! These run in real time and measure scheduling, so they're ignored by default: a shared CI
//! runner starves their threads and they fail (even the defaults test). Run them on the bench,
//! one at a time:
//!
//! ```sh
//! cargo test -p castwright-media --features gst --test audio_latency -- --ignored --test-threads=1
//! ```
//!
//! The trim logic itself is unit-tested deterministically in `inter_audio`.
#![cfg(feature = "gst")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::unit::Unit;
use castwright_media::inter_audio;
use castwright_media::mixer::{MixerControl, MixerUnit, Strip};
use castwright_media::{MIX_CAPS, audio_channel};
use gstreamer as gst;
use gstreamer::prelude::*;

fn available() -> bool {
    gst::init().is_ok() && gst::ElementFactory::find("interaudiosink").is_some()
}

/// Block `name`'s streaming thread while `flag` is set: a hitch.
fn stall_at(pipeline: &gst::Pipeline, name: &str, flag: Arc<AtomicBool>) {
    let pad = pipeline.by_name(name).unwrap().static_pad("src").unwrap();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        while flag.load(Ordering::Relaxed) {
            sleep(Duration::from_millis(5));
        }
        gst::PadProbeReturn::Ok
    });
}

/// Clock milliseconds since `t0`.
fn ms(t: gst::ClockTime, t0: gst::ClockTime) -> f64 {
    (t.nseconds() as f64 - t0.nseconds() as f64) / 1e6
}

/// Live audio at 10 ms a buffer into `channel`, each frame carrying its capture time in clock
/// ms since `t0` (plus one, so it's never silence). Stalls at `gate` while `stall` is set.
fn writer(
    channel: &str,
    t0: gst::ClockTime,
    stall: Arc<AtomicBool>,
    watched: bool,
) -> gst::Pipeline {
    let p = gst::parse::launch(&format!(
        "audiotestsrc is-live=true samplesperbuffer=480 ! {MIX_CAPS} ! identity name=stamp \
         ! identity name=gate ! {MIX_CAPS} ! interaudiosink sync=false channel={channel}"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    p.use_clock(Some(&gst::SystemClock::obtain()));
    let w = p.downgrade();
    p.by_name("stamp")
        .unwrap()
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let base = w.upgrade().and_then(|p| p.base_time()).unwrap_or_default();
            if let Some(buf) = info.buffer_mut() {
                let at = ms(base + buf.pts().unwrap_or_default(), t0);
                let mut m = buf.make_mut().map_writable().unwrap();
                // Interleaved stereo: both samples of a frame carry its time.
                for (i, frame) in m
                    .as_mut_slice()
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .enumerate()
                {
                    let stamp = (at + i as f64 / 48.0) as f32 + 1.0;
                    frame[..4].copy_from_slice(&stamp.to_le_bytes());
                    frame[4..].copy_from_slice(&stamp.to_le_bytes());
                }
            }
            gst::PadProbeReturn::Ok
        });
    stall_at(&p, "gate", stall);
    if watched {
        inter_audio::watch(p.upcast_ref());
    }
    p
}

/// What a reader heard: (clock ms when it arrived, latency ms).
type Heard = Arc<Mutex<Vec<(f64, f64)>>>;

/// Read `channel` the way an encoder does. Stalls at `gate` while `stall` is set.
fn reader(
    channel: &str,
    t0: gst::ClockTime,
    stall: Arc<AtomicBool>,
    watched: bool,
) -> (gst::Pipeline, Heard) {
    let p = gst::parse::launch(&format!(
        "interaudiosrc channel={channel} ! {MIX_CAPS} ! identity name=gate ! appsink name=out sync=false"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let clock = gst::SystemClock::obtain();
    p.use_clock(Some(&clock));
    stall_at(&p, "gate", stall);
    if watched {
        inter_audio::watch(p.upcast_ref());
    }
    let heard: Heard = Arc::default();
    let h = heard.clone();
    let r = p.downgrade();
    p.by_name("out")
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap()
        .set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let (Some(buf), Some(p)) = (sample.buffer(), r.upgrade()) else {
                        return Ok(gst::FlowSuccess::Ok);
                    };
                    let base = p.base_time().unwrap_or_default();
                    let end =
                        base + buf.pts().unwrap_or_default() + buf.duration().unwrap_or_default();
                    let m = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let n = m.len() / 4;
                    if n == 0 {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    let last = f32::from_le_bytes(m[(n - 1) * 4..n * 4].try_into().unwrap());
                    if last >= 1.0 {
                        let now = ms(clock.time(), t0);
                        // The last frame plays one frame before the buffer ends.
                        let played = ms(end, t0) - 1.0 / 48.0;
                        h.lock()
                            .unwrap()
                            .push((now, played - f64::from(last - 1.0)));
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    (p, heard)
}

/// The latency heard over the `window` before now.
fn latency_over(heard: &Heard, t0: gst::ClockTime, window: Duration) -> Option<(f64, f64)> {
    let now = ms(gst::SystemClock::obtain().time(), t0);
    let from = now - window.as_secs_f64() * 1000.0;
    let h = heard.lock().unwrap();
    let l: Vec<f64> = h
        .iter()
        .filter(|(t, _)| *t >= from)
        .map(|(_, l)| *l)
        .collect();
    if l.is_empty() {
        return None;
    }
    let lo = l.iter().copied().fold(f64::MAX, f64::min);
    let hi = l.iter().copied().fold(f64::MIN, f64::max);
    Some((lo, hi))
}

#[derive(Clone, Copy, Debug)]
enum Stall {
    /// The reader's thread blocks (an encoder hitch).
    ReaderBlocked,
    /// The reader is paused.
    ReaderPaused,
    /// The reader stops and starts again later (an encoder restarting, or starting when the
    /// stream goes live while the mix already runs).
    ReaderRestarted,
    /// The writer's thread blocks and then catches up in a burst (a mixer or device hitch).
    WriterBurst,
}

struct Run {
    writer: gst::Pipeline,
    reader: gst::Pipeline,
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.reader.set_state(gst::State::Null);
        let _ = self.writer.set_state(gst::State::Null);
    }
}

/// Run one channel through `stall` for 3 s. Returns the latency (lowest, highest) heard over
/// the second before the stall and over the second after `settle` past it.
fn through(
    stall: Stall,
    channel: &str,
    watched: bool,
    settle: Duration,
) -> ((f64, f64), (f64, f64)) {
    let t0 = gst::SystemClock::obtain().time();
    let (ws, rs) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let w = writer(channel, t0, ws.clone(), watched);
    let (r, heard) = reader(channel, t0, rs.clone(), watched);
    let run = Run {
        writer: w,
        reader: r,
    };
    run.writer.set_state(gst::State::Playing).unwrap();
    run.reader.set_state(gst::State::Playing).unwrap();
    sleep(Duration::from_secs(2));
    let before = latency_over(&heard, t0, Duration::from_secs(1)).expect("heard nothing");
    match stall {
        Stall::ReaderBlocked => {
            rs.store(true, Ordering::Relaxed);
            sleep(Duration::from_secs(3));
            rs.store(false, Ordering::Relaxed);
        }
        Stall::ReaderPaused => {
            run.reader.set_state(gst::State::Paused).unwrap();
            sleep(Duration::from_secs(3));
            run.reader.set_state(gst::State::Playing).unwrap();
        }
        Stall::ReaderRestarted => {
            run.reader.set_state(gst::State::Null).unwrap();
            sleep(Duration::from_secs(3));
            run.reader.set_state(gst::State::Playing).unwrap();
        }
        Stall::WriterBurst => {
            ws.store(true, Ordering::Relaxed);
            sleep(Duration::from_secs(3));
            ws.store(false, Ordering::Relaxed);
        }
    }
    sleep(settle + Duration::from_secs(1));
    let after = latency_over(&heard, t0, Duration::from_secs(1)).expect("heard nothing after");
    eprintln!(
        "{stall:?} ({}): before {:.0}–{:.0} ms, {settle:?} after {:.0}–{:.0} ms, channel model {:?}",
        if watched {
            "bounded"
        } else {
            "GStreamer defaults"
        },
        before.0,
        before.1,
        after.0,
        after.1,
        inter_audio::standing(channel)
    );
    (before, after)
}

const ALL: [Stall; 4] = [
    Stall::ReaderBlocked,
    Stall::ReaderPaused,
    Stall::ReaderRestarted,
    Stall::WriterBurst,
];

/// What #615 found: on GStreamer's defaults, a paused or late reader or a writer's burst
/// leaves a second of audio in the channel for good. Kept as the record of why the bounds
/// exist; if GStreamer ever drains its own buffer, this fails and they can be revisited.
#[test]
#[ignore = "timing; run on the bench with --test-threads=1"]
fn on_gstreamers_defaults_a_stall_adds_a_second_for_good() {
    if !available() {
        return;
    }
    for (i, stall) in ALL.into_iter().enumerate() {
        let (before, after) = through(stall, &format!("t-raw-{i}"), false, Duration::from_secs(4));
        assert!(before.1 < 150.0, "{stall:?}: {before:?}");
        match stall {
            // A blocked reader catches up on its own: its next buffers are late, so it reads
            // them back to back until the channel is empty.
            Stall::ReaderBlocked => assert!(after.1 < 150.0, "{stall:?}: {after:?}"),
            _ => assert!(after.0 > 900.0, "{stall:?}: {after:?}"),
        }
    }
}

/// A trim takes at most 1 ms per 10 ms of sound (the tone here is never silent): a second to
/// notice the 200 ms backlog, 1.6 s to take 160 ms off it, so 4 s to settle at the 40 ms
/// target plus a reader period or two.
#[test]
#[ignore = "timing; run on the bench with --test-threads=1"]
fn after_any_stall_a_bounded_channel_is_back_under_250_ms_within_seconds() {
    if !available() {
        return;
    }
    for (i, stall) in ALL.into_iter().enumerate() {
        let (before, after) = through(
            stall,
            &format!("t-bounded-{i}"),
            true,
            Duration::from_secs(4),
        );
        assert!(before.1 < 100.0, "{stall:?}: steady state {before:?}");
        assert!(after.1 < 250.0, "{stall:?}: after the stall {after:?}");
        assert!(
            after.1 < 100.0,
            "{stall:?}: trimmed back to the target {after:?}"
        );
    }
}

/// Program is shared by every mixer in this process.
static PROGRAM: Mutex<()> = Mutex::new(());

/// Through the real mixer to an encoder's reader: a mic into its strip, the mix into Program.
/// The encoder joins after the mix has run for a while (as when the stream goes live), then
/// the mixer hitches for 3 s. Audio settles within 150 ms of its capture at the encoder: the
/// video beside it is stamped when it's drawn, so that's the A/V offset audio adds. After a
/// trim each of the two channels holds its 40 ms target, plus the mix's latency and a period
/// read on each side — about 130 ms at worst, under the ~125–185 ms where late audio starts
/// to show.
#[test]
#[ignore = "timing; run on the bench with --test-threads=1"]
fn through_the_mixer_the_encoder_hears_the_mic_within_150_ms_and_after_a_hitch() {
    if !available() {
        return;
    }
    let _turn = PROGRAM.lock().unwrap_or_else(|e| e.into_inner());
    let t0 = gst::SystemClock::obtain().time();
    let mic = writer(&audio_channel("lat-mic"), t0, Arc::default(), true);
    mic.set_state(gst::State::Playing).unwrap();
    let ctl = Arc::new(MixerControl::new(vec![Strip::new("lat-mic")]));
    let mut mixer = MixerUnit::new(ctl.clone());
    mixer.start().unwrap();
    let hitch = Arc::new(AtomicBool::new(false));
    let h = hitch.clone();
    mixer
        .element("cw-tap")
        .unwrap()
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            while h.load(Ordering::Relaxed) {
                sleep(Duration::from_millis(5));
            }
            gst::PadProbeReturn::Ok
        });
    // The encoder starts 3 s into the mix.
    sleep(Duration::from_secs(3));
    let tap = castwright_media::program_tap::ProgramTap::open();
    let (enc, heard) = reader(tap.channel(), t0, Arc::default(), true);
    let run = Run {
        writer: mic,
        reader: enc,
    };
    run.reader.set_state(gst::State::Playing).unwrap();

    let settled = |what: &str| {
        let t = Instant::now();
        let mut last = None;
        while t.elapsed() < Duration::from_secs(8) {
            sleep(Duration::from_millis(500));
            last = latency_over(&heard, t0, Duration::from_secs(1));
            if last.is_some_and(|(_, hi)| hi < 150.0) {
                eprintln!(
                    "{what}: {last:?} after {:?}, Program {:?}",
                    t.elapsed(),
                    inter_audio::standing(tap.channel())
                );
                return;
            }
        }
        let mut q = gst::query::Latency::new();
        let mix = mixer
            .element("mix")
            .unwrap()
            .static_pad("src")
            .unwrap()
            .query(&mut q);
        panic!(
            "{what}: the encoder hears the mic {last:?} ms late; strip {:?}, Program {:?}, mix latency {:?} ({mix})",
            inter_audio::standing(&audio_channel("lat-mic")),
            inter_audio::standing(tap.channel()),
            q.result()
        );
    };
    settled("the encoder joining a running mix");
    sleep(Duration::from_secs(1));
    let steady = latency_over(&heard, t0, Duration::from_secs(1)).unwrap();
    assert!(steady.1 < 150.0, "steady state {steady:?}");
    // What stats.get shows agrees with what was heard.
    let m = mixer.metrics();
    let estimate = m
        .iter()
        .find(|(k, _)| *k == "audio_latency_ms")
        .map(|(_, v)| *v);
    eprintln!("mixer metrics: {m:?}");
    assert!(
        estimate.is_some_and(|e| (e - steady.1).abs() < 30.0),
        "estimated {estimate:?} ms, heard {steady:?}"
    );

    hitch.store(true, Ordering::Relaxed);
    sleep(Duration::from_secs(3));
    hitch.store(false, Ordering::Relaxed);
    settled("after a 3 s mixer hitch");

    mixer.stop();
}
