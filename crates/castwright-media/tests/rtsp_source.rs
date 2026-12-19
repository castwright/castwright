// SPDX-License-Identifier: AGPL-3.0-or-later
//! The RTSP camera source (castwright/castwright#540) against a small RTSP server on loopback,
//! standing in for a wired IP camera: Basic auth, a video and an audio track, RTP interleaved
//! over the RTSP connection. Its H.264 comes from `x264enc ! rtph264pay`. Skips itself where
//! GStreamer lacks those, `rtspsrc` or `avdec_h264`.
#![cfg(feature = "gst")]

use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{JoinHandle, sleep};
use std::time::{Duration, Instant};

use castwright_core::model::{AudioPolicy, Id, RtspCodec, RtspTransport, Source, SourceKind};
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::{Context, MediaCaps, source_unit_in};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

const USER: &str = "viewer";
const PASSWORD: &str = "hunter2-secret";

fn have_everything() -> bool {
    if gst::init().is_err() {
        return false;
    }
    let missing: Vec<_> = [
        "rtspsrc",
        "rtph264depay",
        "rtph264pay",
        "x264enc",
        "avdec_h264",
        "h264parse",
    ]
    .into_iter()
    .filter(|e| gst::ElementFactory::find(e).is_none())
    .collect();
    if !missing.is_empty() {
        eprintln!("skipping: GStreamer lacks {missing:?}");
    }
    missing.is_empty()
}

fn base64(s: &str) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in s.as_bytes().chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// What the fake camera sends.
#[derive(Clone, Copy, PartialEq)]
enum Sends {
    H264,
    Mjpeg,
}

/// A fake IP camera: one RTSP server on loopback.
struct Camera {
    /// The port it listens on: picked by the OS, so parallel test runs never collide.
    port: u16,
    stop: Arc<AtomicBool>,
    conns: Arc<Mutex<Vec<TcpStream>>>,
    /// Whether anyone ever asked to set up the audio track.
    audio_setup: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl Camera {
    /// A camera on a free port the OS picks.
    fn start(sends: Sends) -> Camera {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind the fake camera");
        Camera::serve_on(listener, sends)
    }

    /// The same camera back on the port it had. Something else may have grabbed the port while
    /// the camera was away — another test's outgoing connection can land on it — so keep trying
    /// until it's free rather than failing on the first `AddrInUse`.
    fn restart(port: u16, sends: Sends) -> Camera {
        let deadline = Instant::now() + Duration::from_secs(30);
        let listener = loop {
            match TcpListener::bind(("127.0.0.1", port)) {
                Ok(l) => break l,
                Err(e)
                    if e.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline =>
                {
                    sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("rebind the fake camera on {port}: {e}"),
            }
        };
        Camera::serve_on(listener, sends)
    }

    fn serve_on(listener: TcpListener, sends: Sends) -> Camera {
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let conns: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let audio_setup = Arc::new(AtomicBool::new(false));
        let accept = {
            let (stop, conns, audio_setup) = (stop.clone(), conns.clone(), audio_setup.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((s, _)) => {
                            s.set_nonblocking(false).unwrap();
                            conns.lock().unwrap().push(s.try_clone().unwrap());
                            let (stop, audio_setup) = (stop.clone(), audio_setup.clone());
                            std::thread::spawn(move || serve(s, port, sends, &stop, &audio_setup));
                        }
                        Err(_) => sleep(Duration::from_millis(20)),
                    }
                }
            })
        };
        Camera {
            port,
            stop,
            conns,
            audio_setup,
            accept: Some(accept),
        }
    }

    /// The camera goes away: listener closed, every connection dropped.
    fn kill(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for c in self.conns.lock().unwrap().drain(..) {
            let _ = c.shutdown(Shutdown::Both);
        }
        if let Some(a) = self.accept.take() {
            let _ = a.join();
        }
    }
}

/// One RTSP session: OPTIONS, DESCRIBE (behind Basic auth), SETUP, PLAY, then RTP interleaved
/// on channel 0 until the connection or the camera goes.
fn serve(s: TcpStream, port: u16, sends: Sends, stop: &Arc<AtomicBool>, audio_setup: &AtomicBool) {
    let mut reader = BufReader::new(s.try_clone().unwrap());
    let out = Arc::new(Mutex::new(s));
    let mut streaming: Option<(gst::Pipeline, JoinHandle<()>)> = None;
    let want = format!("Basic {}", base64(&format!("{USER}:{PASSWORD}")));
    loop {
        let mut head = Vec::new();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    if let Some((p, _)) = streaming.take() {
                        let _ = p.set_state(gst::State::Null);
                    }
                    return;
                }
                Ok(_) => {}
            }
            let line = line.trim_end().to_string();
            if line.is_empty() {
                break;
            }
            head.push(line);
        }
        if head.is_empty() {
            continue;
        }
        let header = |name: &str| {
            head.iter().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
            })
        };
        let cseq = header("CSeq").unwrap_or_default();
        let mut parts = head[0].split_whitespace();
        let (method, url) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        let authorized = header("Authorization").as_deref() == Some(want.as_str());
        let base = format!("rtsp://127.0.0.1:{port}/stream");
        let reply = match method {
            "OPTIONS" => "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER\r\n\r\n".to_string(),
            "DESCRIBE" if !authorized => "RTSP/1.0 401 Unauthorized\r\nCSeq: {cseq}\r\nWWW-Authenticate: Basic realm=\"camera\"\r\n\r\n".to_string(),
            "DESCRIBE" => {
                let video = match sends {
                    Sends::H264 => "m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\n",
                    Sends::Mjpeg => "m=video 0 RTP/AVP 26\r\na=rtpmap:26 JPEG/90000\r\n",
                };
                let sdp = format!(
                    "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=camera\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
                     {video}a=control:{base}/trackID=0\r\n\
                     m=audio 0 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=control:{base}/trackID=1\r\n"
                );
                format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {{cseq}}\r\nContent-Base: {base}/\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                    sdp.len()
                )
            }
            "SETUP" => {
                if url.ends_with("trackID=1") {
                    audio_setup.store(true, Ordering::Relaxed);
                }
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\nSession: 12345678;timeout=60\r\n\r\n".to_string()
            }
            "PLAY" => {
                if streaming.is_none() {
                    streaming = Some(rtp(sends, out.clone(), stop.clone()));
                }
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 12345678\r\n\r\n".to_string()
            }
            _ => "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 12345678\r\n\r\n".to_string(),
        }
        .replace("{cseq}", &cseq);
        if out.lock().unwrap().write_all(reply.as_bytes()).is_err() {
            return;
        }
    }
}

/// Test video as RTP, written interleaved on channel 0.
fn rtp(
    sends: Sends,
    out: Arc<Mutex<TcpStream>>,
    stop: Arc<AtomicBool>,
) -> (gst::Pipeline, JoinHandle<()>) {
    let enc = match sends {
        Sends::H264 => {
            "x264enc tune=zerolatency speed-preset=ultrafast key-int-max=15 ! rtph264pay config-interval=-1 pt=96"
        }
        Sends::Mjpeg => "jpegenc ! rtpjpegpay pt=26",
    };
    // I420: left to negotiate, a live JPEG encode on macOS's GStreamer sent nothing.
    let format = match sends {
        Sends::H264 => "",
        Sends::Mjpeg => ",format=I420",
    };
    let p = gst::parse::launch(&format!(
        "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=30/1{format} ! {enc} \
         ! appsink name=out sync=false max-buffers=200"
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
    let h = std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) else {
                if sink.is_eos() {
                    return;
                }
                continue;
            };
            let Some(buf) = sample.buffer() else { continue };
            let map = buf.map_readable().unwrap();
            let mut frame = vec![b'$', 0];
            frame.extend_from_slice(&(map.len() as u16).to_be_bytes());
            frame.extend_from_slice(&map);
            if out.lock().unwrap().write_all(&frame).is_err() {
                return;
            }
        }
    });
    (p, h)
}

fn camera_source(port: u16, credentials_ref: Option<&str>) -> Source {
    Source {
        fallback: None,
        id: Id::new("overhead"),
        name: "Overhead".into(),
        kind: SourceKind::Rtsp {
            uri: format!("rtsp://127.0.0.1:{port}/stream"),
            credentials_ref: credentials_ref.map(String::from),
            transport: RtspTransport::Tcp,
            latency_ms: 100,
            codec: RtspCodec::Auto,
            stall_timeout_s: 1,
        },
        audio: AudioPolicy::Drop,
        volume: 1.0,
        mute: false,
        offset_ms: 0,
        video_delay_ms: 0,
        profiles: Vec::new(),
        extra: Default::default(),
    }
}

fn unit(source: &Source) -> Box<dyn Unit> {
    let ctx = Context {
        caps: MediaCaps::detect(),
        secrets: Some(Arc::new(|r: &str| match r {
            "env:GOOD" => Ok(format!("{USER}:{PASSWORD}")),
            "env:WRONG" => Ok(format!("{USER}:not-{PASSWORD}")),
            _ => Err("not in the keyring".into()),
        })),
        ..Context::detect()
    };
    source_unit_in(source, &ctx).expect("an rtsp unit")
}

/// The lowest rate a 30 fps camera may report. macOS CI runners are slow, shared VMs.
const MIN_FPS: f32 = if cfg!(target_os = "macos") {
    10.0
} else {
    20.0
};

/// Polls until `want`, keeping every reason seen so the test can check none shows the login.
fn wait_for(
    unit: &mut dyn Unit,
    secs: u64,
    seen: &mut Vec<String>,
    want: impl Fn(&UnitHealth) -> bool,
) -> UnitHealth {
    let t0 = Instant::now();
    loop {
        let h = unit.health();
        seen.push(format!("{h:?}"));
        if want(&h) || t0.elapsed() > Duration::from_secs(secs) {
            return h;
        }
        sleep(Duration::from_millis(100));
    }
}

fn assert_no_login(seen: &[String]) {
    for s in seen {
        assert!(!s.contains(PASSWORD), "the password reached a reason: {s}");
    }
}

#[test]
fn an_rtsp_camera_goes_live_without_its_audio_and_comes_back_after_a_restart() {
    if !have_everything() {
        return;
    }
    let cam = Camera::start(Sends::H264);
    let port = cam.port;
    let mut u = unit(&camera_source(port, Some("env:GOOD")));
    let mut seen = Vec::new();
    u.start().unwrap();
    let h = wait_for(
        u.as_mut(),
        15,
        &mut seen,
        |h| matches!(h, UnitHealth::Live { fps: Some(f) } if *f >= MIN_FPS),
    );
    assert!(
        matches!(h, UnitHealth::Live { .. }),
        "never went live: {h:?}"
    );
    assert!(
        !cam.audio_setup.load(Ordering::Relaxed),
        "the camera's audio track is never set up"
    );

    // The camera goes away: the source says so.
    cam.kill();
    let h = wait_for(u.as_mut(), 10, &mut seen, |h| {
        !matches!(h, UnitHealth::Live { .. })
    });
    eprintln!("after the camera went: {h:?}");
    assert!(
        matches!(h, UnitHealth::Stalled | UnitHealth::Failed(_)),
        "{h:?}"
    );

    // While it's away, a retry says nobody's there.
    u.stop();
    let _ = u.start();
    let h = wait_for(u.as_mut(), 10, &mut seen, |h| {
        matches!(h, UnitHealth::Failed(_))
    });
    eprintln!("retry with the camera away: {h:?}");
    assert!(
        matches!(&h, UnitHealth::Failed(r) if r.starts_with(&format!("can't connect to 127.0.0.1:{port}"))),
        "{h:?}"
    );

    // The camera comes back; the supervisor's restart (stop + start) reconnects.
    let cam = Camera::restart(port, Sends::H264);
    u.stop();
    u.start().unwrap();
    let h = wait_for(u.as_mut(), 15, &mut seen, |h| {
        matches!(h, UnitHealth::Live { fps: Some(_) })
    });
    assert!(
        matches!(h, UnitHealth::Live { .. }),
        "after the restart: {h:?}"
    );
    u.stop();
    cam.kill();
    assert_no_login(&seen);
}

#[test]
fn a_wrong_or_missing_login_says_so_without_showing_it() {
    if !have_everything() {
        return;
    }
    let cam = Camera::start(Sends::H264);
    let port = cam.port;
    let mut seen = Vec::new();
    for (r, want) in [
        (
            Some("env:WRONG"),
            "127.0.0.1 turned the login down: check the user and password in credentials_ref",
        ),
        (None, "127.0.0.1 wants a login: set credentials_ref"),
    ] {
        let mut u = unit(&camera_source(port, r));
        u.start().unwrap();
        let h = wait_for(u.as_mut(), 10, &mut seen, |h| {
            matches!(h, UnitHealth::Failed(_))
        });
        assert_eq!(h, UnitHealth::Failed(want.into()));
        u.stop();
    }
    cam.kill();
    assert_no_login(&seen);
}

#[test]
fn an_mjpeg_camera_is_refused() {
    if !have_everything() || gst::ElementFactory::find("rtpjpegpay").is_none() {
        return;
    }
    let cam = Camera::start(Sends::Mjpeg);
    let port = cam.port;
    let mut u = unit(&camera_source(port, Some("env:GOOD")));
    let mut seen = Vec::new();
    u.start().unwrap();
    let h = wait_for(u.as_mut(), 10, &mut seen, |h| {
        matches!(h, UnitHealth::Failed(_))
    });
    assert!(
        matches!(&h, UnitHealth::Failed(r) if r.starts_with("the camera sends MJPEG")),
        "{h:?}"
    );
    u.stop();
    cam.kill();
}
