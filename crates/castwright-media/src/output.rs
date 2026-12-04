// SPDX-License-Identifier: AGPL-3.0-or-later
//! Outputs: one encode of the program, fanned out to destinations that can't take each other
//! down (Phase 0 R4), plus a separate recording encode.
//!
//! - The compositor publishes the program on an inter-pipeline video channel and the mixer the
//!   mix on an audio one; encoders read those, so an encoder restart never touches the program.
//! - [`StreamEncoderUnit`] encodes once (H.264 + AAC) and muxes FLV once into an [`FlvHub`].
//! - Each [`DestinationUnit`] is its own small pipeline fed from the hub: it joins on a
//!   keyframe (the FLV stream headers ride in the caps), and a watchdog restarts it when the
//!   server stops taking data. One platform failing never touches another, or the encode.
//! - [`RecordingUnit`] writes hour-long MKV files. With its own encoder it encodes the program
//!   again (e.g. HEVC at recording quality); when it names the same encoder as a stream it
//!   records that stream's FLV from the hub instead, so the program is encoded once.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use castwright_core::model::Codec;
use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::pipeline::PipelineUnit;
use crate::{MediaCaps, PROGRAM_AUDIO_CHANNEL};

/// The channel the compositor publishes the program on.
pub const PROGRAM_VIDEO_CHANNEL: &str = "cw-program-video";

/// The program, already scaled to `width`×`height` by the compositor for an encoder that
/// doesn't encode at the canvas size (see `CompositorUnit::encode_sizes`).
pub fn scaled_program_channel(width: u32, height: u32) -> String {
    format!("{PROGRAM_VIDEO_CHANNEL}-{width}x{height}")
}

/// One encode's settings.
#[derive(Debug, Clone, PartialEq)]
pub struct EncoderSpec {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

/// An encode never runs faster than the canvas: the extra frames would only be repeats, each
/// scaled, uploaded and encoded again, and when the encoder fell behind a leaky queue dropped
/// them. On the bench a 60 fps encode of a 30 fps canvas came out at 13 real fps, and CBR
/// (which budgets per frame at the declared rate) sent a third of the bitrate.
fn at_most_canvas(mut spec: EncoderSpec, canvas: (u32, u32, u32)) -> EncoderSpec {
    spec.fps = spec.fps.min(canvas.2.max(1));
    spec
}

/// The program, as the encoders read it: raw NV12 at the canvas size, scaled to the encode.
/// The program at the encoder's size and rate, in system memory as NV12. When the encoder's
/// size isn't the canvas's, the compositor has already scaled it on the GPU: scaling here
/// (`vapostproc` uploading every 1080p frame) held the bench to ~12 fps encoded under load.
fn program_video(
    spec: &EncoderSpec,
    canvas: (u32, u32, u32),
    _caps: MediaCaps,
    feed: bool,
) -> String {
    if feed {
        // Frames from the wgpu compositor's feed at this size (see `spawn_program_feeder`):
        // VA DMA-BUFs go into the VA encoder as they are. Caps come with the first frame.
        return "appsrc name=cw-video is-live=true format=time do-timestamp=false max-buffers=2 \
                leaky-type=downstream block=false ! queue max-size-buffers=2 leaky=downstream"
            .to_string();
    }
    let (cw, ch, cfps) = canvas;
    let channel = if (spec.width, spec.height) == (cw, ch) {
        PROGRAM_VIDEO_CHANNEL.to_string()
    } else {
        scaled_program_channel(spec.width, spec.height)
    };
    format!(
        "intervideosrc channel={channel} timeout=5000000000 ! video/x-raw,format=NV12,width={},height={},framerate={cfps}/1 \
         ! videorate ! video/x-raw,framerate={}/1 ! queue max-size-buffers=4 leaky=downstream",
        spec.width, spec.height, spec.fps
    )
}

fn program_audio() -> String {
    format!(
        "interaudiosrc channel={PROGRAM_AUDIO_CHANNEL} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 \
         ! avenc_aac bitrate=160000 ! aacparse ! queue max-size-time=1000000000"
    )
}

fn video_encoder(spec: &EncoderSpec, caps: MediaCaps) -> String {
    let gop = spec.fps * 2; // 2 s keyframes: what Twitch and YouTube ask for
    match (spec.codec, caps.va) {
        // b-frames=0: Phase 0 R5a measured 720p60 at ~100 fps on Vega 8 without them.
        (Codec::H264, true) => format!(
            "vah264enc bitrate={} rate-control=cbr key-int-max={gop} b-frames=0 ! h264parse",
            spec.bitrate_kbps
        ),
        (Codec::H264, false) => format!(
            "videoconvert ! x264enc bitrate={} tune=zerolatency speed-preset=veryfast key-int-max={gop} ! h264parse",
            spec.bitrate_kbps
        ),
        (Codec::Hevc, true) => format!(
            "vah265enc bitrate={} rate-control=cbr key-int-max={gop} ! h265parse",
            spec.bitrate_kbps
        ),
        (Codec::Hevc, false) => format!(
            "videoconvert ! x265enc bitrate={} speed-preset=veryfast key-int-max={gop} ! h265parse",
            spec.bitrate_kbps
        ),
    }
}

// ---- FLV hub -----------------------------------------------------------------------------

/// The muxed FLV stream, handed to every destination. A slow destination drops tags (its
/// channel is bounded) rather than slowing the encode.
#[derive(Default)]
pub struct FlvHub {
    caps: Mutex<Option<gst::Caps>>,
    subscribers: Mutex<Vec<SyncSender<gst::Buffer>>>,
}

impl FlvHub {
    fn publish(&self, caps: Option<gst::Caps>, buffer: gst::Buffer) {
        if let Some(c) = caps {
            let mut cur = self.caps.lock().unwrap();
            if cur.as_ref() != Some(&c) {
                *cur = Some(c);
            }
        }
        self.subscribers
            .lock()
            .unwrap()
            .retain(|tx| match tx.try_send(buffer.clone()) {
                Ok(()) | Err(TrySendError::Full(_)) => true,
                Err(TrySendError::Disconnected(_)) => false,
            });
    }

    fn subscribe(&self) -> Receiver<gst::Buffer> {
        // ~5 s of tags at 60 fps video + audio.
        let (tx, rx) = mpsc::sync_channel(600);
        self.subscribers.lock().unwrap().push(tx);
        rx
    }

    /// The FLV caps, including the stream headers a late joiner needs.
    pub fn caps(&self) -> Option<gst::Caps> {
        self.caps.lock().unwrap().clone()
    }
}

/// Feed a hub subscription into an `appsrc`: join on a keyframe with the stream headers from
/// the hub's caps, then pass every tag through. Stops when `stop` is set or the pipeline goes.
fn spawn_feeder(
    hub: Arc<FlvHub>,
    src: gst_app::AppSrc,
    name: &str,
) -> Result<(Arc<std::sync::atomic::AtomicBool>, JoinHandle<()>), String> {
    let rx = hub.subscribe();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let mut joined = false;
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                let Ok(buf) = rx.recv_timeout(Duration::from_millis(200)) else {
                    continue;
                };
                if !joined {
                    let key = buf.map_readable().is_ok_and(|m| is_flv_keyframe(&m));
                    let Some(caps) = hub.caps().filter(|_| key) else {
                        continue;
                    };
                    src.set_caps(Some(&caps));
                    joined = true;
                }
                if src.push_buffer(buf).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| format!("feeder thread: {e}"))?;
    Ok((stop, thread))
}

/// Feed a stream encoder's encoded video and audio into a recording's two `appsrc`s. Starts on
/// a video keyframe, drops audio from before it, and shifts timestamps so the file starts at 0.
type Feeder = (Arc<std::sync::atomic::AtomicBool>, JoinHandle<()>);

/// Push the program from `feed` into an encoder's `appsrc` as frames arrive, at most `fps` a
/// second (an encode never runs faster than it needs: frames past that are only repeats).
fn spawn_program_feeder(
    feed: Arc<crate::frames::ProgramFeed>,
    src: gst_app::AppSrc,
    fps: u32,
) -> Result<Feeder, String> {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    // Frames are paced on the encode's grid: at most one per frame period, the one nearest
    // its start, so jitter in when frames were drawn never costs one.
    let period = 1e9 / f64::from(fps.max(1));
    let thread = std::thread::Builder::new()
        .name("cw-encode-feed".into())
        .spawn(move || {
            // Frames carry the time they were rendered; the encoders get them at that time,
            // shifted once onto this pipeline's running time.
            let (mut seen, mut caps, mut last, mut shift): (
                u64,
                Option<gst::Caps>,
                Option<i64>,
                Option<i128>,
            ) = (0, None, None, None);
            let mut origin: Option<gst::ClockTime> = None;
            let debug = std::env::var_os("CW_DEBUG_PUSHER").is_some();
            let (mut got, mut missed, mut paced, mut pushed, mut window) =
                (0u64, 0u64, 0u64, 0u64, Instant::now());
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                if debug && window.elapsed() >= Duration::from_secs(3) {
                    eprintln!(
                        "encode feed: {got} frames, {missed} missed, {paced} over the rate, {pushed} pushed in {:?}",
                        window.elapsed()
                    );
                    (got, missed, paced, pushed, window) = (0, 0, 0, 0, Instant::now());
                }
                let Some((n, sample)) = feed.next_after(seen, Duration::from_millis(250)) else {
                    continue;
                };
                got += 1;
                missed += n.saturating_sub(seen + 1);
                seen = n;
                let (Some(mut buf), Some(c)) = (sample.buffer_owned(), sample.caps_owned()) else {
                    continue;
                };
                let Some(at) = buf.pts() else { continue };
                let origin = *origin.get_or_insert(at);
                let slot = ((at.nseconds() as f64 - origin.nseconds() as f64) / period + 0.5)
                    .floor() as i64;
                if last.is_some_and(|l| slot <= l) {
                    paced += 1;
                    continue; // faster than the encode's rate, or out of order
                }
                if shift.is_none() {
                    let Some(now) = src.current_running_time() else {
                        continue; // not running yet
                    };
                    shift = Some(i128::from(now.nseconds()) - i128::from(at.nseconds()));
                }
                let pts = i128::from(at.nseconds()) + shift.unwrap_or(0);
                buf.make_mut()
                    .set_pts(gst::ClockTime::from_nseconds(pts.max(0) as u64));
                if caps.as_ref() != Some(&c) {
                    src.set_caps(Some(&c));
                    caps = Some(c);
                }
                last = Some(slot);
                pushed += 1;
                if src.push_buffer(buf).is_err() {
                    break; // the pipeline is stopping
                }
            }
        })
        .map_err(|e| format!("encoder feed thread: {e}"))?;
    Ok((stop, thread))
}

fn stop_feeder(f: &mut Option<Feeder>) {
    if let Some((stop, thread)) = f.take() {
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = thread.join();
    }
}

fn spawn_es_feeder(
    video: Arc<FlvHub>,
    audio: Arc<FlvHub>,
    vsrc: gst_app::AppSrc,
    asrc: gst_app::AppSrc,
) -> Result<(Arc<std::sync::atomic::AtomicBool>, JoinHandle<()>), String> {
    let (vrx, arx) = (video.subscribe(), audio.subscribe());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::Builder::new()
        .name("cw-recording".into())
        .spawn(move || {
            let mut start: Option<gst::ClockTime> = None;
            let shift = |mut buf: gst::Buffer, by: gst::ClockTime| {
                let b = buf.make_mut();
                let (pts, dts) = (b.pts(), b.dts());
                b.set_pts(pts.map(|t| t.saturating_sub(by)));
                b.set_dts(dts.map(|t| t.saturating_sub(by)));
                buf
            };
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                let mut idle = true;
                while let Ok(buf) = vrx.try_recv() {
                    idle = false;
                    let s = match start {
                        Some(s) => s,
                        None => {
                            if buf.flags().contains(gst::BufferFlags::DELTA_UNIT) {
                                continue;
                            }
                            let (Some(vc), Some(ac), Some(t)) =
                                (video.caps(), audio.caps(), buf.dts_or_pts())
                            else {
                                continue;
                            };
                            vsrc.set_caps(Some(&vc));
                            asrc.set_caps(Some(&ac));
                            *start.insert(t)
                        }
                    };
                    if vsrc.push_buffer(shift(buf, s)).is_err() {
                        return;
                    }
                }
                while let Ok(buf) = arx.try_recv() {
                    idle = false;
                    let Some(s) = start else { continue };
                    if buf.pts().is_none_or(|p| p < s) {
                        continue;
                    }
                    if asrc.push_buffer(shift(buf, s)).is_err() {
                        return;
                    }
                }
                if idle {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        })
        .map_err(|e| format!("feeder thread: {e}"))?;
    Ok((stop, thread))
}

/// A buffer's timestamps as running time. Video and audio arrive on different segments (the
/// video encoder starts its at 1000 h, to leave room for DTS before PTS), so their raw
/// timestamps don't compare.
fn in_running_time(sample: &gst::Sample, mut buf: gst::Buffer) -> gst::Buffer {
    let Some(seg) = sample
        .segment()
        .and_then(|s| s.downcast_ref::<gst::ClockTime>())
    else {
        return buf;
    };
    let b = buf.make_mut();
    let pts = b.pts().and_then(|t| seg.to_running_time(t));
    let dts = b.dts().and_then(|t| seg.to_running_time(t)).or(pts);
    b.set_pts(pts);
    b.set_dts(dts);
    buf
}

/// An FLV video tag carrying a keyframe: tag type 9, frame type 1 (high nibble of the first
/// video-data byte, after the 11-byte tag header).
fn is_flv_keyframe(tag: &[u8]) -> bool {
    tag.len() > 11 && tag[0] == 9 && tag[11] >> 4 == 1
}

// ---- Stream encoder ------------------------------------------------------------------------

pub struct StreamEncoderUnit {
    spec: EncoderSpec,
    canvas: (u32, u32, u32),
    caps: MediaCaps,
    hub: Arc<FlvHub>,
    /// The encoded video and audio before muxing, for a recording of this stream.
    es: (Arc<FlvHub>, Arc<FlvHub>),
    /// The program from the wgpu compositor, instead of the intervideo channel.
    feed: Option<Arc<crate::frames::ProgramFeed>>,
    feeder: Option<Feeder>,
    inner: Option<PipelineUnit>,
}

impl StreamEncoderUnit {
    pub fn new(spec: EncoderSpec, canvas: (u32, u32, u32), caps: MediaCaps) -> Self {
        Self {
            spec: at_most_canvas(spec, canvas),
            canvas,
            caps,
            hub: Arc::default(),
            es: Default::default(),
            feed: None,
            feeder: None,
            inner: None,
        }
    }

    /// Take the program from the wgpu compositor's feed at the encode's size.
    pub fn from_feeds(mut self, feeds: &crate::frames::ProgramFeeds) -> Self {
        self.feed = Some(feeds.get(self.spec.width, self.spec.height));
        self
    }

    /// The encoded video and audio before muxing, for [`RecordingUnit::from_stream`]. The same
    /// hubs survive encoder restarts.
    pub fn elementary(&self) -> (Arc<FlvHub>, Arc<FlvHub>) {
        self.es.clone()
    }

    /// What a recording of this stream needs, kept apart from the unit so a recording can be
    /// made while the encoder is already running under the supervisor.
    pub fn tap(&self) -> StreamTap {
        StreamTap {
            video: self.es.0.clone(),
            audio: self.es.1.clone(),
            codec: self.spec.codec,
        }
    }

    /// Where destinations take the stream from. The same hub survives encoder restarts.
    pub fn hub(&self) -> Arc<FlvHub> {
        self.hub.clone()
    }

    pub fn description(&self) -> String {
        // The encoded streams also go, unmuxed, to two appsinks for a recording of this stream.
        // Leaky and dropping, so a stalled recording never holds up the stream.
        let es = "queue max-size-buffers=120 max-size-bytes=0 max-size-time=0 leaky=downstream \
                  ! appsink max-buffers=8 drop=true sync=false emit-signals=false";
        format!(
            "{} ! {} ! tee name=vt vt. ! queue ! mux.video vt. ! {es} name=es-video \
             {} ! tee name=at at. ! queue ! mux.audio at. ! {es} name=es-audio \
             flvmux name=mux streamable=true latency=100000000 ! identity name=cw-tap silent=true \
             ! appsink name=flv max-buffers=64 drop=false sync=false emit-signals=false",
            program_video(&self.spec, self.canvas, self.caps, self.feed.is_some()),
            video_encoder(&self.spec, self.caps),
            program_audio()
        )
    }
}

impl Unit for StreamEncoderUnit {
    fn start(&mut self) -> Result<(), String> {
        let mut inner = PipelineUnit::new(self.description(), Duration::from_secs(3));
        inner.start()?;
        let sink = inner
            .element("flv")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .ok_or("encoder has no FLV appsink")?;
        for (name, hub) in [("es-video", &self.es.0), ("es-audio", &self.es.1)] {
            let sink = inner
                .element(name)
                .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
                .ok_or("encoder has no elementary appsink")?;
            let hub = hub.clone();
            sink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |s| {
                        if let Ok(sample) = s.pull_sample()
                            && let Some(buf) = sample.buffer_owned()
                        {
                            hub.publish(sample.caps_owned(), in_running_time(&sample, buf));
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
        }
        let hub = self.hub.clone();
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    if let Ok(sample) = s.pull_sample()
                        && let Some(buf) = sample.buffer_owned()
                    {
                        hub.publish(sample.caps_owned(), buf);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        if let Some(feed) = &self.feed {
            let src = inner
                .element("cw-video")
                .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
                .ok_or("encoder has no program appsrc")?;
            self.feeder = Some(spawn_program_feeder(feed.clone(), src, self.spec.fps)?);
        }
        self.inner = Some(inner);
        Ok(())
    }

    fn stop(&mut self) {
        stop_feeder(&mut self.feeder);
        if let Some(mut inner) = self.inner.take() {
            inner.stop();
        }
    }

    fn health(&mut self) -> UnitHealth {
        self.inner
            .as_mut()
            .map_or(UnitHealth::Failed("not running".into()), |i| i.health())
    }
}

// ---- Destination ---------------------------------------------------------------------------

/// How long a destination may go without the server taking bytes before it's stalled.
const SEND_STALL: Duration = Duration::from_secs(3);
/// How much may back up in front of the sink before it's stalled (the server stopped reading).
const BACKLOG_STALL: Duration = Duration::from_millis(1500);
/// Slack over the server's acknowledgement window before unacknowledged bytes mean a dead
/// connection: covers what's in flight while an ack is on its way.
const ACK_SLACK: u64 = 512 * 1024;

/// Whether the server has stopped acknowledging. The kernel keeps accepting writes into its
/// send buffer for seconds after a connection dies (12 s on the bench at 1.2 Mbit/s), so bytes
/// written aren't proof of delivery. RTMP servers acknowledge every window of bytes they
/// receive; more than a window outstanding means they aren't receiving. Only judged once the
/// server has acknowledged something, so a server that never sends acks isn't failed for it.
fn unacknowledged(sent: u64, acked: u64, window: u64) -> bool {
    acked > 0 && window > 0 && sent.saturating_sub(acked) > window + ACK_SLACK
}

pub struct DestinationUnit {
    location: String,
    hub: Arc<FlvHub>,
    inner: Option<PipelineUnit>,
    feeder: Option<(Arc<std::sync::atomic::AtomicBool>, JoinHandle<()>)>,
    /// (last out-bytes-total, when it last grew)
    progress: Option<(u64, Instant)>,
    /// (out-bytes-total, when) at the start of the current rate window.
    window: Option<(u64, Instant)>,
    kbps: Option<f64>,
    backlog_ms: f64,
}

/// How often a destination's bitrate is worked out.
const RATE_WINDOW: Duration = Duration::from_secs(1);

impl DestinationUnit {
    /// `location` is the full RTMP(S) URL including the stream key. It never appears in logs.
    pub fn new(location: impl Into<String>, hub: Arc<FlvHub>) -> Self {
        Self {
            location: location.into(),
            hub,
            inner: None,
            feeder: None,
            progress: None,
            window: None,
            kbps: None,
            backlog_ms: 0.0,
        }
    }

    /// Bitrate from the bytes the server has taken, over [`RATE_WINDOW`].
    fn measure(&mut self, sent: u64, now: Instant) {
        match self.window {
            Some((bytes, at)) if now.duration_since(at) >= RATE_WINDOW => {
                let secs = now.duration_since(at).as_secs_f64();
                self.kbps = Some(sent.saturating_sub(bytes) as f64 * 8.0 / 1000.0 / secs);
                self.window = Some((sent, now));
            }
            Some(_) => {}
            None => self.window = Some((sent, now)),
        }
    }

    fn description() -> &'static str {
        "appsrc name=src is-live=true format=time do-timestamp=false max-bytes=0 max-buffers=0 \
         ! queue name=backlog max-size-time=2000000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream \
         ! identity name=cw-tap silent=true ! rtmp2sink name=sink async-connect=true sync=false"
    }
}

impl Unit for DestinationUnit {
    fn start(&mut self) -> Result<(), String> {
        let location = self.location.clone();
        let mut inner = PipelineUnit::new(Self::description(), Duration::from_secs(5)).with_setup(
            Box::new(move |p: &gst::Pipeline| {
                p.by_name("sink")
                    .ok_or("no rtmp2sink")?
                    .set_property("location", &location);
                Ok(())
            }),
        );
        inner.start()?;
        let src = inner
            .element("src")
            .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
            .ok_or("destination has no appsrc")?;
        self.feeder = Some(spawn_feeder(self.hub.clone(), src, "cw-destination")?);
        self.inner = Some(inner);
        self.progress = None;
        self.window = None;
        self.kbps = None;
        Ok(())
    }

    fn stop(&mut self) {
        if let Some((stop, thread)) = self.feeder.take() {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = thread.join();
        }
        if let Some(mut inner) = self.inner.take() {
            inner.stop();
        }
    }

    fn metrics(&self) -> Vec<(&'static str, f64)> {
        let mut m = vec![("backlog_ms", self.backlog_ms.round())];
        if let Some(k) = self.kbps {
            m.push(("kbps", k.round()));
        }
        m
    }

    fn health(&mut self) -> UnitHealth {
        let Some(inner) = &mut self.inner else {
            return UnitHealth::Failed("not running".into());
        };
        let h = inner.health();
        if !matches!(h, UnitHealth::Live { .. }) {
            return h;
        }
        // A server that stops reading backs data up in front of the sink: stalled.
        let backlog = inner
            .element("backlog")
            .map(|q| q.property::<u64>("current-level-time"))
            .unwrap_or(0);
        self.backlog_ms = backlog as f64 / 1e6;
        if backlog >= BACKLOG_STALL.as_nanos() as u64 {
            return UnitHealth::Stalled;
        }
        // Live means the server is taking bytes, not just that we're queueing them.
        let stats = inner
            .element("sink")
            .and_then(|s| s.property::<Option<gst::Structure>>("stats"));
        let stat = |k: &str| stats.as_ref().and_then(|st| st.get::<u64>(k).ok());
        let sent = stat("out-bytes-total").unwrap_or(0);
        let acked = stat("out-bytes-acked").unwrap_or(0);
        let window = stats
            .as_ref()
            .and_then(|st| st.get::<u32>("in-window-ack-size").ok())
            .map_or(0, u64::from);
        if unacknowledged(sent, acked, window) {
            return UnitHealth::Stalled;
        }
        let now = Instant::now();
        self.measure(sent, now);
        match self.progress {
            Some((last, _)) if sent > last => self.progress = Some((sent, now)),
            Some((_, since)) if now.duration_since(since) >= SEND_STALL => {
                return UnitHealth::Stalled;
            }
            Some(_) => {}
            None => self.progress = Some((sent, now)),
        }
        if sent == 0 {
            // Data is queueing for the sink but nothing has gone out: still connecting (or
            // the connect is hanging, which the send stall above catches).
            return UnitHealth::Starting;
        }
        h
    }
}

impl Drop for DestinationUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---- Recording -----------------------------------------------------------------------------

pub struct RecordingUnit {
    from: RecordFrom,
    dir: PathBuf,
    inner: Option<PipelineUnit>,
    feeder: Option<Feeder>,
}

/// A stream encoder's encoded video and audio, for recordings of it. The same hubs survive
/// encoder restarts.
#[derive(Clone)]
pub struct StreamTap {
    video: Arc<FlvHub>,
    audio: Arc<FlvHub>,
    codec: Codec,
}

enum RecordFrom {
    /// Its own encode of the program.
    Encode {
        spec: EncoderSpec,
        canvas: (u32, u32, u32),
        caps: MediaCaps,
        /// The program from the wgpu compositor, instead of the intervideo channel.
        feed: Option<Arc<crate::frames::ProgramFeed>>,
    },
    /// A stream encoder's encoded video and audio, muxed as they are: no second encode.
    Stream {
        video: Arc<FlvHub>,
        audio: Arc<FlvHub>,
        codec: Codec,
    },
}

impl RecordingUnit {
    pub fn new(
        spec: EncoderSpec,
        canvas: (u32, u32, u32),
        caps: MediaCaps,
        dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            from: RecordFrom::Encode {
                spec: at_most_canvas(spec, canvas),
                canvas,
                caps,
                feed: None,
            },
            dir: dir.into(),
            inner: None,
            feeder: None,
        }
    }

    /// Take the program from the wgpu compositor's feed at the encode's size (a recording
    /// with its own encode only).
    pub fn from_feeds(mut self, feeds: &crate::frames::ProgramFeeds) -> Self {
        if let RecordFrom::Encode { spec, feed, .. } = &mut self.from {
            *feed = Some(feeds.get(spec.width, spec.height));
        }
        self
    }

    /// Record a stream encoder's output as it is. Encoding the program twice at the same
    /// settings cost the bench a third of its frames (~18 fps out on Scope Camera).
    pub fn from_stream(encoder: &StreamEncoderUnit, dir: impl Into<PathBuf>) -> Self {
        Self::from_tap(&encoder.tap(), dir)
    }

    /// [`Self::from_stream`], from the encoder's [`StreamTap`].
    pub fn from_tap(tap: &StreamTap, dir: impl Into<PathBuf>) -> Self {
        Self {
            from: RecordFrom::Stream {
                video: tap.video.clone(),
                audio: tap.audio.clone(),
                codec: tap.codec,
            },
            dir: dir.into(),
            inner: None,
            feeder: None,
        }
    }

    /// Hour-long Matroska segments named by start time (still playable if a crash cuts one off).
    /// The tap counts video frames, before the muxer.
    pub fn description(&self, started: &str) -> String {
        let location = self.dir.join(format!("castwright-{started}-%03d.mkv"));
        let sink = format!(
            "splitmuxsink name=mux muxer=matroskamux max-size-time=3600000000000 location=\"{}\"",
            location.display()
        );
        let tap = "identity name=cw-tap silent=true";
        match &self.from {
            RecordFrom::Encode {
                spec,
                canvas,
                caps,
                feed,
            } => format!(
                "{} ! {} ! {tap} ! queue ! mux.video {} ! mux.audio_0 {sink}",
                program_video(spec, *canvas, *caps, feed.is_some()),
                video_encoder(spec, *caps),
                program_audio(),
            ),
            RecordFrom::Stream { codec, .. } => {
                let parse = match codec {
                    Codec::H264 => "h264parse",
                    Codec::Hevc => "h265parse",
                };
                let src = "is-live=true format=time do-timestamp=false max-bytes=0 max-buffers=0";
                format!(
                    "appsrc name=vsrc {src} ! queue ! {parse} ! {tap} ! queue ! mux.video \
                     appsrc name=asrc {src} ! queue ! aacparse ! mux.audio_0 {sink}"
                )
            }
        }
    }
}

impl Unit for RecordingUnit {
    fn start(&mut self) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("recording folder {}: {e}", self.dir.display()))?;
        let started = time_stamp();
        let mut inner = PipelineUnit::new(self.description(&started), Duration::from_secs(5));
        inner.start()?;
        if let RecordFrom::Stream { video, audio, .. } = &self.from {
            let src = |n: &str| {
                inner
                    .element(n)
                    .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
                    .ok_or("recording has no appsrc")
            };
            self.feeder = Some(spawn_es_feeder(
                video.clone(),
                audio.clone(),
                src("vsrc")?,
                src("asrc")?,
            )?);
        }
        if let RecordFrom::Encode {
            feed: Some(feed),
            spec,
            ..
        } = &self.from
        {
            let src = inner
                .element("cw-video")
                .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
                .ok_or("recording has no program appsrc")?;
            self.feeder = Some(spawn_program_feeder(feed.clone(), src, spec.fps)?);
        }
        self.inner = Some(inner);
        Ok(())
    }

    fn stop(&mut self) {
        stop_feeder(&mut self.feeder);
        if let Some(inner) = &self.inner
            && let Some(p) = inner
                .element("mux")
                .and_then(|m| m.parent())
                .and_then(|p| p.downcast::<gst::Pipeline>().ok())
        {
            // Finish the file properly: EOS through the muxer, then stop.
            p.send_event(gst::event::Eos::new());
            let _ = p.bus().map(|b| {
                b.timed_pop_filtered(gst::ClockTime::from_seconds(5), &[gst::MessageType::Eos])
            });
        }
        if let Some(mut inner) = self.inner.take() {
            inner.stop();
        }
    }

    fn health(&mut self) -> UnitHealth {
        self.inner
            .as_mut()
            .map_or(UnitHealth::Failed("not running".into()), |i| i.health())
    }
}

impl Drop for RecordingUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Local time as `YYYYmmdd-HHMMSS` for file names.
fn time_stamp() -> String {
    std::process::Command::new("date")
        .arg("+%Y%m%d-%H%M%S")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs().to_string())
                .unwrap_or_default()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_bitrate_is_measured_over_a_window() {
        let mut d = DestinationUnit::new("rtmp://x/app/key", Arc::new(FlvHub::default()));
        assert_eq!(
            d.metrics(),
            vec![("backlog_ms", 0.0)],
            "no rate before a window"
        );
        let t0 = Instant::now();
        d.measure(1_000, t0);
        d.measure(200_000, t0 + Duration::from_millis(500));
        assert_eq!(d.kbps, None, "half a window isn't enough");
        d.measure(563_500, t0 + Duration::from_secs(1));
        // 562,500 bytes in 1 s = 4500 kbps
        assert_eq!(d.metrics()[1], ("kbps", 4500.0));
    }

    const STREAM: EncoderSpec = EncoderSpec {
        codec: Codec::H264,
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_kbps: 4500,
    };
    const VA: MediaCaps = MediaCaps {
        va: true,
        gl: true,
        dmabuf: false,
    };

    #[test]
    fn stream_encoder_encodes_once_and_muxes_flv() {
        let d = StreamEncoderUnit::new(STREAM, (1920, 1080, 60), VA).description();
        assert!(
            d.starts_with("intervideosrc channel=cw-program-video-1280x720 timeout=5000000000 ! video/x-raw,format=NV12,width=1280,height=720"),
            "takes the compositor's scaled program: {d}"
        );
        assert!(!d.contains("vapostproc"), "no scaling in the encoder: {d}");
        assert!(
            d.contains("vah264enc bitrate=4500 rate-control=cbr key-int-max=120 b-frames=0"),
            "{d}"
        );
        assert!(
            d.contains("interaudiosrc channel=cw-program-audio") && d.contains("avenc_aac"),
            "{d}"
        );
        assert!(d.contains("flvmux name=mux streamable=true"), "{d}");
    }

    #[test]
    fn a_server_that_stops_acknowledging_is_stalled() {
        const W: u64 = 2_500_000;
        assert!(!unacknowledged(1_000_000, 0, W), "no ack yet: not judged");
        assert!(
            !unacknowledged(9_000_000, 0, W),
            "a server that never acks isn't failed"
        );
        assert!(
            !unacknowledged(5_000_000, 2_500_000, W),
            "one window out: normal"
        );
        assert!(
            !unacknowledged(5_500_000, 2_500_000, W),
            "window + in flight: normal"
        );
        assert!(
            unacknowledged(5_600_000, 2_500_000, W),
            "past window + slack: dead"
        );
        assert!(
            !unacknowledged(9_000_000, 2_500_000, 0),
            "no window announced: not judged"
        );
    }

    #[test]
    fn encodes_never_outrun_the_canvas() {
        let d = StreamEncoderUnit::new(STREAM, (1920, 1080, 30), VA).description();
        assert!(d.contains("videorate ! video/x-raw,framerate=30/1"), "{d}");
        assert!(
            d.contains("key-int-max=60 "),
            "2 s keyframes at 30 fps: {d}"
        );
        let r = RecordingUnit::new(STREAM, (1920, 1080, 30), VA, "/tmp").description("t");
        assert!(r.contains("framerate=30/1"), "{r}");
        // A slower encode than the canvas is fine.
        let half = EncoderSpec { fps: 30, ..STREAM };
        let d = StreamEncoderUnit::new(half, (1920, 1080, 60), VA).description();
        assert!(d.contains("videorate ! video/x-raw,framerate=30/1"), "{d}");
    }

    #[test]
    fn software_fallback_uses_x264() {
        let d =
            StreamEncoderUnit::new(STREAM, (1920, 1080, 60), MediaCaps::default()).description();
        assert!(
            d.contains("x264enc bitrate=4500") && !d.contains("vah264enc"),
            "{d}"
        );
    }

    #[test]
    fn encoders_take_the_compositors_scaled_program() {
        // 720p from a 1080p canvas: the compositor's GPU-scaled copy, no scaling here.
        let d = StreamEncoderUnit::new(STREAM, (1920, 1080, 30), VA).description();
        assert!(
            d.starts_with("intervideosrc channel=cw-program-video-1280x720 timeout=5000000000 ! video/x-raw,format=NV12,width=1280,height=720"),
            "{d}"
        );
        assert!(
            !d.contains("vapostproc") && !d.contains("videoscale"),
            "{d}"
        );
        // At the canvas size: the program itself.
        let full = EncoderSpec {
            width: 1920,
            height: 1080,
            ..STREAM
        };
        let d = StreamEncoderUnit::new(full, (1920, 1080, 30), VA).description();
        assert!(
            d.starts_with("intervideosrc channel=cw-program-video timeout=5000000000 !"),
            "{d}"
        );
    }

    #[test]
    fn a_recording_of_the_stream_remuxes_instead_of_encoding() {
        let enc = StreamEncoderUnit::new(STREAM, (1920, 1080, 30), VA);
        let d = enc.description();
        assert!(
            d.contains("tee name=vt") && d.contains("name=es-video"),
            "{d}"
        );
        assert!(
            d.contains("tee name=at") && d.contains("name=es-audio"),
            "{d}"
        );
        let r = RecordingUnit::from_stream(&enc, "/rec").description("t");
        assert!(
            r.contains("appsrc name=vsrc") && r.contains("appsrc name=asrc"),
            "{r}"
        );
        assert!(r.contains("h264parse ! identity name=cw-tap"), "{r}");
        assert!(r.contains("aacparse ! mux.audio_0"), "{r}");
        assert!(!r.contains("flvdemux"), "{r}");
        assert!(r.contains("location=\"/rec/castwright-t-%03d.mkv\""), "{r}");
        for encode in ["intervideosrc", "vah264enc", "x264enc", "avenc_aac"] {
            assert!(!r.contains(encode), "no second encode ({encode}): {r}");
        }
    }

    #[test]
    fn recording_is_hevc_in_hourly_mkv() {
        let spec = EncoderSpec {
            codec: Codec::Hevc,
            width: 1920,
            height: 1080,
            fps: 30,
            bitrate_kbps: 12000,
        };
        let d =
            RecordingUnit::new(spec, (1920, 1080, 60), VA, "/rec").description("20261201-180000");
        assert!(d.contains("vah265enc bitrate=12000"), "{d}");
        assert!(
            d.contains("splitmuxsink name=mux muxer=matroskamux max-size-time=3600000000000"),
            "{d}"
        );
        assert!(
            d.contains("location=\"/rec/castwright-20261201-180000-%03d.mkv\""),
            "{d}"
        );
        assert!(
            d.contains("framerate=30/1"),
            "recorded at its own rate: {d}"
        );
    }

    #[test]
    fn flv_keyframes_are_recognised() {
        let mut tag = vec![9u8, 0, 0, 10, 0, 0, 0, 0, 0, 0, 0, 0x17, 0];
        assert!(is_flv_keyframe(&tag));
        tag[11] = 0x27; // inter frame
        assert!(!is_flv_keyframe(&tag));
        tag[0] = 8; // audio
        tag[11] = 0x17;
        assert!(!is_flv_keyframe(&tag));
    }

    #[test]
    fn the_stream_key_is_set_as_a_property_not_in_the_description() {
        assert!(!DestinationUnit::description().contains("location"));
    }

    #[test]
    fn destinations_send_without_clock_sync() {
        // A rejoining destination's FLV timestamps are already far along; with sync it would
        // wait for the clock to catch up and send nothing.
        assert!(
            DestinationUnit::description()
                .contains("rtmp2sink name=sink async-connect=true sync=false")
        );
        assert!(DestinationUnit::description().contains("queue name=backlog"));
    }
}
