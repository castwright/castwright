// SPDX-License-Identifier: AGPL-3.0-or-later
//! The file an upload sends (#858), from a recording this test makes the way the engine does:
//! `splitmuxsink` cutting H.264 + AAC Matroska into several files. Software encode only, so
//! it runs the same on CI and on a laptop.
#![cfg(feature = "gst")]

use std::path::{Path, PathBuf};

use castwright_media::uploads::{STOPPED, join};
use gstreamer as gst;
use gstreamer::prelude::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("cw-uploads-gst-{name}-{}", std::process::id()));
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

fn has(element: &str) -> bool {
    gst::init().unwrap();
    gst::ElementFactory::find(element).is_some()
}

fn ready() -> bool {
    let need = [
        "x264enc",
        "mp4mux",
        "matroskamux",
        "splitmuxsink",
        "splitmuxsrc",
        "qtdemux",
        castwright_media::elements::current().aac,
    ];
    let missing: Vec<_> = need.iter().filter(|e| !has(e)).collect();
    if !missing.is_empty() {
        eprintln!("skipping: missing {missing:?}");
    }
    missing.is_empty()
}

/// A 6 s recording split every 2 s, named like the engine's; returns its files in order.
fn make_recording(dir: &Path) -> Vec<PathBuf> {
    let aac = castwright_media::elements::current().aac;
    let location = dir.join("castwright-20261220-190000-%03d.mkv");
    let desc = format!(
        "videotestsrc num-buffers=180 pattern=ball ! video/x-raw,width=320,height=180,framerate=30/1 \
         ! x264enc bitrate=500 key-int-max=30 speed-preset=ultrafast ! h264parse ! queue ! mux.video \
         audiotestsrc num-buffers=282 samplesperbuffer=1024 ! audio/x-raw,rate=48000,channels=2 \
         ! audioconvert ! {aac} bitrate=128000 ! aacparse ! queue ! mux.audio_0 \
         splitmuxsink name=mux muxer=matroskamux max-size-time=2000000000 location=\"{}\"",
        location.display()
    );
    let p = gst::parse::launch(&desc).expect("the fixture pipeline");
    p.set_state(gst::State::Playing).unwrap();
    let msg = p
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(60),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("the fixture finished");
    assert_eq!(msg.type_(), gst::MessageType::Eos, "{msg:?}");
    p.set_state(gst::State::Null).unwrap();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "mkv"))
        .collect();
    files.sort();
    files
}

/// The streams in `path` (caps names) and its length.
fn inspect(path: &Path) -> (Vec<String>, u64) {
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc")
        .property("location", path.to_string_lossy().as_ref())
        .build()
        .unwrap();
    let demux = gst::ElementFactory::make("parsebin").build().unwrap();
    pipeline.add_many([&src, &demux]).unwrap();
    src.link(&demux).unwrap();
    let found = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let f = found.clone();
    let weak = pipeline.downgrade();
    demux.connect_pad_added(move |_, pad| {
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        f.lock()
            .unwrap()
            .push(caps.structure(0).unwrap().name().to_string());
        let pipeline = weak.upgrade().unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .unwrap();
        pipeline.add(&sink).unwrap();
        sink.sync_state_with_parent().unwrap();
        pad.link(&sink.static_pad("sink").unwrap()).unwrap();
    });
    pipeline.set_state(gst::State::Paused).unwrap();
    let _ = pipeline.bus().unwrap().timed_pop_filtered(
        gst::ClockTime::from_seconds(10),
        &[gst::MessageType::AsyncDone, gst::MessageType::Error],
    );
    let len = pipeline
        .query_duration::<gst::ClockTime>()
        .map_or(0, |d| d.mseconds());
    pipeline.set_state(gst::State::Null).unwrap();
    let mut kinds = found.lock().unwrap().clone();
    kinds.sort();
    (kinds, len)
}

#[test]
fn the_audio_is_copied_out_of_every_hour_file_into_one_m4a() {
    if !ready() {
        return;
    }
    let dir = TempDir::new("audio");
    let files = make_recording(&dir.0);
    assert!(files.len() >= 3, "the fixture split into {files:?}");
    let out = dir.0.join("out.m4a");
    join(&files, &out, true, &|| false).unwrap();
    let (kinds, len) = inspect(&out);
    assert_eq!(kinds, ["audio/mpeg"], "only the audio, still AAC");
    // All 6 s of it, joined: not just the first file's 2 s.
    assert!((5_500..=6_600).contains(&len), "{len} ms");
}

#[test]
fn the_hour_files_are_joined_into_one_video_without_re_encoding() {
    if !ready() {
        return;
    }
    let dir = TempDir::new("video");
    let files = make_recording(&dir.0);
    let out = dir.0.join("out.mkv");
    join(&files, &out, false, &|| false).unwrap();
    let (kinds, len) = inspect(&out);
    assert_eq!(kinds, ["audio/mpeg", "video/x-h264"]);
    assert!((5_500..=6_600).contains(&len), "{len} ms");
}

#[test]
fn a_join_stops_when_told() {
    if !ready() {
        return;
    }
    let dir = TempDir::new("stop");
    let files = make_recording(&dir.0);
    let err = join(&files, &dir.0.join("out.m4a"), true, &|| true).unwrap_err();
    assert_eq!(err, STOPPED);
    let missing = join(
        &[dir.0.join("nope.mkv")],
        &dir.0.join("x.m4a"),
        true,
        &|| false,
    );
    assert!(missing.unwrap_err().contains("isn't there"));
}
