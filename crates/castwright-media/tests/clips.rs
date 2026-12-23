// SPDX-License-Identifier: AGPL-3.0-or-later
//! Cutting clips (#687) from a short synthetic recording this test makes with GStreamer: a
//! 6 s Matroska file of `videotestsrc` and `audiotestsrc`, H.264 + AAC like a real recording.
//! Software encode only (`MediaCaps::default()`), so it runs the same on CI and on a laptop.
#![cfg(feature = "gst")]

use std::path::{Path, PathBuf};

use castwright_core::clips::{
    self, ClipStore, ClipsConfig, CutInputs, Placement, RenderJob, Renderer, Vertical,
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
            source: rec.clone(),
            in_ms: 1_500,
            out_ms: 4_000,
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
            source: rec,
            in_ms: 0,
            out_ms: 2_000,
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
            source: rec,
            in_ms: 2_000,
            out_ms: 5_000,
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
        source: rec,
        in_ms: 0,
        out_ms: 6_000,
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
