// SPDX-License-Identifier: AGPL-3.0-or-later
//! Cutting clips (#687) from a short synthetic recording this test makes with GStreamer: a
//! 6 s Matroska file of `videotestsrc` and `audiotestsrc`, H.264 + AAC like a real recording.
//! Software encode only (`MediaCaps::default()`), so it runs the same on CI and on a laptop.
#![cfg(feature = "gst")]

use std::path::{Path, PathBuf};

use castwright_core::clips::{
    self, ClipStore, ClipsConfig, CutInputs, Piece, Placement, RenderJob, Renderer, Vertical,
};
use castwright_core::markers::{Marker, Source};
use castwright_media::MediaCaps;
use castwright_media::clips::{GstRenderer, probe, render};
use gstreamer as gst;
use gstreamer::prelude::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("cw-clips-gst-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes a 6 s 640×360 recording to `path`; false when an element is missing here.
fn make_recording(path: &Path) -> bool {
    gst::init().unwrap();
    let aac = castwright_media::elements::current().aac;
    let desc = format!(
        "videotestsrc num-buffers=180 pattern=ball ! video/x-raw,width=640,height=360,framerate=30/1 \
         ! x264enc bitrate=1500 key-int-max=60 speed-preset=ultrafast ! h264parse ! queue ! mux.video_0 \
         audiotestsrc num-buffers=282 samplesperbuffer=1024 ! audio/x-raw,rate=48000,channels=2 \
         ! audioconvert ! {aac} ! aacparse ! queue ! mux.audio_0 \
         matroskamux name=mux ! filesink location=\"{}\"",
        path.display()
    );
    let p = match gst::parse::launch(&desc) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("the fixture didn't build: {e}");
            return false;
        }
    };
    p.set_state(gst::State::Playing).unwrap();
    let ok = matches!(
        p.bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(60),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .map(|m| m.type_()),
        Some(gst::MessageType::Eos)
    );
    p.set_state(gst::State::Null).unwrap();
    ok
}

fn has(element: &str) -> bool {
    gst::init().unwrap();
    gst::ElementFactory::find(element).is_some()
}

fn ready() -> bool {
    let need = [
        "x264enc",
        "mp4mux",
        "matroskamux",
        "compositor",
        "videocrop",
        castwright_media::elements::current().aac,
    ];
    let missing: Vec<_> = need.iter().filter(|e| !has(e)).collect();
    if !missing.is_empty() {
        eprintln!("skipping: missing {missing:?}");
    }
    missing.is_empty()
}

#[test]
fn a_cut_is_exact_and_starts_at_zero() {
    if !ready() {
        return;
    }
    let d = TempDir::new("flat");
    let rec = d.0.join("castwright-20261220-190000-000.mkv");
    assert!(make_recording(&rec));
    let p = probe(&rec).unwrap();
    assert_eq!((p.width, p.height), (640, 360));
    assert!((5_800..=6_200).contains(&p.duration_ms), "{p:?}");

    let out = d.0.join("cut.mp4");
    render(
        &RenderJob {
            pieces: vec![Piece {
                source: rec.clone(),
                in_ms: 1_500,
                out_ms: 4_000,
            }],
            out: out.clone(),
            vertical: None,
        },
        MediaCaps::default(),
        &|| false,
    )
    .unwrap();
    let c = probe(&out).unwrap();
    assert_eq!((c.width, c.height), (640, 360));
    assert!((2_300..=2_700).contains(&c.duration_ms), "{c:?}");
}

#[test]
fn a_vertical_cut_stacks_the_regions() {
    if !ready() {
        return;
    }
    let d = TempDir::new("vertical");
    let rec = d.0.join("castwright-20261220-190000-000.mkv");
    assert!(make_recording(&rec));
    // The left half on top, the right half below, into a small 9:16 frame so the test is
    // quick; the real size is the same pipeline.
    let size = (360, 640);
    let regions = [
        clips::Region {
            x: 0,
            y: 0,
            w: 960,
            h: 1080,
        },
        clips::Region {
            x: 960,
            y: 0,
            w: 960,
            h: 1080,
        },
    ];
    let placements: Vec<Placement> = clips::place(&regions, (1920, 1080), (640, 360), size);
    let out = d.0.join("vertical.mp4");
    render(
        &RenderJob {
            pieces: vec![Piece {
                source: rec,
                in_ms: 0,
                out_ms: 2_000,
            }],
            out: out.clone(),
            vertical: Some(Vertical { size, placements }),
        },
        MediaCaps::default(),
        &|| false,
    )
    .unwrap();
    let c = probe(&out).unwrap();
    assert_eq!((c.width, c.height), size);
    assert!((1_800..=2_200).contains(&c.duration_ms), "{c:?}");
}

#[test]
fn a_stream_is_cut_end_to_end_from_its_markers() {
    if !ready() {
        return;
    }
    let d = TempDir::new("stream");
    let rec_dir = d.0.join("rec");
    std::fs::create_dir_all(&rec_dir).unwrap();
    let rec = rec_dir.join("castwright-20261220-190000-000.mkv");
    assert!(make_recording(&rec));
    // The recording started at go-live; the marker is 3 s in.
    let live = 1_700_000_000_000;
    std::fs::write(
        rec_dir.join("castwright-20261220-190000.json"),
        serde_json::to_vec(&clips::Sidecar {
            started_ms: live,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    let marker = Marker {
        id: 1,
        stream: live,
        offset_ms: 3_000,
        at_ms: live + 3_000,
        by: "deck".into(),
        source: Source::Deck,
        platform: None,
        note: Some("ball bounced".into()),
        twitch: None,
    };
    let config = ClipsConfig {
        before_s: Some(2),
        after_s: Some(1),
        ..Default::default()
    };
    let store = ClipStore::new(d.0.join("clips"));
    let r = GstRenderer {
        caps: MediaCaps::default(),
    };
    let got = clips::cut_stream(
        &CutInputs {
            stream: live,
            markers: std::slice::from_ref(&marker),
            marks: &[],
            config: &config,
            canvas: (1920, 1080),
            recording_dirs: std::slice::from_ref(&rec_dir),
            store: &store,
            which: clips::Which::All,
            now_ms: live + 10_000,
        },
        &r,
        &|| false,
        &mut |_| {},
    )
    .unwrap()
    .clips;
    assert_eq!(got.len(), 1);
    assert!(got[0].error.is_none(), "{:?}", got[0].error);
    assert_eq!(got[0].duration_ms, 3_000);
    let file = store.stream_dir(live).join(got[0].file.as_deref().unwrap());
    let c = r.probe(&file).unwrap();
    assert!((2_800..=3_200).contains(&c.duration_ms), "{c:?}");
}

/// The same cut with the encoder this machine found: VideoToolbox on a Mac, VA on Linux
/// with the encode block, `x264enc` otherwise.
#[test]
fn a_cut_with_this_machines_encoder() {
    if !ready() {
        return;
    }
    let d = TempDir::new("detected");
    let rec = d.0.join("castwright-20261220-190000-000.mkv");
    assert!(make_recording(&rec));
    let caps = MediaCaps::detect();
    eprintln!(
        "encoder: {}",
        castwright_media::clips::encoder(caps, castwright_media::clips::CLIP_KBPS)
    );
    let out = d.0.join("cut.mp4");
    render(
        &RenderJob {
            pieces: vec![Piece {
                source: rec,
                in_ms: 2_000,
                out_ms: 5_000,
            }],
            out: out.clone(),
            vertical: None,
        },
        caps,
        &|| false,
    )
    .unwrap();
    let c = probe(&out).unwrap();
    assert!((2_800..=3_200).contains(&c.duration_ms), "{c:?}");
}

/// The stream going live stops a render mid-way: it gives up promptly instead of finishing.
#[test]
fn a_render_stops_when_told() {
    if !ready() {
        return;
    }
    let d = TempDir::new("stop");
    let rec = d.0.join("castwright-20261220-190000-000.mkv");
    assert!(make_recording(&rec));
    let job = RenderJob {
        pieces: vec![Piece {
            source: rec,
            in_ms: 0,
            out_ms: 6_000,
        }],
        out: d.0.join("stopped.mp4"),
        vertical: None,
    };
    // Told before it starts.
    let e = render(&job, MediaCaps::default(), &|| true).unwrap_err();
    assert_eq!(e, castwright_media::clips::STOPPED);
    // Told mid-way, after the pipelines are running.
    let started = std::time::Instant::now();
    let calls = std::cell::Cell::new(0);
    let e = render(&job, MediaCaps::default(), &|| {
        calls.set(calls.get() + 1);
        calls.get() > 2
    })
    .unwrap_err();
    assert_eq!(e, castwright_media::clips::STOPPED);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

/// Decodes `path` to the end (software decoders, like the cut) and counts the video frames.
fn decode_all(path: &Path) -> Result<u64, String> {
    gst::init().unwrap();
    let p = gst::parse::launch(&format!(
        "filesrc location=\"{}\" ! decodebin force-sw-decoders=true ! videoconvert \
         ! appsink name=v sync=false",
        path.display()
    ))
    .map_err(|e| e.to_string())?
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = p
        .by_name("v")
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    p.set_state(gst::State::Playing)
        .map_err(|e| e.to_string())?;
    let mut frames = 0;
    while sink.pull_sample().is_ok() {
        frames += 1;
    }
    let err = p
        .bus()
        .unwrap()
        .pop_filtered(&[gst::MessageType::Error])
        .map(|m| format!("{m:?}"));
    p.set_state(gst::State::Null).unwrap();
    match err {
        Some(e) => Err(e),
        None => Ok(frames),
    }
}

/// A recording, one marker 3 s in, cut 2 s either side with a vertical layout; then the
/// clip's trim `1..3 s` saved as the review page would.
struct TrimWorld {
    _d: TempDir,
    rec_dir: PathBuf,
    store: ClipStore,
    config: ClipsConfig,
    live: u64,
}

fn trim_world(name: &str) -> Option<TrimWorld> {
    if !ready() {
        return None;
    }
    let d = TempDir::new(name);
    let rec_dir = d.0.join("rec");
    std::fs::create_dir_all(&rec_dir).unwrap();
    assert!(make_recording(
        &rec_dir.join("castwright-20261220-190000-000.mkv")
    ));
    let live = 1_700_000_000_000;
    std::fs::write(
        rec_dir.join("castwright-20261220-190000.json"),
        serde_json::to_vec(&clips::Sidecar {
            started_ms: live,
            pauses: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();
    let marker = Marker {
        id: 1,
        stream: live,
        offset_ms: 3_000,
        at_ms: live + 3_000,
        by: "deck".into(),
        source: Source::Deck,
        platform: None,
        note: None,
        twitch: None,
    };
    let half = |x| clips::Region {
        x,
        y: 0,
        w: 960,
        h: 1080,
    };
    let config = ClipsConfig {
        before_s: Some(2),
        after_s: Some(2),
        vertical: vec![clips::VerticalLayout {
            scene: None,
            regions: vec![half(0), half(960)],
        }],
        ..Default::default()
    };
    let store = ClipStore::new(d.0.join("clips"));
    let r = GstRenderer {
        caps: MediaCaps::default(),
    };
    let got = clips::cut_stream(
        &CutInputs {
            stream: live,
            markers: std::slice::from_ref(&marker),
            marks: &[],
            config: &config,
            canvas: (1920, 1080),
            recording_dirs: std::slice::from_ref(&rec_dir),
            store: &store,
            which: clips::Which::All,
            now_ms: live + 10_000,
        },
        &r,
        &|| false,
        &mut |_| {},
    )
    .unwrap()
    .clips;
    assert!(got[0].error.is_none(), "{:?}", got[0].error);
    assert!(got[0].vertical.is_some());
    let mut clips = store.list(live);
    let d2 = clips::decide(&clips[0], clips::Action::Trim, Some(1_000), Some(3_000), 1).unwrap();
    clips::apply_decision(&store.stream_dir(live), &mut clips[0], d2);
    store.save(live, &clips).unwrap();
    Some(TrimWorld {
        _d: d,
        rec_dir,
        store,
        config,
        live,
    })
}

/// Renders and settles the trim; what the clip says after, and the progress heard.
fn render_the_trim(w: &TrimWorld) -> (clips::Clip, Vec<u8>) {
    let r = GstRenderer {
        caps: MediaCaps::default(),
    };
    let dir = w.store.stream_dir(w.live);
    let mut clips = w.store.list(w.live);
    clips::start_trim(&mut clips[0], 2);
    let heard = std::sync::Mutex::new(Vec::new());
    let t = clips::render_trim(
        &clips::TrimInputs {
            config: &w.config,
            canvas: (1920, 1080),
            recording_dirs: std::slice::from_ref(&w.rec_dir),
            dir: &dir,
        },
        &clips[0],
        &r,
        &|| false,
        &|p| heard.lock().unwrap().push(p),
    );
    assert!(clips::settle_trim(&dir, &mut clips[0], t, 3));
    (clips.remove(0), heard.into_inner().unwrap())
}

#[test]
fn a_trim_is_cut_again_from_the_recording_and_decodes() {
    let Some(w) = trim_world("trim") else { return };
    let (clip, heard) = render_the_trim(&w);
    let r = clip.render.unwrap();
    assert_eq!(r.state, clips::RenderState::Ready, "{:?}", r.error);
    assert_eq!(r.from, Some(clips::RenderFrom::Recording));
    assert!(r.error.is_none(), "{:?}", r.error);
    let dir = w.store.stream_dir(w.live);
    let flat = dir.join(r.file.unwrap());
    let vertical = dir.join(r.vertical.unwrap());
    let p = probe(&flat).unwrap();
    assert_eq!((p.width, p.height), (640, 360));
    assert!((1_800..=2_200).contains(&p.duration_ms), "{p:?}");
    let v = probe(&vertical).unwrap();
    assert_eq!((v.width, v.height), clips::VERTICAL);
    assert!((1_800..=2_200).contains(&v.duration_ms), "{v:?}");
    // Two seconds at 30 fps, decoded to the end without an error.
    let frames = decode_all(&flat).unwrap();
    assert!((54..=66).contains(&frames), "{frames} frames");
    let vframes = decode_all(&vertical).unwrap();
    assert!((54..=66).contains(&vframes), "{vframes} frames");
    // Progress was heard along the way, ending at 100.
    assert_eq!(heard.last(), Some(&100));
    assert!(heard.windows(2).all(|w| w[0] <= w[1]), "{heard:?}");
    assert!(
        dir.read_dir()
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().ends_with(".part"))
    );
}

#[test]
fn without_the_recording_the_trim_comes_from_the_clip_and_decodes() {
    let Some(w) = trim_world("trim-fallback") else {
        return;
    };
    std::fs::remove_dir_all(&w.rec_dir).unwrap();
    let (clip, _) = render_the_trim(&w);
    let r = clip.render.unwrap();
    assert_eq!(r.state, clips::RenderState::Ready, "{:?}", r.error);
    assert_eq!(r.from, Some(clips::RenderFrom::Clip));
    let dir = w.store.stream_dir(w.live);
    for (f, size) in [
        (r.file.unwrap(), (640, 360)),
        (r.vertical.unwrap(), clips::VERTICAL),
    ] {
        let p = probe(&dir.join(&f)).unwrap();
        assert_eq!((p.width, p.height), size, "{f}");
        assert!((1_800..=2_200).contains(&p.duration_ms), "{f}: {p:?}");
        let frames = decode_all(&dir.join(&f)).unwrap();
        assert!((54..=66).contains(&frames), "{f}: {frames} frames");
    }
}

/// Writes a 6 s recording split the way a real one is (`splitmuxsink`, Matroska), but every
/// 3 s instead of every hour: `castwright-20261220-190000-000.mkv`, `-001.mkv`, … in `dir`.
/// The files' lengths, in order.
fn make_split_recording(dir: &Path) -> Vec<(PathBuf, u64)> {
    gst::init().unwrap();
    let aac = castwright_media::elements::current().aac;
    let location = dir.join("castwright-20261220-190000-%03d.mkv");
    let desc = format!(
        "videotestsrc num-buffers=180 pattern=ball ! video/x-raw,width=640,height=360,framerate=30/1 \
         ! x264enc bitrate=1500 key-int-max=30 speed-preset=ultrafast ! h264parse ! queue ! mux.video \
         audiotestsrc num-buffers=282 samplesperbuffer=1024 ! audio/x-raw,rate=48000,channels=2 \
         ! audioconvert ! {aac} ! aacparse ! queue ! mux.audio_0 \
         splitmuxsink name=mux muxer=matroskamux max-size-time=3000000000 location=\"{}\"",
        location.display()
    );
    let p = gst::parse::launch(&desc).unwrap();
    p.set_state(gst::State::Playing).unwrap();
    let msg = p.bus().unwrap().timed_pop_filtered(
        gst::ClockTime::from_seconds(60),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    p.set_state(gst::State::Null).unwrap();
    assert_eq!(
        msg.as_ref().map(|m| m.type_()),
        Some(gst::MessageType::Eos),
        "{msg:?}"
    );
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "mkv"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|f| {
            let ms = probe(&f).unwrap().duration_ms;
            (f, ms)
        })
        .collect()
}

/// Every video frame's time in `path`, in ms, and how much audio it holds, in ms: decoded
/// to the end like [`decode_all`].
fn timeline(path: &Path) -> (Vec<u64>, u64) {
    gst::init().unwrap();
    let p = gst::parse::launch(&format!(
        "filesrc location=\"{}\" ! decodebin name=d force-sw-decoders=true \
         d. ! queue ! videoconvert ! appsink name=v sync=false \
         d. ! queue ! audioconvert ! audio/x-raw,format=S16LE,rate=48000,channels=2 \
         ! appsink name=a sync=false",
        path.display()
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = |n: &str| {
        p.by_name(n)
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap()
    };
    let (v, a) = (sink("v"), sink("a"));
    p.set_state(gst::State::Playing).unwrap();
    let audio = std::thread::spawn(move || {
        let mut bytes = 0u64;
        while let Ok(s) = a.pull_sample() {
            bytes += s.buffer().map_or(0, |b| b.size() as u64);
        }
        // 48 kHz, two channels of two bytes.
        bytes * 1000 / (48_000 * 4)
    });
    let mut frames = Vec::new();
    while let Ok(s) = v.pull_sample() {
        let pts = s.buffer().and_then(|b| b.pts()).unwrap();
        frames.push(pts.mseconds());
    }
    let audio_ms = audio.join().unwrap();
    p.set_state(gst::State::Null).unwrap();
    (frames, audio_ms)
}

/// A clip whose window crosses from one recording file into the next, through
/// `cut_stream` with a vertical layout, and then a trim across the same split.
#[test]
fn a_clip_across_a_split_is_cut_from_both_files_and_joined() {
    if !ready() || !has("splitmuxsink") {
        return;
    }
    let d = TempDir::new("split");
    let rec_dir = d.0.join("rec");
    std::fs::create_dir_all(&rec_dir).unwrap();
    let files = make_split_recording(&rec_dir);
    assert!(files.len() >= 2, "one file: {files:?}");
    // The files add up to the whole recording.
    let total: u64 = files.iter().map(|(_, ms)| ms).sum();
    assert!((5_800..=6_200).contains(&total), "{files:?}");
    let split = files[0].1;
    assert!((1_000..=5_000).contains(&split), "{files:?}");

    let live = 1_700_000_000_000;
    std::fs::write(
        rec_dir.join("castwright-20261220-190000.json"),
        serde_json::to_vec(&clips::Sidecar {
            started_ms: live,
            pauses: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();
    // The marker right on the split: 1 s of the first file before it, 1 s of the second
    // after.
    let marker = Marker {
        id: 1,
        stream: live,
        offset_ms: split,
        at_ms: live + split,
        by: "deck".into(),
        source: Source::Deck,
        platform: None,
        note: None,
        twitch: None,
    };
    let config = ClipsConfig {
        before_s: Some(1),
        after_s: Some(1),
        vertical: vec![clips::VerticalLayout {
            scene: None,
            regions: vec![clips::Region {
                x: 656,
                y: 0,
                w: 608,
                h: 1080,
            }],
        }],
        ..Default::default()
    };
    let store = ClipStore::new(d.0.join("clips"));
    let r = GstRenderer {
        caps: MediaCaps::default(),
    };
    let got = clips::cut_stream(
        &CutInputs {
            stream: live,
            markers: std::slice::from_ref(&marker),
            marks: &[],
            config: &config,
            canvas: (1920, 1080),
            recording_dirs: std::slice::from_ref(&rec_dir),
            store: &store,
            which: clips::Which::All,
            now_ms: live + 10_000,
        },
        &r,
        &|| false,
        &mut |_| {},
    )
    .unwrap()
    .clips;
    let c = &got[0];
    assert!(c.error.is_none(), "{:?}", c.error);
    assert!(!c.clamped, "the split isn't a gap");
    assert_eq!(c.duration_ms, 2_000);
    let dir = store.stream_dir(live);
    for (f, size) in [
        (c.file.clone().unwrap(), (640, 360)),
        (c.vertical.clone().unwrap(), clips::VERTICAL),
    ] {
        let path = dir.join(&f);
        let p = probe(&path).unwrap();
        assert_eq!((p.width, p.height), size, "{f}");
        assert!((1_800..=2_200).contains(&p.duration_ms), "{f}: {p:?}");
        let (frames, audio_ms) = timeline(&path);
        // Two seconds at 30 fps: nothing dropped at the join, nothing doubled.
        assert!(
            (57..=63).contains(&frames.len()),
            "{f}: {} frames",
            frames.len()
        );
        // One timeline: every frame after the last, none more than a frame and a bit apart.
        let worst = frames.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(
            frames.windows(2).all(|w| w[1] > w[0]) && worst <= 50,
            "{f}: a {worst} ms gap in {frames:?}"
        );
        assert!(
            (1_850..=2_150).contains(&audio_ms),
            "{f}: {audio_ms} ms of audio"
        );
    }

    // A trim across the same split comes from the recording, both files, not the clip.
    let mut list = store.list(live);
    let t = clips::decide(&list[0], clips::Action::Trim, Some(500), Some(1_500), 1).unwrap();
    clips::apply_decision(&dir, &mut list[0], t);
    clips::start_trim(&mut list[0], 2);
    let t = clips::render_trim(
        &clips::TrimInputs {
            config: &config,
            canvas: (1920, 1080),
            recording_dirs: std::slice::from_ref(&rec_dir),
            dir: &dir,
        },
        &list[0],
        &r,
        &|| false,
        &|_| {},
    );
    assert!(clips::settle_trim(&dir, &mut list[0], t, 3));
    let tr = list[0].render.clone().unwrap();
    assert_eq!(tr.state, clips::RenderState::Ready, "{:?}", tr.error);
    assert_eq!(tr.from, Some(clips::RenderFrom::Recording));
    for f in [tr.file.unwrap(), tr.vertical.unwrap()] {
        let (frames, audio_ms) = timeline(&dir.join(&f));
        assert!(
            (27..=33).contains(&frames.len()),
            "{f}: {} frames",
            frames.len()
        );
        let worst = frames.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(worst <= 50, "{f}: a {worst} ms gap in {frames:?}");
        assert!(
            (900..=1_100).contains(&audio_ms),
            "{f}: {audio_ms} ms of audio"
        );
    }
}

/// Two pieces of two files rendered straight: the output is as long as both, in order. With
/// software x264 and with the encoder this machine found (VideoToolbox on a Mac), which is
/// the one that trips on two frames at one time.
#[test]
fn two_pieces_render_as_one_timeline() {
    if !ready() || !has("splitmuxsink") {
        return;
    }
    let d = TempDir::new("pieces");
    let files = make_split_recording(&d.0);
    assert!(files.len() >= 2, "{files:?}");
    let (a, a_ms) = files[0].clone();
    let (b, _) = files[1].clone();
    for (n, caps) in [MediaCaps::default(), MediaCaps::detect()]
        .into_iter()
        .enumerate()
    {
        let out = d.0.join(format!("joined-{n}.mp4"));
        render(
            &RenderJob {
                pieces: vec![
                    Piece {
                        source: a.clone(),
                        in_ms: a_ms - 1_500,
                        out_ms: a_ms,
                    },
                    Piece {
                        source: b.clone(),
                        in_ms: 0,
                        out_ms: 1_000,
                    },
                ],
                out: out.clone(),
                vertical: None,
            },
            caps,
            &|| false,
        )
        .unwrap();
        let p = probe(&out).unwrap();
        assert!((2_300..=2_700).contains(&p.duration_ms), "{n}: {p:?}");
        let (frames, audio_ms) = timeline(&out);
        assert!(
            (72..=78).contains(&frames.len()),
            "{n}: {} frames",
            frames.len()
        );
        let worst = frames.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(worst <= 50, "{n}: a {worst} ms gap in {frames:?}");
        assert!(
            (2_350..=2_650).contains(&audio_ms),
            "{n}: {audio_ms} ms of audio"
        );
    }
}
