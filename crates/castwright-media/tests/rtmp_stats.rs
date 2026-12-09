// SPDX-License-Identifier: AGPL-3.0-or-later
//! A stream encoder and a destination against a local RTMP listener (ffmpeg), checking the
//! numbers the Stats dock shows: bytes sent, frames sent and dropped, frames into the encoder
//! (castwright/castwright#266). Never talks to a real platform. Skips itself without `ffmpeg`
//! or `x264enc`, unless `CW_REQUIRE_RTMP` is set.
#![cfg(feature = "gst")]

use std::collections::BTreeMap;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::model::Codec;
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::MediaCaps;
use castwright_media::frames::ProgramFeeds;
use castwright_media::output::{DestinationUnit, EncoderSpec, StreamEncoderUnit};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// The rates a shared CI runner must manage. macOS runners are small VMs that share their
/// cores, so x264 there falls behind now and then even at 320×180.
const MIN_FPS: f64 = if cfg!(target_os = "macos") {
    15.0
} else {
    22.5
};
const MAX_SKIPPED: f64 = if cfg!(target_os = "macos") { 0.3 } else { 0.05 };

fn skip(why: &str) -> bool {
    if std::env::var_os("CW_REQUIRE_RTMP").is_some() {
        panic!("CW_REQUIRE_RTMP is set but {why}");
    }
    eprintln!("skipping: {why}");
    true
}

/// ffmpeg as an RTMP server on loopback, reading the stream and throwing it away.
struct Listener(Child);

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn listener(port: u16) -> Option<Listener> {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-listen", "1", "-i"])
        .arg(format!("rtmp://127.0.0.1:{port}/live/test"))
        .args(["-c", "copy", "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .ok()
        .map(Listener)
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Test frames into `feeds` at 320×180, 30 a second, as the compositor publishes them.
fn program(feeds: &ProgramFeeds, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    let feed = feeds.get(320, 180);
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

fn metrics(u: &dyn Unit) -> BTreeMap<&'static str, f64> {
    u.metrics().into_iter().collect()
}

#[test]
fn a_destination_counts_what_it_sends_and_drops() {
    if gst::init().is_err() {
        skip("GStreamer won't initialise");
        return;
    }
    let have = |e: &str| gst::ElementFactory::find(e).is_some();
    if !have("x264enc") || !have("rtmp2sink") || !have("avenc_aac") {
        skip("x264enc, rtmp2sink or avenc_aac isn't installed");
        return;
    }
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        skip("ffmpeg isn't installed");
        return;
    }
    let port = free_port();
    let _server = listener(port).expect("ffmpeg");
    sleep(Duration::from_millis(500)); // let it listen

    let feeds = ProgramFeeds::default();
    let stop = Arc::new(AtomicBool::new(false));
    let frames = program(&feeds, stop.clone());
    let spec = EncoderSpec {
        codec: Codec::H264,
        width: 320,
        height: 180,
        fps: 30,
        bitrate_kbps: 800,
    };
    let mut enc = StreamEncoderUnit::new(spec, (320, 180, 30), MediaCaps::default(), &feeds);
    assert_eq!(enc.labels(), vec![("encoder", "x264enc".to_string())]);
    enc.start().expect("encoder starts");
    let mut dest = DestinationUnit::new(format!("rtmp://127.0.0.1:{port}/live/test"), enc.hub());
    dest.start().expect("destination starts");

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut live_since = None;
    let m = loop {
        let _ = enc.health();
        let h = dest.health();
        let m = metrics(&dest);
        if matches!(h, UnitHealth::Live { .. }) {
            live_since.get_or_insert_with(Instant::now);
        }
        if live_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(4)) {
            break m;
        }
        assert!(Instant::now() < deadline, "never went live: {h:?} {m:?}");
        sleep(Duration::from_millis(250));
    };
    let e = metrics(&enc);
    dest.stop();
    enc.stop();
    stop.store(true, Ordering::Relaxed);
    let _ = frames.join();

    eprintln!("destination {m:?}\nencoder {e:?}");
    assert!(m["bytes_sent"] > 20_000.0, "bytes sent: {m:?}");
    assert!(
        m["frames_sent"] >= 4.0 * MIN_FPS,
        "about 30 frames a second: {m:?}"
    );
    assert_eq!(
        m["frames_dropped"], 0.0,
        "a fast local server drops nothing"
    );
    assert!(m["kbps"] > 0.0, "{m:?}");
    assert!(e["frames_in"] >= m["frames_sent"], "{e:?} vs {m:?}");
    assert!(
        e["frames_skipped"] <= e["frames_in"] * MAX_SKIPPED,
        "x264 at 320×180 keeps up: {e:?}"
    );
}
