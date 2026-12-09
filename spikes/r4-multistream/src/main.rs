// SPDX-License-Identifier: AGPL-3.0-or-later
//! R4 spike: fan one encode out to destinations that can't take each other down.
//!
//! One encoder pipeline (test sources, VA H.264 + AAC, FLV muxed once). Every video tag is
//! numbered in its buffer offset, so a destination can count the frames it never sent.
//!
//! Modes:
//! - `tee`: one pipeline, `tee` to one `rtmp2sink` per destination. Shared fate (baseline).
//! - `appsink`: the engine's design. `appsink` → a hub → one thread per destination pushing
//!   into that destination's own pipeline (`appsrc ! queue ! rtmp2sink`), joining on a keyframe.
//! - `inter`: `intersink` (gst-plugins-rs `inter`) → one `intersrc ! queue ! rtmp2sink`
//!   pipeline per destination.
//!
//! In `appsink` and `inter`, a supervisor checks each destination every 250 ms (bus error,
//! backlog ≥ 1.5 s, more than an ack window unacknowledged, or no bytes out for 3 s), tears a
//! failed one down on its own thread and restarts it with 1/2/4/8 s backoff.
//!
//! Prints one JSON line a second: encoder fps and, per destination, state, frames sent and
//! dropped in that second, backlog, restarts.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

const BACKLOG_STALL_NS: u64 = 1_500_000_000;
const SEND_STALL: Duration = Duration::from_secs(3);
const ACK_SLACK: u64 = 512 * 1024;
const TICK: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Tee,
    Appsink,
    Inter,
}

fn encoder_head() -> String {
    // 720p30 like the BENCH stream: CBR 4.5 Mbit/s, 2 s GOP, no b-frames.
    "videotestsrc is-live=true pattern=ball motion=sweep \
       ! video/x-raw,format=NV12,width=1280,height=720,framerate=30/1 \
       ! queue max-size-buffers=2 leaky=downstream \
       ! vah264enc bitrate=4500 rate-control=cbr key-int-max=60 b-frames=0 \
       ! h264parse name=parse ! queue ! m.video \
     audiotestsrc is-live=true wave=ticks ! audio/x-raw,rate=48000,channels=2 \
       ! avenc_aac bitrate=160000 ! aacparse ! queue ! m.audio \
     flvmux name=m streamable=true latency=100000000"
        .into()
}

fn is_flv_video(buf: &gst::BufferRef) -> bool {
    !buf.flags().contains(gst::BufferFlags::HEADER)
        && buf.map_readable().is_ok_and(|m| m.first() == Some(&9))
}

fn is_flv_keyframe(m: &[u8]) -> bool {
    // tag type 9 (video), then 11 header bytes; frame type in the high nibble of byte 11.
    m.len() > 11 && m[0] == 9 && (m[11] >> 4) == 1
}

/// Numbers video tags leaving the muxer (offset), and counts encoder frames.
fn number_video(mux: &gst::Element, frames: Arc<AtomicU64>) {
    let seq = Arc::new(AtomicU64::new(0));
    mux.static_pad("src").unwrap().add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(gst::PadProbeData::Buffer(buf)) = info.data.as_mut()
            && is_flv_video(buf)
        {
            buf.make_mut().set_offset(seq.fetch_add(1, Ordering::Relaxed));
            frames.fetch_add(1, Ordering::Relaxed);
        }
        gst::PadProbeReturn::Ok
    });
}

#[derive(Default)]
struct Count {
    last: Option<u64>,
    sent: u64,
    dropped: u64,
}

impl Count {
    fn saw(&mut self, n: u64) {
        match self.last {
            Some(l) if n <= l => return,
            Some(l) => self.dropped += n - l - 1,
            None => {}
        }
        self.last = Some(n);
        self.sent += 1;
    }
}

fn count_at_sink(sink: &gst::Element, count: Arc<Mutex<Count>>) {
    sink.static_pad("sink").unwrap().add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(buf) = info.buffer()
            && is_flv_video(buf)
        {
            count.lock().unwrap().saw(buf.offset());
        }
        gst::PadProbeReturn::Ok
    });
}

// ---- hub (appsink mode) ----------------------------------------------------------------------

#[derive(Default)]
struct Hub {
    caps: Mutex<Option<gst::Caps>>,
    subs: Mutex<Vec<SyncSender<gst::Buffer>>>,
}

impl Hub {
    fn publish(&self, caps: Option<gst::Caps>, buf: gst::Buffer) {
        if let Some(c) = caps {
            *self.caps.lock().unwrap() = Some(c);
        }
        self.subs.lock().unwrap().retain(|tx| match tx.try_send(buf.clone()) {
            Ok(()) | Err(TrySendError::Full(_)) => true,
            Err(TrySendError::Disconnected(_)) => false,
        });
    }
    fn subscribe(&self) -> Receiver<gst::Buffer> {
        let (tx, rx) = mpsc::sync_channel(600);
        self.subs.lock().unwrap().push(tx);
        rx
    }
}

fn spawn_feeder(hub: Arc<Hub>, src: gst_app::AppSrc, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    let rx = hub.subscribe();
    std::thread::spawn(move || {
        let mut joined = false;
        while !stop.load(Ordering::Relaxed) {
            let Ok(buf) = rx.recv_timeout(Duration::from_millis(200)) else { continue };
            if !joined {
                let key = buf.map_readable().is_ok_and(|m| is_flv_keyframe(&m));
                let Some(caps) = hub.caps.lock().unwrap().clone().filter(|_| key) else { continue };
                src.set_caps(Some(&caps));
                joined = true;
            }
            if src.push_buffer(buf).is_err() {
                break;
            }
        }
    })
}

// ---- destination -----------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Starting,
    Live,
    Down,
}

struct Running {
    pipe: gst::Pipeline,
    feeder: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
    progress: Option<(u64, Instant)>,
}

struct Dest {
    name: String,
    url: String,
    mode: Mode,
    hub: Option<Arc<Hub>>,
    run: Option<Running>,
    state: State,
    restart_at: Option<Instant>,
    backoff: u64,
    live_since: Option<Instant>,
    restarts: u32,
    count: Arc<Mutex<Count>>,
    last_sent: u64,
    last_dropped: u64,
    backlog_ms: f64,
    reason: String,
    /// Slowest teardown seen (set_state(NULL) on a failed destination), ms.
    teardown_ms: Arc<AtomicU64>,
}

impl Dest {
    fn description(&self) -> String {
        let src = match self.mode {
            Mode::Appsink => "appsrc name=src is-live=true format=time do-timestamp=false max-bytes=0 max-buffers=0",
            Mode::Inter => "intersrc producer-name=r4",
            Mode::Tee => unreachable!(),
        };
        format!(
            "{src} ! queue name=backlog max-size-time=2000000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream \
             ! rtmp2sink name=sink async-connect=true sync=false location={}",
            self.url
        )
    }

    fn start(&mut self) -> Result<()> {
        let pipe = gst::parse::launch(&self.description())?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        let sink = pipe.by_name("sink").context("sink")?;
        count_at_sink(&sink, self.count.clone());
        let feeder = if self.mode == Mode::Appsink {
            let src = pipe.by_name("src").unwrap().downcast::<gst_app::AppSrc>().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            Some((stop.clone(), spawn_feeder(self.hub.clone().unwrap(), src, stop)))
        } else {
            None
        };
        if pipe.set_state(gst::State::Playing).is_err() {
            bail!("set_state PLAYING failed");
        }
        self.run = Some(Running { pipe, feeder, progress: None });
        self.state = State::Starting;
        Ok(())
    }

    /// Tear down on another thread: a sink stuck in a blocking write must not stall the
    /// supervisor (or anyone else).
    fn teardown(&mut self, reason: &str) {
        self.reason = reason.into();
        if let Some(mut r) = self.run.take() {
            let t = self.teardown_ms.clone();
            std::thread::spawn(move || {
                let t0 = Instant::now();
                if let Some((stop, th)) = r.feeder.take() {
                    stop.store(true, Ordering::Relaxed);
                    let _ = th.join();
                }
                let _ = r.pipe.set_state(gst::State::Null);
                t.fetch_max(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
            });
        }
        self.state = State::Down;
        self.restarts += 1;
        self.restart_at = Some(Instant::now() + Duration::from_secs(self.backoff));
        self.backoff = (self.backoff * 2).min(8);
        self.live_since = None;
    }

    fn check(&mut self) {
        let now = Instant::now();
        if self.run.is_none() {
            if self.restart_at.is_some_and(|t| now >= t) {
                self.restart_at = None;
                if let Err(e) = self.start() {
                    self.teardown(&format!("start: {e}"));
                }
            }
            return;
        }
        let r = self.run.as_mut().unwrap();
        let bus = r.pipe.bus().unwrap();
        while let Some(m) = bus.pop() {
            if let gst::MessageView::Error(e) = m.view() {
                let msg = format!("error: {}", e.error());
                self.teardown(&msg);
                return;
            }
        }
        let backlog = r.pipe.by_name("backlog").unwrap().property::<u64>("current-level-time");
        self.backlog_ms = backlog as f64 / 1e6;
        if backlog >= BACKLOG_STALL_NS {
            self.teardown("backlog");
            return;
        }
        let stats = r.pipe.by_name("sink").unwrap().property::<Option<gst::Structure>>("stats");
        let stat = |k: &str| stats.as_ref().and_then(|s| s.get::<u64>(k).ok()).unwrap_or(0);
        let (sent, acked) = (stat("out-bytes-total"), stat("out-bytes-acked"));
        let window = stats.as_ref().and_then(|s| s.get::<u32>("in-window-ack-size").ok()).unwrap_or(0) as u64;
        if acked > 0 && window > 0 && sent.saturating_sub(acked) > window + ACK_SLACK {
            self.teardown("unacknowledged");
            return;
        }
        match r.progress {
            Some((last, _)) if sent > last => r.progress = Some((sent, now)),
            Some((_, since)) if now.duration_since(since) >= SEND_STALL => {
                self.teardown("no bytes out");
                return;
            }
            Some(_) => {}
            None => r.progress = Some((sent, now)),
        }
        if sent > 0 && self.state != State::Live {
            self.state = State::Live;
            self.live_since = Some(now);
        }
        if self.live_since.is_some_and(|t| now.duration_since(t) > Duration::from_secs(30)) {
            self.backoff = 1;
        }
    }

    fn report(&mut self) -> String {
        let c = self.count.lock().unwrap();
        let (s, d) = (c.sent - self.last_sent, c.dropped - self.last_dropped);
        self.last_sent = c.sent;
        self.last_dropped = c.dropped;
        format!(
            r#"{{"name":"{}","state":"{:?}","fps":{s},"dropped":{d},"total_dropped":{},"backlog_ms":{:.0},"restarts":{},"reason":"{}","teardown_ms":{}}}"#,
            self.name,
            self.state,
            c.dropped,
            self.backlog_ms,
            self.restarts,
            self.reason.replace('"', "'"),
            self.teardown_ms.load(Ordering::Relaxed)
        )
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        bail!("usage: r4 <tee|appsink|inter> <secs> <name=rtmp://url> ...");
    }
    let mode = match args[1].as_str() {
        "tee" => Mode::Tee,
        "appsink" => Mode::Appsink,
        "inter" => Mode::Inter,
        m => bail!("unknown mode {m}"),
    };
    let secs: u64 = args[2].parse()?;
    let urls: Vec<(String, String)> = args[3..]
        .iter()
        .map(|a| {
            let (n, u) = a.split_once('=').expect("name=url");
            (n.to_string(), u.to_string())
        })
        .collect();

    gst::init()?;
    gstrsinter::plugin_register_static()?;

    let enc_frames = Arc::new(AtomicU64::new(0));
    let mut desc = encoder_head();
    match mode {
        Mode::Tee => {
            desc += " ! tee name=t";
            for (n, u) in &urls {
                desc += &format!(
                    " t. ! queue name=q_{n} max-size-time=2000000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream \
                     ! rtmp2sink name=s_{n} async-connect=true sync=false location={u}"
                );
            }
        }
        Mode::Appsink => desc += " ! appsink name=out max-buffers=64 drop=false sync=false emit-signals=false",
        Mode::Inter => desc += " ! intersink producer-name=r4",
    }
    let enc = gst::parse::launch(&desc)?.downcast::<gst::Pipeline>().unwrap();
    number_video(&enc.by_name("m").unwrap(), enc_frames.clone());

    let hub = Arc::new(Hub::default());
    if mode == Mode::Appsink {
        let out = enc.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
        let h = hub.clone();
        out.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(b) = sample.buffer_owned() {
                        h.publish(sample.caps().map(|c| c.to_owned()), b);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }

    let mut tee_counts = Vec::new();
    if mode == Mode::Tee {
        for (n, _) in &urls {
            let c = Arc::new(Mutex::new(Count::default()));
            count_at_sink(&enc.by_name(&format!("s_{n}")).unwrap(), c.clone());
            tee_counts.push((n.clone(), c, (0u64, 0u64)));
        }
    }
    enc.set_state(gst::State::Playing)?;

    let mut dests: Vec<Dest> = Vec::new();
    if mode != Mode::Tee {
        for (n, u) in &urls {
            let mut d = Dest {
                name: n.clone(),
                url: u.clone(),
                mode,
                hub: Some(hub.clone()),
                run: None,
                state: State::Down,
                restart_at: None,
                backoff: 1,
                live_since: None,
                restarts: 0,
                count: Arc::default(),
                last_sent: 0,
                last_dropped: 0,
                backlog_ms: 0.0,
                reason: String::new(),
                teardown_ms: Arc::default(),
            };
            d.start()?;
            dests.push(d);
        }
    }

    let t0 = Instant::now();
    let mut next_report = t0 + Duration::from_secs(1);
    let mut last_enc = 0;
    let enc_bus = enc.bus().unwrap();
    let mut enc_error = String::new();
    while t0.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(TICK);
        while let Some(m) = enc_bus.pop() {
            if let gst::MessageView::Error(e) = m.view() {
                enc_error = format!("{} ({:?})", e.error(), e.src().map(|s| s.name()));
            }
        }
        for d in &mut dests {
            d.check();
        }
        if Instant::now() >= next_report {
            next_report += Duration::from_secs(1);
            let n = enc_frames.load(Ordering::Relaxed);
            let mut parts: Vec<String> = dests.iter_mut().map(|d| d.report()).collect();
            for (name, c, (ls, ld)) in &mut tee_counts {
                let c = c.lock().unwrap();
                parts.push(format!(
                    r#"{{"name":"{name}","fps":{},"dropped":{},"total_dropped":{}}}"#,
                    c.sent - *ls,
                    c.dropped - *ld,
                    c.dropped
                ));
                (*ls, *ld) = (c.sent, c.dropped);
            }
            let err = std::mem::take(&mut enc_error);
            println!(
                r#"{{"t":{:.0},"mode":"{:?}","encoder_fps":{},"encoder_error":"{}","dests":[{}]}}"#,
                t0.elapsed().as_secs_f64(),
                mode,
                n - last_enc,
                err.replace('"', "'"),
                parts.join(",")
            );
            last_enc = n;
        }
    }
    for d in &mut dests {
        if let Some(r) = d.run.take() {
            if let Some((s, th)) = r.feeder {
                s.store(true, Ordering::Relaxed);
                let _ = th.join();
            }
            let _ = r.pipe.set_state(gst::State::Null);
        }
    }
    let _ = enc.set_state(gst::State::Null);
    Ok(())
}
