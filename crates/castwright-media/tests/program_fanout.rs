// SPDX-License-Identifier: AGPL-3.0-or-later
//! Every reader of Program hears all of it (#619): streaming and recording at once, through the
//! real mixer, encoders and muxers, then each output decoded and checked for holes. Two readers
//! on one inter audio channel split it between them — about half of each was silence.
//!
//! Skips itself without x264, libav's AAC or Matroska.
#![cfg(feature = "gst")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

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
/// - GitHub's small macOS runner: up to 7.3 a second, 14.5 %, the longest 65 ms.
/// - far slower than either (background cores only, two suites at once): 10 a second. A third
///   of the audio is gone by then, so these tests fail, and should.
///
/// Two readers splitting one channel take turns at it: a hole every 20–30 ms while both read,
/// 24–43 a second for at least one of them, and from 16 % of the audio.
///
/// So the rate is what tells the two apart, and its limit sits midway. The share barely does:
/// its limit and the longest hole's are for silence that comes some other way.
const MAX_HOLES_PER_S: f64 = 14.0;
const MAX_HOLE_SHARE: f64 = 0.2;
///
/// The longest hole may also be as long as the machine itself froze ([`Freezes`]): nothing can
/// play through that. GitHub's macOS runner left one of 400 ms (#556). A long hole with no
/// freeze to match is a real cut, and fails.
const MAX_HOLE_MS: f64 = 100.0;
/// How much checked audio a paused recording needs before its hole rate and share count.
const RATE_OVER: Duration = Duration::from_secs(3);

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

/// Watches for the machine freezing: a thread that only sleeps, and notes how late it wakes.
/// It shares nothing with GStreamer or the mixer, so a stall of theirs never shows here.
struct Freezes {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
    longest_us: Arc<AtomicU64>,
}

impl Freezes {
    fn watch() -> Self {
        const NAP: Duration = Duration::from_millis(5);
        let (stop, longest_us) = (
            Arc::new(AtomicBool::new(false)),
            Arc::<AtomicU64>::default(),
        );
        let (st, longest) = (stop.clone(), longest_us.clone());
        let thread = std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                let from = Instant::now();
                sleep(NAP);
                let late = from.elapsed().saturating_sub(NAP).as_micros() as u64;
                longest.fetch_max(late, Ordering::Relaxed);
            }
        });
        Self {
            stop,
            thread,
            longest_us,
        }
    }

    /// The longest freeze seen, in ms.
    fn longest_ms(self) -> f64 {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
        self.longest_us.load(Ordering::Relaxed) as f64 / 1000.0
    }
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
    // Until a deadline, not a count of rounds: on a loaded machine each round's health checks
    // take a while on top of its sleep.
    let until = Instant::now() + for_;
    loop {
        for u in units.iter_mut() {
            let _ = u.health();
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        sleep(left.min(Duration::from_millis(200)));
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
    /// When the longest starts, in seconds into what's checked.
    longest_at_s: f64,
    count: usize,
    /// When the first holes start, in seconds into what's checked.
    at_s: Vec<f64>,
}

impl Holes {
    fn per_s(&self) -> f64 {
        self.count as f64 / self.checked_s.max(0.001)
    }

    /// No longer than a starved machine leaves, or than it froze for.
    fn short_enough(&self, froze_ms: f64) -> bool {
        self.longest_ms < MAX_HOLE_MS + froze_ms
    }

    /// Few enough, and little enough in all, for a starved machine.
    fn starved_at_most(&self) -> bool {
        self.per_s() <= MAX_HOLES_PER_S && self.total_ms <= self.checked_s * 1000.0 * MAX_HOLE_SHARE
    }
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
    let mut longest_at = 0usize;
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
            if run > longest {
                (longest, longest_at) = (run, i + 1 - run);
            }
        } else {
            run = 0;
        }
    }
    Holes {
        checked_s: checked.len() as f64 * ms_per / 1000.0,
        total_ms: total as f64 * ms_per,
        longest_ms: longest as f64 * ms_per,
        longest_at_s: longest_at as f64 * ms_per / 1000.0,
        count,
        at_s,
    }
}

/// `what` carries the tone the whole time it ran: about `ran` of it, and no more holes than a
/// starved machine leaves. `froze_ms`: the longest the machine froze meanwhile.
fn assert_continuous(what: &str, dir: &Path, ran: Duration, froze_ms: f64) {
    let h = holes(&decode(dir));
    eprintln!(
        "{what}: {} holes, {:.0} ms in all in {:.1} s, the longest {:.0} ms at {:.2} s, the first \
         at {:?} s; the machine froze for up to {froze_ms:.0} ms",
        h.count, h.total_ms, h.checked_s, h.longest_ms, h.longest_at_s, h.at_s
    );
    let expected = ran.saturating_sub(START_UP + TAIL).as_secs_f64();
    assert!(
        h.checked_s > expected * 0.4,
        "{what}: only {:.1} s of audio in about {expected:.1} s",
        h.checked_s
    );
    assert!(
        h.starved_at_most() && h.short_enough(froze_ms),
        "{what}: {} holes in the audio ({:.1} a second), {:.0} ms in all, the longest \
         {:.0} ms at {:.2} s, the first at {:?} s; the machine froze for up to {froze_ms:.0} ms",
        h.count,
        h.per_s(),
        h.total_ms,
        h.longest_ms,
        h.longest_at_s,
        h.at_s
    );
}

/// Five seconds of tone with a `hole_ms` hole every `every_ms`, measured.
fn holed(every_ms: usize, hole_ms: usize) -> Holes {
    let ran = START_UP + TAIL + Duration::from_secs(5);
    let samples: Vec<f32> = (0..ran.as_millis() as usize)
        .flat_map(|ms| {
            let v = if ms % every_ms < hole_ms { 0.0 } else { 0.3 };
            std::iter::repeat_n(v, 96) // 48 stereo frames
        })
        .collect();
    holes(&samples)
}

/// The limits against what has been measured: the worst a starved runner did passes, and the
/// mildest split doesn't.
#[test]
fn the_limits_tell_a_starved_mix_from_a_split_channel() {
    let starved = holed(140, 20); // 7.1 a second, 14 %
    assert!(starved.starved_at_most() && starved.short_enough(0.0));
    let split = holed(40, 5); // 25 a second, only 12.5 %
    assert!(!split.starved_at_most());
    let stalled = holed(1000, 150); // one a second, 15 %
    assert!(stalled.starved_at_most() && !stalled.short_enough(0.0));
    // A long hole passes only when the machine froze for about as long.
    let cut = holed(3000, 400);
    assert!(cut.starved_at_most() && (cut.longest_at_s - 2.0).abs() < 0.01);
    assert!(!cut.short_enough(0.0) && !cut.short_enough(200.0) && cut.short_enough(390.0));
}

#[test]
fn streaming_and_recording_at_once_both_hear_all_of_program() {
    if !available() {
        return;
    }
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let freezes = Freezes::watch();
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
    let froze_ms = freezes.longest_ms();

    assert_continuous("the stream", &stream_dir, ran, froze_ms);
    assert_continuous("the recording", &own_dir, ran, froze_ms);
    let _ = std::fs::remove_dir_all(&stream_dir);
    let _ = std::fs::remove_dir_all(&own_dir);
}

#[test]
fn a_stream_starting_and_stopping_never_cuts_into_a_recording() {
    if !available() {
        return;
    }
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let freezes = Freezes::watch();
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
    let froze_ms = freezes.longest_ms();

    assert_continuous("the recording", &dir, ran, froze_ms);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A recording as decoded: each video frame's time, and the audio's start and length.
struct Decoded {
    frames: Vec<f64>,
    audio_from_s: f64,
    audio_s: f64,
    samples: Vec<f32>,
}

/// Decode the one recording in `dir` all the way through, video and audio.
fn decode_av(dir: &Path) -> Decoded {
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
         ! appsink name=a sync=false \
         d.video_0 ! queue ! h264parse ! avdec_h264 ! appsink name=v sync=false",
        files[0].display()
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = |n: &str| {
        p.by_name(n)
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap()
    };
    let (a, v) = (sink("a"), sink("v"));
    p.set_state(gst::State::Playing).unwrap();
    let video = std::thread::spawn(move || {
        let mut frames = Vec::new();
        while let Ok(s) = v.pull_sample() {
            frames.push(s.buffer().unwrap().pts().unwrap().nseconds() as f64 / 1e9);
        }
        frames
    });
    let (mut samples, mut from) = (Vec::new(), None);
    while let Ok(s) = a.pull_sample() {
        let b = s.buffer().unwrap();
        from.get_or_insert(b.pts().unwrap().nseconds() as f64 / 1e9);
        let map = b.map_readable().unwrap();
        samples.extend(
            map.as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b)),
        );
    }
    let frames = video.join().unwrap();
    let err = p
        .bus()
        .unwrap()
        .pop_filtered(&[gst::MessageType::Error])
        .map(|m| format!("{m:?}"));
    let _ = p.set_state(gst::State::Null);
    assert!(err.is_none(), "decoding {}: {err:?}", files[0].display());
    Decoded {
        frames,
        audio_from_s: from.unwrap_or(0.0),
        audio_s: samples.len() as f64 / 2.0 / 48_000.0,
        samples,
    }
}

/// How far a file's length may be from the time it was recording for: starting, stopping and
/// frames on their way. Well under any pause the tests cut, so a pause left in still fails.
const SLACK: f64 = 0.6;

/// The stream encoder's keyframe interval: 2 s.
const KEYFRAMES_MS: u64 = 2000;

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// How close to the splice, in the file's time, a step counts as the splice's: the sidecar
/// places it to within a few tens of ms.
const AT_SPLICE_S: f64 = 0.3;

/// A paused recording plays straight through: about `kept` long (up to `extra_cut` less),
/// the video with no gap and no frame shown twice as long, the audio with no hole, and the
/// two ending together. `splice`: where the cut was, in the file's time, from its sidecar.
/// `froze_ms`: the longest the machine froze meanwhile.
fn assert_spliced(
    what: &str,
    dir: &Path,
    kept: Duration,
    extra_cut: Duration,
    splice: Option<f64>,
    froze_ms: f64,
) {
    let d = decode_av(dir);
    let (first, last) = (d.frames[0], *d.frames.last().unwrap());
    let video_s = last - first;
    // Each step between frames, and where it starts.
    let steps: Vec<(f64, f64)> = d.frames.windows(2).map(|w| (w[0], w[1] - w[0])).collect();
    let longest_of = |near: bool| {
        steps
            .iter()
            .filter(|(at, _)| splice.is_some_and(|s| (at - s).abs() <= AT_SPLICE_S) == near)
            .fold(
                (0.0, 0.0),
                |a, &(at, step)| if step > a.1 { (at, step) } else { a },
            )
    };
    let (at, longest) = longest_of(false);
    let (_, at_splice) = longest_of(true);
    let audio_end = d.audio_from_s + d.audio_s;
    eprintln!(
        "{what}: video {first:.3}–{last:.3} s ({} frames, longest step {:.0} ms at {at:.3} s, \
         {:.0} ms at the splice at {:?} s), audio {:.3}–{audio_end:.3} s",
        d.frames.len(),
        longest * 1000.0,
        at_splice * 1000.0,
        splice.map(|s| (s * 1000.0).round() / 1000.0),
        d.audio_from_s,
    );
    let kept = kept.as_secs_f64();
    let (low, high) = (kept - extra_cut.as_secs_f64() - SLACK, kept + SLACK);
    assert!(
        (low..=high).contains(&video_s),
        "{what}: {video_s:.2} s of video, expected {low:.2}–{high:.2}"
    );
    // At the splice, 30 fps: a step of three frame periods or more is the cut dropping frames
    // beside it, or a frozen frame. A splice can cost up to a frame on top of whatever else the
    // file loses, so on a starved machine that skipped frames elsewhere, a skip landing beside
    // the splice can make it one frame longer than the longest step elsewhere, and no more.
    let splice_limit = f64::max(0.09, longest + 0.04);
    assert!(
        at_splice < splice_limit,
        "{what}: a {:.0} ms step in the video at the splice (the longest elsewhere {:.0} ms)",
        at_splice * 1000.0,
        longest * 1000.0
    );
    // Anywhere else, no pause left in: a hole or a frozen frame as long as the pause, over a
    // second here. A starved encoder skips frames on its own, anywhere in the file (encoding
    // lag: 100–180 ms steps seen on CI's macOS runner and with every core busy, in files with
    // no splice too), so a step under a quarter second isn't this check's business.
    assert!(
        longest < 0.25,
        "{what}: a {:.0} ms step in the video at {at:.3} s",
        longest * 1000.0
    );
    // In sync: the audio ends with the video (it would end a pause away if one were cut and
    // the other not).
    assert!(
        (audio_end - last).abs() < 0.25,
        "{what}: audio ends at {audio_end:.3} s, video at {last:.3} s"
    );
    // Silence in the decoded audio is the mix starving, not the cut: a cut drops samples, it
    // doesn't add quiet ones (and audio cut short shows up in the end check above). So the
    // limits are the starved machine's, as for any reader of Program, plus no long hole.
    // A rate over a second or so of audio is noise (one 55 ms starve is 4% of it), so the
    // rate and share limits wait for RATE_OVER of checked audio; a long hole fails anywhere.
    let h = holes(&d.samples);
    let rated = h.checked_s < RATE_OVER.as_secs_f64() || h.starved_at_most();
    assert!(
        rated && h.short_enough(froze_ms),
        "{what}: {} holes in the audio ({:.1} a second) in {:.1} s, {:.0} ms in all, the longest \
         {:.0} ms at {:.2} s, the first at {:?} s; the machine froze for up to {froze_ms:.0} ms",
        h.count,
        h.per_s(),
        h.checked_s,
        h.total_ms,
        h.longest_ms,
        h.longest_at_s,
        h.at_s
    );
}

#[test]
fn a_paused_recording_plays_straight_through_without_the_pause() {
    if !available() || gst::ElementFactory::find("avdec_h264").is_none() {
        return;
    }
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let freezes = Freezes::watch();
    let program = Program::start("fanout-pause");
    let (stream_dir, own_dir) = (folder("pause-stream"), folder("pause-own"));

    // Both kinds of recording: its own encode, and the stream's encode recorded as it is.
    let mut enc = StreamEncoderUnit::new(SPEC, CANVAS, MediaCaps::default(), &program.feeds);
    enc.start().expect("stream encoder starts");
    let mut stream = RecordingUnit::from_stream(&enc, &stream_dir);
    let stream_started_ms = wall_ms();
    stream.start().expect("stream recording starts");
    let mut own = RecordingUnit::new(SPEC, CANVAS, MediaCaps::default(), &program.feeds, &own_dir);
    own.start().expect("recording starts");
    let own_from = Instant::now();
    let (sp, op) = (stream.pause_control(), own.pause_control());

    // What's kept is measured, not assumed: on a loaded machine `run` can still overrun.
    run(
        &mut [&mut enc, &mut stream, &mut own],
        Duration::from_millis(2500),
    );
    let paused_at = Instant::now();
    assert!(sp.pause() && op.pause());
    assert!(!op.pause(), "pausing twice changes nothing");
    assert!(op.paused());
    run(
        &mut [&mut enc, &mut stream, &mut own],
        Duration::from_millis(1500),
    );
    let resumed_at = Instant::now();
    assert!(sp.resume() && op.resume());
    assert!(!op.resume());
    run(
        &mut [&mut enc, &mut stream, &mut own],
        Duration::from_millis(3000),
    );
    let stopped_at = Instant::now();
    own.stop();
    // The stream's recording keeps what was drawn up to its own stop press.
    let stream_stopped_ms = wall_ms();
    stream.stop();
    enc.stop();
    drop(program);
    let froze_ms = freezes.longest_ms();

    let paused = resumed_at - paused_at;
    let after = stopped_at - resumed_at;
    eprintln!(
        "recorded {:.3} s, paused {:.3} s, recorded {:.3} s",
        (paused_at - own_from).as_secs_f64(),
        paused.as_secs_f64(),
        after.as_secs_f64()
    );
    let sidecar = |dir: &Path| -> castwright_core::clips::Sidecar {
        let f = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .find(|e| e.path().extension().is_some_and(|x| x == "json"))
            .expect("a sidecar");
        serde_json::from_slice(&std::fs::read(f.path()).unwrap()).unwrap()
    };
    // Where the cut is in each file: its sidecar's pause, from the file's start.
    let splice = |s: &castwright_core::clips::Sidecar| {
        s.pauses
            .first()
            .map(|p| p.at_ms.saturating_sub(s.started_ms) as f64 / 1000.0)
    };
    assert_spliced(
        "its own encode",
        &own_dir,
        (paused_at - own_from) + after,
        Duration::ZERO,
        splice(&sidecar(&own_dir)),
        froze_ms,
    );
    // The sidecars list the pause, so clips find their place in the file. Its own encode cuts
    // from the pause to the resume; the stream's runs on to its first keyframe drawn at or
    // after the resume (#803).
    let paused_ms = paused.as_millis() as u64;
    for (dir, longer_by) in [(&own_dir, 0), (&stream_dir, KEYFRAMES_MS)] {
        let s = sidecar(dir);
        assert_eq!(s.pauses.len(), 1, "{}: {s:?}", dir.display());
        let for_ms = s.pauses[0].for_ms;
        assert!(
            for_ms + 200 >= paused_ms && for_ms <= paused_ms + longer_by + 200,
            "{}: paused for {paused_ms} ms: {s:?}",
            dir.display()
        );
    }
    // The stream's file holds just what its sidecar says: from its first keyframe (the
    // stream's last one before the start press, replayed) to the stop press, less the cut.
    // Nothing drawn before the pause press is lost, nor anything before the stop's.
    let s = sidecar(&stream_dir);
    let kept = stream_stopped_ms - s.started_ms - s.pauses[0].for_ms;
    eprintln!(
        "the stream's sidecar: starts {} ms before its start press, cut {} ms, {kept} ms kept",
        stream_started_ms as i64 - s.started_ms as i64,
        s.pauses[0].for_ms
    );
    assert!(
        s.started_ms <= stream_started_ms + 200
            && s.started_ms + KEYFRAMES_MS + 200 >= stream_started_ms,
        "starts at a keyframe up to one interval before its start press: {s:?}"
    );
    assert_spliced(
        "the stream's",
        &stream_dir,
        Duration::from_millis(kept),
        Duration::ZERO,
        splice(&s),
        froze_ms,
    );
    let _ = std::fs::remove_dir_all(&stream_dir);
    let _ = std::fs::remove_dir_all(&own_dir);
}

#[test]
fn stopping_a_paused_recording_still_finishes_its_file() {
    if !available() || gst::ElementFactory::find("avdec_h264").is_none() {
        return;
    }
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let freezes = Freezes::watch();
    let program = Program::start("fanout-pause-stop");
    let dir = folder("pause-stop");
    let mut own = RecordingUnit::new(SPEC, CANVAS, MediaCaps::default(), &program.feeds, &dir);
    own.start().expect("recording starts");
    let from = Instant::now();
    run(&mut [&mut own], Duration::from_millis(2500));
    let before = from.elapsed();
    assert!(own.pause_control().pause());
    run(&mut [&mut own], Duration::from_millis(1000));
    own.stop();
    drop(program);
    let froze_ms = freezes.longest_ms();
    eprintln!("recorded {:.3} s, then paused", before.as_secs_f64());
    assert_spliced(
        "stopped while paused",
        &dir,
        before,
        Duration::ZERO,
        None,
        froze_ms,
    );
    let _ = std::fs::remove_dir_all(&dir);
}
