// SPDX-License-Identifier: AGPL-3.0-or-later
//! A stream encoder and destinations riding out a bad uplink (castwright/castwright#608), against
//! local RTMP listeners (ffmpeg) behind an in-process proxy that can stop reading (a Wi-Fi
//! blackout) or read slowly (a squeeze). No frame may be lost, no connection torn down, and
//! the encoder steps its bitrate down under a squeeze, never for a blackout, and the stream
//! stays decodable across a change. No `tc`, no root, never a real platform. Skips itself
//! without `ffmpeg` or `x264enc`, unless `CW_REQUIRE_RTMP` is set.
#![cfg(all(feature = "gst", unix))]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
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

/// One test at a time: each runs a real encode, and two at once on a small CI runner would
/// only measure the runner.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Whether this machine can run these, or (without `CW_REQUIRE_RTMP`) skip.
fn ready() -> bool {
    let skip = |why: &str| {
        if std::env::var_os("CW_REQUIRE_RTMP").is_some() {
            panic!("CW_REQUIRE_RTMP is set but {why}");
        }
        eprintln!("skipping: {why}");
        false
    };
    if gst::init().is_err() {
        return skip("GStreamer won't initialise");
    }
    let have = |e: &str| gst::ElementFactory::find(e).is_some();
    if !have("x264enc") || !have("rtmp2sink") || !have("avenc_aac") {
        return skip("x264enc, rtmp2sink or avenc_aac isn't installed");
    }
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return skip("ffmpeg isn't installed");
    }
    true
}

struct Listener(Child);

impl Listener {
    /// Let ffmpeg finish its file: the stream ended, so it exits on its own.
    fn finish(mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            sleep(Duration::from_millis(100));
        }
    }
}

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

/// ffmpeg as an RTMP server on loopback: throws the stream away, or with `keep` copies it to
/// an FLV file as it came.
fn listener(port: u16, keep: Option<&Path>) -> Listener {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-listen", "1", "-i"])
        .arg(format!("rtmp://127.0.0.1:{port}/live/test"));
    match keep {
        Some(file) => cmd.args(["-c", "copy", "-f", "flv", "-y"]).arg(file),
        None => cmd.args(["-c", "copy", "-f", "null", "-"]),
    };
    let l = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .map(Listener)
        .expect("ffmpeg");
    sleep(Duration::from_millis(500)); // let it listen
    l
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

impl Proxy {
    fn set(&self, link: Link) {
        *self.link.lock().unwrap() = link;
    }
}

/// Buffer sizes on loopback sockets, so a stall shows in seconds rather than vanishing into
/// megabytes of kernel buffering: Linux grows a loopback connection's send buffer to 4 MB,
/// where a real uplink's stays near its bandwidth-delay product.
#[allow(unsafe_code)] // setsockopt and getpeername; std has neither for these
mod sockets {
    pub fn set(fd: i32, option: libc::c_int, bytes: libc::c_int) {
        // SAFETY: a socket fd and a c_int option value of the right size.
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                option,
                (&bytes as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }

    /// The local socket connected to 127.0.0.1:`port`: the destination's, in this process.
    pub fn connected_to(port: u16) -> Option<i32> {
        (3..4096).find(|&fd| {
            // SAFETY: sockaddr_in is plain data; getpeername fails harmlessly on fds that
            // aren't sockets.
            unsafe {
                let mut addr: libc::sockaddr_in = std::mem::zeroed();
                let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
                libc::getpeername(fd, (&mut addr as *mut libc::sockaddr_in).cast(), &mut len) == 0
                    && libc::c_int::from(addr.sin_family) == libc::AF_INET
                    && u16::from_be(addr.sin_port) == port
                    && u32::from_be(addr.sin_addr.s_addr) == 0x7f00_0001
            }
        })
    }
}

fn proxy(server: u16) -> Proxy {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    sockets::set(listener.as_raw_fd(), libc::SO_RCVBUF, 32 * 1024);
    let port = listener.local_addr().unwrap().port();
    let link = Arc::new(Mutex::new(Link::Open));
    let connections = Arc::new(AtomicUsize::new(0));
    let (l, n) = (link.clone(), connections.clone());
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(mut client) = client else { return };
            n.fetch_add(1, Ordering::Relaxed);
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
fn program(
    feeds: &ProgramFeeds,
    (w, h): (u32, u32),
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let feed = feeds.get(w, h);
    let p = gst::parse::launch(&format!(
        "videotestsrc is-live=true pattern=snow ! video/x-raw,format=NV12,width={w},height={h},framerate=30/1 \
         ! appsink name=out sync=false max-buffers=4 drop=true"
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
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            if let Some(s) = sink.try_pull_sample(gst::ClockTime::from_mseconds(200)) {
                feed.publish(s);
            }
        }
        let _ = p.set_state(gst::State::Null);
    })
}

/// An encode of moving noise and the program feeding it; stops the program when dropped.
struct Encode {
    enc: StreamEncoderUnit,
    stop: Arc<AtomicBool>,
    frames: Option<std::thread::JoinHandle<()>>,
}

impl Encode {
    fn start(size: (u32, u32), kbps: u32, adaptive: Option<AdaptiveBitrate>) -> Self {
        let feeds = ProgramFeeds::default();
        let stop = Arc::new(AtomicBool::new(false));
        let frames = program(&feeds, size, stop.clone());
        let spec = EncoderSpec {
            codec: Codec::H264,
            width: size.0,
            height: size.1,
            fps: 30,
            bitrate_kbps: kbps,
        };
        let mut enc =
            StreamEncoderUnit::new(spec, (size.0, size.1, 30), MediaCaps::default(), &feeds);
        if let Some(a) = adaptive {
            enc = enc.with_adaptive_bitrate(a);
        }
        enc.start().expect("encoder starts");
        Encode {
            enc,
            stop,
            frames: Some(frames),
        }
    }
}

impl Drop for Encode {
    fn drop(&mut self) {
        self.enc.stop();
        self.stop.store(true, Ordering::Relaxed);
        if let Some(f) = self.frames.take() {
            let _ = f.join();
        }
    }
}

/// A destination through the proxy, live, with its socket's send buffer held to a real
/// uplink's size.
fn live_destination(enc: &mut StreamEncoderUnit, px: &Proxy) -> DestinationUnit {
    let mut dest =
        DestinationUnit::new(format!("rtmp://127.0.0.1:{}/live/test", px.port), enc.hub());
    dest.start().expect("destination starts");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let _ = enc.health();
        if matches!(dest.health(), UnitHealth::Live { .. }) {
            break;
        }
        assert!(Instant::now() < deadline, "never went live");
        sleep(Duration::from_millis(250));
    }
    let fd = sockets::connected_to(px.port).expect("the destination's socket");
    sockets::set(fd, libc::SO_SNDBUF, 64 * 1024);
    dest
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
    highest_kbps: f64,
    last_kbps: f64,
    /// The longest run of polls with no new frame reaching the sink.
    longest_quiet: Duration,
}

fn run(enc: &mut StreamEncoderUnit, dest: &mut DestinationUnit, for_: Duration) -> Seen {
    run_until(enc, dest, for_, for_, |_| true)
}

/// [`run`] for at least `min`, then on until `done` says so or `max` is up.
fn run_until(
    enc: &mut StreamEncoderUnit,
    dest: &mut DestinationUnit,
    min: Duration,
    max: Duration,
    done: impl Fn(&Seen) -> bool,
) -> Seen {
    let mut seen = Seen {
        lowest_kbps: f64::MAX,
        ..Default::default()
    };
    let start = Instant::now();
    let (mut frames, mut moved) = (metrics(dest)["frames_sent"], Instant::now());
    while start.elapsed() < max && !(start.elapsed() >= min && done(&seen)) {
        let _ = enc.health();
        let h = dest.health();
        if !matches!(h, UnitHealth::Live { .. }) {
            seen.not_live.push(format!("{h:?}"));
        }
        if dest.labels().contains(&("link", "congested".into())) {
            seen.congested = true;
        }
        let (d, e) = (metrics(dest), metrics(enc));
        if d["frames_sent"] > frames {
            (frames, moved) = (d["frames_sent"], Instant::now());
        }
        seen.longest_quiet = seen.longest_quiet.max(moved.elapsed());
        seen.deepest_backlog_ms = seen.deepest_backlog_ms.max(d["backlog_ms"]);
        seen.lowest_kbps = seen.lowest_kbps.min(e["bitrate_kbps"]);
        seen.highest_kbps = seen.highest_kbps.max(e["bitrate_kbps"]);
        seen.last_kbps = e["bitrate_kbps"];
        sleep(Duration::from_millis(250));
    }
    seen
}

/// Shorter clocks than the bench's, so a test doesn't take minutes.
fn quick(min_kbps: u32) -> AdaptiveBitrate {
    AdaptiveBitrate {
        change_every: Duration::from_secs(1),
        clean_for: Duration::from_secs(3),
        ..AdaptiveBitrate::new(min_kbps)
    }
}

#[test]
fn a_blackout_and_a_squeeze_lose_no_frames_and_never_reconnect() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if !ready() {
        return;
    }
    let server = free_port();
    let _server = listener(server, None);
    let px = proxy(server);
    let mut e = Encode::start((320, 180), 1500, Some(quick(300)));
    let mut dest = live_destination(&mut e.enc, &px);
    let enc = &mut e.enc;

    let warm = run(enc, &mut dest, Duration::from_secs(3));
    assert!(warm.not_live.is_empty(), "warm-up: {warm:?}");
    // A 5 s blackout, then time to drain.
    px.set(Link::Blackout);
    let blackout = run(enc, &mut dest, Duration::from_secs(5));
    px.set(Link::Open);
    let drain = run(enc, &mut dest, Duration::from_secs(5));
    eprintln!("blackout {blackout:?}\ndrain {drain:?}");
    // A squeeze well under the stream's rate, then clear.
    px.set(Link::Squeeze(75_000)); // 600 kbit/s, well under the stream's 1500 + audio
    let squeeze = run(enc, &mut dest, Duration::from_secs(15));
    px.set(Link::Open);
    let clear = run(enc, &mut dest, Duration::from_secs(12));
    eprintln!("squeeze {squeeze:?}\nclear {clear:?}");
    let d = metrics(&dest);
    dest.stop();
    eprintln!("destination {d:?}");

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
    assert!(d["backlog_ms"] < 1000.0, "the backlog drained: {d:?}");
    assert!(
        blackout.congested,
        "the blackout showed as congested: {blackout:?}"
    );
    assert_eq!(
        (blackout.lowest_kbps, drain.lowest_kbps),
        (1500.0, 1500.0),
        "a blackout never steps the bitrate down"
    );
    assert!(squeeze.congested, "{squeeze:?}");
    assert!(
        squeeze.lowest_kbps < 600.0,
        "stepped under the squeeze: {squeeze:?}"
    );
    assert!(
        clear.last_kbps > squeeze.lowest_kbps.min(clear.lowest_kbps),
        "stepped back up once clear: {clear:?}"
    );
}

#[test]
fn a_blackout_past_the_pipelines_stall_timeout_stays_live() {
    // The sink blocks during a blackout, so frames stop reaching the pipeline's tap. Past its
    // 5 s stall timeout the destination used to say stalled, and the supervisor reconnected
    // (#608 review). Here the tap goes quiet for longer than that and nothing goes down.
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if !ready() {
        return;
    }
    let server = free_port();
    let _server = listener(server, None);
    let px = proxy(server);
    let mut e = Encode::start((640, 360), 8000, Some(quick(2000)));
    let mut dest = live_destination(&mut e.enc, &px);
    let enc = &mut e.enc;

    let warm = run(enc, &mut dest, Duration::from_secs(3));
    assert!(warm.not_live.is_empty(), "warm-up: {warm:?}");
    px.set(Link::Blackout);
    // The tap goes quiet once the buffers between it and the proxy fill. That took 4.4 s of a
    // 9 s blackout on a loaded macOS runner, which left the quiet short of the 5.5 s this test
    // is about (#645). So the blackout runs on, a poll at a time, until the tap has been quiet
    // that long, up to 10.5 s: under the ~11 s an overdue ack takes to call the link dead.
    let quiet = Duration::from_millis(5500);
    let blackout = run_until(
        enc,
        &mut dest,
        Duration::from_secs(9),
        Duration::from_millis(10_500),
        |s| s.longest_quiet > quiet,
    );
    px.set(Link::Open);
    let drain = run(enc, &mut dest, Duration::from_secs(8));
    let d = metrics(&dest);
    dest.stop();
    eprintln!("blackout {blackout:?}\ndrain {drain:?}\ndestination {d:?}");

    assert!(
        blackout.longest_quiet > quiet,
        "the tap really went quiet past the 5 s stall timeout: {blackout:?}"
    );
    assert!(blackout.not_live.is_empty(), "went down: {blackout:?}");
    assert!(drain.not_live.is_empty(), "went down: {drain:?}");
    assert_eq!(
        px.connections.load(Ordering::Relaxed),
        1,
        "never reconnected"
    );
    assert_eq!(d["frames_dropped"], 0.0, "no frame lost: {d:?}");
    assert!(d["backlog_ms"] < 1000.0, "the backlog drained: {d:?}");
    assert_eq!(
        (blackout.lowest_kbps, drain.lowest_kbps),
        (8000.0, 8000.0),
        "a blackout never steps the bitrate down"
    );
}

/// Decode `file` all the way through: ffmpeg's errors, if any.
fn decode_errors(file: &Path) -> String {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-v", "error", "-i"])
        .arg(file)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Every packet in `file` whose DTS doesn't move past the one before it in its stream, with
/// the packets either side: `stream,pts,dts,size,flags,hash` a line. The hash tells a packet
/// sent twice (same bytes) from two packets that share a timestamp. For a failure's message
/// (#645: repeated DTS in video and audio, at different points in different runs).
fn repeated_dts_packets(file: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_data_hash", "CRC32"])
        .args([
            "-show_entries",
            "packet=stream_index,pts,dts,size,flags,data_hash",
            "-of",
            "csv=p=0",
        ])
        .arg(file)
        .output()
        .expect("ffprobe");
    let text = String::from_utf8_lossy(&out.stdout);
    let rows: Vec<&str> = text.lines().collect();
    let field = |r: &str, i: usize| r.split(',').nth(i).and_then(|v| v.parse::<i64>().ok());
    let mut last: std::collections::HashMap<i64, i64> = Default::default();
    let mut hits = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let (Some(stream), Some(dts)) = (field(r, 0), field(r, 2)) else {
            continue;
        };
        if last.get(&stream).is_some_and(|&l| dts <= l) {
            hits.push(i);
        }
        last.insert(stream, dts);
    }
    if hits.is_empty() {
        return format!("no repeated DTS in the file's {} packets", rows.len());
    }
    let mut msg = format!("{} packets of {} repeat a DTS:\n", hits.len(), rows.len());
    for &i in hits.iter().take(6) {
        for r in &rows[i.saturating_sub(3)..(i + 2).min(rows.len())] {
            msg += &format!("  {r}\n");
        }
        msg += "  --\n";
    }
    msg
}

fn frames_in(file: &Path) -> u64 {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-count_frames"])
        .args(["-show_entries", "stream=nb_read_frames", "-of", "csv=p=0"])
        .arg(file)
        .output()
        .expect("ffprobe");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

#[test]
fn a_bitrate_change_mid_stream_stays_decodable_for_every_destination() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if !ready() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("cw-bitrate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let files: [PathBuf; 2] = [dir.join("first.flv"), dir.join("late.flv")];
    let (a, b) = (free_port(), free_port());
    let mut servers = vec![listener(a, Some(&files[0]))];
    let mut e = Encode::start((320, 180), 1500, None);
    let enc = &mut e.enc;
    let rtmp = |p: u16| format!("rtmp://127.0.0.1:{p}/live/test");
    let mut first = DestinationUnit::new(rtmp(a), enc.hub());
    first.start().unwrap();
    let mut late = DestinationUnit::new(rtmp(b), enc.hub());
    let poll = |enc: &mut StreamEncoderUnit, ds: &mut [&mut DestinationUnit], secs: u64| {
        for _ in 0..secs * 4 {
            let _ = enc.health();
            for d in ds.iter_mut() {
                let _ = d.health();
            }
            sleep(Duration::from_millis(250));
        }
    };
    poll(enc, &mut [&mut first], 4);
    assert!(
        enc.apply_bitrate(600, "test"),
        "x264enc takes it while playing"
    );
    assert_eq!(enc.bitrate_kbps(), 600);
    poll(enc, &mut [&mut first], 4);
    // A destination joining (or reconnecting) after the change.
    servers.push(listener(b, Some(&files[1])));
    late.start().unwrap();
    poll(enc, &mut [&mut first, &mut late], 4);
    assert!(enc.apply_bitrate(1200, "test"));
    poll(enc, &mut [&mut first, &mut late], 4);
    let m = (metrics(&first), metrics(&late));
    first.stop();
    late.stop();
    drop(e);
    for s in servers {
        s.finish();
    }
    eprintln!("first {:?}\nlate {:?}", m.0, m.1);

    for f in &files {
        // The file's own timestamps, checked directly: every stream's DTS moves forward.
        let repeats = repeated_dts_packets(f);
        assert!(
            repeats.starts_with("no repeated DTS"),
            "{} sent a timestamp twice:\n{repeats}",
            f.display()
        );
        // And it decodes. ffmpeg's null output rounds the decoded frames onto a frame rate it
        // guesses, and frames a slow runner spaced unevenly can round onto the same tick: it
        // then logs "non monotonically increasing dts to muxer" for a file whose own DTS are
        // all in order (#645: four of those, and "no repeated DTS in the file's 1673
        // packets"). That's the checker's rounding, not the stream: the line above covers the
        // timestamps, so only the other errors count here.
        let errors: Vec<_> = decode_errors(f)
            .lines()
            .filter(|l| !l.contains("non monotonically increasing dts to muxer"))
            .filter(|l| !l.trim_start().starts_with("Last message repeated"))
            .filter(|l| !l.trim().is_empty())
            .map(String::from)
            .collect();
        assert!(
            errors.is_empty(),
            "{} doesn't decode cleanly:\n{}",
            f.display(),
            errors.join("\n")
        );
    }
    assert!(
        frames_in(&files[0]) > 300,
        "about 16 s of video in the first"
    );
    assert!(frames_in(&files[1]) > 150, "about 8 s in the late one");
    let _ = std::fs::remove_dir_all(&dir);
}
