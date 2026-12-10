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
use std::sync::atomic::{AtomicU64, Ordering};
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

/// The program at the encoder's size, from the compositor's feed (see `spawn_program_feeder`):
/// scaled on the GPU, and with VA the DMA-BUFs go into the VA encoder as they are. Caps come
/// with the first frame. When the encoder falls behind, the `appsrc` and the queue drop
/// frames; [`EncodeLag`] counts them.
fn program_video() -> &'static str {
    "appsrc name=cw-video is-live=true format=time do-timestamp=false max-buffers=2 \
     leaky-type=downstream block=false ! queue name=cw-video-q max-size-buffers=2 leaky=downstream"
}

/// Frames skipped because an encoder fell behind, as OBS counts "encoding lag": the frames
/// pushed toward the encoder that never reached it. Kept across restarts of the unit.
#[derive(Default)]
pub struct EncodeLag {
    /// Frames pushed into the current pipeline's `appsrc`.
    pushed: AtomicU64,
    /// Frames that left its queue for the encoder.
    passed: AtomicU64,
    /// Frames pushed into, and skipped by, earlier pipelines.
    pushed_before: AtomicU64,
    skipped_before: AtomicU64,
}

impl EncodeLag {
    fn push(&self) {
        self.pushed.fetch_add(1, Ordering::Relaxed);
    }

    /// Count the frames leaving `cw-video-q` for the encoder.
    fn watch(self: &Arc<Self>, inner: &PipelineUnit) {
        let Some(pad) = inner
            .element("cw-video-q")
            .and_then(|q| q.static_pad("src"))
        else {
            return;
        };
        let lag = self.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            lag.passed.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
    }

    /// Frames waiting in front of the encoder right now.
    fn queued(inner: Option<&PipelineUnit>) -> u64 {
        let element = |name: &str| inner.and_then(|i| i.element(name));
        // appsrc's level is a guint64, the queue's a guint.
        let src = element("cw-video").map_or(0, |e| e.property::<u64>("current-level-buffers"));
        let queue = element("cw-video-q")
            .map_or(0, |e| u64::from(e.property::<u32>("current-level-buffers")));
        src + queue
    }

    /// (frames pushed, frames skipped) so far, with `queued` frames still on their way.
    pub fn counts(&self, queued: u64) -> (u64, u64) {
        let pushed = self.pushed.load(Ordering::Relaxed);
        let passed = self.passed.load(Ordering::Relaxed);
        let skipped = pushed.saturating_sub(passed).saturating_sub(queued);
        (
            self.pushed_before.load(Ordering::Relaxed) + pushed,
            self.skipped_before.load(Ordering::Relaxed) + skipped,
        )
    }

    /// The pipeline is gone: what it never passed on was skipped, and the next starts empty.
    fn restart(&self) {
        let pushed = self.pushed.swap(0, Ordering::Relaxed);
        let passed = self.passed.swap(0, Ordering::Relaxed);
        self.pushed_before.fetch_add(pushed, Ordering::Relaxed);
        self.skipped_before
            .fetch_add(pushed.saturating_sub(passed), Ordering::Relaxed);
    }
}

/// The encoder element an encode uses: this OS's hardware encoder when [`MediaCaps`] found
/// its encode block, else software ([`crate::elements`]).
pub fn encoder_element(codec: Codec, caps: MediaCaps) -> &'static str {
    crate::elements::video_encoder(codec, caps).0
}

fn program_audio() -> String {
    format!(
        "interaudiosrc channel={PROGRAM_AUDIO_CHANNEL} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 \
         ! {} bitrate=160000 ! aacparse ! queue max-size-time=1000000000",
        crate::elements::current().aac
    )
}

fn video_encoder(spec: &EncoderSpec, caps: MediaCaps) -> String {
    video_encoder_on(spec, caps, crate::elements::Host::CURRENT)
}

/// The encoder part of an encode's pipeline on `host` (#364 tunes Intel Macs).
fn video_encoder_on(spec: &EncoderSpec, caps: MediaCaps, host: crate::elements::Host) -> String {
    use crate::elements::{Accel, Host};
    let gop = spec.fps * 2; // 2 s keyframes: what Twitch and YouTube ask for
    let kbps = spec.bitrate_kbps;
    let (enc, accel) = crate::elements::video_encoder(spec.codec, caps);
    let parse = match spec.codec {
        Codec::H264 => "h264parse",
        Codec::Hevc => "h265parse",
    };
    match (accel, spec.codec) {
        // b-frames=0: Phase 0 R5a measured 720p60 at ~100 fps on Vega 8 without them.
        (Some(Accel::Va), Codec::H264) => {
            format!("{enc} bitrate={kbps} rate-control=cbr key-int-max={gop} b-frames=0 ! {parse}")
        }
        (Some(Accel::Va), Codec::Hevc) => {
            format!("{enc} bitrate={kbps} rate-control=cbr key-int-max={gop} ! {parse}")
        }
        // Real-time, no B-frames (live ingest), keyframes on the same 2 s.
        (Some(Accel::VideoToolbox), _) if host == Host::IntelMac => {
            // Intel's VideoToolbox has no CBR, and its average-bitrate mode overshoots on
            // busy scenes. Peaks are held to 1.25× the target over each second, so the
            // uplink and the ingest buffer never see a burst (R5b, #364).
            let peak = kbps.saturating_mul(5) / 4;
            format!(
                "videoconvert ! {enc} bitrate={kbps} realtime=true allow-frame-reordering=false \
                 max-keyframe-interval={gop} data-rate-limits=\"{peak},1\" ! {parse}"
            )
        }
        (Some(Accel::VideoToolbox), _) => format!(
            "videoconvert ! {enc} bitrate={kbps} realtime=true allow-frame-reordering=false \
             max-keyframe-interval={gop} ! {parse}"
        ),
        // Software on an Intel Mac: the fastest presets that still look like video, so the
        // CPU keeps room for capture and the compositor.
        (None, Codec::H264) if host == Host::IntelMac => format!(
            "videoconvert ! {enc} bitrate={kbps} tune=zerolatency speed-preset=superfast key-int-max={gop} ! {parse}"
        ),
        (None, Codec::Hevc) if host == Host::IntelMac => format!(
            "videoconvert ! {enc} bitrate={kbps} speed-preset=ultrafast key-int-max={gop} ! {parse}"
        ),
        (None, Codec::H264) => format!(
            "videoconvert ! {enc} bitrate={kbps} tune=zerolatency speed-preset=veryfast key-int-max={gop} ! {parse}"
        ),
        (None, Codec::Hevc) => format!(
            "videoconvert ! {enc} bitrate={kbps} speed-preset=veryfast key-int-max={gop} ! {parse}"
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
    /// The next video tag's number (see [`Self::publish_flv`]).
    video_seq: AtomicU64,
}

/// Whether an FLV buffer is a video tag (not the file header, an audio or a script tag).
fn is_flv_video(buf: &gst::BufferRef) -> bool {
    !buf.flags().contains(gst::BufferFlags::HEADER)
        && buf.map_readable().is_ok_and(|m| m.first() == Some(&9))
}

impl FlvHub {
    /// Publish a muxed FLV tag. Video tags are numbered in their `offset`, so a destination
    /// can count the ones it never sent (dropped here or in its backlog) from the gaps.
    fn publish_flv(&self, caps: Option<gst::Caps>, mut buffer: gst::Buffer) {
        if is_flv_video(&buffer) {
            let n = self.video_seq.fetch_add(1, Ordering::Relaxed);
            buffer.make_mut().set_offset(n);
        }
        self.publish(caps, buffer);
    }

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
    lag: Arc<EncodeLag>,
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
                lag.push();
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
    caps: MediaCaps,
    hub: Arc<FlvHub>,
    /// The encoded video and audio before muxing, for a recording of this stream.
    es: (Arc<FlvHub>, Arc<FlvHub>),
    /// The program from the compositor, at the encode's size.
    feed: Arc<crate::frames::ProgramFeed>,
    feeder: Option<Feeder>,
    inner: Option<PipelineUnit>,
    lag: Arc<EncodeLag>,
    /// Frames on their way to the encoder at the last poll.
    queued: u64,
}

impl StreamEncoderUnit {
    /// An encode of the program, taken from `feeds` at the encode's size.
    pub fn new(
        spec: EncoderSpec,
        canvas: (u32, u32, u32),
        caps: MediaCaps,
        feeds: &crate::frames::ProgramFeeds,
    ) -> Self {
        let spec = at_most_canvas(spec, canvas);
        Self {
            feed: feeds.get(spec.width, spec.height),
            spec,
            caps,
            hub: Arc::default(),
            es: Default::default(),
            feeder: None,
            inner: None,
            lag: Arc::default(),
            queued: 0,
        }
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
            program_video(),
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
                        hub.publish_flv(sample.caps_owned(), buf);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let src = inner
            .element("cw-video")
            .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
            .ok_or("encoder has no program appsrc")?;
        self.lag.watch(&inner);
        self.feeder = Some(spawn_program_feeder(
            self.feed.clone(),
            src,
            self.spec.fps,
            self.lag.clone(),
        )?);
        self.inner = Some(inner);
        Ok(())
    }

    fn stop(&mut self) {
        stop_feeder(&mut self.feeder);
        if let Some(mut inner) = self.inner.take() {
            inner.stop();
            self.lag.restart();
        }
        self.queued = 0;
    }

    fn health(&mut self) -> UnitHealth {
        self.queued = EncodeLag::queued(self.inner.as_ref());
        self.inner
            .as_mut()
            .map_or(UnitHealth::Failed("not running".into()), |i| i.health())
    }

    /// `frames_in`: frames pushed toward the encoder; `frames_skipped`: those it fell too far
    /// behind to take. Both count from the unit's creation.
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        let (pushed, skipped) = self.lag.counts(self.queued);
        vec![
            ("frames_in", pushed as f64),
            ("frames_skipped", skipped as f64),
        ]
    }

    fn labels(&self) -> Vec<(&'static str, String)> {
        vec![(
            "encoder",
            encoder_element(self.spec.codec, self.caps).to_string(),
        )]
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
    /// Bytes the server took over earlier connections, and over this one so far.
    bytes_before: u64,
    bytes_now: u64,
    /// Video frames sent and dropped, from the hub's numbering. Kept across reconnects, so
    /// frames missed while reconnecting count as dropped.
    frames: Arc<Mutex<FrameCount>>,
}

/// Video frames that reached a destination's sink, and the ones that never did: the hub
/// numbers each video tag, so a gap is frames dropped on the way (a full channel at the hub,
/// or the backlog queue leaking while the network was slow).
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct FrameCount {
    last: Option<u64>,
    pub sent: u64,
    pub dropped: u64,
}

impl FrameCount {
    pub fn saw(&mut self, n: u64) {
        match self.last {
            Some(l) if n <= l => return, // never happens: the hub only counts up
            Some(l) => self.dropped += n - l - 1,
            None => {}
        }
        self.last = Some(n);
        self.sent += 1;
    }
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
            bytes_before: 0,
            bytes_now: 0,
            frames: Arc::default(),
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
        // Video tags as they reach the sink: what went out, and the gaps.
        if let Some(pad) = inner.element("sink").and_then(|s| s.static_pad("sink")) {
            let frames = self.frames.clone();
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(buf) = info.buffer()
                    && is_flv_video(buf)
                {
                    frames.lock().unwrap().saw(buf.offset());
                }
                gst::PadProbeReturn::Ok
            });
        }
        self.feeder = Some(spawn_feeder(self.hub.clone(), src, "cw-destination")?);
        self.inner = Some(inner);
        self.progress = None;
        self.window = None;
        self.kbps = None;
        self.bytes_before += std::mem::take(&mut self.bytes_now);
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

    /// `kbps` over the last second and `backlog_ms`; `bytes_sent`, `frames_sent` and
    /// `frames_dropped` count from the unit's creation, across reconnects.
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        let mut m = vec![("backlog_ms", self.backlog_ms.round())];
        if let Some(k) = self.kbps {
            m.push(("kbps", k.round()));
        }
        let f = *self.frames.lock().unwrap();
        m.push(("bytes_sent", (self.bytes_before + self.bytes_now) as f64));
        m.push(("frames_sent", f.sent as f64));
        m.push(("frames_dropped", f.dropped as f64));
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
        self.bytes_now = self.bytes_now.max(sent);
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

// ---- SRT out -------------------------------------------------------------------------------

/// How long one connection attempt gets before the SRT branch is torn down and built again:
/// longer than SRT's own 3 s connect timeout, so a slow handshake to a far relay finishes.
const SRT_ATTEMPT: Duration = Duration::from_secs(4);
/// How long the byte count may stand still before the link counts as gone. A program
/// always has bytes to send (audio alone is ~25 packets a second), so a second is plenty.
const SRT_IDLE: Duration = Duration::from_secs(2);
/// The longest wait between rebuilds while the relay stays away.
const SRT_ATTEMPT_MAX: Duration = Duration::from_secs(15);
/// The SRT latency a URI that doesn't set one gets: room for retransmits over a home uplink.
pub const SRT_DEFAULT_LATENCY_MS: i32 = 1000;

/// An SRT caller URI: `mode=caller` unless the URI picks a mode. The passphrase never goes
/// in here: it's set as a property.
pub fn srt_caller_uri(uri: &str) -> String {
    if uri.contains("mode=") {
        return uri.to_string();
    }
    let sep = if uri.contains('?') { '&' } else { '?' };
    format!("{uri}{sep}mode=caller")
}

/// SRT to a relay (#365, the Venue rig): a stream encoder's video and audio, remuxed into
/// MPEG-TS as they are (no second encode) and sent by an SRT caller.
///
/// The program never waits on it: the encoder's hubs drop what a slow output doesn't take,
/// and a backlog queue in front of `srtsink` leaks.
///
/// Reconnecting is this unit's job, not `srtsink`'s: its `auto-reconnect` only retries after a
/// write fails, and on GStreamer 1.24 (Ubuntu 24.04) a caller whose first connect was refused
/// never tried again. While there's no link, the unit tears the SRT branch down and builds it
/// again, [`SRT_ATTEMPT`] after the last attempt, doubling to [`SRT_ATTEMPT_MAX`], for as long
/// as the show runs. It says why in its `waiting` label, and stays `Starting` (not failed) so
/// the supervisor never gives up on the relay. Pipeline errors still fail it.
pub struct SrtOutputUnit {
    uri: String,
    passphrase: Option<String>,
    video: Arc<FlvHub>,
    audio: Arc<FlvHub>,
    codec: Codec,
    inner: Option<PipelineUnit>,
    feeder: Option<Feeder>,
    /// When the current attempt started, how long until the next, and since when there's
    /// been no link (None while connected).
    attempt_at: Option<Instant>,
    attempt_wait: Duration,
    down_since: Option<Instant>,
    /// When the byte count last grew.
    moved_at: Option<Instant>,
    reconnects: u64,
    waiting: Option<String>,
    window: Option<(u64, Instant)>,
    kbps: Option<f64>,
    rtt_ms: Option<f64>,
    bytes_before: u64,
    bytes_now: u64,
}

impl SrtOutputUnit {
    /// `uri` is `srt://host:port[?…]`; `passphrase` encrypts the stream (AES, from the
    /// keyring). Neither appears in logs or the pipeline description.
    pub fn new(uri: &str, passphrase: Option<String>, tap: &StreamTap) -> Self {
        Self {
            uri: srt_caller_uri(uri),
            passphrase,
            video: tap.video.clone(),
            audio: tap.audio.clone(),
            codec: tap.codec,
            inner: None,
            feeder: None,
            attempt_at: None,
            attempt_wait: SRT_ATTEMPT,
            down_since: None,
            moved_at: None,
            reconnects: 0,
            waiting: None,
            window: None,
            kbps: None,
            rtt_ms: None,
            bytes_before: 0,
            bytes_now: 0,
        }
    }

    pub fn description(&self) -> String {
        let parse = match self.codec {
            Codec::H264 => "h264parse",
            Codec::Hevc => "h265parse",
        };
        let src = "is-live=true format=time do-timestamp=false max-bytes=0 max-buffers=0";
        // Parameter sets before every keyframe: a relay or player joining mid-stream can
        // start at the next one.
        format!(
            "appsrc name=vsrc {src} ! queue ! {parse} config-interval=-1 \
             ! identity name=cw-tap silent=true ! queue ! mux. \
             appsrc name=asrc {src} ! queue ! aacparse ! queue ! mux. \
             mpegtsmux name=mux alignment=7 \
             ! queue name=backlog max-size-time=2000000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream \
             ! srtsink name=sink wait-for-connection=false auto-reconnect=true sync=false async=false"
        )
    }

    /// (connected, bytes sent, round trip ms) from `srtsink`'s stats.
    fn stats(&self) -> (u64, Option<f64>) {
        let Some(st) = self
            .inner
            .as_ref()
            .and_then(|i| i.element("sink"))
            .and_then(|s| s.property::<Option<gst::Structure>>("stats"))
        else {
            return (0, None);
        };
        let num = |k: &str| {
            st.get::<u64>(k)
                .ok()
                .or_else(|| st.get::<i64>(k).ok().map(|v| v.max(0) as u64))
        };
        let bytes = num("bytes-sent-total")
            .or_else(|| num("bytes-sent"))
            .unwrap_or(0);
        let rtt = st.get::<f64>("rtt-ms").ok();
        (bytes, rtt)
    }
}

impl SrtOutputUnit {
    /// Build and play the SRT branch: a fresh `srtsink`, so a fresh connect.
    fn build(&mut self) -> Result<(), String> {
        let (uri, passphrase) = (self.uri.clone(), self.passphrase.clone());
        let mut inner = PipelineUnit::new(self.description(), Duration::from_secs(5)).with_setup(
            Box::new(move |p: &gst::Pipeline| {
                let sink = p.by_name("sink").ok_or("no srtsink")?;
                // Before the URI, so a `latency=` in the URI wins.
                sink.set_property("latency", SRT_DEFAULT_LATENCY_MS);
                sink.set_property("uri", &uri);
                if let Some(pass) = &passphrase {
                    sink.set_property("passphrase", pass);
                }
                Ok(())
            }),
        );
        inner.start()?;
        let src = |n: &str| {
            inner
                .element(n)
                .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
                .ok_or("SRT output has no appsrc")
        };
        self.feeder = Some(spawn_es_feeder(
            self.video.clone(),
            self.audio.clone(),
            src("vsrc")?,
            src("asrc")?,
        )?);
        self.inner = Some(inner);
        self.bytes_before += std::mem::take(&mut self.bytes_now);
        self.attempt_at = Some(Instant::now());
        self.moved_at = None;
        self.window = None;
        self.kbps = None;
        self.rtt_ms = None;
        Ok(())
    }

    fn teardown(&mut self) {
        stop_feeder(&mut self.feeder);
        if let Some(mut inner) = self.inner.take() {
            inner.stop();
        }
    }
}

impl Unit for SrtOutputUnit {
    fn start(&mut self) -> Result<(), String> {
        self.teardown();
        self.attempt_wait = SRT_ATTEMPT;
        self.down_since = Some(Instant::now());
        self.waiting = None;
        self.build()
    }

    fn stop(&mut self) {
        self.teardown();
    }

    fn health(&mut self) -> UnitHealth {
        let Some(inner) = &mut self.inner else {
            return UnitHealth::Failed("not running".into());
        };
        let h = inner.health();
        if let UnitHealth::Failed(_) = h {
            return h;
        }
        // Linked means bytes are leaving: which stats fields a caller reports, and when,
        // differs between GStreamer releases (1.24 and 1.28 disagree), but the byte count
        // only grows while the peer takes them.
        let (bytes, rtt) = self.stats();
        let now = Instant::now();
        if bytes > self.bytes_now {
            self.moved_at = Some(now);
        }
        let connected = self
            .moved_at
            .is_some_and(|at| now.duration_since(at) < SRT_IDLE);
        self.bytes_now = self.bytes_now.max(bytes);
        self.rtt_ms = rtt;
        match self.window {
            Some((b, at)) if now.duration_since(at) >= RATE_WINDOW => {
                let secs = now.duration_since(at).as_secs_f64();
                self.kbps = Some(self.bytes_now.saturating_sub(b) as f64 * 8.0 / 1000.0 / secs);
                self.window = Some((self.bytes_now, now));
            }
            Some(_) => {}
            None => self.window = Some((self.bytes_now, now)),
        }
        if connected {
            self.down_since = None;
            self.waiting = None;
            self.attempt_wait = SRT_ATTEMPT;
            return h;
        }
        let down = *self.down_since.get_or_insert(now);
        let to = crate::srt::host_port(&self.uri)
            .map_or_else(|| "the relay".to_string(), |(h, p)| format!("{h}:{p}"));
        self.waiting = Some(format!(
            "not connected to {to} for {} s (is the relay up, and the port open?)",
            now.duration_since(down).as_secs()
        ));
        if self
            .attempt_at
            .is_none_or(|at| now.duration_since(at) >= self.attempt_wait)
        {
            // A fresh srtsink, so a fresh connect.
            self.teardown();
            if let Err(e) = self.build() {
                return UnitHealth::Failed(e);
            }
            self.reconnects += 1;
            self.attempt_wait = (self.attempt_wait * 2).min(SRT_ATTEMPT_MAX);
        }
        UnitHealth::Starting
    }

    /// `kbps` over the last second, `rtt_ms` while connected, and `bytes_sent` and
    /// `reconnects` from the unit's creation.
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        let mut m = vec![
            ("bytes_sent", (self.bytes_before + self.bytes_now) as f64),
            ("reconnects", self.reconnects as f64),
        ];
        if let Some(k) = self.kbps {
            m.push(("kbps", k.round()));
        }
        if let Some(r) = self.rtt_ms {
            m.push(("rtt_ms", (r * 10.0).round() / 10.0));
        }
        m
    }

    /// `waiting`: why there's no link, while there isn't one.
    fn labels(&self) -> Vec<(&'static str, String)> {
        self.waiting
            .iter()
            .map(|w| ("waiting", w.clone()))
            .collect()
    }
}

impl Drop for SrtOutputUnit {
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
    lag: Arc<EncodeLag>,
    queued: u64,
    /// The current recording's file name prefix, `castwright-<started>-`.
    prefix: Option<String>,
    /// Bytes in earlier recordings' files, and in the current one's.
    bytes_before: u64,
    bytes_now: u64,
    /// (bytes, when) at the start of the current rate window.
    window: Option<(u64, Instant)>,
    kbps: Option<f64>,
    disk_free: Option<u64>,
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
        caps: MediaCaps,
        /// The program from the compositor, at the encode's size.
        feed: Arc<crate::frames::ProgramFeed>,
    },
    /// A stream encoder's encoded video and audio, muxed as they are: no second encode.
    Stream {
        video: Arc<FlvHub>,
        audio: Arc<FlvHub>,
        codec: Codec,
    },
}

impl RecordingUnit {
    /// A recording with its own encode of the program, taken from `feeds` at the encode's size.
    pub fn new(
        spec: EncoderSpec,
        canvas: (u32, u32, u32),
        caps: MediaCaps,
        feeds: &crate::frames::ProgramFeeds,
        dir: impl Into<PathBuf>,
    ) -> Self {
        let spec = at_most_canvas(spec, canvas);
        Self::with(
            RecordFrom::Encode {
                feed: feeds.get(spec.width, spec.height),
                spec,
                caps,
            },
            dir.into(),
        )
    }

    /// Record a stream encoder's output as it is. Encoding the program twice at the same
    /// settings cost the bench a third of its frames (~18 fps out on Scope Camera).
    pub fn from_stream(encoder: &StreamEncoderUnit, dir: impl Into<PathBuf>) -> Self {
        Self::from_tap(&encoder.tap(), dir)
    }

    /// [`Self::from_stream`], from the encoder's [`StreamTap`].
    pub fn from_tap(tap: &StreamTap, dir: impl Into<PathBuf>) -> Self {
        Self::with(
            RecordFrom::Stream {
                video: tap.video.clone(),
                audio: tap.audio.clone(),
                codec: tap.codec,
            },
            dir.into(),
        )
    }

    fn with(from: RecordFrom, dir: PathBuf) -> Self {
        Self {
            from,
            dir,
            inner: None,
            feeder: None,
            lag: Arc::default(),
            queued: 0,
            prefix: None,
            bytes_before: 0,
            bytes_now: 0,
            window: None,
            kbps: None,
            disk_free: None,
        }
    }

    /// Bytes in the current recording's files so far.
    fn written(&self) -> u64 {
        let Some(prefix) = &self.prefix else { return 0 };
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        entries
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(prefix.as_str()))
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum()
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
            RecordFrom::Encode { spec, caps, .. } => format!(
                "{} ! {} ! {tap} ! queue ! mux.video {} ! mux.audio_0 {sink}",
                program_video(),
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
        self.bytes_before += std::mem::take(&mut self.bytes_now);
        self.prefix = Some(format!("castwright-{started}-"));
        self.window = None;
        self.kbps = None;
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
        if let RecordFrom::Encode { feed, spec, .. } = &self.from {
            let src = inner
                .element("cw-video")
                .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
                .ok_or("recording has no program appsrc")?;
            self.lag.watch(&inner);
            self.feeder = Some(spawn_program_feeder(
                feed.clone(),
                src,
                spec.fps,
                self.lag.clone(),
            )?);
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
            self.lag.restart();
        }
        self.queued = 0;
    }

    fn health(&mut self) -> UnitHealth {
        self.queued = EncodeLag::queued(self.inner.as_ref());
        let now = Instant::now();
        self.bytes_now = self.bytes_now.max(self.written());
        match self.window {
            Some((bytes, at)) if now.duration_since(at) >= RATE_WINDOW => {
                let secs = now.duration_since(at).as_secs_f64();
                self.kbps = Some(self.bytes_now.saturating_sub(bytes) as f64 * 8.0 / 1000.0 / secs);
                self.window = Some((self.bytes_now, now));
            }
            Some(_) => {}
            None => self.window = Some((self.bytes_now, now)),
        }
        self.disk_free = disk_free_bytes(&self.dir);
        self.inner
            .as_mut()
            .map_or(UnitHealth::Failed("not running".into()), |i| i.health())
    }

    /// `bytes_written` (from the unit's creation), `kbps` over the last second, the free
    /// space where it records, and, with its own encode, `frames_in` and `frames_skipped`.
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        let mut m = vec![("bytes_written", (self.bytes_before + self.bytes_now) as f64)];
        if let Some(k) = self.kbps {
            m.push(("kbps", k.round()));
        }
        if let Some(free) = self.disk_free {
            m.push(("disk_free_mib", (free >> 20) as f64));
        }
        if matches!(self.from, RecordFrom::Encode { .. }) {
            let (pushed, skipped) = self.lag.counts(self.queued);
            m.push(("frames_in", pushed as f64));
            m.push(("frames_skipped", skipped as f64));
        }
        m
    }

    fn labels(&self) -> Vec<(&'static str, String)> {
        match &self.from {
            RecordFrom::Encode { spec, caps, .. } => {
                vec![("encoder", encoder_element(spec.codec, *caps).to_string())]
            }
            RecordFrom::Stream { .. } => Vec::new(),
        }
    }
}

/// Free space for an unprivileged writer on the file system holding `dir`.
#[cfg(unix)]
fn disk_free_bytes(dir: &std::path::Path) -> Option<u64> {
    let st = rustix::fs::statvfs(dir).ok()?;
    Some(st.f_bavail.saturating_mul(st.f_frsize))
}

#[cfg(not(unix))]
fn disk_free_bytes(_dir: &std::path::Path) -> Option<u64> {
    None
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

    fn tag(kind: u8) -> gst::Buffer {
        gst::Buffer::from_slice(vec![kind, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0x17])
    }

    #[test]
    fn the_hub_numbers_video_tags_and_a_full_channel_shows_as_a_gap() {
        gst::init().unwrap();
        let hub = FlvHub::default();
        let rx = hub.subscribe();
        let mut header = gst::Buffer::from_slice(b"FLV\x01\x05".to_vec());
        header
            .get_mut()
            .unwrap()
            .set_flags(gst::BufferFlags::HEADER);
        hub.publish_flv(None, header);
        // More video than the channel holds, with an audio tag between each.
        for _ in 0..700 {
            hub.publish_flv(None, tag(9));
            hub.publish_flv(None, tag(8));
        }
        let mut count = FrameCount::default();
        let mut audio = 0;
        while let Ok(b) = rx.try_recv() {
            if is_flv_video(&b) {
                count.saw(b.offset());
            } else if b.map_readable().unwrap()[0] == 8 {
                audio += 1;
            }
        }
        // The channel took the first 600 tags: the header, then video and audio by turns.
        assert_eq!((count.sent, audio), (300, 299));
        // The other 400 video tags never reached it: the next one that does shows the gap.
        hub.publish_flv(None, tag(9));
        count.saw(rx.try_recv().unwrap().offset());
        assert_eq!((count.sent, count.dropped), (301, 400));
    }

    #[test]
    fn frame_counts_find_gaps_and_ignore_repeats() {
        let mut c = FrameCount::default();
        for n in [5, 6, 7, 10, 10, 11] {
            c.saw(n);
        }
        assert_eq!((c.sent, c.dropped), (5, 2));
    }

    #[test]
    fn encode_lag_counts_what_never_reached_the_encoder() {
        let lag = EncodeLag::default();
        for _ in 0..100 {
            lag.push();
        }
        lag.passed.store(90, Ordering::Relaxed);
        assert_eq!(lag.counts(3), (100, 7), "3 still queued, 7 dropped");
        // A restart: everything not passed on is lost.
        lag.restart();
        assert_eq!(lag.counts(0), (100, 10));
        lag.push();
        lag.passed.store(1, Ordering::Relaxed);
        assert_eq!(lag.counts(0), (101, 10));
        assert_eq!(lag.counts(5), (101, 10), "never negative");
    }

    #[test]
    fn encoders_are_named_for_the_stats() {
        let va = MediaCaps {
            va: true,
            ..Default::default()
        };
        assert_eq!(encoder_element(Codec::H264, va), "vah264enc");
        assert_eq!(
            encoder_element(Codec::Hevc, MediaCaps::default()),
            "x265enc"
        );
    }

    #[test]
    fn destination_bitrate_is_measured_over_a_window() {
        let mut d = DestinationUnit::new("rtmp://x/app/key", Arc::new(FlvHub::default()));
        assert_eq!(
            d.metrics()[..1],
            [("backlog_ms", 0.0)],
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
    fn feeds() -> crate::frames::ProgramFeeds {
        crate::frames::ProgramFeeds::default()
    }

    const VA: MediaCaps = MediaCaps {
        va: true,
        va_jpeg: false,
        dmabuf: false,
        videotoolbox: false,
    };

    #[test]
    fn stream_encoder_encodes_once_and_muxes_flv() {
        let d = StreamEncoderUnit::new(STREAM, (1920, 1080, 60), VA, &feeds()).description();
        assert!(
            d.starts_with("appsrc name=cw-video "),
            "takes the compositor's feed: {d}"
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
        let enc = StreamEncoderUnit::new(STREAM, (1920, 1080, 30), VA, &feeds());
        assert_eq!(enc.spec.fps, 30);
        let d = enc.description();
        assert!(
            d.contains("key-int-max=60 "),
            "2 s keyframes at 30 fps: {d}"
        );
        let r = RecordingUnit::new(STREAM, (1920, 1080, 30), VA, &feeds(), "/tmp").description("t");
        assert!(r.contains("key-int-max=60 "), "{r}");
        // A slower encode than the canvas is fine.
        let half = EncoderSpec { fps: 30, ..STREAM };
        let enc = StreamEncoderUnit::new(half, (1920, 1080, 60), VA, &feeds());
        assert_eq!(enc.spec.fps, 30);
    }

    #[test]
    fn srt_outputs_call_unless_told_otherwise_and_keep_secrets_out_of_the_description() {
        assert_eq!(
            srt_caller_uri("srt://relay.example:9000"),
            "srt://relay.example:9000?mode=caller"
        );
        assert_eq!(
            srt_caller_uri("srt://relay.example:9000?latency=2000"),
            "srt://relay.example:9000?latency=2000&mode=caller"
        );
        assert_eq!(
            srt_caller_uri("srt://:9000?mode=listener"),
            "srt://:9000?mode=listener"
        );
        let tap = StreamTap {
            video: Arc::default(),
            audio: Arc::default(),
            codec: Codec::Hevc,
        };
        let u = SrtOutputUnit::new(
            "srt://relay.example:9000",
            Some("hunter2hunter2".into()),
            &tap,
        );
        let d = u.description();
        assert!(d.contains("h265parse config-interval=-1"), "{d}");
        assert!(
            d.contains("mpegtsmux") && d.contains("srtsink name=sink"),
            "{d}"
        );
        assert!(
            d.contains("leaky=downstream"),
            "a slow link never holds the stream up: {d}"
        );
        assert!(
            !d.contains("relay.example") && !d.contains("hunter2"),
            "{d}"
        );
    }

    /// A free UDP port on loopback, for an SRT listener.
    fn free_udp_port() -> u16 {
        std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn srt_out_reaches_a_relay_that_comes_up_late() {
        gst::init().unwrap();
        for e in [
            "srtsink",
            "srtsrc",
            "mpegtsmux",
            "tsdemux",
            "x264enc",
            "avenc_aac",
        ] {
            if gst::ElementFactory::find(e).is_none() {
                eprintln!("skipping: no {e}");
                return;
            }
        }
        // A stream encoder's elementary streams, published the way StreamEncoderUnit does.
        let tap = StreamTap {
            video: Arc::default(),
            audio: Arc::default(),
            codec: Codec::H264,
        };
        let enc = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=180,framerate=30/1 \
             ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=30 bitrate=500 \
             ! h264parse ! video/x-h264,stream-format=avc ! appsink name=v sync=false \
             audiotestsrc is-live=true ! audioconvert ! audioresample ! avenc_aac \
             ! aacparse ! appsink name=a sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        for (name, hub) in [("v", tap.video.clone()), ("a", tap.audio.clone())] {
            enc.by_name(name)
                .unwrap()
                .downcast::<gst_app::AppSink>()
                .unwrap()
                .set_callbacks(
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
        enc.set_state(gst::State::Playing).unwrap();

        let port = free_udp_port();
        let mut out =
            SrtOutputUnit::new(&format!("srt://127.0.0.1:{port}?latency=120"), None, &tap);
        out.start().unwrap();
        let waiting = |out: &SrtOutputUnit| {
            out.labels()
                .into_iter()
                .find(|(k, _)| *k == "waiting")
                .map(|(_, v)| v)
        };
        let reconnects = |out: &SrtOutputUnit| {
            out.metrics()
                .into_iter()
                .find(|(k, _)| *k == "reconnects")
                .map_or(0.0, |(_, v)| v)
        };
        // Nothing listening: it says why, keeps trying, and never fails or blocks the encoder.
        let deadline = Instant::now() + Duration::from_secs(30);
        while reconnects(&out) < 1.0 {
            let h = out.health();
            assert!(matches!(h, UnitHealth::Starting), "{h:?}");
            assert!(Instant::now() < deadline, "never tried again");
            std::thread::sleep(Duration::from_millis(100));
        }
        let why = waiting(&out).expect("says why it's waiting");
        assert!(why.contains(&format!("127.0.0.1:{port}")), "{why}");

        // A relay comes up (late), goes away mid-stream, and comes back: each time the
        // output finds it again by itself.
        let relay = |port: u16| {
            let p = gst::parse::launch(&format!(
                "srtsrc uri=srt://127.0.0.1:{port}?mode=listener latency=120 ! tsdemux name=d \
                 d. ! video/x-h264 ! queue ! h264parse ! identity name=got silent=true \
                    ! fakesink sync=false async=false \
                 d. ! audio/mpeg ! queue ! fakesink sync=false async=false"
            ))
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
            let frames = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let f = frames.clone();
            p.by_name("got")
                .unwrap()
                .static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    f.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });
            p.set_state(gst::State::Playing).unwrap();
            (p, frames)
        };
        let until_frames = |out: &mut SrtOutputUnit,
                            relay: &gst::Pipeline,
                            frames: &std::sync::atomic::AtomicU64,
                            what: &str| {
            // Rebuild waits double to 15 s; a minute covers several.
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let live = matches!(out.health(), UnitHealth::Live { .. });
                let n = frames.load(std::sync::atomic::Ordering::Relaxed);
                if live && n >= 30 {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "{what}: relay got {n} frames, health {:?}, waiting {:?}, \
                         srtsink stats {:?}, relay {:?}",
                    out.health(),
                    waiting(out),
                    out.inner
                        .as_ref()
                        .and_then(|i| i.element("sink"))
                        .and_then(|s| s.property::<Option<gst::Structure>>("stats")),
                    relay.state(gst::ClockTime::ZERO),
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        let (first, frames) = relay(port);
        until_frames(&mut out, &first, &frames, "relay up late");
        assert_eq!(waiting(&out), None);

        first.set_state(gst::State::Null).unwrap();
        drop(first);
        let deadline = Instant::now() + Duration::from_secs(30);
        while waiting(&out).is_none() {
            out.health();
            assert!(
                Instant::now() < deadline,
                "never noticed the relay went away"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let (second, frames) = relay(port);
        until_frames(&mut out, &second, &frames, "relay back");

        let m = out.metrics();
        let sent = m.iter().find(|(k, _)| *k == "bytes_sent").unwrap().1;
        assert!(sent > 0.0, "{m:?}");
        out.stop();
        second.set_state(gst::State::Null).unwrap();
        enc.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn intel_macs_cap_videotoolbox_peaks_and_use_faster_software_presets() {
        use crate::elements::Host;
        let spec = EncoderSpec {
            codec: Codec::H264,
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_kbps: 4000,
        };
        let vt = MediaCaps {
            videotoolbox: true,
            ..Default::default()
        };
        let intel = video_encoder_on(&spec, vt, Host::IntelMac);
        assert!(intel.contains("vtenc_h264_hw bitrate=4000"), "{intel}");
        assert!(intel.contains(r#"data-rate-limits="5000,1""#), "{intel}");
        assert!(intel.contains("allow-frame-reordering=false"), "{intel}");
        let silicon = video_encoder_on(&spec, vt, Host::Other);
        assert!(!silicon.contains("data-rate-limits"), "{silicon}");

        let sw = video_encoder_on(&spec, MediaCaps::default(), Host::IntelMac);
        assert!(sw.contains("speed-preset=superfast"), "{sw}");
        let hevc = EncoderSpec {
            codec: Codec::Hevc,
            ..spec
        };
        let sw = video_encoder_on(&hevc, MediaCaps::default(), Host::IntelMac);
        assert!(sw.contains("speed-preset=ultrafast"), "{sw}");
        let sw = video_encoder_on(&hevc, MediaCaps::default(), Host::Other);
        assert!(sw.contains("speed-preset=veryfast"), "{sw}");
    }

    #[test]
    fn intel_mac_videotoolbox_settings_parse() {
        // The real elements, where this GStreamer has them (macOS): a wrong property or value
        // would only fail at go-live.
        gst::init().unwrap();
        if gst::ElementFactory::find("vtenc_h264").is_none() {
            return;
        }
        let spec = EncoderSpec {
            codec: Codec::H264,
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_kbps: 4000,
        };
        let vt = MediaCaps {
            videotoolbox: true,
            ..Default::default()
        };
        // The software VideoToolbox element has the same properties and exists on CI VMs.
        let d = video_encoder_on(&spec, vt, crate::elements::Host::IntelMac)
            .replace("vtenc_h264_hw", "vtenc_h264");
        gst::parse::bin_from_description(&d, true).unwrap_or_else(|e| panic!("{d}: {e}"));
    }

    #[test]
    fn software_fallback_uses_x264() {
        let d = StreamEncoderUnit::new(STREAM, (1920, 1080, 60), MediaCaps::default(), &feeds())
            .description();
        assert!(
            d.contains("x264enc bitrate=4500") && !d.contains("vah264enc"),
            "{d}"
        );
    }

    #[test]
    fn encoders_take_the_compositors_feed_at_their_size() {
        // 720p from a 1080p canvas: the compositor's GPU-scaled feed, no scaling here.
        let f = feeds();
        let enc = StreamEncoderUnit::new(STREAM, (1920, 1080, 30), VA, &f);
        assert!(Arc::ptr_eq(&enc.feed, &f.get(1280, 720)));
        let d = enc.description();
        assert!(
            !d.contains("vapostproc") && !d.contains("videoscale") && !d.contains("intervideo"),
            "{d}"
        );
    }

    #[test]
    fn a_recording_of_the_stream_remuxes_instead_of_encoding() {
        let enc = StreamEncoderUnit::new(STREAM, (1920, 1080, 30), VA, &feeds());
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
        for encode in ["cw-video", "vah264enc", "x264enc", "avenc_aac"] {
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
        let d = RecordingUnit::new(spec, (1920, 1080, 60), VA, &feeds(), "/rec")
            .description("20261201-180000");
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
            d.contains("key-int-max=60 "),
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
