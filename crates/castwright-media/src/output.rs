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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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
use crate::program_tap::ProgramTap;
use crate::record_pause::{Cutter, Held, RecordPause, RunningTime};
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

/// Program's audio, AAC-encoded, from `tap`'s own channel. Before the encode starts there's no
/// tap, and the description shows Program's base name.
fn program_audio(tap: Option<&ProgramTap>) -> String {
    let channel = tap.map_or(PROGRAM_AUDIO_CHANNEL, ProgramTap::channel);
    format!(
        "interaudiosrc channel={channel} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 \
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

/// How long flvmux waits for a late frame before muxing what it has. FLV keeps one clock
/// for audio and video, so flvmux stamps a tag that arrives behind one it already sent with
/// that one's time: a frame the encoder took too long over went out with the audio's
/// timestamp, two video tags shared a DTS, and destinations can reject that
/// (castwright/castwright#751). It costs nothing while both streams flow: the wait only runs
/// while one of them has nothing queued. 100 ms was too little for a slow encode (CI's
/// macOS runner, a busy bench): frames were seen up to ~190 ms late. A stall past even 1 s
/// still happens on a loaded machine; [`DtsClamp`] keeps those tags' DTS moving forward.
const MUX_LATENCY_NS: u64 = 1_000_000_000;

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
    /// The last timestamp each stream's tags went out with (see [`DtsClamp`]).
    clamp: Mutex<DtsClamp>,
    /// Each destination's link, for an adaptive encoder (#608).
    links: Mutex<Vec<std::sync::Weak<LinkGauge>>>,
    /// What the stream sends now, video plus audio and framing, in kbps: what a destination
    /// paces its catch-up against (#637). 0 until an encoder says.
    stream_kbps: AtomicU32,
    /// What a new subscriber is handed first (#803): see [`Replay`].
    replay: Mutex<Replay>,
    /// The encoder publishing here, for its running time: the base its buffers are stamped in.
    clock: Mutex<Option<gst::glib::WeakRef<gst::Pipeline>>>,
}

/// What a hub of the stream's encoded video or audio keeps for a recording that starts in the
/// middle of a keyframe interval (#803): it starts at the stream's last keyframe, before its
/// start press, instead of losing up to an interval waiting for the next one.
#[derive(Default)]
struct Replay {
    keep: Keep,
    buffers: std::collections::VecDeque<gst::Buffer>,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Keep {
    /// Nothing: an FLV hub's destinations take the stream from now.
    #[default]
    Nothing,
    /// The last keyframe and the frames after it.
    Gop,
    /// The last few seconds, as far back as a keyframe can be.
    Recent,
}

impl Replay {
    /// Video past this many frames since its keyframe means a lost keyframe: start over.
    const MAX_GOP: usize = 600;
    /// Audio this far behind the newest goes: more than any keyframe interval.
    const RECENT_NS: u64 = 5_000_000_000;

    fn take(&mut self, buf: &gst::Buffer) {
        match self.keep {
            Keep::Nothing => {}
            Keep::Gop => {
                if !buf.flags().contains(gst::BufferFlags::DELTA_UNIT) {
                    self.buffers.clear();
                } else if self.buffers.is_empty() || self.buffers.len() >= Self::MAX_GOP {
                    self.buffers.clear();
                    return;
                }
                self.buffers.push_back(buf.clone());
            }
            Keep::Recent => {
                self.buffers.push_back(buf.clone());
                let newest = buf.pts().map_or(0, gst::ClockTime::nseconds);
                while self.buffers.front().is_some_and(|b| {
                    b.pts()
                        .is_none_or(|t| t.nseconds() + Self::RECENT_NS < newest)
                }) {
                    self.buffers.pop_front();
                }
            }
        }
    }
}

/// A destination's [`LinkLoad`], shared with its encoder through the hub.
#[derive(Debug, Default)]
pub struct LinkGauge {
    backlog_ms: AtomicU64,
    kbps: AtomicU64,
    starved: AtomicBool,
}

impl LinkGauge {
    pub fn store(&self, l: LinkLoad) {
        self.backlog_ms.store(l.backlog_ms, Ordering::Relaxed);
        self.kbps.store(l.kbps, Ordering::Relaxed);
        self.starved.store(l.starved, Ordering::Relaxed);
    }

    pub fn load(&self) -> LinkLoad {
        LinkLoad {
            backlog_ms: self.backlog_ms.load(Ordering::Relaxed),
            kbps: self.kbps.load(Ordering::Relaxed),
            starved: self.starved.load(Ordering::Relaxed),
        }
    }
}

/// Whether an FLV buffer is a video tag (not the file header, an audio or a script tag).
fn is_flv_video(buf: &gst::BufferRef) -> bool {
    !buf.flags().contains(gst::BufferFlags::HEADER)
        && buf.map_readable().is_ok_and(|m| m.first() == Some(&9))
}

/// Keeps each stream's FLV timestamps moving forward on the way out of flvmux.
///
/// FLV has one clock for audio and video, so flvmux stamps a tag that arrives behind one it
/// already sent with that one's time. [`MUX_LATENCY_NS`] covers a frame that's a little late,
/// but an encode stalled past it (a loaded machine, CI's macOS runner) comes out as a run of
/// late tags all stamped with the same time: two video tags, or five audio ones, on one DTS
/// (castwright/castwright#751). An RTMP ingest wants each stream's DTS to rise, so a tag that
/// doesn't move past its stream's last one goes out 1 ms after it. Only for a small step back:
/// flvmux never stamps a tag behind the last one, so a big one is a new timeline, not a late
/// tag, and clamping it would pin every tag after it to +1 ms.
#[derive(Default)]
struct DtsClamp {
    /// The last timestamp in ms of the audio and the video tags.
    last: [Option<u32>; 2],
    /// Tags moved so far, for the log.
    moved: u64,
}

impl DtsClamp {
    /// Past this far back a tag starts a new timeline.
    const NEW_TIMELINE_MS: u32 = 5_000;

    fn apply(&mut self, buffer: &mut gst::Buffer) {
        if buffer.flags().contains(gst::BufferFlags::HEADER) {
            return;
        }
        let Some((stream, ms)) = buffer
            .map_readable()
            .ok()
            .and_then(|m| Some((flv_stream(&m)?, flv_tag_ms(&m)?)))
        else {
            return;
        };
        let to = match self.last[stream] {
            Some(last) if ms <= last && last - ms < Self::NEW_TIMELINE_MS => last.saturating_add(1),
            _ => ms,
        };
        self.last[stream] = Some(to);
        if to == ms {
            return;
        }
        let b = buffer.make_mut();
        if let Ok(mut m) = b.map_writable() {
            set_flv_tag_ms(&mut m, to);
        }
        let shift = gst::ClockTime::from_mseconds(u64::from(to - ms));
        if let Some(dts) = b.dts() {
            b.set_dts(dts + shift);
        }
        if let Some(pts) = b.pts() {
            b.set_pts(pts + shift);
        }
        self.moved += 1;
        if self.moved.is_power_of_two() {
            tracing::warn!(
                stream = if stream == 1 { "video" } else { "audio" },
                from_ms = ms,
                to_ms = to,
                moved = self.moved,
                "stream: flvmux stamped a late tag on its stream's last time; moved it 1 ms on"
            );
        }
    }
}

/// Which stream an FLV tag belongs to: 0 audio, 1 video, `None` for anything else.
fn flv_stream(tag: &[u8]) -> Option<usize> {
    match tag.first() {
        Some(8) => Some(0),
        Some(9) => Some(1),
        _ => None,
    }
}

/// An FLV tag's timestamp in ms: 24 bits big-endian at bytes 4–6, the top 8 at byte 7.
fn flv_tag_ms(tag: &[u8]) -> Option<u32> {
    (tag.len() >= 11).then(|| u32::from_be_bytes([tag[7], tag[4], tag[5], tag[6]]))
}

fn set_flv_tag_ms(tag: &mut [u8], ms: u32) {
    let [top, hi, mid, lo] = ms.to_be_bytes();
    tag[4..8].copy_from_slice(&[hi, mid, lo, top]);
}

impl FlvHub {
    /// Publish a muxed FLV tag. Video tags are numbered in their `offset`, so a destination
    /// can count the ones it never sent (dropped here or in its backlog) from the gaps.
    fn publish_flv(&self, caps: Option<gst::Caps>, mut buffer: gst::Buffer) {
        self.clamp.lock().unwrap().apply(&mut buffer);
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
        let mut subscribers = self.subscribers.lock().unwrap();
        // Under the subscribers' lock, so a new one gets each buffer once: replayed or sent.
        self.replay.lock().unwrap().take(&buffer);
        subscribers.retain(|tx| match tx.try_send(buffer.clone()) {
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

    /// A new encode starts its timestamps over: forget the last one's.
    fn new_timeline(&self) {
        *self.clamp.lock().unwrap() = DtsClamp::default();
        self.replay.lock().unwrap().buffers.clear();
    }

    /// A hub of the stream's encoded video (`gop`) or audio, for recordings of it: a new
    /// subscriber gets the last keyframe interval first. See [`Replay`].
    fn replaying(gop: bool) -> Self {
        let hub = Self::default();
        hub.replay.lock().unwrap().keep = if gop { Keep::Gop } else { Keep::Recent };
        hub
    }

    fn subscribe(&self) -> Receiver<gst::Buffer> {
        let mut subscribers = self.subscribers.lock().unwrap();
        let replay = self.replay.lock().unwrap();
        // ~5 s of tags at 60 fps video + audio, on top of what's replayed.
        let (tx, rx) = mpsc::sync_channel(600 + replay.buffers.len());
        for b in &replay.buffers {
            let _ = tx.try_send(b.clone());
        }
        subscribers.push(tx);
        rx
    }

    /// The running time of the encoder publishing here, ns: the base its buffers are stamped
    /// in. `None` while none runs.
    fn running_time(&self) -> Option<u64> {
        let p = self.clock.lock().unwrap().as_ref()?.upgrade()?;
        p.current_running_time().map(gst::ClockTime::nseconds)
    }

    fn set_clock(&self, p: Option<&gst::Pipeline>) {
        *self.clock.lock().unwrap() = p.map(|p| p.downgrade());
    }

    /// The FLV caps, including the stream headers a late joiner needs.
    pub fn caps(&self) -> Option<gst::Caps> {
        self.caps.lock().unwrap().clone()
    }

    /// Where a destination reports its link for [`Self::links`]. Dropping the gauge takes it
    /// off the hub.
    pub fn link_gauge(&self) -> Arc<LinkGauge> {
        let gauge = Arc::new(LinkGauge::default());
        self.links.lock().unwrap().push(Arc::downgrade(&gauge));
        gauge
    }

    /// Every destination's link right now.
    pub fn links(&self) -> Vec<LinkLoad> {
        self.links_but(None)
    }

    /// Every other destination's link: all but `me`'s.
    pub fn other_links(&self, me: &Arc<LinkGauge>) -> Vec<LinkLoad> {
        self.links_but(Some(me))
    }

    fn links_but(&self, me: Option<&Arc<LinkGauge>>) -> Vec<LinkLoad> {
        let mut gauges = self.links.lock().unwrap();
        gauges.retain(|g| g.strong_count() > 0);
        gauges
            .iter()
            .filter_map(|g| g.upgrade())
            .filter(|g| me.is_none_or(|m| !Arc::ptr_eq(g, m)))
            .map(|g| g.load())
            .collect()
    }

    /// What the stream sends now (video plus audio and framing), in kbps; 0 if unknown.
    pub fn stream_kbps(&self) -> u32 {
        self.stream_kbps.load(Ordering::Relaxed)
    }

    fn set_stream_kbps(&self, video_kbps: u32) {
        self.stream_kbps.store(
            video_kbps.saturating_add(AdaptiveBitrate::AUDIO_AND_FRAMING_KBPS),
            Ordering::Relaxed,
        );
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
    // The timestamp of the last tag to leave the backlog for the sink (u64::MAX: none yet).
    let out = Arc::new(AtomicU64::new(u64::MAX));
    if let Some(pad) = backlog.as_ref().and_then(|q| q.static_pad("src")) {
        let out = out.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(t) = info.buffer().and_then(|b| b.dts_or_pts()) {
                out.store(t.nseconds(), Ordering::Relaxed);
            }
            gst::PadProbeReturn::Ok
        });
    }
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
                // How far behind what's going out this tag would sit; the queue's level until
                // anything has gone out.
                let sending = out.load(Ordering::Relaxed);
                let behind = match buf.dts_or_pts() {
                    Some(t) if sending != u64::MAX => t.nseconds().saturating_sub(sending),
                    _ => backlog
                        .as_ref()
                        .map_or(0, |q| q.property::<u64>("current-level-time")),
                };
                let was_dropping = gate.dropping;
                if !gate.admit(Tag::of(&buf), Duration::from_nanos(behind)) {
                    if !was_dropping {
                        runs += 1;
                        tracing::warn!(
                            behind_ms = behind / 1_000_000,
                            runs,
                            "stream: the send backlog is full; dropping video to the next keyframe"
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
    pause: RecordPause,
    finish: Arc<AtomicU64>,
) -> Result<(Arc<std::sync::atomic::AtomicBool>, JoinHandle<()>), String> {
    let (vrx, arx) = (video.subscribe(), audio.subscribe());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::Builder::new()
        .name("cw-recording".into())
        .spawn(move || {
            let mut start: Option<gst::ClockTime> = None;
            // Audio waiting for the video to decide which side of a pause's cut it's on.
            let mut held = Held::default();
            let shift = |mut buf: gst::Buffer, by: gst::ClockTime| {
                let b = buf.make_mut();
                let (pts, dts) = (b.pts(), b.dts());
                b.set_pts(pts.map(|t| t.saturating_sub(by)));
                b.set_dts(dts.map(|t| t.saturating_sub(by)));
                buf
            };
            let push_audio = |held: &mut Held, buf: Option<gst::Buffer>, s: gst::ClockTime| {
                for (b, by) in held.offer(&pause, buf) {
                    if asrc
                        .push_buffer(shift(b, s + gst::ClockTime::from_nseconds(by)))
                        .is_err()
                    {
                        return false;
                    }
                }
                true
            };
            // Stopping: whether each stream got past the stop press, and since when nothing came.
            let (mut video_done, mut audio_done, mut quiet) = (false, false, None::<Instant>);
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                let mut idle = true;
                let until = finish.load(Ordering::Relaxed);
                if until != RUNNING {
                    // Everything drawn before the stop press is in: done. So is a stream that
                    // went quiet (its encoder stopped first), or one that never started.
                    let quiet_for = quiet.get_or_insert_with(Instant::now).elapsed();
                    if start.is_none()
                        || (video_done && audio_done)
                        || quiet_for > Duration::from_millis(300)
                    {
                        break;
                    }
                }
                while let Ok(buf) = vrx.try_recv() {
                    idle = false;
                    let t = buf.dts_or_pts().map_or(0, gst::ClockTime::nseconds);
                    if t >= until {
                        video_done = true;
                        continue;
                    }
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
                            pause.started_at(t.nseconds());
                            *start.insert(t)
                        }
                    };
                    let key = !buf.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    // A pause's cut drops it, or moves it back by the cuts before it.
                    if let Some(by) = pause.video(t, key)
                        && vsrc
                            .push_buffer(shift(buf, s + gst::ClockTime::from_nseconds(by)))
                            .is_err()
                    {
                        return;
                    }
                    if !push_audio(&mut held, None, s) {
                        return;
                    }
                }
                while let Ok(buf) = arx.try_recv() {
                    idle = false;
                    let Some(s) = start else { continue };
                    if buf.pts().is_none_or(|p| p < s) {
                        continue;
                    }
                    if buf.pts().is_some_and(|p| p.nseconds() >= until) {
                        audio_done = true;
                        continue;
                    }
                    if !push_audio(&mut held, Some(buf), s) {
                        return;
                    }
                }
                if idle {
                    std::thread::sleep(Duration::from_millis(5));
                } else {
                    quiet = None;
                }
            }
            // What the video has placed goes in; audio still waiting on a cut that never
            // closed was in it.
            if let Some(s) = start {
                let _ = push_audio(&mut held, None, s);
            }
        })
        .map_err(|e| format!("feeder thread: {e}"))?;
    Ok((stop, thread))
}

/// A recording of the stream's feeder, running: no stop press yet.
const RUNNING: u64 = u64::MAX;

/// How long a recording of the stream waits at a stop for what was drawn before it to come out
/// of a busy encoder.
const STOP_DRAIN: Duration = Duration::from_secs(3);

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

/// How a stream encoder steps its bitrate while its destinations' links can't keep up
/// (castwright/castwright#608). Down while a destination's backlog is over `congested_ms` and
/// its link is taking less than the stream (a squeeze, not a blackout: during a blackout a
/// lower bitrate doesn't help, the backlog drains at line rate once the link is back). Back up
/// by `up_step` of the target after `clean_for` with no link congested, if every backlog is
/// under half the threshold right then. A step up the link can't take, stepped back down within
/// [`UP_REVERSED_WITHIN`], doubles the wait before the next one. Never more than one
/// change every `change_every`: each change can reconfigure the encoder (VA encoders restart
/// their session), so a squeeze coalesces into one step to under what the link is taking.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdaptiveBitrate {
    /// The floor.
    pub min_kbps: u32,
    /// A backlog over this is congested.
    pub congested_ms: u64,
    /// At least this long between two changes.
    pub change_every: Duration,
    /// Clear this long before each step back up.
    pub clean_for: Duration,
    /// Each step up, as a share of the target.
    pub up_step: f64,
}

impl AdaptiveBitrate {
    /// What a step down keeps, at most.
    const DOWN: f64 = 0.66;
    /// A step down goes at most to this share of what the link is taking, leaving it room to
    /// drain the backlog.
    const UNDER_LINK: f64 = 0.8;
    /// What a destination sends beside the video: 160 kbps of AAC, plus FLV and RTMP framing.
    const AUDIO_AND_FRAMING_KBPS: u32 = 250;
    /// The lowest floor: 10% of the target, and never under this.
    const LOWEST_FLOOR_KBPS: u32 = 300;

    pub fn new(min_kbps: u32) -> Self {
        Self {
            min_kbps,
            congested_ms: CONGESTED_AT.as_millis() as u64,
            change_every: Duration::from_secs(10),
            clean_for: Duration::from_secs(20),
            up_step: 0.15,
        }
    }

    /// The floor when the config sets none: 40% of the target.
    pub fn default_min_kbps(bitrate_kbps: u32) -> u32 {
        bitrate_kbps.saturating_mul(2) / 5
    }

    /// The floor actually used for `target`: at least 10% of it and 300 kbps, at most all of it.
    fn floor(min_kbps: u32, target: u32) -> u32 {
        min_kbps
            .max(target / 10)
            .max(Self::LOWEST_FLOOR_KBPS)
            .min(target)
    }
}

/// One destination's link, as the encoder sees it through the hub.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LinkLoad {
    /// Queued plus stuck unacknowledged, in ms.
    pub backlog_ms: u64,
    /// What the link took over the last few seconds ([`LINK_RATE_OVER`]), in kbps; 0 before
    /// it's measured.
    pub kbps: u64,
    /// Something waiting to go, and the link has taken nothing for [`SEND_PAUSE`]: another
    /// destination on the same uplink may be taking it all (#637).
    pub starved: bool,
}

impl LinkLoad {
    /// Congested and still moving: the backlog is building but the link takes bytes.
    fn congested_and_moving(&self) -> bool {
        self.backlog_ms > CONGESTED_AT.as_millis() as u64 && self.kbps > 0
    }
}

/// The bitrate an [`AdaptiveBitrate`] encoder runs at, polled with its destinations' links.
#[derive(Debug, Clone)]
struct BitrateControl {
    cfg: AdaptiveBitrate,
    target: u32,
    current: u32,
    last_change: Option<Instant>,
    clean_since: Option<Instant>,
    /// Since when a link has been squeezed: congested and still moving, slower than the
    /// stream. With the last time it was, and the rate it took then.
    squeezed_since: Option<Instant>,
    squeezed_last: Option<(Instant, u64)>,
    /// When the last step up took.
    last_up: Option<Instant>,
    /// How long it must be clear before the next step up: `clean_for`, doubled each time a
    /// step up is undone soon after.
    up_wait: Duration,
}

/// A step down this soon after a step up undoes it: the link couldn't take the higher rate.
const UP_REVERSED_WITHIN: Duration = Duration::from_secs(60);
/// The longest wait before a step up, however often they've been undone.
const UP_WAIT_MAX: Duration = Duration::from_secs(160);

/// How long a link must stay squeezed before a step down. As a blackout starts a link still
/// shows the last bytes it took for a second or two, and that isn't a squeeze.
const SQUEEZED_FOR: Duration = Duration::from_secs(5);
/// A squeezed link may take nothing for this long and still be squeezed: a slow link takes
/// bytes in bursts, a second or so apart.
const SQUEEZE_GAP: Duration = Duration::from_secs(2);

impl BitrateControl {
    fn new(cfg: AdaptiveBitrate, target: u32) -> Self {
        Self {
            cfg: AdaptiveBitrate {
                min_kbps: AdaptiveBitrate::floor(cfg.min_kbps, target),
                ..cfg
            },
            target,
            current: target,
            last_change: None,
            clean_since: None,
            squeezed_since: None,
            squeezed_last: None,
            last_up: None,
            up_wait: cfg.clean_for,
        }
    }

    /// The bitrate to change to, if any. Call [`Self::changed`] once it took.
    fn update(&mut self, links: &[LinkLoad], now: Instant) -> Option<u32> {
        let cfg = self.cfg;
        let due = self
            .last_change
            .is_none_or(|t| now.duration_since(t) >= cfg.change_every);
        let stream = u64::from(self.current + AdaptiveBitrate::AUDIO_AND_FRAMING_KBPS);
        // Congested links still moving, slower than the stream: the slowest one.
        let squeezed = links
            .iter()
            .filter(|l| l.backlog_ms > cfg.congested_ms && l.kbps > 0 && l.kbps < stream)
            .map(|l| l.kbps)
            .min();
        match squeezed {
            Some(kbps) => {
                self.squeezed_since.get_or_insert(now);
                self.squeezed_last = Some((now, kbps));
            }
            None if self
                .squeezed_last
                .is_none_or(|(t, _)| now.duration_since(t) >= SQUEEZE_GAP) =>
            {
                (self.squeezed_since, self.squeezed_last) = (None, None);
            }
            None => {}
        }
        if links.iter().any(|l| l.backlog_ms > cfg.congested_ms) {
            self.clean_since = None;
            // Squeezed right now, and for a while: as a blackout starts the link's rate fades
            // to nothing over a few seconds, and that isn't a squeeze.
            let (Some(since), Some(link)) = (self.squeezed_since, squeezed) else {
                return None;
            };
            if !due || self.current <= cfg.min_kbps || now.duration_since(since) < SQUEEZED_FOR {
                return None;
            }
            // One step to under what the link takes, rather than a third at a time.
            let fits = (link as f64 * AdaptiveBitrate::UNDER_LINK) as u32;
            let fits = fits.saturating_sub(AdaptiveBitrate::AUDIO_AND_FRAMING_KBPS);
            let third = (f64::from(self.current) * AdaptiveBitrate::DOWN).round() as u32;
            let down = fits.min(third).max(cfg.min_kbps);
            return (down != self.current).then_some(down);
        }
        // Clear: no link congested. A backlog under the threshold comes and goes with the
        // link's acks, and more so at a lower bitrate (the same bytes in flight are more ms of
        // it), so it doesn't restart the clock (the bench sat at the floor for 46 minutes when
        // it did, 2026-12-17). It only holds a step up while it's over half the threshold.
        let clean = *self.clean_since.get_or_insert(now);
        if links.iter().any(|l| l.backlog_ms > cfg.congested_ms / 2) {
            return None; // draining: hold
        }
        if self.current < self.target && due && now.duration_since(clean) >= self.up_wait {
            let step = ((f64::from(self.target) * cfg.up_step).round() as u32).max(1);
            let up = (self.current + step).min(self.target);
            return (up != self.current).then_some(up);
        }
        None
    }

    /// The encoder took `kbps`.
    fn changed(&mut self, kbps: u32, now: Instant) {
        if kbps > self.current {
            self.last_up = Some(now);
        } else if self
            .last_up
            .is_some_and(|t| now.duration_since(t) < UP_REVERSED_WITHIN)
        {
            self.up_wait = (self.up_wait * 2).min(UP_WAIT_MAX);
        }
        if kbps >= self.target {
            self.up_wait = self.cfg.clean_for; // back at the target: start over
        }
        self.current = kbps;
        self.last_change = Some(now);
        self.clean_since = Some(now); // a step up waits another `clean_for`
    }
}

/// Whether a running encoder can take a new bitrate: a writable `bitrate` in kbps as a
/// `guint`, as x264enc, the VA, VideoToolbox and NVENC encoders all have.
fn can_set_bitrate(enc: &gst::Element) -> bool {
    enc.find_property("bitrate").is_some_and(|p| {
        p.value_type() == u32::static_type() && p.flags().contains(gst::glib::ParamFlags::WRITABLE)
    })
}

/// Set a running encoder's bitrate, without restarting the encode, and read it back: `true`
/// if it took. An Intel Mac's VideoToolbox peak limit follows it.
fn set_bitrate(enc: &gst::Element, kbps: u32) -> bool {
    if !can_set_bitrate(enc) {
        return false;
    }
    enc.set_property("bitrate", kbps);
    if enc.find_property("data-rate-limits").is_some_and(|p| {
        p.value_type() == String::static_type()
            && p.flags().contains(gst::glib::ParamFlags::WRITABLE)
    }) {
        let peak = kbps.saturating_mul(5) / 4;
        enc.set_property("data-rate-limits", format!("{peak},1"));
    }
    enc.property::<u32>("bitrate") == kbps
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
    /// What it encodes at now.
    kbps: u32,
    /// Its own channel of Program's audio while it runs (#619).
    audio: Option<ProgramTap>,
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
            es: (
                Arc::new(FlvHub::replaying(true)),
                Arc::new(FlvHub::replaying(false)),
            ),
            feeder: None,
            inner: None,
            lag: Arc::default(),
            queued: 0,
            adaptive: None,
            kbps: 0,
            audio: None,
        }
        .at_target()
    }

    fn at_target(mut self) -> Self {
        self.kbps = self.spec.bitrate_kbps;
        self
    }

    /// Step the bitrate down while a destination's backlog builds, and back up once it's
    /// clear (castwright/castwright#608).
    pub fn with_adaptive_bitrate(mut self, cfg: AdaptiveBitrate) -> Self {
        self.adaptive = Some(BitrateControl::new(cfg, self.spec.bitrate_kbps));
        self
    }

    /// The bitrate it encodes at now.
    pub fn bitrate_kbps(&self) -> u32 {
        self.kbps
    }

    /// Change the running encode's bitrate without restarting it: `true` if the encoder took
    /// it. Logged with the old and new rate and the element, to line up with what the stream
    /// did. An encoder that won't take it turns adaptive bitrate off.
    pub fn apply_bitrate(&mut self, kbps: u32, why: &str) -> bool {
        let element = encoder_element(self.spec.codec, self.caps);
        let Some(enc) = self.inner.as_ref().and_then(|i| i.element("cw-enc")) else {
            return false;
        };
        let old = self.kbps;
        if !set_bitrate(&enc, kbps) {
            tracing::warn!(
                element,
                old,
                new = kbps,
                "the encoder didn't take a new bitrate; adaptive bitrate is off"
            );
            self.adaptive = None;
            return false;
        }
        tracing::info!(
            element,
            old,
            new = kbps,
            target = self.spec.bitrate_kbps,
            why,
            "stream: encoder bitrate changed"
        );
        self.kbps = kbps;
        self.hub.set_stream_kbps(kbps);
        if let Some(ctl) = self.adaptive.as_mut() {
            ctl.changed(kbps, Instant::now());
        }
        true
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
             flvmux name=mux streamable=true latency={MUX_LATENCY_NS} ! identity name=cw-tap silent=true \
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
            program_audio(self.audio.as_ref())
        )
    }
}

impl Unit for StreamEncoderUnit {
    fn start(&mut self) -> Result<(), String> {
        self.audio = Some(ProgramTap::open());
        self.hub.new_timeline();
        self.es.0.new_timeline();
        self.es.1.new_timeline();
        let mut inner = PipelineUnit::new(self.description(), Duration::from_secs(3));
        if let Err(e) = inner.start() {
            self.audio = None;
            return Err(e);
        }
        let sink = inner
            .element("flv")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .ok_or("encoder has no FLV appsink")?;
        // A recording of the stream reads its presses off this pipeline's running time.
        self.es
            .0
            .set_clock(sink.parent().and_downcast::<gst::Pipeline>().as_ref());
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
        if self.adaptive.is_some() && !inner.element("cw-enc").is_some_and(|e| can_set_bitrate(&e))
        {
            tracing::warn!(
                element = encoder_element(self.spec.codec, self.caps),
                "the encoder has no bitrate to change while running; adaptive bitrate is off"
            );
            self.adaptive = None;
        }
        self.lag.watch(&inner);
        self.hub.set_stream_kbps(self.kbps);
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
        self.es.0.set_clock(None);
        if let Some(mut inner) = self.inner.take() {
            inner.stop();
            self.lag.restart();
        }
        self.audio = None;
        self.queued = 0;
    }

    fn health(&mut self) -> UnitHealth {
        self.queued = EncodeLag::queued(self.inner.as_ref());
        if let Some(ctl) = self.adaptive.as_mut()
            && self.inner.is_some()
        {
            let links = self.hub.links();
            if let Some(kbps) = ctl.update(&links, Instant::now()) {
                let why = format!(
                    "links (backlog ms, kbps): {:?}",
                    links
                        .iter()
                        .map(|l| (l.backlog_ms, l.kbps))
                        .collect::<Vec<_>>()
                );
                self.apply_bitrate(kbps, &why);
            }
        }
        self.inner
            .as_mut()
            .map_or(UnitHealth::Failed("not running".into()), |i| i.health())
    }

    /// `frames_in`: frames pushed toward the encoder; `frames_skipped`: those it fell too far
    /// behind to take. Both count from the unit's creation. `bitrate_kbps`: what it encodes
    /// at now, lower than configured while an adaptive encode rides out a slow uplink. `fps`:
    /// what it encodes at, never over the canvas's rate (#636).
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        let (pushed, skipped) = self.lag.counts(self.queued);
        vec![
            ("frames_in", pushed as f64),
            ("frames_skipped", skipped as f64),
            ("bitrate_kbps", f64::from(self.bitrate_kbps())),
            ("fps", f64::from(self.spec.fps)),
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
/// How long a connection may go without progress before it's dead and reconnects: no ack for
/// this long past when one was due (or, from a server that never acknowledges, nothing taken
/// for this long).
const NO_PROGRESS: Duration = Duration::from_secs(10);
/// The most patience a link gets on its own: a dead one reconnects within this.
const NO_PROGRESS_MAX: Duration = Duration::from_secs(15);
/// The patience a link gets while another destination on the same uplink is congested and
/// still moving: a shared bottleneck, where one TCP flow can take the whole link for seconds
/// while it catches up its backlog. A reconnect then would only queue behind the same
/// congestion (castwright/castwright#637).
const STARVED_PATIENCE: Duration = Duration::from_secs(25);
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
    /// The usual gap between two acknowledgements: each new gap averaged in, so one long gap
    /// (the ack that ends a blackout) fades once acks come regularly again.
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

    /// Something waiting, and nothing taken for [`SEND_PAUSE`].
    fn starved(&self, backlog: Duration, now: Instant) -> bool {
        !backlog.is_zero()
            && self
                .sent
                .is_some_and(|(s, t)| s > 0 && now.duration_since(t) >= SEND_PAUSE)
    }

    /// `shared`: another destination on this uplink is congested and still moving, so this
    /// one taking nothing is more likely starved than dead: it gets [`STARVED_PATIENCE`].
    fn judge(
        &mut self,
        sent: u64,
        acked: u64,
        window: u64,
        backlog: Duration,
        shared: bool,
        now: Instant,
    ) -> LinkState {
        let (no_progress, most) = if shared {
            (STARVED_PATIENCE, STARVED_PATIENCE)
        } else {
            (NO_PROGRESS, NO_PROGRESS_MAX)
        };
        let since = *self.since.get_or_insert(now);
        match self.sent {
            Some((s, _)) if sent <= s => {}
            _ => self.sent = Some((sent, now)),
        }
        match self.acked {
            Some((a, _)) if acked <= a => {}
            Some((a, at)) => {
                let gap = now.duration_since(at);
                self.ack_gap = if self.ack_gap.is_zero() {
                    gap
                } else {
                    (self.ack_gap + gap) / 2
                };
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
            // Acks come a window at a time (4.4 s apart at 4500 kbps to Twitch), slower under
            // a squeeze, so the wait counts from when the next one was due.
            Some((a, at)) if window > 0 && sent.saturating_sub(a) > window + ACK_SLACK => {
                let patience = (self.ack_gap + no_progress).min(most);
                if now.duration_since(at) >= patience {
                    return LinkState::Dead(format!(
                        "the server acknowledged nothing for {} s",
                        now.duration_since(at).as_secs()
                    ));
                }
            }
            // Not due an ack yet, or a server that never acknowledges: bytes taken count, while
            // there's something to take.
            _ => {
                if !backlog.is_zero() && now.duration_since(last_sent) >= no_progress {
                    return LinkState::Dead(format!(
                        "the server took nothing for {} s",
                        now.duration_since(last_sent).as_secs()
                    ));
                }
            }
        }
        let stuck = !backlog.is_zero() && now.duration_since(last_sent) >= SEND_PAUSE;
        if backlog >= CONGESTED_AT || stuck {
            LinkState::Congested
        } else {
            LinkState::Flowing
        }
    }
}

/// While another destination is starved, this one sends at most this much over the stream's
/// rate: enough to catch up its own backlog, while leaving the other some of the link (#637).
const PACE_OVER_STREAM: f64 = 1.25;
/// What a paced destination may send at once, as time at the paced rate.
const PACE_BURST: Duration = Duration::from_millis(250);
/// The longest a paced destination waits before any one tag.
const PACE_SLEEP_MAX: Duration = Duration::from_millis(500);
/// How long the longer patience holds after another destination last looked congested and
/// moving. A squeezed link takes bytes in bursts, so its rate over a few seconds keeps
/// dropping to nothing mid-squeeze: without a hold the patience flickered on and off every
/// second or two on the bench (2026-12-18), and could lapse right when it mattered.
const SHARED_HOLD: Duration = Duration::from_secs(10);
/// How long pacing holds after another destination last looked starved, for the same reason.
const PACE_HOLD: Duration = Duration::from_secs(5);

/// A condition that stays on for a while after it was last seen.
#[derive(Debug, Default)]
struct Hold {
    until: Option<Instant>,
}

impl Hold {
    /// Whether it's on at `now`, with `seen` this poll.
    fn update(&mut self, seen: bool, hold: Duration, now: Instant) -> bool {
        if seen {
            self.until = Some(now + hold);
        }
        self.until.is_some_and(|u| now < u)
    }

    fn clear(&mut self) {
        self.until = None;
    }
}

/// A token bucket for a destination's sends, in time: each tag costs its bytes at the paced
/// rate, with up to [`PACE_BURST`] of credit built up while idle.
#[derive(Debug, Default)]
struct Pacer {
    /// When the bytes already let through will have gone at the paced rate.
    next: Option<Instant>,
}

impl Pacer {
    /// How long to wait before sending `bytes` at `kbps` (0: not pacing, no wait).
    fn delay(&mut self, bytes: usize, kbps: u32, now: Instant) -> Duration {
        if kbps == 0 {
            self.next = None;
            return Duration::ZERO;
        }
        let credit = now.checked_sub(PACE_BURST).unwrap_or(now);
        let start = self.next.map_or(credit, |n| n.max(credit));
        let cost = Duration::from_secs_f64(bytes as f64 * 8.0 / (f64::from(kbps) * 1000.0));
        let next = start + cost;
        self.next = Some(next);
        next.saturating_duration_since(now).min(PACE_SLEEP_MAX)
    }
}

/// Once dropping, a keyframe starts sending again only this far behind what's going out, so
/// the GOP it starts has room to fit.
const BACKLOG_RESUME: Duration = Duration::from_secs(8);

/// An FLV tag, as the gate sorts it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Tag {
    /// Stream headers: always sent.
    Header,
    /// Tiny next to video: always sent, so sound carries on through a dropped GOP.
    Audio,
    Video {
        keyframe: bool,
    },
}

impl Tag {
    fn of(buf: &gst::BufferRef) -> Self {
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            return Tag::Header;
        }
        match buf.map_readable() {
            Ok(m) if m.first() == Some(&9) => Tag::Video {
                keyframe: is_flv_keyframe(&m),
            },
            Ok(m) if m.first() == Some(&8) => Tag::Audio,
            _ => Tag::Header, // the file header or a script tag
        }
    }
}

/// Keeps a destination's backlog under [`BACKLOG_MAX`] by dropping whole runs of video: from
/// the frame that would overflow it up to the next keyframe that fits under
/// [`BACKLOG_RESUME`]. What's left of a GOP still decodes (only its tail is gone), and every
/// frame dropped shows in `frames_dropped`. A leaky queue dropped single frames mid-GOP
/// instead, smearing everything after them until the next keyframe.
///
/// It judges each tag by how far behind what's going out it would sit (its timestamp minus the
/// last one to leave the queue), not by the queue's level: after a dropped run the level
/// would jump by the whole gap the moment a keyframe went in.
#[derive(Debug, Default)]
struct GopGate {
    dropping: bool,
}

impl GopGate {
    /// Whether to send a tag on that would sit `behind` what's going out now.
    fn admit(&mut self, tag: Tag, behind: Duration) -> bool {
        let Tag::Video { keyframe } = tag else {
            return true;
        };
        if self.dropping {
            if keyframe && behind < BACKLOG_RESUME {
                self.dropping = false;
                return true;
            }
            return false;
        }
        if behind >= BACKLOG_MAX {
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
    /// The last rate the link took anything at: what a backlog drains at.
    drain_kbps: Option<f64>,
    /// (out-bytes-total, when) over the last [`LINK_RATE_OVER`], for the encoder.
    recent: std::collections::VecDeque<(u64, Instant)>,
    /// When this connection first sent anything: its rate means nothing to the encoder for
    /// [`LINK_WARMUP`] after.
    first_sent: Option<Instant>,
    backlog_ms: f64,
    /// Where the encoder reads this destination's link, to step its bitrate.
    gauge: Arc<LinkGauge>,
    /// The rate the sink is paced at, in kbps (0: not paced), while another destination is
    /// starved (#637).
    pace: Arc<AtomicU32>,
    /// Whether the last poll judged this link with [`STARVED_PATIENCE`], held for
    /// [`SHARED_HOLD`].
    shared: bool,
    shared_hold: Hold,
    /// Another destination starved lately, held for [`PACE_HOLD`].
    others_starved: Hold,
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
/// What the encoder judges a link's rate over. A slow link takes bytes in bursts a second or
/// two apart, so one second reads as nothing, then as more than the stream.
const LINK_RATE_OVER: Duration = Duration::from_secs(4);
/// How long after a connection first sends before the encoder reads its rate. A new
/// connection's TCP ramps up from a slow start while the first keyframes queue, and that looks
/// just like a squeeze: the bench stepped to its floor 10 s into a go-live (2026-12-17).
const LINK_WARMUP: Duration = Duration::from_secs(15);

impl DestinationUnit {
    /// `location` is the full RTMP(S) URL including the stream key. It never appears in logs.
    pub fn new(location: impl Into<String>, hub: Arc<FlvHub>) -> Self {
        Self {
            location: location.into(),
            gauge: hub.link_gauge(),
            hub,
            pace: Arc::default(),
            shared: false,
            shared_hold: Hold::default(),
            others_starved: Hold::default(),
            inner: None,
            feeder: None,
            link: Link::default(),
            congested: false,
            window: None,
            kbps: None,
            drain_kbps: None,
            recent: Default::default(),
            first_sent: None,
            backlog_ms: 0.0,
            bytes_before: 0,
            bytes_now: 0,
            frames: Arc::default(),
        }
    }

    /// The link's rate over the last [`LINK_RATE_OVER`], in kbps; 0 until it's been measured
    /// that long.
    fn link_rate(&mut self, sent: u64, now: Instant) -> u64 {
        if sent > 0 {
            self.first_sent.get_or_insert(now);
        }
        self.recent.push_back((sent, now));
        while self
            .recent
            .get(1)
            .is_some_and(|(_, t)| now.duration_since(*t) >= LINK_RATE_OVER)
        {
            self.recent.pop_front();
        }
        if self
            .first_sent
            .is_none_or(|t| now.duration_since(t) < LINK_WARMUP)
        {
            return 0; // warming up: not a rate to judge by, like a blackout
        }
        match self.recent.front() {
            Some(&(bytes, at)) if now.duration_since(at) >= LINK_RATE_OVER => {
                let secs = now.duration_since(at).as_secs_f64();
                (sent.saturating_sub(bytes) as f64 * 8.0 / 1000.0 / secs).round() as u64
            }
            _ => 0,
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
    ///
    /// `timeout=30`: rtmp2sink errors out a socket write that blocks past its timeout (5 s by
    /// default), which a blackout over 5 s does. The [`Link`] decides when a connection is
    /// dead (within [`NO_PROGRESS_MAX`], or [`STARVED_PATIENCE`] under a shared bottleneck);
    /// the sink's own timeout only backs it up.
    fn description() -> &'static str {
        "appsrc name=src is-live=true format=time do-timestamp=false max-bytes=0 max-buffers=0 \
         ! queue name=backlog max-size-time=20000000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream \
         ! identity name=cw-tap silent=true ! rtmp2sink name=sink async-connect=true sync=false timeout=30"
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
            // Paced while another destination is starved: blocks the backlog's thread, so
            // the wait builds up in the backlog like any slow link.
            let pace = self.pace.clone();
            let pacer = Mutex::new(Pacer::default());
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(buf) = info.buffer() {
                    let kbps = pace.load(Ordering::Relaxed);
                    let wait = pacer
                        .lock()
                        .unwrap()
                        .delay(buf.size(), kbps, Instant::now());
                    if !wait.is_zero() {
                        std::thread::sleep(wait);
                    }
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
        self.shared = false;
        self.shared_hold.clear();
        self.others_starved.clear();
        self.pace.store(0, Ordering::Relaxed);
        self.window = None;
        self.kbps = None;
        self.drain_kbps = None;
        self.recent.clear();
        self.first_sent = None;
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
        self.gauge.store(LinkLoad::default());
        self.congested = false;
        self.shared = false;
        self.shared_hold.clear();
        self.others_starved.clear();
        self.pace.store(0, Ordering::Relaxed);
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
        let tap = inner.health();
        if !matches!(tap, UnitHealth::Live { .. } | UnitHealth::Stalled) {
            self.congested = false;
            return tap;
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
        // Averaged over the windows the link took anything in, so the trickle as a blackout
        // starts doesn't make the backlog look like hours.
        if let Some(k) = self.kbps.filter(|k| *k > 0.0)
            && self.window.is_some_and(|(_, at)| at == now)
        {
            self.drain_kbps = Some(self.drain_kbps.map_or(k, |d| d * 0.8 + k * 0.2));
        }
        let hidden = match self.drain_kbps {
            Some(k) => {
                let excess = self.link.unacked_excess(sent) as f64;
                Duration::from_secs_f64((excess * 8.0 / 1000.0 / k).min(3600.0))
            }
            _ => Duration::ZERO,
        };
        let backlog = Duration::from_nanos(queued) + hidden;
        self.backlog_ms = backlog.as_secs_f64() * 1e3;
        let kbps = self.link_rate(sent, now);
        let others = self.hub.other_links(&self.gauge);
        let shared = self.shared_hold.update(
            others.iter().any(LinkLoad::congested_and_moving),
            SHARED_HOLD,
            now,
        );
        if shared != self.shared {
            if shared {
                tracing::info!(
                    patience_s = STARVED_PATIENCE.as_secs(),
                    "stream: another destination is congested on the same uplink; waiting longer before calling this link dead"
                );
            } else {
                tracing::info!(
                    "stream: no other destination congested; back to the usual patience"
                );
            }
            self.shared = shared;
        }
        let state = self.link.judge(sent, acked, window, backlog, shared, now);
        let starved = self.link.starved(backlog, now);
        self.gauge.store(LinkLoad {
            backlog_ms: backlog.as_millis() as u64,
            kbps,
            starved,
        });
        let stream = self.hub.stream_kbps();
        let others_starved =
            self.others_starved
                .update(others.iter().any(|l| l.starved), PACE_HOLD, now);
        let pace = if stream > 0 && !starved && others_starved {
            (f64::from(stream) * PACE_OVER_STREAM).round() as u32
        } else {
            0
        };
        let was = self.pace.swap(pace, Ordering::Relaxed);
        if (was == 0) != (pace == 0) {
            if pace > 0 {
                tracing::info!(
                    pace_kbps = pace,
                    "stream: another destination is starved; pacing this one's catch-up"
                );
            } else {
                tracing::info!("stream: no destination starved; pacing off");
            }
        }
        self.congested = state == LinkState::Congested;
        verdict(tap, state, backlog)
    }
}

/// A destination's health from its pipeline's (`tap`, frames reaching the sink) and its
/// link's. A sink blocked on a slow link stops the tap long before the connection is dead —
/// that's the backpressure that fills the backlog — so a stalled tap with something waiting
/// to go is the link's to judge (#608). A stalled tap with nothing waiting is the stream
/// stopping upstream: stalled, as before.
fn verdict(tap: UnitHealth, link: LinkState, backlog: Duration) -> UnitHealth {
    match (tap, link) {
        (_, LinkState::Dead(why)) => UnitHealth::Failed(why),
        (_, LinkState::Connecting) => UnitHealth::Starting,
        (UnitHealth::Stalled, _) if backlog.is_zero() => UnitHealth::Stalled,
        (UnitHealth::Live { fps }, _) => UnitHealth::Live { fps },
        (_, LinkState::Flowing | LinkState::Congested) => UnitHealth::Live { fps: None },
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
    /// Its own channel of Program's audio while it runs its own encode (#619).
    audio: Option<ProgramTap>,
    pause: RecordPause,
    /// A recording of the stream's stop press, for its feeder ([`RUNNING`] until then).
    finish: Arc<AtomicU64>,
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
            audio: None,
            pause: RecordPause::default(),
            finish: Arc::new(AtomicU64::new(RUNNING)),
        }
    }

    /// Its pause control (#71), the same across restarts: see [`crate::record_pause`].
    pub fn pause_control(&self) -> RecordPause {
        self.pause.clone()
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
                program_audio(self.audio.as_ref()),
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
        if matches!(self.from, RecordFrom::Encode { .. }) {
            self.audio = Some(ProgramTap::open());
        }
        let mut inner = PipelineUnit::new(self.description(&started), Duration::from_secs(5));
        if let Err(e) = inner.start() {
            self.audio = None;
            return Err(e);
        }
        // When it started, so clips around stream markers (#687) can find their moment in
        // it. A sidecar that can't be written costs that, not the recording.
        let (sidecar, body) = write_sidecar(&self.dir, &started);
        let pipeline = inner
            .element("mux")
            .and_then(|m| m.parent())
            .and_then(|p| p.downcast::<gst::Pipeline>().ok());
        if matches!(self.from, RecordFrom::Encode { .. }) {
            // Pausing cuts the raw program before the encoders: the video as it leaves its
            // queue, the audio as it leaves the inter channel. Frames the encoder lag counts
            // as passed are counted before the cut drops any, so a pause isn't lag.
            self.lag.watch(&inner);
            let video = inner
                .element("cw-video-q")
                .and_then(|e| e.static_pad("src"));
            let audio = pipeline.as_ref().and_then(|p| {
                p.iterate_recurse()
                    .into_iter()
                    .flatten()
                    .find(|e| e.factory().is_some_and(|f| f.name() == "interaudiosrc"))
                    .and_then(|e| e.static_pad("src"))
            });
            let (Some(video), Some(audio)) = (video, audio) else {
                return Err("recording: nowhere to pause its audio and video".into());
            };
            crate::record_pause::gate(&video, self.pause.clone(), true);
            crate::record_pause::gate(&audio, self.pause.clone(), false);
            let Some(pipeline) = pipeline else {
                return Err("recording: no pipeline to read a pause's time from".into());
            };
            let clock: RunningTime = Arc::new(move || {
                pipeline
                    .current_running_time()
                    .map(gst::ClockTime::nseconds)
            });
            self.pause.begin(Cutter::Own(clock), sidecar, body);
        } else if let RecordFrom::Stream { video, .. } = &self.from {
            // A press is read off the stream encoder's running time, which its buffers carry.
            let video = video.clone();
            let clock: RunningTime = Arc::new(move || video.running_time());
            self.pause.begin(Cutter::Stream(clock), sidecar, body);
        }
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
                self.pause.clone(),
                {
                    self.finish = Arc::new(AtomicU64::new(RUNNING));
                    self.finish.clone()
                },
            )?);
        }
        if let RecordFrom::Encode { feed, spec, .. } = &self.from {
            let src = inner
                .element("cw-video")
                .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
                .ok_or("recording has no program appsrc")?;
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
        // A recording of the stream takes in everything drawn before the stop press: a busy
        // encoder can still be working on the last of it.
        if matches!(self.from, RecordFrom::Stream { .. })
            && let Some((_, thread)) = &self.feeder
            && let Some(at) = self.pause.stream_now()
        {
            self.finish.store(at, Ordering::Relaxed);
            let until = Instant::now() + STOP_DRAIN;
            while !thread.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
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
        self.pause.end();
        self.audio = None;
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

/// `castwright-<started>.json` beside a recording's files: its start in wall time
/// ([`castwright_core::clips::Sidecar`]). Returns where it is and what it says, for pauses to
/// add to.
fn write_sidecar(
    dir: &std::path::Path,
    started: &str,
) -> (PathBuf, castwright_core::clips::Sidecar) {
    let started_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let path = dir.join(castwright_core::clips::sidecar_name(&format!(
        "castwright-{started}"
    )));
    let body = castwright_core::clips::Sidecar {
        started_ms,
        pauses: Vec::new(),
    };
    crate::record_pause::write_sidecar_at(&path, &body);
    (path, body)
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

    /// An FLV tag of `kind` at `ms`, its buffer stamped the same.
    fn tag_at(kind: u8, ms: u32) -> gst::Buffer {
        let mut b = tag(kind);
        {
            let b = b.get_mut().unwrap();
            set_flv_tag_ms(&mut b.map_writable().unwrap(), ms);
            b.set_dts(gst::ClockTime::from_mseconds(u64::from(ms)));
            b.set_pts(gst::ClockTime::from_mseconds(u64::from(ms)));
        }
        b
    }

    fn sent(rx: &Receiver<gst::Buffer>) -> Vec<(u8, u32, u64)> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|b| {
                let m = b.map_readable().unwrap();
                (m[0], flv_tag_ms(&m).unwrap(), b.dts().unwrap().mseconds())
            })
            .collect()
    }

    #[test]
    fn flv_tag_timestamps_round_trip_with_the_extended_byte() {
        let mut t = [0u8; 11];
        set_flv_tag_ms(&mut t, 0x1234_5678);
        assert_eq!(&t[4..8], &[0x34, 0x56, 0x78, 0x12]);
        assert_eq!(flv_tag_ms(&t), Some(0x1234_5678));
    }

    #[test]
    fn late_tags_flvmux_stamped_on_one_time_go_out_rising() {
        gst::init().unwrap();
        let hub = FlvHub::default();
        let rx = hub.subscribe();
        // #751: two video frames a stalled encode sent late, both stamped with the audio's
        // 9472, and audio that a later stall left five deep on one time.
        for (kind, ms) in [(8, 9451), (9, 9472), (9, 9472), (8, 9472), (9, 9505)] {
            hub.publish_flv(None, tag_at(kind, ms));
        }
        for _ in 0..5 {
            hub.publish_flv(None, tag_at(8, 20767));
        }
        hub.publish_flv(None, tag_at(8, 20780));
        assert_eq!(
            sent(&rx),
            [
                (8, 9451, 9451),
                (9, 9472, 9472),
                (9, 9473, 9473),
                (8, 9472, 9472),
                (9, 9505, 9505),
                (8, 20767, 20767),
                (8, 20768, 20768),
                (8, 20769, 20769),
                (8, 20770, 20770),
                (8, 20771, 20771),
                (8, 20780, 20780),
            ]
        );
    }

    #[test]
    fn a_new_timeline_isnt_clamped_to_the_old_one() {
        gst::init().unwrap();
        let hub = FlvHub::default();
        let rx = hub.subscribe();
        hub.publish_flv(None, tag_at(9, 60_000));
        // A restarted encode starts over: after new_timeline, and even without it.
        hub.new_timeline();
        hub.publish_flv(None, tag_at(9, 0));
        hub.publish_flv(None, tag_at(9, 33));
        hub.publish_flv(None, tag_at(9, 90_000));
        hub.publish_flv(None, tag_at(9, 0));
        let ms: Vec<_> = sent(&rx).into_iter().map(|t| t.1).collect();
        assert_eq!(ms, [60_000, 0, 33, 90_000, 0]);
    }

    /// #803: a recording of the stream that starts between keyframes starts at the last one,
    /// with the audio from as far back, instead of losing up to a keyframe interval.
    #[test]
    fn a_recording_starting_between_keyframes_gets_the_last_one_replayed() {
        gst::init().unwrap();
        let es = |t_ms: u64, key: bool| {
            let mut b = gst::Buffer::new();
            let m = b.get_mut().unwrap();
            m.set_pts(gst::ClockTime::from_mseconds(t_ms));
            if !key {
                m.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
            b
        };
        let ms = |rx: &Receiver<gst::Buffer>| -> Vec<u64> {
            rx.try_iter().map(|b| b.pts().unwrap().mseconds()).collect()
        };
        let (video, audio) = (FlvHub::replaying(true), FlvHub::replaying(false));
        // Deltas before any keyframe can't start a file.
        video.publish(None, es(0, false));
        assert!(ms(&video.subscribe()).is_empty());
        for t in (100..=8000).step_by(100) {
            video.publish(None, es(t, t % 2000 == 0));
            audio.publish(None, es(t + 10, true));
        }
        // Joining at 8.0 s: from the keyframe at 8 s; then at 9.5 s, from it still.
        assert_eq!(ms(&video.subscribe()), [8000]);
        for t in (8100..=9500).step_by(100) {
            video.publish(None, es(t, false));
            audio.publish(None, es(t + 10, true));
        }
        let (v, a) = (video.subscribe(), audio.subscribe());
        assert_eq!(ms(&v), (8000..=9500).step_by(100).collect::<Vec<_>>());
        let a = ms(&a);
        assert!(a[0] <= 8000 && *a.last().unwrap() == 9510, "{a:?}");
        // And everything after, once each.
        video.publish(None, es(9600, false));
        assert_eq!(ms(&v), [9600]);
        // A destination's FLV hub replays nothing.
        let flv = FlvHub::default();
        flv.publish(None, es(0, true));
        assert!(ms(&flv.subscribe()).is_empty());
        // A new encode's timeline starts over.
        video.new_timeline();
        assert!(ms(&video.subscribe()).is_empty());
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
    fn a_links_rate_for_the_encoder_smooths_out_bursts() {
        let mut d = DestinationUnit::new("rtmp://x/app/key", Arc::new(FlvHub::default()));
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // 250 kB every 2 s: 1000 kbps, though a single second reads 0 or 2000.
        let mut rates = Vec::new();
        for i in 0..100u64 {
            let sent = (i * 250 / 2000 + 1) * 250_000;
            rates.push(d.link_rate(sent, at(i * 250)));
        }
        assert_eq!(
            rates[..60],
            [0; 60],
            "nothing while the connection warms up"
        );
        assert!(
            rates[60..].iter().all(|r| (750..=1250).contains(r)),
            "{rates:?}"
        );
    }

    #[test]
    fn a_new_connection_warms_up_before_its_rate_counts() {
        // A go-live: TCP ramps from a slow start while the first keyframes queue. The encoder
        // must see that as no rate (like a blackout: never a step down), not as a squeeze.
        let mut d = DestinationUnit::new("rtmp://x/app/key", Arc::new(FlvHub::default()));
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        for s in 0..=14 {
            assert_eq!(d.link_rate(s * s * 20_000 + 1, at(s)), 0, "{s} s in");
        }
        assert!(d.link_rate(15 * 600_000, at(15)) > 0, "measured from 15 s");
        // A reconnect warms up again.
        d.first_sent = None;
        d.recent.clear();
        assert_eq!(d.link_rate(1, at(20)), 0);
        assert_eq!(d.link_rate(5_000_000, at(30)), 0);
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
        // Room for a slow encode's late frame: at 100 ms a CI runner's went out with the
        // audio's timestamp, two video tags sharing a DTS (#751).
        assert!(
            d.contains("flvmux name=mux streamable=true latency=1000000000 "),
            "{d}"
        );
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
                    false,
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
    fn a_blackout_is_congested_until_ten_seconds_past_a_due_ack() {
        // Flowing with acks every ~4 s, then nothing moves at all.
        let mut l = Link::default();
        let t0 = Instant::now();
        let mut steps = Vec::new();
        for s in 0..9u64 {
            steps.push((s * 600_000 + 600_000, (s / 4) * W, 0.0));
        }
        let (sent, acked) = (steps[8].0, steps[8].1);
        let last_ack = 8; // acked last grew at second 8
        for s in 0..16u64 {
            steps.push((sent + 3 * MB, acked, s as f64)); // the kernel took 3 MB, then nothing
        }
        let states = judge_each_second(&mut l, t0, W, &steps);
        let first_dead = states
            .iter()
            .position(|s| matches!(s, LinkState::Dead(_)))
            .expect("dead in the end");
        assert_eq!(
            first_dead - last_ack,
            14,
            "acks 4 s apart, plus 10: {states:?}"
        );
        assert!(
            states[10..first_dead]
                .iter()
                .all(|s| *s == LinkState::Congested),
            "{states:?}"
        );
    }

    /// Something waiting to go out.
    const WAITING: Duration = Duration::from_millis(500);

    #[test]
    fn a_slow_link_earns_patience_from_its_ack_gap_up_to_fifteen_seconds() {
        // Acks 9 s apart under a squeeze: the next may take up to 15 s (not 18).
        let mut l = Link::default();
        let t0 = Instant::now();
        let at = |s| t0 + secs(s);
        l.judge(MB, W, W, WAITING, false, at(0));
        l.judge(2 * MB, 2 * W, W, WAITING, false, at(9));
        let behind = 2 * W + W + ACK_SLACK + 1;
        assert_eq!(
            l.judge(behind, 2 * W, W, WAITING, false, at(20)),
            LinkState::Flowing
        );
        assert_eq!(
            l.judge(behind, 2 * W, W, WAITING, false, at(23)),
            LinkState::Congested
        );
        assert!(matches!(
            l.judge(behind, 2 * W, W, WAITING, false, at(24)),
            LinkState::Dead(_)
        ));
    }

    #[test]
    fn one_long_ack_gap_fades_once_acks_come_regularly_again() {
        let mut l = Link::default();
        let t0 = Instant::now();
        let mut t = 0;
        let mut acked = W;
        l.judge(MB, acked, W, WAITING, false, t0);
        // The ack that ends a 14 s blackout, then acks every 2 s.
        t += 14;
        acked += W;
        l.judge(acked + MB, acked, W, WAITING, false, t0 + secs(t));
        assert_eq!(l.ack_gap, secs(14));
        for _ in 0..4 {
            t += 2;
            acked += W;
            l.judge(acked + MB, acked, W, WAITING, false, t0 + secs(t));
        }
        assert!(l.ack_gap < Duration::from_secs(3), "{:?}", l.ack_gap);
        // So a dead link is dead 10 s past its next due ack again, well inside 15.
        let behind = acked + W + ACK_SLACK + 1;
        assert!(!matches!(
            l.judge(behind, acked, W, WAITING, false, t0 + secs(t + 9)),
            LinkState::Dead(_)
        ));
        assert!(matches!(
            l.judge(behind, acked, W, WAITING, false, t0 + secs(t + 13)),
            LinkState::Dead(_)
        ));
    }

    #[test]
    fn a_server_not_yet_due_an_ack_is_judged_on_bytes_taken() {
        // Under a window outstanding: the server simply hasn't read a window yet.
        let mut l = Link::default();
        let t0 = Instant::now();
        assert_eq!(l.judge(MB, 100, W, WAITING, false, t0), LinkState::Flowing);
        assert_eq!(
            l.judge(2 * MB, 100, W, WAITING, false, t0 + secs(20)),
            LinkState::Flowing,
            "bytes still going out"
        );
        assert_eq!(
            l.judge(2 * MB, 100, W, WAITING, false, t0 + secs(23)),
            LinkState::Congested
        );
        assert!(matches!(
            l.judge(2 * MB, 100, W, WAITING, false, t0 + secs(30)),
            LinkState::Dead(w) if w.contains("took nothing")
        ));
    }

    #[test]
    fn nothing_to_send_is_neither_congested_nor_dead() {
        // The stream stopped upstream: the link has nothing to take.
        let mut l = Link::default();
        let t0 = Instant::now();
        let b = Duration::ZERO;
        assert_eq!(l.judge(MB, 100, W, b, false, t0), LinkState::Flowing);
        assert_eq!(
            l.judge(MB, 100, W, b, false, t0 + secs(30)),
            LinkState::Flowing
        );
    }

    #[test]
    fn bytes_stuck_unacknowledged_past_an_ack_step_count_as_backlog() {
        let mut l = Link::default();
        let t0 = Instant::now();
        let b = Duration::ZERO;
        assert_eq!(l.unacked_excess(9 * MB), 0, "nothing acknowledged yet");
        l.judge(MB, 1_250_000, W, b, false, t0);
        l.judge(2 * MB, 2_500_000, W, b, false, t0 + secs(1));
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
        assert_eq!(
            l.judge(9 * MB, 0, 0, WAITING, false, t0),
            LinkState::Flowing
        );
        assert_eq!(
            l.judge(9 * MB, 0, 0, Duration::from_secs(3), false, t0 + secs(1)),
            LinkState::Congested
        );
        assert!(matches!(
            l.judge(9 * MB, 0, 0, WAITING, false, t0 + secs(10)),
            LinkState::Dead(_)
        ));
    }

    #[test]
    fn a_sink_blocked_on_a_live_link_is_live_not_stalled() {
        // rtmp2sink blocks while the link is slow, so frames stop reaching the tap: the
        // pipeline says stalled after 5 s. The link decides (#608 review).
        let live = UnitHealth::Live { fps: Some(30.0) };
        let w = Duration::from_secs(6);
        assert_eq!(
            verdict(UnitHealth::Stalled, LinkState::Congested, w),
            UnitHealth::Live { fps: None }
        );
        assert_eq!(
            verdict(UnitHealth::Stalled, LinkState::Flowing, w),
            UnitHealth::Live { fps: None }
        );
        assert_eq!(verdict(live.clone(), LinkState::Congested, w), live);
        assert!(matches!(
            verdict(UnitHealth::Stalled, LinkState::Dead("x".into()), w),
            UnitHealth::Failed(_)
        ));
        assert_eq!(
            verdict(UnitHealth::Stalled, LinkState::Connecting, w),
            UnitHealth::Starting
        );
        // Nothing waiting and no frames: the stream stopped upstream.
        assert_eq!(
            verdict(UnitHealth::Stalled, LinkState::Flowing, Duration::ZERO),
            UnitHealth::Stalled
        );
    }

    #[test]
    fn a_full_backlog_drops_video_to_the_next_keyframe_that_fits() {
        let mut g = GopGate::default();
        let ok = Duration::from_secs(9);
        let full = BACKLOG_MAX;
        let room = Duration::from_millis(7900);
        let v = |keyframe| Tag::Video { keyframe };
        // (tag, how far behind it would sit) → sent?
        let run = [
            ((v(true), ok), true),
            ((v(false), ok), true),
            ((v(false), full), false), // overflow mid-GOP: the rest of it goes
            ((v(false), ok), false),   // even once there's room again
            ((Tag::Header, full), true), // stream headers always go
            ((Tag::Audio, full), true), // and so does audio
            ((v(true), full), false),  // a keyframe that doesn't fit: that GOP too
            ((v(true), ok), false),    // nor one with less than a GOP of room
            ((v(false), ok), false),
            ((v(true), room), true), // the next keyframe with room starts sending again
            ((v(false), ok), true),
        ];
        for (i, ((t, b), want)) in run.into_iter().enumerate() {
            assert_eq!(g.admit(t, b), want, "tag {i}");
        }
    }

    #[test]
    fn a_hold_stays_on_after_it_was_last_seen() {
        let mut h = Hold::default();
        let t0 = Instant::now();
        assert!(!h.update(false, secs(10), t0));
        assert!(h.update(true, secs(10), t0 + secs(1)));
        // A squeezed sibling's rate reads nothing between bursts: still on.
        assert!(h.update(false, secs(10), t0 + secs(5)));
        assert!(h.update(true, secs(10), t0 + secs(9)));
        assert!(h.update(false, secs(10), t0 + secs(18)));
        assert!(
            !h.update(false, secs(10), t0 + secs(19)),
            "10 s past the last sighting"
        );
        h.update(true, secs(10), t0 + secs(20));
        h.clear();
        assert!(
            !h.update(false, secs(10), t0 + secs(21)),
            "cleared on restart"
        );
    }

    #[test]
    fn a_link_starved_behind_a_congested_sibling_gets_twenty_five_seconds() {
        // A server that never acks, so bytes taken decide. The sibling is congested and
        // still moving: this one taking nothing is starvation, not a dead server (#637).
        let mut l = Link::default();
        let t0 = Instant::now();
        assert_eq!(l.judge(MB, 0, 0, WAITING, true, t0), LinkState::Flowing);
        for s in [10, 15, 24] {
            assert!(
                !matches!(
                    l.judge(MB, 0, 0, WAITING, true, t0 + secs(s)),
                    LinkState::Dead(_)
                ),
                "still waiting at {s} s"
            );
        }
        assert!(matches!(
            l.judge(MB, 0, 0, WAITING, true, t0 + secs(25)),
            LinkState::Dead(w) if w.contains("took nothing for 25 s")
        ));
    }

    #[test]
    fn an_overdue_ack_behind_a_congested_sibling_gets_twenty_five_seconds() {
        let mut l = Link::default();
        let t0 = Instant::now();
        l.judge(MB, W, W, WAITING, true, t0);
        let behind = W + W + ACK_SLACK + 1;
        assert!(!matches!(
            l.judge(behind, W, W, WAITING, true, t0 + secs(20)),
            LinkState::Dead(_)
        ));
        assert!(matches!(
            l.judge(behind, W, W, WAITING, true, t0 + secs(25)),
            LinkState::Dead(w) if w.contains("acknowledged nothing")
        ));
    }

    #[test]
    fn a_dead_link_with_no_congested_sibling_still_dies_at_ten_seconds() {
        let mut l = Link::default();
        let t0 = Instant::now();
        assert_eq!(l.judge(MB, 0, 0, WAITING, false, t0), LinkState::Flowing);
        assert!(matches!(
            l.judge(MB, 0, 0, WAITING, false, t0 + secs(10)),
            LinkState::Dead(w) if w.contains("took nothing for 10 s")
        ));
    }

    #[test]
    fn a_sibling_counts_only_while_congested_and_moving() {
        assert!(link(2400, 5400).congested_and_moving());
        assert!(!link(300, 5400).congested_and_moving(), "not congested");
        assert!(
            !link(2400, 0).congested_and_moving(),
            "not moving: a blackout"
        );
    }

    #[test]
    fn a_link_is_starved_once_it_takes_nothing_for_two_seconds_with_something_waiting() {
        let mut l = Link::default();
        let t0 = Instant::now();
        l.judge(MB, 0, 0, WAITING, false, t0);
        assert!(!l.starved(WAITING, t0 + secs(1)));
        assert!(l.starved(WAITING, t0 + secs(2)));
        assert!(!l.starved(Duration::ZERO, t0 + secs(5)), "nothing waiting");
        l.judge(2 * MB, 0, 0, WAITING, false, t0 + secs(5));
        assert!(!l.starved(WAITING, t0 + secs(5)), "took something");
        let fresh = Link::default();
        assert!(!fresh.starved(WAITING, t0), "never sent: connecting");
    }

    #[test]
    fn a_paced_destination_sends_at_the_paced_rate_after_a_short_burst() {
        let mut p = Pacer::default();
        let t0 = Instant::now() + secs(1);
        // Not paced: never waits, and forgets any debt.
        assert_eq!(p.delay(1_000_000, 0, t0), Duration::ZERO);
        // 2000 kbps is 250 bytes a ms. The first 250 ms of it go at once (the burst)...
        assert_eq!(p.delay(62_500, 2000, t0), Duration::ZERO);
        // ...then every 25_000 bytes is 100 ms more.
        assert_eq!(p.delay(25_000, 2000, t0), Duration::from_millis(100));
        assert_eq!(p.delay(25_000, 2000, t0), Duration::from_millis(200));
        // A huge tag waits at most PACE_SLEEP_MAX at once.
        assert_eq!(p.delay(1_000_000, 2000, t0), PACE_SLEEP_MAX);
        // Off again: no wait, and the debt is gone.
        assert_eq!(p.delay(25_000, 0, t0), Duration::ZERO);
        assert_eq!(p.next, None);
    }

    #[test]
    fn a_destination_sees_every_link_but_its_own() {
        gst::init().unwrap();
        let hub = Arc::new(FlvHub::default());
        let a = DestinationUnit::new("rtmp://x/app/a", hub.clone());
        let b = DestinationUnit::new("rtmp://x/app/b", hub.clone());
        a.gauge.store(link(300, 4600));
        b.gauge.store(LinkLoad {
            starved: true,
            ..link(2400, 0)
        });
        assert_eq!(
            hub.other_links(&a.gauge),
            [LinkLoad {
                starved: true,
                ..link(2400, 0)
            }]
        );
        assert_eq!(hub.other_links(&b.gauge), [link(300, 4600)]);
        assert_eq!(hub.links().len(), 2);
    }

    #[test]
    fn the_hub_knows_the_streams_rate_with_audio_and_framing() {
        let hub = FlvHub::default();
        assert_eq!(hub.stream_kbps(), 0);
        hub.set_stream_kbps(1800);
        assert_eq!(hub.stream_kbps(), 2050);
    }

    fn link(backlog_ms: u64, kbps: u64) -> LinkLoad {
        LinkLoad {
            backlog_ms,
            kbps,
            ..Default::default()
        }
    }

    #[test]
    fn the_bitrate_steps_under_a_squeezed_link_and_back_up_when_clear() {
        let cfg = AdaptiveBitrate::new(AdaptiveBitrate::default_min_kbps(4500));
        assert_eq!(cfg.min_kbps, 1800);
        assert_eq!(cfg.change_every, secs(10));
        let mut c = BitrateControl::new(cfg, 4500);
        let t0 = Instant::now();
        let at = |s: u64| t0 + secs(s);
        let apply = |c: &mut BitrateControl, l: LinkLoad, t: u64| {
            let r = c.update(&[link(0, 5000), l], at(t));
            if let Some(k) = r {
                c.changed(k, at(t));
            }
            r
        };
        assert_eq!(apply(&mut c, link(0, 4700), 0), None);
        // Squeezed to 3600 kbps: one step to under what the link takes, not a third at a time.
        assert_eq!(
            apply(&mut c, link(1500, 3600), 1),
            None,
            "squeezed for 5 s first"
        );
        // A slow link takes bytes in bursts: a second with nothing is still a squeeze.
        assert_eq!(apply(&mut c, link(1800, 0), 2), None);
        assert_eq!(apply(&mut c, link(2000, 3600), 3), None);
        assert_eq!(
            apply(&mut c, link(2200, 3600), 6),
            Some(2630),
            "3600 × 0.8 - 250"
        );
        assert_eq!(
            apply(&mut c, link(2500, 2400), 8),
            None,
            "one change per 10 s"
        );
        assert_eq!(apply(&mut c, link(2500, 2400), 16), Some(1800), "the floor");
        assert_eq!(apply(&mut c, link(2500, 1000), 30), None, "nowhere lower");
        // Congested again: the clock restarts.
        assert_eq!(apply(&mut c, link(1200, 4000), 80), None);
        // Draining (between half and all of the threshold): hold, but the clock runs.
        assert_eq!(apply(&mut c, link(600, 4000), 81), None);
        assert_eq!(apply(&mut c, link(600, 4000), 90), None);
        // Clear for 20 s and under half right now: up 15% of the target, each after another 20 s.
        assert_eq!(apply(&mut c, link(100, 2000), 100), None);
        assert_eq!(apply(&mut c, link(100, 2000), 101), Some(2475));
        assert_eq!(apply(&mut c, link(0, 2500), 110), None);
        assert_eq!(apply(&mut c, link(0, 2500), 121), Some(3150));
        let mut t = 121;
        while c.current < 4500 {
            t += 20;
            apply(&mut c, link(0, 5000), t);
        }
        assert_eq!(c.current, 4500, "back to the target, and no further");
        assert!(t - 101 <= 120, "floor to target in about 2 minutes: {t}");
        assert_eq!(apply(&mut c, link(0, 5000), t + 60), None);
    }

    #[test]
    fn a_jittery_backlog_under_the_threshold_still_steps_back_up() {
        // The bench at 1800 kbps on 2026-12-17: YouTube's backlog bounced between 0 and ~600 ms
        // with its acks, and the old rule (all of them under 250 ms for 20 s) never stepped up.
        let mut c = BitrateControl::new(AdaptiveBitrate::new(1800), 4500);
        let t0 = Instant::now();
        c.changed(1800, t0);
        let mut ups = 0;
        for s in 1..=120u64 {
            let yt = if s % 3 == 0 { 600 } else { 40 };
            if let Some(k) = c.update(&[link(0, 2000), link(yt, 2000)], t0 + secs(s)) {
                assert!(k > c.current);
                c.changed(k, t0 + secs(s));
                ups += 1;
            }
        }
        assert!(
            ups >= 4,
            "steps back up through the jitter: {ups}, at {}",
            c.current
        );
    }

    #[test]
    fn a_step_up_the_link_cant_take_doubles_the_wait() {
        let mut c = BitrateControl::new(AdaptiveBitrate::new(1800), 4500);
        let t0 = Instant::now();
        let at = |s: u64| t0 + secs(s);
        c.changed(1800, at(0));
        assert_eq!(c.update(&[link(0, 2000)], at(1)), None);
        assert_eq!(c.update(&[link(0, 2000)], at(21)), Some(2475));
        c.changed(2475, at(21));
        // Squeezed straight away: back down, and the next step up waits 40 s.
        for s in 22..=27 {
            c.update(&[link(1500, 2000)], at(s));
        }
        assert_eq!(c.update(&[link(1500, 2000)], at(31)), Some(1800));
        c.changed(1800, at(31));
        assert_eq!(c.update(&[link(0, 2000)], at(32)), None);
        assert_eq!(
            c.update(&[link(0, 2000)], at(60)),
            None,
            "20 s isn't enough now"
        );
        assert_eq!(c.update(&[link(0, 2000)], at(72)), Some(2475));
    }

    #[test]
    fn a_blackout_never_steps_the_bitrate_down() {
        // Nothing moving: a lower bitrate wouldn't help, the backlog drains when it's back.
        let mut c = BitrateControl::new(AdaptiveBitrate::new(1800), 4500);
        let t0 = Instant::now();
        for s in 0..30 {
            assert_eq!(c.update(&[link(s * 300, 0)], t0 + secs(s)), None);
        }
        // As one starts: a second of the last few bytes the link took, then nothing.
        let mut c = BitrateControl::new(AdaptiveBitrate::new(1800), 4500);
        assert_eq!(c.update(&[link(1200, 300)], t0), None);
        assert_eq!(c.update(&[link(1500, 300)], t0 + secs(1)), None);
        for s in 2..12 {
            assert_eq!(
                c.update(&[link(s * 1000, 0)], t0 + secs(s)),
                None,
                "{s} s in"
            );
        }
        // Draining at line rate after it: faster than the stream, no step either.
        assert_eq!(c.update(&[link(8000, 20_000)], t0 + secs(31)), None);
    }

    #[test]
    fn the_floor_is_at_least_a_tenth_of_the_target_and_300_kbps() {
        let floor = |min, target| {
            BitrateControl::new(AdaptiveBitrate::new(min), target)
                .cfg
                .min_kbps
        };
        assert_eq!(floor(0, 4500), 450);
        assert_eq!(floor(100, 2000), 300);
        assert_eq!(
            floor(9000, 4500),
            4500,
            "a floor over the target is the target"
        );
        let mut c = BitrateControl::new(AdaptiveBitrate::new(9000), 4500);
        assert_eq!(
            c.update(&[link(5000, 1000)], Instant::now()),
            None,
            "nowhere to go"
        );
    }

    #[test]
    fn an_adaptive_encoder_restarts_at_the_bitrate_it_got_to() {
        let mut enc = StreamEncoderUnit::new(STREAM, (1920, 1080, 60), VA, &feeds())
            .with_adaptive_bitrate(AdaptiveBitrate::new(1000));
        assert_eq!(enc.bitrate_kbps(), 4500);
        assert!(
            !enc.apply_bitrate(2970, "test"),
            "not running: nothing to set"
        );
        enc.kbps = 2970; // as if it took
        let d = enc.description();
        assert!(d.contains("vah264enc bitrate=2970 "), "{d}");
        assert!(d.contains(" name=cw-enc ! h264parse"), "{d}");
        assert!(
            enc.metrics().contains(&("bitrate_kbps", 2970.0)),
            "shown in the stats: {:?}",
            enc.metrics()
        );
    }

    #[test]
    fn x264_takes_a_new_bitrate_while_playing_and_reads_it_back() {
        gst::init().unwrap();
        let Ok(enc) = gst::ElementFactory::make("x264enc").build() else {
            return;
        };
        assert!(can_set_bitrate(&enc));
        assert!(set_bitrate(&enc, 1234));
        assert_eq!(enc.property::<u32>("bitrate"), 1234);
        // An element without a writable guint `bitrate` is refused, never panics.
        let other = gst::ElementFactory::make("identity").build().unwrap();
        assert!(!can_set_bitrate(&other));
        assert!(!set_bitrate(&other, 1234));
    }

    #[test]
    fn the_hub_reports_each_destinations_link() {
        gst::init().unwrap();
        let hub = Arc::new(FlvHub::default());
        assert!(hub.links().is_empty());
        let a = DestinationUnit::new("rtmp://x/app/a", hub.clone());
        let b = DestinationUnit::new("rtmp://x/app/b", hub.clone());
        a.gauge.store(link(300, 4600));
        b.gauge.store(link(2400, 2000));
        assert_eq!(hub.links(), [link(300, 4600), link(2400, 2000)]);
        drop(b);
        assert_eq!(
            hub.links(),
            [link(300, 4600)],
            "a destination gone is off the hub"
        );
    }

    #[test]
    fn the_sinks_own_timeout_never_beats_the_links_judgement() {
        let d = DestinationUnit::description();
        let timeout: u64 = d
            .split("timeout=")
            .nth(1)
            .and_then(|t| t.split_whitespace().next())
            .and_then(|t| t.parse().ok())
            .expect("rtmp2sink's timeout is set");
        assert!(
            Duration::from_secs(timeout) > NO_PROGRESS_MAX.max(STARVED_PATIENCE),
            "a {timeout} s sink timeout would error a blackout the link would ride out"
        );
    }

    #[test]
    fn a_destination_queues_ten_seconds_behind_a_gate() {
        let d = DestinationUnit::description();
        assert_eq!(BACKLOG_MAX, Duration::from_secs(10));
        // The queue's own cap sits past the gate's, so it never leaks single frames.
        assert!(
            d.contains("queue name=backlog max-size-time=20000000000 "),
            "{d}"
        );
    }

    #[test]
    fn encodes_never_outrun_the_canvas() {
        let enc = StreamEncoderUnit::new(STREAM, (1920, 1080, 30), VA, &feeds());
        assert_eq!(enc.spec.fps, 30);
        // The stats say what it encodes at, not what the config asked for (#636).
        assert!(
            enc.metrics().contains(&("fps", 30.0)),
            "{:?}",
            enc.metrics()
        );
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
