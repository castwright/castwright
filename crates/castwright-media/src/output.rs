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
///
/// `max-bytes=0`: `appsrc` also caps its queue at 200,000 bytes by default, less than one
/// 720p frame (1.4 MB). So it held one frame, not two, and two frames arriving together (the
/// feeder catching up after a late render) dropped the first: 10–16 single frames per five
/// minutes of stream, with the encoder idle (castwright/castwright#406).
///
/// Four frames each, not two: a 3 h soak on the bench lost every one of its 15 frames here,
/// a frame or two at a time when the encoder took a beat longer, and a repeated frame from
/// the feeder (two arriving together) needs the room too. Four frames are 133 ms at 30 fps,
/// and they only fill while the encoder is behind; the VA ring has 12 (castwright/castwright#451).
fn program_video() -> &'static str {
    "appsrc name=cw-video is-live=true format=time do-timestamp=false max-buffers=4 max-bytes=0 \
     leaky-type=downstream block=false ! queue name=cw-video-q max-size-buffers=4 leaky=downstream"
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
        // target-usage=2: vah264enc always sends a quality level, and Mesa's radeonsi reads
        // it as bits. The default, 4, turns on a pre-encode pass that doubles VCN time:
        // 12.95 → 7.20 ms a frame for 720p30 on the G11, with SSIM 0.9949 → 0.9954
        // (castwright/castwright#405, scripts/bench/enc/). HEVC doesn't change with it.
        (Some(Accel::Va), Codec::H264) => format!(
            "{enc} bitrate={kbps} rate-control=cbr key-int-max={gop} b-frames=0 target-usage=2 name=cw-enc ! {parse}"
        ),
        (Some(Accel::Va), Codec::Hevc) => {
            format!("{enc} bitrate={kbps} rate-control=cbr key-int-max={gop} name=cw-enc ! {parse}")
        }
        // Real-time, no B-frames (live ingest), keyframes on the same 2 s.
        (Some(Accel::VideoToolbox), _) if host == Host::IntelMac => {
            // Intel's VideoToolbox has no CBR, and its average-bitrate mode overshoots on
            // busy scenes. Peaks are held to 1.25× the target over each second, so the
            // uplink and the ingest buffer never see a burst (R5b, #364).
            let peak = kbps.saturating_mul(5) / 4;
            format!(
                "videoconvert ! {enc} bitrate={kbps} realtime=true allow-frame-reordering=false \
                 max-keyframe-interval={gop} data-rate-limits=\"{peak},1\" name=cw-enc ! {parse}"
            )
        }
        (Some(Accel::VideoToolbox), _) => format!(
            "videoconvert ! {enc} bitrate={kbps} realtime=true allow-frame-reordering=false \
             max-keyframe-interval={gop} name=cw-enc ! {parse}"
        ),
        // Software on an Intel Mac: the fastest presets that still look like video, so the
        // CPU keeps room for capture and the compositor.
        (None, Codec::H264) if host == Host::IntelMac => format!(
            "videoconvert ! {enc} bitrate={kbps} tune=zerolatency speed-preset=superfast key-int-max={gop} name=cw-enc ! {parse}"
        ),
        (None, Codec::Hevc) if host == Host::IntelMac => format!(
            "videoconvert ! {enc} bitrate={kbps} speed-preset=ultrafast key-int-max={gop} name=cw-enc ! {parse}"
        ),
        (None, Codec::H264) => format!(
            "videoconvert ! {enc} bitrate={kbps} tune=zerolatency speed-preset=veryfast key-int-max={gop} name=cw-enc ! {parse}"
        ),
        (None, Codec::Hevc) => format!(
            "videoconvert ! {enc} bitrate={kbps} speed-preset=veryfast key-int-max={gop} name=cw-enc ! {parse}"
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
    /// Video tags a destination's channel was too full to take (#406).
    video_full: AtomicU64,
    /// Each destination's send backlog in ms, for an adaptive encoder (#608).
    backlogs: Mutex<Vec<std::sync::Weak<AtomicU64>>>,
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
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    if is_flv_video(&buffer) {
                        let n = self.video_full.fetch_add(1, Ordering::Relaxed) + 1;
                        eprintln!(
                            "stream: a destination's channel is full; dropped video tag {} ({n} so far)",
                            buffer.offset()
                        );
                    }
                    true
                }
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

    /// Where a destination reports its send backlog (in ms) for [`Self::worst_backlog_ms`].
    /// Dropping the gauge takes it off the hub.
    pub fn backlog_gauge(&self) -> Arc<AtomicU64> {
        let gauge = Arc::new(AtomicU64::new(0));
        self.backlogs.lock().unwrap().push(Arc::downgrade(&gauge));
        gauge
    }

    /// The deepest send backlog among this stream's destinations, in ms.
    pub fn worst_backlog_ms(&self) -> u64 {
        let mut gauges = self.backlogs.lock().unwrap();
        gauges.retain(|g| g.strong_count() > 0);
        gauges
            .iter()
            .filter_map(|g| g.upgrade())
            .map(|g| g.load(Ordering::Relaxed))
            .max()
            .unwrap_or(0)
    }
}

/// Feed a hub subscription into an `appsrc`: join on a keyframe with the stream headers from
/// the hub's caps, then pass every tag through, unless `backlog` (the queue behind the
/// `appsrc`) is full: then a [`GopGate`] drops up to the next keyframe that fits. Stops when
/// `stop` is set or the pipeline goes.
fn spawn_feeder(
    hub: Arc<FlvHub>,
    src: gst_app::AppSrc,
    backlog: Option<gst::Element>,
    name: &str,
) -> Result<(Arc<std::sync::atomic::AtomicBool>, JoinHandle<()>), String> {
    let rx = hub.subscribe();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let mut joined = false;
            let (mut gate, mut runs) = (GopGate::default(), 0u64);
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                let Ok(buf) = rx.recv_timeout(Duration::from_millis(200)) else {
                    continue;
                };
                let key = buf.map_readable().is_ok_and(|m| is_flv_keyframe(&m));
                if !joined {
                    let Some(caps) = hub.caps().filter(|_| key) else {
                        continue;
                    };
                    src.set_caps(Some(&caps));
                    joined = true;
                }
                let queued = backlog
                    .as_ref()
                    .map_or(0, |q| q.property::<u64>("current-level-time"));
                let was_dropping = gate.dropping;
                let header = buf.flags().contains(gst::BufferFlags::HEADER);
                if !gate.admit(header, key, Duration::from_nanos(queued)) {
                    if !was_dropping {
                        runs += 1;
                        eprintln!(
                            "stream: the send backlog is full ({} ms); dropping to the next keyframe ({runs} so far)",
                            queued / 1_000_000
                        );
                    }
                    continue;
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

/// Repeats at most this many frames to close a hole. Past that the program really stalled,
/// and a burst of copies would only fill the encoder's queue.
const MAX_FILL: i64 = 8;

/// Where a frame drawn at `raw` frame periods past the first goes on the encode's grid, given
/// the `last` slot filled: `(slot, first slot to fill)`, the frame repeated from the second up
/// to the first. `None` when the slot is taken (faster than the encode, or out of order).
///
/// A frame that's late by less than a period still takes the slot after `last`: rounding it
/// to the next one would leave its own slot empty and push the next on-time frame out as a
/// repeat. On a loaded bench the render thread wakes 17 ms+ late now and then, and each of
/// those cost a frame (castwright/castwright#451).
fn place(raw: f64, last: Option<i64>) -> Option<(i64, i64)> {
    let nearest = (raw + 0.5).floor() as i64;
    let Some(last) = last else {
        return Some((nearest, nearest));
    };
    let slot = if nearest > last + 1 && raw < (last + 2) as f64 {
        last + 1
    } else {
        nearest
    };
    if slot <= last {
        return None;
    }
    Some((slot, (last + 1).max(slot - MAX_FILL)))
}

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
            let (mut got, mut missed, mut paced, mut pushed, mut filled, mut window) =
                (0u64, 0u64, 0u64, 0u64, 0u64, Instant::now());
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                if debug && window.elapsed() >= Duration::from_secs(3) {
                    eprintln!(
                        "encode feed: {got} frames, {missed} missed, {paced} over the rate, {pushed} pushed ({filled} repeats) in {:?}",
                        window.elapsed()
                    );
                    (got, missed, paced, pushed, filled, window) = (0, 0, 0, 0, 0, Instant::now());
                }
                let Some((n, sample)) = feed.next_after(seen, Duration::from_millis(250)) else {
                    continue;
                };
                got += 1;
                missed += n.saturating_sub(seen + 1);
                seen = n;
                let (Some(buf), Some(c)) = (sample.buffer_owned(), sample.caps_owned()) else {
                    continue;
                };
                let Some(at) = buf.pts() else { continue };
                let origin = *origin.get_or_insert(at);
                let raw = (at.nseconds() as f64 - origin.nseconds() as f64) / period;
                let Some((slot, fill_from)) = place(raw, last) else {
                    paced += 1;
                    continue; // faster than the encode's rate, or out of order
                };
                if shift.is_none() {
                    let Some(now) = src.current_running_time() else {
                        continue; // not running yet
                    };
                    // The first frame pushed goes out at this pipeline's running time now.
                    shift = Some(
                        i128::from(now.nseconds())
                            - i128::from(origin.nseconds())
                            - (slot as f64 * period).round() as i128,
                    );
                }
                // Every frame goes out on the encode's grid, so the stream's timestamps never
                // carry the render thread's wake-up jitter.
                let grid = |s: i64| {
                    let t = i128::from(origin.nseconds())
                        + (s as f64 * period).round() as i128
                        + shift.unwrap_or(0);
                    gst::ClockTime::from_nseconds(t.max(0) as u64)
                };
                if caps.as_ref() != Some(&c) {
                    src.set_caps(Some(&c));
                    caps = Some(c);
                }
                last = Some(slot);
                // Slots no frame landed in get this one again: a repeated frame is invisible, a
                // missing one is a hole in the stream (castwright/castwright#451).
                let mut stopping = false;
                for s in fill_from..=slot {
                    let mut out = if s == slot { buf.clone() } else { buf.copy() };
                    out.make_mut().set_pts(grid(s));
                    pushed += 1;
                    if s != slot {
                        filled += 1;
                    }
                    if src.push_buffer(out).is_err() {
                        stopping = true;
                        break;
                    }
                    lag.push();
                }
                if stopping {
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

/// How a stream encoder steps its bitrate while its destinations' backlogs build
/// (castwright/castwright#608): down by a third at a time while any backlog is over
/// `congested_ms`, and back up by a tenth of the target after `clean_for` with every backlog
/// under a quarter of that. Down fast and up slowly, the way TCP itself backs off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdaptiveBitrate {
    /// The floor.
    pub min_kbps: u32,
    /// A backlog over this steps the bitrate down.
    pub congested_ms: u64,
    /// At most one step down this often, so a step takes effect before the next.
    pub step_down_every: Duration,
    /// Clear this long before each step back up.
    pub clean_for: Duration,
}

impl AdaptiveBitrate {
    /// What a step down keeps.
    const DOWN: f64 = 0.66;

    pub fn new(min_kbps: u32) -> Self {
        Self {
            min_kbps,
            congested_ms: CONGESTED_AT.as_millis() as u64,
            step_down_every: Duration::from_secs(2),
            clean_for: Duration::from_secs(30),
        }
    }

    /// The floor when the config sets none: 40% of the target.
    pub fn default_min_kbps(bitrate_kbps: u32) -> u32 {
        (bitrate_kbps.saturating_mul(2) / 5).max(1)
    }
}

/// The bitrate an [`AdaptiveBitrate`] encoder runs at, polled with its destinations' worst
/// backlog.
#[derive(Debug, Clone)]
struct BitrateControl {
    cfg: AdaptiveBitrate,
    target: u32,
    current: u32,
    last_step: Option<Instant>,
    clean_since: Option<Instant>,
}

impl BitrateControl {
    fn new(cfg: AdaptiveBitrate, target: u32) -> Self {
        Self {
            cfg: AdaptiveBitrate {
                min_kbps: cfg.min_kbps.min(target),
                ..cfg
            },
            target,
            current: target,
            last_step: None,
            clean_since: None,
        }
    }

    /// The new bitrate, when it changes.
    fn update(&mut self, backlog_ms: u64, now: Instant) -> Option<u32> {
        let cfg = self.cfg;
        if backlog_ms > cfg.congested_ms {
            self.clean_since = None;
            let due = self
                .last_step
                .is_none_or(|t| now.duration_since(t) >= cfg.step_down_every);
            if self.current > cfg.min_kbps && due {
                let down = (f64::from(self.current) * AdaptiveBitrate::DOWN).round() as u32;
                return Some(self.step(down.max(cfg.min_kbps), now));
            }
            return None;
        }
        if backlog_ms > cfg.congested_ms / 4 {
            self.clean_since = None; // not congested, not clear either: hold
            return None;
        }
        let clean = *self.clean_since.get_or_insert(now);
        if self.current < self.target && now.duration_since(clean) >= cfg.clean_for {
            self.clean_since = Some(now);
            let up = self.current + (self.target / 10).max(1);
            return Some(self.step(up.min(self.target), now));
        }
        None
    }

    fn step(&mut self, kbps: u32, now: Instant) -> u32 {
        self.current = kbps;
        self.last_step = Some(now);
        kbps
    }
}

/// Set a running encoder's bitrate. x264enc, the VA, VideoToolbox and NVENC encoders all take
/// `bitrate` (kbps) while playing, so the encode never restarts; an Intel Mac's peak limit
/// follows it.
fn set_bitrate(enc: &gst::Element, kbps: u32) {
    enc.set_property_from_str("bitrate", &kbps.to_string());
    if enc.find_property("data-rate-limits").is_some() {
        let peak = kbps.saturating_mul(5) / 4;
        enc.set_property_from_str("data-rate-limits", &format!("{peak},1"));
    }
}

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
    /// Steps the bitrate with the destinations' backlogs, when on.
    adaptive: Option<BitrateControl>,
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
            adaptive: None,
        }
    }

    /// Step the bitrate down while a destination's backlog builds, and back up once it's
    /// clear (castwright/castwright#608).
    pub fn with_adaptive_bitrate(mut self, cfg: AdaptiveBitrate) -> Self {
        self.adaptive = Some(BitrateControl::new(cfg, self.spec.bitrate_kbps));
        self
    }

    /// The bitrate it encodes at now.
    pub fn bitrate_kbps(&self) -> u32 {
        self.adaptive
            .as_ref()
            .map_or(self.spec.bitrate_kbps, |a| a.current)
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
            // A restart keeps whatever bitrate the link last allowed.
            video_encoder(
                &EncoderSpec {
                    bitrate_kbps: self.bitrate_kbps(),
                    ..self.spec.clone()
                },
                self.caps
            ),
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
        if let (Some(ctl), Some(inner)) = (self.adaptive.as_mut(), self.inner.as_ref()) {
            let worst = self.hub.worst_backlog_ms();
            if let Some(kbps) = ctl.update(worst, Instant::now())
                && let Some(enc) = inner.element("cw-enc")
            {
                eprintln!(
                    "stream: a destination's backlog is {worst} ms; encoding at {kbps} kbps (target {})",
                    ctl.target
                );
                set_bitrate(&enc, kbps);
            }
        }
        self.inner
            .as_mut()
            .map_or(UnitHealth::Failed("not running".into()), |i| i.health())
    }

    /// `frames_in`: frames pushed toward the encoder; `frames_skipped`: those it fell too far
    /// behind to take. Both count from the unit's creation. `bitrate_kbps`: what it encodes
    /// at now, lower than configured while an adaptive encode rides out a slow uplink.
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        let (pushed, skipped) = self.lag.counts(self.queued);
        vec![
            ("frames_in", pushed as f64),
            ("frames_skipped", skipped as f64),
            ("bitrate_kbps", f64::from(self.bitrate_kbps())),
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

/// How much a destination queues before it drops anything. A Wi-Fi blackout or squeeze this
/// long costs no frames, only delay: the stream falls behind live by the hiccup, then the
/// backlog drains at line rate (castwright/castwright#608).
pub const BACKLOG_MAX: Duration = Duration::from_secs(10);
/// A backlog this deep says the link is congested (and steps an adaptive encoder down).
pub const CONGESTED_AT: Duration = Duration::from_secs(1);
/// How long a connection may go without progress before it's dead and reconnects: nothing
/// acknowledged (or, from a server that never acknowledges, nothing taken).
const NO_PROGRESS: Duration = Duration::from_secs(10);
/// The most patience a slow link earns: twice its last gap between acknowledgements.
const NO_PROGRESS_MAX: Duration = Duration::from_secs(30);
/// How long a destination may take to send its first byte (a connect that hangs).
const CONNECT_STALL: Duration = Duration::from_secs(5);
/// Writes stuck this long while the backlog is still shallow: congested all the same (the
/// kernel's send buffer is soaking it up).
const SEND_PAUSE: Duration = Duration::from_secs(2);
/// Slack over the server's acknowledgement window before unacknowledged bytes mean an ack is
/// overdue: covers what's in flight while an ack is on its way.
const ACK_SLACK: u64 = 512 * 1024;

/// What a destination's connection is doing, from the sink's byte counters.
#[derive(Debug, Clone, PartialEq)]
enum LinkState {
    /// Nothing sent yet.
    Connecting,
    Flowing,
    /// Alive, but the backlog is building: the uplink is slower than the stream.
    Congested,
    /// No progress for too long: reconnect.
    Dead(String),
}

/// Judges a destination's connection. The kernel keeps accepting writes into its send buffer
/// for seconds after a connection dies (12 s on the bench at 1.2 Mbit/s), so bytes written
/// aren't proof of delivery. RTMP servers acknowledge every window of bytes they receive: while
/// acks keep coming, however slowly, the connection is alive and a reconnect would only queue
/// behind the same congestion (castwright/castwright#608).
#[derive(Debug, Default)]
struct Link {
    /// When it was first judged.
    since: Option<Instant>,
    /// Bytes written, and when that last grew.
    sent: Option<(u64, Instant)>,
    /// Bytes acknowledged, and when that last grew.
    acked: Option<(u64, Instant)>,
    /// The last gap between two acknowledgements.
    ack_gap: Duration,
    /// Bytes the last acknowledgement covered: how often this server acknowledges (ffmpeg
    /// every half window, others every window).
    ack_step: u64,
}

impl Link {
    /// Bytes written but not yet acknowledged, past what the server acknowledges at a time:
    /// sitting in the kernel's send buffer or in flight, behind a slow link. Linux grows that
    /// buffer to megabytes, so a squeeze can hide there for seconds before the backlog queue
    /// sees it. 0 until the server has acknowledged something.
    fn unacked_excess(&self, sent: u64) -> u64 {
        match self.acked {
            Some((a, _)) => sent.saturating_sub(a).saturating_sub(self.ack_step),
            None => 0,
        }
    }

    fn judge(
        &mut self,
        sent: u64,
        acked: u64,
        window: u64,
        backlog: Duration,
        now: Instant,
    ) -> LinkState {
        let since = *self.since.get_or_insert(now);
        match self.sent {
            Some((s, _)) if sent <= s => {}
            _ => self.sent = Some((sent, now)),
        }
        match self.acked {
            Some((a, _)) if acked <= a => {}
            Some((a, at)) => {
                self.ack_gap = now.duration_since(at);
                self.ack_step = acked - a;
                self.acked = Some((acked, now));
            }
            None if acked > 0 => {
                self.ack_step = acked;
                self.acked = Some((acked, now));
            }
            None => {}
        }
        let last_sent = self.sent.map_or(since, |(_, t)| t);
        if sent == 0 {
            return if now.duration_since(since) >= CONNECT_STALL {
                LinkState::Dead(format!("sent nothing in {} s", CONNECT_STALL.as_secs()))
            } else {
                LinkState::Connecting
            };
        }
        match self.acked {
            // A server that acknowledges: an ack overdue for too long is a dead connection.
            // Under a squeeze acks come slower, so a link earns twice its last gap.
            Some((a, at)) if window > 0 && sent.saturating_sub(a) > window + ACK_SLACK => {
                let patience = (self.ack_gap * 2).clamp(NO_PROGRESS, NO_PROGRESS_MAX);
                if now.duration_since(at) >= patience {
                    return LinkState::Dead(format!(
                        "the server acknowledged nothing for {} s",
                        now.duration_since(at).as_secs()
                    ));
                }
            }
            // Not due an ack yet, or a server that never acknowledges: bytes taken count.
            _ => {
                if now.duration_since(last_sent) >= NO_PROGRESS {
                    return LinkState::Dead(format!(
                        "the server took nothing for {} s",
                        now.duration_since(last_sent).as_secs()
                    ));
                }
            }
        }
        if backlog >= CONGESTED_AT || now.duration_since(last_sent) >= SEND_PAUSE {
            LinkState::Congested
        } else {
            LinkState::Flowing
        }
    }
}

/// Keeps a destination's backlog under [`BACKLOG_MAX`] by dropping whole runs of tags: from
/// the frame that would overflow it up to the next keyframe that fits. What's left of a GOP
/// still decodes (only its tail is gone), and every frame dropped shows in `frames_dropped`.
/// A leaky queue dropped single frames mid-GOP instead, smearing everything after them until
/// the next keyframe.
#[derive(Debug, Default)]
struct GopGate {
    dropping: bool,
}

impl GopGate {
    /// Whether to send a tag on, with `backlog` queued in front of the sink.
    fn admit(&mut self, header: bool, keyframe: bool, backlog: Duration) -> bool {
        if header {
            return true;
        }
        let full = backlog >= BACKLOG_MAX;
        if self.dropping {
            if keyframe && !full {
                self.dropping = false;
                return true;
            }
            return false;
        }
        if full {
            self.dropping = true;
            return false;
        }
        true
    }
}

pub struct DestinationUnit {
    location: String,
    hub: Arc<FlvHub>,
    inner: Option<PipelineUnit>,
    feeder: Option<(Arc<std::sync::atomic::AtomicBool>, JoinHandle<()>)>,
    link: Link,
    congested: bool,
    /// (out-bytes-total, when) at the start of the current rate window.
    window: Option<(u64, Instant)>,
    kbps: Option<f64>,
    backlog_ms: f64,
    /// Where the encoder reads this destination's backlog, to step its bitrate.
    gauge: Arc<AtomicU64>,
    /// Bytes the server took over earlier connections, and over this one so far.
    bytes_before: u64,
    bytes_now: u64,
    /// Video frames sent and dropped, from the hub's numbering. Kept across reconnects, so
    /// frames missed while reconnecting count as dropped.
    frames: Arc<Mutex<FrameCount>>,
}

/// Video frames that reached a destination's sink, and the ones that never did: the hub
/// numbers each video tag, so a gap is frames dropped on the way (a full channel at the hub,
/// or the backlog overflowing while the network was slow).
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
            gauge: hub.backlog_gauge(),
            hub,
            inner: None,
            feeder: None,
            link: Link::default(),
            congested: false,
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

    /// The backlog holds up to [`BACKLOG_MAX`], held there by the feeder's [`GopGate`]. The
    /// queue's own cap sits past it and only leaks if the gate somehow doesn't.
    fn description() -> &'static str {
        "appsrc name=src is-live=true format=time do-timestamp=false max-bytes=0 max-buffers=0 \
         ! queue name=backlog max-size-time=15000000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream \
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
        // The backlog only leaks past its own cap, which the gate keeps it under: say so if it
        // ever does, with what it held (#406).
        if let Some(q) = inner.element("backlog") {
            let overruns = Arc::new(AtomicU64::new(0));
            q.connect("overrun", false, move |args| {
                let n = overruns.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(q) = args.first().and_then(|v| v.get::<gst::Element>().ok()) {
                    let level = |k: &str| q.property::<u64>(k);
                    eprintln!(
                        "stream: the send backlog overran ({n} so far): {} ms, {} buffers, {} bytes",
                        level("current-level-time") / 1_000_000,
                        q.property::<u32>("current-level-buffers"),
                        q.property::<u32>("current-level-bytes"),
                    );
                }
                None
            });
        }
        self.feeder = Some(spawn_feeder(
            self.hub.clone(),
            src,
            inner.element("backlog"),
            "cw-destination",
        )?);
        self.inner = Some(inner);
        self.link = Link::default();
        self.congested = false;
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
        self.gauge.store(0, Ordering::Relaxed);
        self.congested = false;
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

    /// `link`: `congested` while the backlog builds on a connection that's still alive (the
    /// state stays `live`: a slow uplink isn't an outage), else `ok`.
    fn labels(&self) -> Vec<(&'static str, String)> {
        let link = if self.congested { "congested" } else { "ok" };
        vec![("link", link.into())]
    }

    fn health(&mut self) -> UnitHealth {
        let Some(inner) = &mut self.inner else {
            return UnitHealth::Failed("not running".into());
        };
        let h = inner.health();
        if !matches!(h, UnitHealth::Live { .. }) {
            self.congested = false;
            return h;
        }
        let queued = inner
            .element("backlog")
            .map(|q| q.property::<u64>("current-level-time"))
            .unwrap_or(0);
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
        let now = Instant::now();
        self.measure(sent, now);
        // The backlog is what's queued here plus what's stuck unacknowledged in the kernel,
        // at the rate the link is taking it: how long it takes to drain (#608).
        let hidden = match self.kbps {
            Some(k) if k > 0.0 => {
                let excess = self.link.unacked_excess(sent) as f64;
                Duration::from_secs_f64((excess * 8.0 / 1000.0 / k).min(3600.0))
            }
            _ => Duration::ZERO,
        };
        let backlog = Duration::from_nanos(queued) + hidden;
        self.backlog_ms = backlog.as_secs_f64() * 1e3;
        self.gauge
            .store(backlog.as_millis() as u64, Ordering::Relaxed);
        let state = self.link.judge(sent, acked, window, backlog, now);
        self.congested = state == LinkState::Congested;
        match state {
            LinkState::Connecting => UnitHealth::Starting,
            LinkState::Flowing | LinkState::Congested => h,
            LinkState::Dead(why) => UnitHealth::Failed(why),
        }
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

    /// Run frames drawn at `raws` (in frame periods) through `place`: the slot each lands in
    /// and every slot that went out, repeats included.
    fn run(raws: &[f64]) -> (Vec<Option<i64>>, Vec<i64>) {
        let (mut last, mut landed, mut out) = (None, Vec::new(), Vec::new());
        for &r in raws {
            match place(r, last) {
                Some((slot, from)) => {
                    out.extend(from..=slot);
                    last = Some(slot);
                    landed.push(Some(slot));
                }
                None => landed.push(None),
            }
        }
        (landed, out)
    }

    #[test]
    fn a_late_wake_up_keeps_its_own_slot_and_costs_no_frame() {
        // Frame 3 drawn 20 ms late at 30 fps (0.6 of a period): it used to round to slot 4,
        // the on-time frame 4 was dropped as a repeat and slot 3 went out empty (#451).
        let (landed, out) = run(&[0.0, 1.0, 2.0, 3.6, 4.0, 5.0]);
        assert_eq!(landed, [0, 1, 2, 3, 4, 5].map(Some));
        assert_eq!(out, (0..=5).collect::<Vec<_>>());
    }

    #[test]
    fn a_frame_never_drawn_is_filled_with_the_next_one() {
        let (landed, out) = run(&[0.0, 1.0, 3.0, 4.0]);
        assert_eq!(landed, [Some(0), Some(1), Some(3), Some(4)]);
        assert_eq!(
            out,
            (0..=4).collect::<Vec<_>>(),
            "slot 2 goes out as a repeat"
        );
    }

    #[test]
    fn a_frame_just_early_for_its_slot_still_leaves_no_hole() {
        let (landed, out) = run(&[0.0, 1.0, 2.98, 4.0]);
        assert_eq!(landed, [Some(0), Some(1), Some(2), Some(4)]);
        assert_eq!(out, (0..=4).collect::<Vec<_>>());
    }

    #[test]
    fn frames_faster_than_the_encode_are_paced_out() {
        // A 60 fps canvas into a 30 fps encode: every other frame.
        let (landed, out) = run(&[0.0, 0.5, 1.0, 1.5, 2.0]);
        assert_eq!(landed, [Some(0), Some(1), None, Some(2), None]);
        assert_eq!(out, [0, 1, 2]);
    }

    #[test]
    fn a_long_stall_repeats_only_a_few_frames() {
        let (_, out) = run(&[0.0, 1.0, 31.0]);
        assert_eq!(out.len(), 2 + MAX_FILL as usize + 1);
        assert_eq!(out.last(), Some(&31));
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
        va_decode: false,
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
        // appsrc's default byte cap (200 kB) is under one frame: without this it holds one
        // frame, and two arriving together drop one (#406).
        assert!(
            d.contains("max-buffers=4 max-bytes=0"),
            "the encode's appsrc holds four whole frames: {d}"
        );
        assert!(
            d.contains("cw-video-q max-size-buffers=4"),
            "and so does its queue (#451): {d}"
        );
        assert!(!d.contains("vapostproc"), "no scaling in the encoder: {d}");
        assert!(
            d.contains(
                "vah264enc bitrate=4500 rate-control=cbr key-int-max=120 b-frames=0 target-usage=2 "
            ),
            "{d}"
        );
        assert!(
            d.contains("interaudiosrc channel=cw-program-audio") && d.contains("avenc_aac"),
            "{d}"
        );
        assert!(d.contains("flvmux name=mux streamable=true"), "{d}");
    }

    /// A link judged once a second (`(sent, acked, backlog s)` per second) from a fake clock.
    fn judge_each_second(
        link: &mut Link,
        t0: Instant,
        window: u64,
        steps: &[(u64, u64, f64)],
    ) -> Vec<LinkState> {
        steps
            .iter()
            .enumerate()
            .map(|(i, &(sent, acked, backlog))| {
                link.judge(
                    sent,
                    acked,
                    window,
                    Duration::from_secs_f64(backlog),
                    t0 + secs(i as u64),
                )
            })
            .collect()
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    const W: u64 = 2_500_000;
    const MB: u64 = 1_000_000;

    #[test]
    fn a_connect_that_sends_nothing_is_dead_after_five_seconds() {
        let mut l = Link::default();
        let states = judge_each_second(&mut l, Instant::now(), 0, &[(0, 0, 0.0); 6]);
        assert_eq!(states[..5], [const { LinkState::Connecting }; 5]);
        assert!(matches!(&states[5], LinkState::Dead(w) if w.contains("sent nothing")));
    }

    #[test]
    fn a_link_that_keeps_acking_through_a_squeeze_is_congested_not_dead() {
        // 4.5 Mbit/s, then a squeeze: acks keep coming, a window at a time, but slower, and
        // the backlog builds to 8 s. It's congested the whole way and never reconnects.
        let mut l = Link::default();
        let t0 = Instant::now();
        let mut steps = vec![(MB, 0, 0.0), (2 * MB, 0, 0.0), (3 * MB, W, 0.0)];
        let (mut sent, mut acked) = (3 * MB, W);
        for s in 0..40u64 {
            sent += 250_000;
            if s % 8 == 7 {
                acked += W; // one window every 8 s
            }
            steps.push((sent, acked, (s as f64 * 0.2).min(8.0)));
        }
        let states = judge_each_second(&mut l, t0, W, &steps);
        assert_eq!(states[..3], [const { LinkState::Flowing }; 3]);
        assert!(
            states.iter().all(|s| !matches!(s, LinkState::Dead(_))),
            "{states:?}"
        );
        assert_eq!(states.last(), Some(&LinkState::Congested));
    }

    #[test]
    fn a_blackout_is_congested_until_ten_seconds_without_an_ack() {
        // Flowing with acks every ~4 s, then nothing moves at all.
        let mut l = Link::default();
        let t0 = Instant::now();
        let mut steps = Vec::new();
        for s in 0..9u64 {
            steps.push((s * 600_000 + 600_000, (s / 4) * W, 0.0));
        }
        let (sent, acked) = (steps[8].0, steps[8].1);
        let last_ack = 8; // acked last grew at second 8
        for s in 0..12u64 {
            steps.push((sent + 3 * MB, acked, s as f64)); // the kernel took 3 MB, then nothing
        }
        let states = judge_each_second(&mut l, t0, W, &steps);
        let first_dead = states
            .iter()
            .position(|s| matches!(s, LinkState::Dead(_)))
            .expect("dead in the end");
        assert_eq!(first_dead - last_ack, 10, "{states:?}");
        assert!(
            states[10..first_dead]
                .iter()
                .all(|s| *s == LinkState::Congested),
            "{states:?}"
        );
    }

    #[test]
    fn a_slow_link_earns_patience_from_its_last_ack_gap() {
        // Acks 9 s apart under a squeeze: the next may take up to 18 s.
        let mut l = Link::default();
        let t0 = Instant::now();
        let at = |s| t0 + secs(s);
        let b = Duration::ZERO;
        l.judge(MB, W, W, b, at(0));
        l.judge(2 * MB, 2 * W, W, b, at(9));
        let behind = 2 * W + W + ACK_SLACK + 1;
        assert_eq!(l.judge(behind, 2 * W, W, b, at(20)), LinkState::Flowing);
        assert_eq!(l.judge(behind, 2 * W, W, b, at(26)), LinkState::Congested);
        assert!(matches!(
            l.judge(behind, 2 * W, W, b, at(27)),
            LinkState::Dead(_)
        ));
    }

    #[test]
    fn a_server_not_yet_due_an_ack_is_judged_on_bytes_taken() {
        // Under a window outstanding: the server simply hasn't read a window yet.
        let mut l = Link::default();
        let t0 = Instant::now();
        let b = Duration::ZERO;
        assert_eq!(l.judge(MB, 100, W, b, t0), LinkState::Flowing);
        assert_eq!(
            l.judge(2 * MB, 100, W, b, t0 + secs(20)),
            LinkState::Flowing,
            "bytes still going out"
        );
        assert_eq!(
            l.judge(2 * MB, 100, W, b, t0 + secs(23)),
            LinkState::Congested
        );
        assert!(matches!(
            l.judge(2 * MB, 100, W, b, t0 + secs(30)),
            LinkState::Dead(w) if w.contains("took nothing")
        ));
    }

    #[test]
    fn bytes_stuck_unacknowledged_past_an_ack_step_count_as_backlog() {
        let mut l = Link::default();
        let t0 = Instant::now();
        let b = Duration::ZERO;
        assert_eq!(l.unacked_excess(9 * MB), 0, "nothing acknowledged yet");
        l.judge(MB, 1_250_000, W, b, t0);
        l.judge(2 * MB, 2_500_000, W, b, t0 + secs(1));
        assert_eq!(l.unacked_excess(3 * MB), 0, "within one ack step: normal");
        assert_eq!(
            l.unacked_excess(5 * MB),
            1_250_000,
            "past it: stuck in the kernel"
        );
    }

    #[test]
    fn a_server_that_never_acks_is_judged_on_bytes_taken() {
        let mut l = Link::default();
        let t0 = Instant::now();
        let b = Duration::ZERO;
        assert_eq!(l.judge(9 * MB, 0, 0, b, t0), LinkState::Flowing);
        assert_eq!(
            l.judge(9 * MB, 0, 0, Duration::from_secs(3), t0 + secs(1)),
            LinkState::Congested
        );
        assert!(matches!(
            l.judge(9 * MB, 0, 0, b, t0 + secs(10)),
            LinkState::Dead(_)
        ));
    }

    #[test]
    fn a_full_backlog_drops_to_the_next_keyframe_that_fits() {
        let mut g = GopGate::default();
        let ok = Duration::from_secs(9);
        let full = BACKLOG_MAX;
        // (header, keyframe, backlog) → sent?
        let run = [
            ((false, true, ok), true),
            ((false, false, ok), true),
            ((false, false, full), false), // overflow mid-GOP: the rest of it goes
            ((false, false, ok), false),   // even once there's room again
            ((true, false, full), true),   // stream headers always go
            ((false, true, full), false),  // a keyframe that doesn't fit: that GOP too
            ((false, false, ok), false),
            ((false, true, ok), true), // the next keyframe that fits starts sending again
            ((false, false, ok), true),
        ];
        for (i, ((h, k, b), want)) in run.into_iter().enumerate() {
            assert_eq!(g.admit(h, k, b), want, "tag {i}");
        }
    }

    #[test]
    fn the_bitrate_steps_down_to_its_floor_and_back_up_when_clear() {
        let cfg = AdaptiveBitrate::new(AdaptiveBitrate::default_min_kbps(4500));
        assert_eq!(cfg.min_kbps, 1800);
        let mut c = BitrateControl::new(cfg, 4500);
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        assert_eq!(c.update(0, at(0)), None);
        assert_eq!(c.update(1500, at(100)), Some(2970), "×0.66");
        assert_eq!(c.update(2000, at(1000)), None, "a step needs time to land");
        assert_eq!(c.update(2000, at(2100)), Some(1960));
        assert_eq!(c.update(2500, at(4100)), Some(1800), "the floor");
        assert_eq!(c.update(3000, at(6100)), None);
        // Draining (between a quarter and all of the threshold): hold.
        assert_eq!(c.update(600, at(8000)), None);
        assert_eq!(c.update(600, at(60_000)), None);
        // Clear for 30 s: up a tenth of the target at a time, each after another 30 s.
        assert_eq!(c.update(100, at(61_000)), None);
        assert_eq!(c.update(100, at(90_000)), None);
        assert_eq!(c.update(100, at(91_000)), Some(2250));
        assert_eq!(c.update(0, at(100_000)), None);
        assert_eq!(c.update(0, at(121_000)), Some(2700));
        // Congested again: straight back down, from where it got to.
        assert_eq!(c.update(1200, at(121_500)), None, "not right after a step");
        assert_eq!(
            c.update(1200, at(123_000)),
            Some(1800),
            "2700 × 0.66, floored"
        );
        let mut steps = 0;
        for s in 0..20 {
            if c.update(0, t0 + secs(200 + s * 30)).is_some() {
                steps += 1;
            }
        }
        assert_eq!(c.current, 4500, "back to the target, and no further");
        assert!(steps <= 7, "{steps}");
    }

    #[test]
    fn a_floor_over_the_target_is_the_target() {
        let mut c = BitrateControl::new(AdaptiveBitrate::new(9000), 4500);
        assert_eq!(c.update(5000, Instant::now()), None, "nowhere to go");
        assert_eq!(c.current, 4500);
    }

    #[test]
    fn an_adaptive_encoder_restarts_at_the_bitrate_it_got_to() {
        let mut enc = StreamEncoderUnit::new(STREAM, (1920, 1080, 60), VA, &feeds())
            .with_adaptive_bitrate(AdaptiveBitrate::new(1000));
        assert_eq!(enc.bitrate_kbps(), 4500);
        enc.adaptive.as_mut().unwrap().update(5000, Instant::now());
        assert_eq!(enc.bitrate_kbps(), 2970);
        let d = enc.description();
        assert!(d.contains("vah264enc bitrate=2970 "), "{d}");
        assert!(d.contains(" name=cw-enc ! h264parse"), "{d}");
        assert_eq!(
            enc.metrics().last(),
            Some(&("bitrate_kbps", 2970.0)),
            "shown in the stats"
        );
    }

    #[test]
    fn the_hub_reports_its_destinations_worst_backlog() {
        gst::init().unwrap();
        let hub = Arc::new(FlvHub::default());
        assert_eq!(hub.worst_backlog_ms(), 0);
        let a = DestinationUnit::new("rtmp://x/app/a", hub.clone());
        let b = DestinationUnit::new("rtmp://x/app/b", hub.clone());
        a.gauge.store(300, Ordering::Relaxed);
        b.gauge.store(2400, Ordering::Relaxed);
        assert_eq!(hub.worst_backlog_ms(), 2400);
        drop(b);
        assert_eq!(
            hub.worst_backlog_ms(),
            300,
            "a destination gone is off the hub"
        );
    }

    #[test]
    fn a_destination_queues_ten_seconds_behind_a_gate() {
        let d = DestinationUnit::description();
        assert_eq!(BACKLOG_MAX, Duration::from_secs(10));
        // The queue's own cap sits past the gate's, so it never leaks single frames.
        assert!(
            d.contains("queue name=backlog max-size-time=15000000000 "),
            "{d}"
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
