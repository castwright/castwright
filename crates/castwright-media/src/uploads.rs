// SPDX-License-Identifier: AGPL-3.0-or-later
//! The file an upload sends (#858), made from a recording's hour files without re-encoding:
//! `splitmuxsrc` reads them end to end as one stream, and the encoded video and audio are
//! muxed again as they are.
//!
//! - **Audio only** (SoundCloud, Mixcloud): the audio track into an M4A. A recording's audio
//!   is AAC (both the recording's own encode and a recording of the stream's encoder use
//!   AAC), which MP4 holds as it is. Any other audio is refused rather than re-encoded.
//! - **Video** (YouTube, several hour files): video and audio into one Matroska file.
//!
//! **A cut** (an upload trimmed to the stream) seeks `splitmuxsrc` before anything is
//! written. Video seeks to the keyframe at or before the in point (`KEY_UNIT | SNAP_BEFORE`),
//! so nothing of the stream is lost: the file starts up to one keyframe interval early (2 s
//! for the engine's recordings). Audio alone seeks exactly (`ACCURATE`) and keeps the AAC
//! frame that holds the in point, so it starts at most one frame (about 21 ms) early. Gates
//! on the source's pads keep what the pipeline read before the seek, and the seek's flush,
//! from the muxer, and drop buffers that end before the cut. The cut's out point ends it.
//!
//! **The seek waits for the source's pads.** `splitmuxsrc` adds its pads once it has opened
//! the first file, which can come after the pipeline says it's paused. A seek sent before then
//! flushes no pad, so no gate ever opens: they drop everything, EOS included, and the join
//! would wait forever (#918). So the seek goes out only once every track has its pad
//! (`no-more-pads`) and each gated one has sent something.
//!
//! **A join that stops writing gives up** after [`STALL`] with nothing new in `out`, rather
//! than waiting out [`TIMEOUT`].
//!
//! `stop` is checked every 100 ms; once it says true the pipeline is torn down and the call
//! fails with [`STOPPED`]. On failure `out` may be left half written: the caller writes to a
//! `.part` and removes it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use castwright_core::uploads::Cut;
use gstreamer as gst;
use gstreamer::prelude::*;

/// What a join stopped by `stop` says.
pub const STOPPED: &str = "stopped: the stream comes first";

/// The longest a join may take before it's given up on: far more than copying a day of
/// recording takes.
const TIMEOUT: Duration = Duration::from_secs(6 * 3600);

/// How long a join may go without `out` growing before it's given up on. Copying without
/// re-encoding writes steadily; a minute of nothing means it's stuck.
const STALL: Duration = Duration::from_secs(60);

/// How long the source may take to open the recording and add its pads.
const OPEN: Duration = Duration::from_secs(60);

/// Stops the pipeline whichever way the join ends.
struct Running(gst::Pipeline);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

fn make(name: &str) -> Result<gst::Element, String> {
    gst::ElementFactory::make(name)
        .build()
        .map_err(|_| format!("GStreamer has no `{name}` here"))
}

/// Joins `files` end to end into `out` without re-encoding: the audio track alone into an
/// M4A with `audio_only`, else video and audio into Matroska. With a `cut`, only that part
/// goes in (see the module's docs). Returns where in the joined files `out` starts, in ms: 0
/// without a cut. Blocks.
pub fn join(
    files: &[PathBuf],
    out: &Path,
    audio_only: bool,
    cut: Option<Cut>,
    stop: &dyn Fn() -> bool,
) -> Result<u64, String> {
    gst::init().map_err(|e| e.to_string())?;
    if files.is_empty() {
        return Err("no recording files to join".into());
    }
    for f in files {
        if !f.is_file() {
            return Err(format!("{} isn't there", f.display()));
        }
    }
    let pipeline = gst::Pipeline::new();
    let running = Running(pipeline.clone());
    let src = make("splitmuxsrc")?;
    // The files in order, whatever their names: splitmuxsrc asks for them.
    let list: Vec<String> = files
        .iter()
        .map(|f| f.to_string_lossy().into_owned())
        .collect();
    src.connect("format-location", false, move |_| {
        Some(gst::glib::StrV::from(list.clone()).to_value())
    });
    let mux = make(if audio_only { "mp4mux" } else { "matroskamux" })?;
    let sink = make("filesink")?;
    sink.set_property("location", out.to_string_lossy().as_ref());
    if cut.is_some() {
        // Nothing reaches it before the seek, so it mustn't wait for a first buffer.
        sink.set_property("async", false);
    }
    pipeline
        .add_many([&src, &mux, &sink])
        .map_err(|e| e.to_string())?;
    mux.link(&sink).map_err(|e| e.to_string())?;
    let problem: Arc<Mutex<Option<String>>> = Arc::default();
    // Where the output starts in the joined files, from the lead track's first buffer.
    let start: Arc<Mutex<Option<u64>>> = Arc::default();
    let lead = if audio_only { "audio_0" } else { "video_0" };
    let start_w = start.clone();
    let weak = pipeline.downgrade();
    let p = problem.clone();
    let mux_w = mux.downgrade();
    // How far the source has got opening the recording, for the seek to wait on (#918).
    let opening: Arc<(Mutex<Opening>, std::sync::Condvar)> = Arc::default();
    let opening_w = opening.clone();
    src.connect_pad_added(move |_, pad| {
        let (Some(pipeline), Some(mux)) = (weak.upgrade(), mux_w.upgrade()) else {
            return;
        };
        let name = pad.name();
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let kind = caps
            .structure(0)
            .map(|s| s.name().to_string())
            .unwrap_or_default();
        let take = if name.starts_with("audio") {
            // The first audio track only.
            if name.as_str() != "audio_0" {
                None
            } else if kind == "audio/mpeg"
                && caps
                    .structure(0)
                    .and_then(|s| s.get::<i32>("mpegversion").ok())
                    .is_some_and(|v| v == 2 || v == 4)
            {
                Some("aacparse")
            } else {
                *p.lock().unwrap() = Some(format!(
                    "the recording's audio is {kind}, not AAC: it can't be copied out without re-encoding"
                ));
                None
            }
        } else if name.starts_with("video") && !audio_only {
            match kind.as_str() {
                "video/x-h264" => Some("h264parse"),
                "video/x-h265" => Some("h265parse"),
                other => {
                    *p.lock().unwrap() = Some(format!("the recording's video is {other}"));
                    None
                }
            }
        } else {
            None
        };
        let desc = match take {
            Some(parse) => format!("queue max-size-time=0 max-size-bytes=0 max-size-buffers=0 ! {parse}"),
            None => "fakesink sync=false async=false".into(),
        };
        let Ok(bin) = gst::parse::bin_from_description(&desc, true) else {
            *p.lock().unwrap() = Some(format!("couldn't build `{desc}`"));
            return;
        };
        if pipeline.add(&bin).is_err() {
            return;
        }
        if take.is_some() {
            let want = if name.starts_with("audio") {
                "audio_%u"
            } else {
                "video_%u"
            };
            let Some(mux_pad) = mux.request_pad_simple(want) else {
                *p.lock().unwrap() = Some(format!("the muxer has no {want} pad"));
                return;
            };
            if let Some(out) = bin.static_pad("src")
                && out.link(&mux_pad).is_err()
            {
                *p.lock().unwrap() = Some(format!("couldn't link {name} to the muxer"));
                return;
            }
        }
        if take.is_some() && cut.is_some() {
            opening_w.0.lock().unwrap().gated += 1;
            gate(
                pad,
                audio_only,
                (name.as_str() == lead).then(|| start_w.clone()),
                opening_w.clone(),
            );
        }
        let _ = bin.sync_state_with_parent();
        if let Some(sink) = bin.static_pad("sink")
            && pad.link(&sink).is_err()
        {
            *p.lock().unwrap() = Some(format!("couldn't link the recording's {name}"));
        }
    });
    let open_w = opening.clone();
    src.connect_no_more_pads(move |_| {
        let (lock, changed) = &*open_w;
        lock.lock().unwrap().all_pads = true;
        changed.notify_all();
    });
    let bus = running.0.bus().ok_or("the pipeline has no bus")?;
    let started = std::time::Instant::now();
    if let Some(c) = cut {
        if c.out_ms <= c.in_ms {
            return Err("the cut is empty".into());
        }
        // Open the files (the gates drop what comes before the seek), then seek.
        running
            .0
            .set_state(gst::State::Paused)
            .map_err(|e| format!("couldn't open the recording: {e}"))?;
        let (r, _, _) = running.0.state(gst::ClockTime::from_seconds(60));
        r.map_err(|e| format!("couldn't open the recording: {e}"))?;
        // The tracks have to be there and running for the seek's flush to reach the gates:
        // a seek before then opens none of them, and nothing would ever be written.
        let (lock, changed) = &*opening;
        let (o, _) = changed
            .wait_timeout_while(lock.lock().unwrap(), OPEN, |o| !o.ready())
            .unwrap();
        if !o.ready() {
            return Err("couldn't open the recording: its tracks never started".into());
        }
        drop(o);
        if let Some(e) = problem.lock().unwrap().take() {
            return Err(e);
        }
        // Video from the keyframe at or before the in point: nothing of the stream is lost
        // and nothing is re-encoded. Audio from the frame that holds the in point.
        let flags = gst::SeekFlags::FLUSH
            | if audio_only {
                gst::SeekFlags::ACCURATE
            } else {
                gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE
            };
        // To the source itself: a muxer passes no seek upstream.
        src.seek(
            1.0,
            flags,
            gst::SeekType::Set,
            gst::ClockTime::from_mseconds(c.in_ms),
            gst::SeekType::Set,
            gst::ClockTime::from_mseconds(c.out_ms),
        )
        .map_err(|e| format!("couldn't seek to the stream's start: {e}"))?;
    }
    running
        .0
        .set_state(gst::State::Playing)
        .map_err(|e| format!("couldn't start the join: {e}"))?;
    let mut written = 0;
    let mut grew = std::time::Instant::now();
    loop {
        if let Some(e) = problem.lock().unwrap().take() {
            return Err(e);
        }
        if stop() {
            return Err(STOPPED.into());
        }
        if started.elapsed() > TIMEOUT {
            return Err("the join took too long".into());
        }
        let now = std::fs::metadata(out).map_or(0, |m| m.len());
        if now != written {
            written = now;
            grew = std::time::Instant::now();
        } else if grew.elapsed() > STALL {
            return Err(format!(
                "the join stalled: nothing written for {} s",
                STALL.as_secs()
            ));
        }
        let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(100),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Eos(_) => break,
            gst::MessageView::Error(e) => {
                if let Some(p) = problem.lock().unwrap().take() {
                    return Err(p);
                }
                return Err(format!(
                    "{}{}",
                    e.error(),
                    e.debug().map(|d| format!(" ({d})")).unwrap_or_default()
                ));
            }
            _ => {}
        }
    }
    if let Some(e) = problem.lock().unwrap().take() {
        return Err(e);
    }
    drop(running);
    let start_ms = match cut {
        None => 0,
        Some(c) => start
            .lock()
            .unwrap()
            .ok_or("nothing of the recording falls in the cut")?
            .min(c.in_ms),
    };
    match std::fs::metadata(out) {
        Ok(m) if m.len() > 0 => Ok(start_ms),
        _ => Err("the join wrote nothing".into()),
    }
}

/// How far the source has got opening the recording.
#[derive(Default)]
struct Opening {
    /// `no-more-pads`: every track has its pad.
    all_pads: bool,
    /// Tracks with a gate.
    gated: usize,
    /// Gated tracks that have sent something (the pipeline reads ahead of the seek).
    flowing: usize,
}

impl Opening {
    fn ready(&self) -> bool {
        self.all_pads && self.flowing >= self.gated
    }
}

/// What a gate has seen of its track.
#[derive(Default)]
struct Gate {
    /// The seek's flush has passed: what comes now is the cut.
    open: bool,
    /// The cut's segment, held back (audio only) until the first buffer says where it starts.
    held: Option<gst::FormattedSegment<gst::ClockTime>>,
    segment: Option<gst::FormattedSegment<gst::ClockTime>>,
    started: bool,
    /// Something came through before the seek: the track is running.
    flowing: bool,
}

/// Lets only the cut through `pad`: nothing from before the seek (the pipeline runs a little
/// before it), not the seek's flush (the muxer would start over), and no buffer that ends
/// before the cut's start. Video's segment already starts at the keyframe. Audio alone keeps
/// the frame that holds the in point: its segment is moved back to that frame, so not a
/// sample of the cut is lost and the file still starts at 0. With `start`, the lead track
/// says where in the joined files the output starts.
fn gate(
    pad: &gst::Pad,
    audio_only: bool,
    start: Option<Arc<Mutex<Option<u64>>>>,
    opening: Arc<(Mutex<Opening>, std::sync::Condvar)>,
) {
    let g: Arc<Mutex<Gate>> = Arc::default();
    pad.add_probe(
        gst::PadProbeType::BUFFER
            | gst::PadProbeType::BUFFER_LIST
            | gst::PadProbeType::EVENT_DOWNSTREAM
            | gst::PadProbeType::EVENT_FLUSH,
        move |pad, info| {
            let mut g = g.lock().unwrap();
            if !g.flowing && !g.open {
                g.flowing = true;
                let (lock, changed) = &*opening;
                lock.lock().unwrap().flowing += 1;
                changed.notify_all();
            }
            match &info.data {
                Some(gst::PadProbeData::Event(e)) => match e.view() {
                    gst::EventView::FlushStart(_) => gst::PadProbeReturn::Drop,
                    gst::EventView::FlushStop(_) => {
                        g.open = true;
                        g.started = false;
                        g.held = None;
                        g.segment = None;
                        gst::PadProbeReturn::Drop
                    }
                    gst::EventView::Segment(s) if g.open => {
                        let Ok(seg) = s.segment().clone().downcast::<gst::ClockTime>() else {
                            return gst::PadProbeReturn::Ok;
                        };
                        g.segment = Some(seg.clone());
                        if audio_only && !g.started {
                            g.held = Some(seg);
                            gst::PadProbeReturn::Drop
                        } else {
                            gst::PadProbeReturn::Ok
                        }
                    }
                    gst::EventView::Segment(_)
                    | gst::EventView::Eos(_)
                    | gst::EventView::Gap(_)
                        if !g.open =>
                    {
                        gst::PadProbeReturn::Drop
                    }
                    _ => gst::PadProbeReturn::Ok,
                },
                Some(gst::PadProbeData::BufferList(_)) if !g.open => gst::PadProbeReturn::Drop,
                Some(gst::PadProbeData::Buffer(b)) => {
                    if !g.open {
                        return gst::PadProbeReturn::Drop;
                    }
                    let Some(seg) = g.segment.clone() else {
                        return gst::PadProbeReturn::Ok;
                    };
                    let (Some(pts), Some(seg_start)) = (b.pts(), seg.start()) else {
                        return gst::PadProbeReturn::Ok;
                    };
                    let end = pts + b.duration().unwrap_or(gst::ClockTime::ZERO);
                    let before = if audio_only && b.duration().is_some() {
                        end <= seg_start
                    } else {
                        pts < seg_start
                    };
                    if before {
                        return gst::PadProbeReturn::Drop;
                    }
                    if !g.started {
                        g.started = true;
                        let mut from = seg.clone();
                        if let Some(held) = g.held.take() {
                            // Back to the frame's start, the stream's time with it.
                            let back = seg_start.saturating_sub(pts);
                            from = held;
                            from.set_start(pts);
                            if let Some(t) = from.time() {
                                from.set_time(t.saturating_sub(back));
                            }
                            from.set_position(pts);
                            g.segment = Some(from.clone());
                            if let Some(peer) = pad.peer() {
                                peer.send_event(gst::event::Segment::new(&from));
                            }
                        }
                        if let (Some(start), Some(t)) = (&start, from.time()) {
                            let in_file = t + pts.saturating_sub(from.start().unwrap_or(pts));
                            *start.lock().unwrap() = Some(in_file.mseconds());
                        }
                    }
                    gst::PadProbeReturn::Ok
                }
                _ => gst::PadProbeReturn::Ok,
            }
        },
    );
}
