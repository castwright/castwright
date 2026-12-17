// SPDX-License-Identifier: AGPL-3.0-or-later
//! A stream encoder and a destination riding out a bad uplink (castwright/castwright#608): a
//! local RTMP listener (ffmpeg) behind an in-process proxy that stops reading for 5 s, then
//! squeezes the link below the stream's bitrate. No frame may be lost, the connection must
//! never be torn down, and the encoder must step its bitrate down and back up. No `tc`, no
//! root, never a real platform. Skips itself without `ffmpeg` or `x264enc`, unless
//! `CW_REQUIRE_RTMP` is set.
#![cfg(all(feature = "gst", unix))]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::model::Codec;
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::MediaCaps;
use castwright_media::frames::ProgramFeeds;
use castwright_media::output::{AdaptiveBitrate, DestinationUnit, EncoderSpec, StreamEncoderUnit};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

fn skip(why: &str) -> bool {
    if std::env::var_os("CW_REQUIRE_RTMP").is_some() {
        panic!("CW_REQUIRE_RTMP is set but {why}");
    }
    eprintln!("skipping: {why}");
    true
}

struct Listener(Child);

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// What the proxy does with the stream on its way to the server.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Link {
    Open,
    /// Reads nothing: a Wi-Fi blackout.
    Blackout,
    /// At most this many bytes a second.
    Squeeze(u64),
}

/// A TCP proxy between the destination and the server, impairing the upstream direction
/// only, so the server's acknowledgements still come back. Counts the connections it took.
struct Proxy {
    port: u16,
    link: Arc<Mutex<Link>>,
    connections: Arc<AtomicUsize>,
}

/// A small receive buffer, so a stall shows up as backlog in seconds rather than vanishing
/// into megabytes of kernel buffering on loopback.
#[allow(unsafe_code)] // one setsockopt; std has no receive-buffer setter
fn small_rcvbuf(fd: i32) {
    let size: libc::c_int = 32 * 1024;
    // SAFETY: a valid socket and a c_int option value of the right size.
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&size as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

fn proxy(server: u16) -> Proxy {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    small_rcvbuf(listener.as_raw_fd());
    let port = listener.local_addr().unwrap().port();
    let link = Arc::new(Mutex::new(Link::Open));
    let connections = Arc::new(AtomicUsize::new(0));
    let (l, n) = (link.clone(), connections.clone());
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(mut client) = client else { return };
            n.fetch_add(1, Ordering::Relaxed);
            small_rcvbuf(client.as_raw_fd());
            let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", server)) else {
                continue;
            };
            let (mut down_from, mut down_to) =
                (upstream.try_clone().unwrap(), client.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut down_from, &mut down_to);
            });
            let link = l.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                // Token bucket for a squeeze: bytes allowed so far this second.
                let (mut window, mut spent) = (Instant::now(), 0u64);
                loop {
                    let mode = *link.lock().unwrap();
                    let chunk = match mode {
                        Link::Blackout => {
                            sleep(Duration::from_millis(10));
                            continue;
                        }
                        Link::Open => buf.len(),
                        Link::Squeeze(rate) => {
                            if window.elapsed() >= Duration::from_secs(1) {
                                (window, spent) = (Instant::now(), 0);
                            }
                            let left = rate.saturating_sub(spent).min(buf.len() as u64);
                            if left == 0 {
                                sleep(Duration::from_millis(5));
                                continue;
                            }
                            left as usize
                        }
                    };
                    match client.read(&mut buf[..chunk]) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            spent += n as u64;
                            if upstream.write_all(&buf[..n]).is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    Proxy {
        port,
        link,
        connections,
    }
}

/// Moving test frames (noise, so the encoder spends its whole bitrate) into `feeds`.
fn program(feeds: &ProgramFeeds, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    let feed = feeds.get(320, 180);
    let p = gst::parse::launch(
        "videotestsrc is-live=true pattern=snow ! video/x-raw,format=NV12,width=320,height=180,framerate=30/1 \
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

/// What a phase saw, polled as the supervisor would (every 250 ms).
#[derive(Debug, Default)]
struct Seen {
    not_live: Vec<String>,
    congested: bool,
    deepest_backlog_ms: f64,
    lowest_kbps: f64,
    last_kbps: f64,
}

#[test]
fn a_blackout_and_a_squeeze_lose_no_frames_and_never_reconnect() {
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
    let server = free_port();
    let _server = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-listen", "1", "-i"])
        .arg(format!("rtmp://127.0.0.1:{server}/live/test"))
        .args(["-c", "copy", "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .map(Listener)
        .expect("ffmpeg");
    sleep(Duration::from_millis(500)); // let it listen
    let px = proxy(server);

    let feeds = ProgramFeeds::default();
    let stop = Arc::new(AtomicBool::new(false));
    let frames = program(&feeds, stop.clone());
    let spec = EncoderSpec {
        codec: Codec::H264,
        width: 320,
        height: 180,
        fps: 30,
        bitrate_kbps: 1500,
    };
    // The bench's steps, on a shorter clock so the test doesn't take minutes.
    let adaptive = AdaptiveBitrate {
        step_down_every: Duration::from_secs(1),
        clean_for: Duration::from_secs(3),
        ..AdaptiveBitrate::new(300)
    };
    let mut enc = StreamEncoderUnit::new(spec, (320, 180, 30), MediaCaps::default(), &feeds)
        .with_adaptive_bitrate(adaptive);
    enc.start().expect("encoder starts");
    let mut dest =
        DestinationUnit::new(format!("rtmp://127.0.0.1:{}/live/test", px.port), enc.hub());
    dest.start().expect("destination starts");

    let run = |enc: &mut StreamEncoderUnit, dest: &mut DestinationUnit, for_: Duration| {
        let mut seen = Seen {
            lowest_kbps: f64::MAX,
            ..Default::default()
        };
        let end = Instant::now() + for_;
        while Instant::now() < end {
            let _ = enc.health();
            let h = dest.health();
            if !matches!(h, UnitHealth::Live { .. }) {
                seen.not_live.push(format!("{h:?}"));
            }
            if dest.labels().contains(&("link", "congested".into())) {
                seen.congested = true;
            }
            let (d, e) = (metrics(dest), metrics(enc));
            seen.deepest_backlog_ms = seen.deepest_backlog_ms.max(d["backlog_ms"]);
            seen.lowest_kbps = seen.lowest_kbps.min(e["bitrate_kbps"]);
            seen.last_kbps = e["bitrate_kbps"];
            sleep(Duration::from_millis(250));
        }
        seen
    };

    // Up and live.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let _ = enc.health();
        if matches!(dest.health(), UnitHealth::Live { .. }) {
            break;
        }
        assert!(Instant::now() < deadline, "never went live");
        sleep(Duration::from_millis(250));
    }
    let warm = run(&mut enc, &mut dest, Duration::from_secs(3));
    assert!(warm.not_live.is_empty(), "warm-up: {warm:?}");

    // A 5 s blackout, then time to drain.
    *px.link.lock().unwrap() = Link::Blackout;
    let blackout = run(&mut enc, &mut dest, Duration::from_secs(5));
    *px.link.lock().unwrap() = Link::Open;
    let drain = run(&mut enc, &mut dest, Duration::from_secs(5));
    eprintln!("blackout {blackout:?}\ndrain {drain:?}");

    // A squeeze well under the stream's rate, then clear.
    *px.link.lock().unwrap() = Link::Squeeze(80_000); // 640 kbit/s
    let squeeze = run(&mut enc, &mut dest, Duration::from_secs(15));
    *px.link.lock().unwrap() = Link::Open;
    let clear = run(&mut enc, &mut dest, Duration::from_secs(12));
    eprintln!("squeeze {squeeze:?}\nclear {clear:?}");

    let d = metrics(&dest);
    let e = metrics(&enc);
    dest.stop();
    enc.stop();
    stop.store(true, Ordering::Relaxed);
    let _ = frames.join();
    eprintln!("destination {d:?}\nencoder {e:?}");

    for (name, phase) in [
        ("blackout", &blackout),
        ("drain", &drain),
        ("squeeze", &squeeze),
        ("clear", &clear),
    ] {
        assert!(phase.not_live.is_empty(), "{name}: went down: {phase:?}");
    }
    assert_eq!(
        px.connections.load(Ordering::Relaxed),
        1,
        "never reconnected"
    );
    assert_eq!(d["frames_dropped"], 0.0, "no frame lost: {d:?}");
    assert!(
        clear.deepest_backlog_ms < 10_000.0 && d["backlog_ms"] < 1000.0,
        "the backlog drained: {d:?}"
    );
    assert!(
        blackout.congested || squeeze.congested,
        "the backlog showed as congested"
    );
    assert!(
        squeeze.lowest_kbps < 1500.0,
        "stepped down under the squeeze: {squeeze:?}"
    );
    assert!(
        clear.last_kbps > squeeze.lowest_kbps.min(clear.lowest_kbps),
        "stepped back up once clear: {clear:?}"
    );
}
