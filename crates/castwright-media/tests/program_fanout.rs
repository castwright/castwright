// SPDX-License-Identifier: AGPL-3.0-or-later
//! Every reader of Program hears all of it (#619): streaming and recording at once, through the
//! real mixer, encoders and muxers, then each output decoded and checked for holes. Two readers
//! on one inter audio channel split it between them — about half of each was silence.
//!
//! Skips itself without x264, libav's AAC or Matroska.
#![cfg(feature = "gst")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;

use castwright_core::model::Codec;
use castwright_core::unit::Unit;
use castwright_media::frames::ProgramFeeds;
use castwright_media::mixer::{MixerControl, MixerUnit, Strip};
use castwright_media::output::{EncoderSpec, RecordingUnit, StreamEncoderUnit};
use castwright_media::{MIX_CAPS, MediaCaps, audio_channel, program_tap};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

const SPEC: EncoderSpec = EncoderSpec {
    codec: Codec::H264,
    width: 320,
    height: 180,
    fps: 30,
    bitrate_kbps: 600,
};
const CANVAS: (u32, u32, u32) = (320, 180, 30);
/// What each file may have before its audio is steady: the AAC encoder's priming and the
/// reader starting. Its last bit is left out too, for the end of stream.
const START_UP: Duration = Duration::from_millis(1000);
const TAIL: Duration = Duration::from_millis(300);
/// Windows the holes are looked for in: 5 ms, 240 frames at 48 kHz.
const WINDOW: usize = 240;
/// A window quieter than this (-60 dBFS) is a hole: the tone is at -10 dBFS.
const HOLE: f32 = 0.001;
/// The holes a reader may have and still count as hearing all of Program. One reader alone
/// has a few when the machine is starved and the mix falls behind for a moment, so the reader
/// plays silence:
/// - an M-series Mac with every core busy, debug build: up to 1 a second, 1.3 % of the audio;
/// - GitHub's small macOS runner: about 4 a second, 5–7 %, the longest 45 ms.
///
/// Two readers splitting one channel take turns at it: a hole every 20–30 ms while both read,
/// 24–38 a second and a fifth to a third of the audio. The limits sit between the two.
const MAX_HOLES_PER_S: f64 = 10.0;
const MAX_HOLE_SHARE: f64 = 0.12;

/// One test at a time: the mixer's Program is one per process.
static TURN: Mutex<()> = Mutex::new(());

fn available() -> bool {
    if gst::init().is_err() {
        eprintln!("skipping: GStreamer won't initialise");
        return false;
    }
    let missing: Vec<_> = [
        "interaudiosink",
        "x264enc",
        "avenc_aac",
        "avdec_aac",
        "matroskamux",
        "matroskademux",
    ]
    .into_iter()
    .filter(|e| gst::ElementFactory::find(e).is_none())
    .collect();
    if missing.is_empty() {
        true
    } else {
        eprintln!("skipping: {missing:?} not installed");
        false
    }
}

/// A steady tone on source `id`'s channel, like a mic.
fn tone(id: &str) -> gst::Pipeline {
    let p = gst::parse::launch(&format!(
        "audiotestsrc is-live=true wave=sine freq=440 volume=0.3 ! {MIX_CAPS} ! interaudiosink channel={}",
        audio_channel(id)
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    p.set_state(gst::State::Playing).unwrap();
    p
}

/// Test frames into `feeds`, as the compositor publishes them.
fn pictures(feeds: &ProgramFeeds, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    let feed = feeds.get(SPEC.width, SPEC.height);
    let p = gst::parse::launch(
        "videotestsrc is-live=true ! video/x-raw,format=NV12,width=320,height=180,framerate=30/1 \
         ! appsink name=out sync=false max-buffers=4 drop=true",
    )
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = p
        .by_name("out")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    p.set_state(gst::State::Playing).unwrap();
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            if let Some(s) = sink.try_pull_sample(gst::ClockTime::from_mseconds(200)) {
                feed.publish(s);
            }
        }
        let _ = p.set_state(gst::State::Null);
    })
}

/// A program running: a tone through the mixer, test pictures from the "compositor".
struct Program {
    source: gst::Pipeline,
    mixer: MixerUnit,
    feeds: ProgramFeeds,
    stop: Arc<AtomicBool>,
    frames: Option<std::thread::JoinHandle<()>>,
}

impl Program {
    fn start(id: &str) -> Self {
        let source = tone(id);
        let mut mixer = MixerUnit::new(Arc::new(MixerControl::new(vec![Strip::new(id)])));
        mixer.start().expect("mixer starts");
        let feeds = ProgramFeeds::default();
        let stop = Arc::new(AtomicBool::new(false));
        let frames = Some(pictures(&feeds, stop.clone()));
        Self {
            source,
            mixer,
            feeds,
            stop,
            frames,
        }
    }

    fn mixer_playing(&self) -> bool {
        let p = self
            .mixer
            .element("mix")
            .and_then(|m| m.parent())
            .and_downcast::<gst::Pipeline>()
            .unwrap();
        p.state(gst::ClockTime::ZERO).1 == gst::State::Playing
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(f) = self.frames.take() {
            let _ = f.join();
        }
        self.mixer.stop();
        let _ = self.source.set_state(gst::State::Null);
    }
}

/// A fresh, empty folder for one recording.
fn folder(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("cw-fanout-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Run `for_` while polling `units`' health, as the supervisor does.
fn run(units: &mut [&mut dyn Unit], for_: Duration) {
    let steps = (for_.as_millis() / 200).max(1);
    for _ in 0..steps {
        for u in units.iter_mut() {
            let _ = u.health();
        }
        sleep(Duration::from_millis(200));
    }
}

/// The audio in the recording in `dir`, decoded to the mix format.
fn decode(dir: &Path) -> Vec<f32> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "mkv"))
        .collect();
    files.sort();
    assert_eq!(files.len(), 1, "one file in {}: {files:?}", dir.display());
    let p = gst::parse::launch(&format!(
        "filesrc location=\"{}\" ! matroskademux name=d \
         d.audio_0 ! queue ! aacparse ! avdec_aac ! audioconvert ! audioresample ! {MIX_CAPS} \
         ! appsink name=out sync=false \
         d.video_0 ! queue ! fakesink sync=false",
        files[0].display()
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = p
        .by_name("out")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    p.set_state(gst::State::Playing).unwrap();
    let mut out = Vec::new();
    while let Ok(s) = sink.pull_sample() {
        let map = s.buffer().unwrap().map_readable().unwrap();
        out.extend(
            map.as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b)),
        );
    }
    let err = p
        .bus()
        .unwrap()
        .pop_filtered(&[gst::MessageType::Error])
        .map(|m| format!("{m:?}"));
    let _ = p.set_state(gst::State::Null);
    assert!(err.is_none(), "decoding {}: {err:?}", files[0].display());
    out
}

/// The holes in decoded stereo audio, past the start-up and before the tail.
struct Holes {
    /// Seconds of audio looked at.
    checked_s: f64,
    /// All the holes together, and the longest.
    total_ms: f64,
    longest_ms: f64,
    count: usize,
    /// When the first holes start, in seconds into what's checked.
    at_s: Vec<f64>,
}

fn holes(samples: &[f32]) -> Holes {
    let ms_per = WINDOW as f64 / 48.0;
    let windows: Vec<f32> = samples
        .as_chunks::<{ WINDOW * 2 }>()
        .0
        .iter()
        .map(|w| w.iter().fold(0.0f32, |m, s| m.max(s.abs())))
        .collect();
    let skip = (START_UP.as_secs_f64() * 1000.0 / ms_per) as usize;
    let tail = (TAIL.as_secs_f64() * 1000.0 / ms_per) as usize;
    let checked = windows
        .get(skip..windows.len().saturating_sub(tail))
        .unwrap_or_default();
    let (mut total, mut longest, mut run, mut count) = (0usize, 0usize, 0usize, 0usize);
    let mut at_s = Vec::new();
    for (i, &peak) in checked.iter().enumerate() {
        if peak < HOLE {
            total += 1;
            run += 1;
            if run == 1 {
                count += 1;
                if at_s.len() < 12 {
                    at_s.push((i as f64 * ms_per).round() / 1000.0);
                }
            }
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    Holes {
        checked_s: checked.len() as f64 * ms_per / 1000.0,
        total_ms: total as f64 * ms_per,
        longest_ms: longest as f64 * ms_per,
        count,
        at_s,
    }
}

/// `what` carries the tone the whole time it ran: about `ran` of it, and no more holes than a
/// starved machine leaves.
fn assert_continuous(what: &str, dir: &Path, ran: Duration) {
    let h = holes(&decode(dir));
    eprintln!(
        "{what}: {} holes, {:.0} ms in all in {:.1} s, the first at {:?} s",
        h.count, h.total_ms, h.checked_s, h.at_s
    );
    let expected = ran.saturating_sub(START_UP + TAIL).as_secs_f64();
    assert!(
        h.checked_s > expected * 0.4,
        "{what}: only {:.1} s of audio in about {expected:.1} s",
        h.checked_s
    );
    let per_s = h.count as f64 / h.checked_s;
    assert!(
        per_s <= MAX_HOLES_PER_S && h.total_ms <= h.checked_s * 1000.0 * MAX_HOLE_SHARE,
        "{what}: {} holes in the audio ({per_s:.1} a second), {:.0} ms in all, the longest \
         {:.0} ms, the first at {:?} s",
        h.count,
        h.total_ms,
        h.longest_ms,
        h.at_s
    );
}

#[test]
fn streaming_and_recording_at_once_both_hear_all_of_program() {
    if !available() {
        return;
    }
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let program = Program::start("fanout-both");
    let (stream_dir, own_dir) = (folder("stream"), folder("own"));

    // The stream's own encode, recorded as it goes out, and a recording with its own encode:
    // two readers of Program.
    let mut enc = StreamEncoderUnit::new(SPEC, CANVAS, MediaCaps::default(), &program.feeds);
    enc.start().expect("stream encoder starts");
    let mut stream = RecordingUnit::from_stream(&enc, &stream_dir);
    stream.start().expect("stream recording starts");
    let mut own = RecordingUnit::new(SPEC, CANVAS, MediaCaps::default(), &program.feeds, &own_dir);
    own.start().expect("recording starts");
    assert_eq!(program_tap::channels().len(), 2, "a channel each");

    let ran = Duration::from_secs(6);
    run(&mut [&mut enc, &mut stream, &mut own], ran);
    own.stop();
    stream.stop();
    enc.stop();
    assert!(program_tap::channels().is_empty(), "both channels gone");
    drop(program);

    assert_continuous("the stream", &stream_dir, ran);
    assert_continuous("the recording", &own_dir, ran);
    let _ = std::fs::remove_dir_all(&stream_dir);
    let _ = std::fs::remove_dir_all(&own_dir);
}

#[test]
fn a_stream_starting_and_stopping_never_cuts_into_a_recording() {
    if !available() {
        return;
    }
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let program = Program::start("fanout-cycle");
    let dir = folder("cycle");

    let mut own = RecordingUnit::new(SPEC, CANVAS, MediaCaps::default(), &program.feeds, &dir);
    own.start().expect("recording starts");
    let mut ran = Duration::ZERO;
    let mut wait = |units: &mut [&mut dyn Unit], d: Duration| {
        run(units, d);
        ran += d;
    };
    wait(&mut [&mut own], Duration::from_millis(1500));
    for round in 0..3 {
        let mut enc = StreamEncoderUnit::new(SPEC, CANVAS, MediaCaps::default(), &program.feeds);
        enc.start().expect("stream encoder starts");
        assert_eq!(program_tap::channels().len(), 2, "round {round}");
        assert!(program.mixer_playing(), "round {round}: a reader joined");
        wait(&mut [&mut own, &mut enc], Duration::from_millis(1200));
        enc.stop();
        assert_eq!(program_tap::channels().len(), 1, "round {round}");
        assert!(program.mixer_playing(), "round {round}: a reader left");
        wait(&mut [&mut own], Duration::from_millis(600));
    }
    own.stop();
    drop(program);

    assert_continuous("the recording", &dir, ran);
    let _ = std::fs::remove_dir_all(&dir);
}
