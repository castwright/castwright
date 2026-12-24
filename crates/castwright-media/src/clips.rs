// SPDX-License-Identifier: AGPL-3.0-or-later
//! Cutting clips out of recordings (#687): the GStreamer side of
//! [`castwright_core::clips`], which decides what to cut.
//!
//! Two pipelines, so the cut is exact and nothing waits on a muxer to preroll:
//!
//! - **Decode**: `filesrc ! decodebin` into an `appsink` per stream, video as I420 and audio as
//!   48 kHz stereo. Software decoders only (`force-sw-decoders`): a clip is small, and it
//!   keeps the GPU's decode block out of a job that runs beside everything else. It prerolls,
//!   then an accurate flushing seek picks the clip's in and out points. A clip that crosses
//!   from one recording file into the next is cut from each in turn, one decode at a time.
//! - **Encode**: an `appsrc` per stream, each buffer stamped with its running time in the
//!   cut (so the clip starts at zero, and a later file's buffers carry on from the earlier's), H.264 + AAC into MP4 (`faststart`, so a browser plays it
//!   before it's all loaded). A vertical clip tees the video into one `videocrop ! videoscale`
//!   per region and stacks them with `compositor`.
//!
//! The encoder is picked the way every other encode's is ([`crate::elements::video_encoder`]):
//! VA on Linux and VideoToolbox on macOS when [`MediaCaps`] found the encode block, `x264enc`
//! otherwise.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::clips::{Piece, Placement, Probe, RenderJob, Renderer, Vertical};
use castwright_core::model::Codec;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::MediaCaps;
use crate::elements::Accel;

/// The clip's video bitrate: well above what a platform re-encodes to, so the clip loses
/// nothing it didn't already lose in the recording.
pub const CLIP_KBPS: u32 = 8000;

/// How long opening a recording may take before it's given up on.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// Keyframes every 2 s at 30 fps: plenty for scrubbing in the review page.
const GOP: u32 = 60;

/// The engine's renderer: [`probe`] and [`render`] with the encoders `caps` found.
pub struct GstRenderer {
    pub caps: MediaCaps,
}

impl Renderer for GstRenderer {
    fn probe(&self, path: &Path) -> Result<Probe, String> {
        probe(path)
    }

    fn render(&self, job: &RenderJob, stop: &dyn Fn() -> bool) -> Result<(), String> {
        render(job, self.caps, stop)
    }

    fn render_with_progress(
        &self,
        job: &RenderJob,
        stop: &dyn Fn() -> bool,
        progress: &dyn Fn(u64),
    ) -> Result<(), String> {
        render_with_progress(job, self.caps, stop, progress)
    }
}

/// The video encoder and its settings for a clip, by what `caps` found.
pub fn encoder(caps: MediaCaps, kbps: u32) -> String {
    let (enc, accel) = crate::elements::video_encoder(Codec::H264, caps);
    match accel {
        Some(Accel::Va) => format!("{enc} bitrate={kbps} key-int-max={GOP} b-frames=0"),
        Some(Accel::VideoToolbox) => {
            format!("{enc} bitrate={kbps} max-keyframe-interval={GOP} allow-frame-reordering=false")
        }
        None => format!("{enc} bitrate={kbps} speed-preset=faster key-int-max={GOP}"),
    }
}

/// `videocrop`'s four edges for `crop` of a `source`-sized frame.
pub fn crop_edges(p: &Placement, source: (u32, u32)) -> (u32, u32, u32, u32) {
    let c = p.crop;
    (
        c.x,
        source.0.saturating_sub(c.x + c.w),
        c.y,
        source.1.saturating_sub(c.y + c.h),
    )
}

/// The video half of the encode pipeline, from the `appsrc` named `v` to `mux.video_0`.
pub fn video_description(vertical: Option<&Vertical>, source: (u32, u32), enc: &str) -> String {
    let tail =
        format!("videoconvert ! video/x-raw,format=NV12 ! {enc} ! h264parse ! queue ! mux.video_0");
    let Some(v) = vertical else {
        return format!("appsrc name=v format=time block=true max-bytes=67108864 ! queue ! {tail}");
    };
    let (w, h) = v.size;
    let pads: String = v
        .placements
        .iter()
        .enumerate()
        .map(|(i, p)| format!(" sink_{i}::xpos=0 sink_{i}::ypos={}", p.out_y))
        .collect();
    let mut d = format!(
        "appsrc name=v format=time block=true max-bytes=67108864 ! queue ! tee name=t \
         compositor name=comp background=black{pads} \
         ! video/x-raw,width={w},height={h},pixel-aspect-ratio=1/1 ! {tail}"
    );
    for (i, p) in v.placements.iter().enumerate() {
        let (l, r, t, b) = crop_edges(p, source);
        d.push_str(&format!(
            " t. ! queue ! videocrop left={l} right={r} top={t} bottom={b} ! videoscale \
             ! video/x-raw,width={w},height={},pixel-aspect-ratio=1/1 ! comp.sink_{i}",
            p.out_h
        ));
    }
    d
}

/// The audio half, from the `appsrc` named `a` to `mux.audio_0`.
pub fn audio_description() -> String {
    format!(
        "appsrc name=a format=time block=true max-bytes=16777216 ! queue ! audioconvert \
         ! audioresample ! {} bitrate=160000 ! aacparse ! queue ! mux.audio_0",
        crate::elements::current().aac
    )
}

/// Stops a pipeline whichever way the job ends.
struct Running(gst::Pipeline);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

/// The decode side, prerolled.
struct Decode {
    pipeline: Running,
    video: Option<gst_app::AppSink>,
    audio: Option<gst_app::AppSink>,
}

#[derive(Default)]
struct Found {
    video: Option<gst_app::AppSink>,
    audio: Option<gst_app::AppSink>,
}

fn error_of(msg: &gst::Message) -> Option<String> {
    match msg.view() {
        gst::MessageView::Error(e) => Some(format!(
            "{}{}",
            e.error(),
            e.debug().map(|d| format!(" ({d})")).unwrap_or_default()
        )),
        _ => None,
    }
}

/// Waits for the pipeline to finish an async state change or a flushing seek.
fn wait_async_done(p: &gst::Pipeline, what: &str) -> Result<(), String> {
    let bus = p.bus().ok_or("the pipeline has no bus")?;
    let msg = bus
        .timed_pop_filtered(
            gst::ClockTime::from_nseconds(OPEN_TIMEOUT.as_nanos() as u64),
            &[gst::MessageType::AsyncDone, gst::MessageType::Error],
        )
        .ok_or_else(|| format!("{what} timed out"))?;
    match error_of(&msg) {
        Some(e) => Err(format!("{what}: {e}")),
        None => Ok(()),
    }
}

/// Opens `path` for decoding and prerolls it.
fn open(path: &Path) -> Result<Decode, String> {
    gst::init().map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("{} isn't there", path.display()));
    }
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc")
        .property("location", path.to_string_lossy().as_ref())
        .build()
        .map_err(|e| e.to_string())?;
    let decode = gst::ElementFactory::make("decodebin")
        .build()
        .map_err(|e| e.to_string())?;
    if decode.find_property("force-sw-decoders").is_some() {
        decode.set_property("force-sw-decoders", true);
    }
    pipeline
        .add_many([&src, &decode])
        .map_err(|e| e.to_string())?;
    src.link(&decode).map_err(|e| e.to_string())?;
    let found = Arc::new(Mutex::new(Found::default()));
    let weak = pipeline.downgrade();
    let f = found.clone();
    decode.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let kind = caps
            .structure(0)
            .map(|s| s.name().to_string())
            .unwrap_or_default();
        let mut found = f.lock().unwrap();
        let desc = if kind.starts_with("video/") && found.video.is_none() {
            "videoconvert ! video/x-raw,format=I420 ! appsink name=sink sync=false"
        } else if kind.starts_with("audio/") && found.audio.is_none() {
            "audioconvert ! audioresample \
             ! audio/x-raw,format=F32LE,rate=48000,channels=2,layout=interleaved \
             ! appsink name=sink sync=false"
        } else {
            "fakesink sync=false"
        };
        let Ok(bin) = gst::parse::bin_from_description(desc, true) else {
            return;
        };
        if pipeline.add(&bin).is_err() {
            return;
        }
        let _ = bin.sync_state_with_parent();
        if let Some(sink) = bin.static_pad("sink") {
            let _ = pad.link(&sink);
        }
        let sink = bin
            .by_name("sink")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok());
        if kind.starts_with("video/") && found.video.is_none() {
            found.video = sink;
        } else if kind.starts_with("audio/") && found.audio.is_none() {
            found.audio = sink;
        }
    });
    let running = Running(pipeline);
    running
        .0
        .set_state(gst::State::Paused)
        .map_err(|e| format!("couldn't open {}: {e}", path.display()))?;
    wait_async_done(&running.0, &format!("opening {}", path.display()))?;
    let found = std::mem::take(&mut *found.lock().unwrap());
    Ok(Decode {
        pipeline: running,
        video: found.video,
        audio: found.audio,
    })
}

/// The prerolled video's width and height.
fn video_size(sink: &gst_app::AppSink) -> Option<(u32, u32)> {
    let caps = sink.static_pad("sink")?.current_caps()?;
    let s = caps.structure(0)?;
    Some((
        u32::try_from(s.get::<i32>("width").ok()?).ok()?,
        u32::try_from(s.get::<i32>("height").ok()?).ok()?,
    ))
}

/// A recording file's length and video size.
pub fn probe(path: &Path) -> Result<Probe, String> {
    let d = open(path)?;
    let video = d
        .video
        .as_ref()
        .ok_or_else(|| format!("{} has no video", path.display()))?;
    let (width, height) =
        video_size(video).ok_or_else(|| format!("{}: no video size", path.display()))?;
    let duration = d
        .pipeline
        .0
        .query_duration::<gst::ClockTime>()
        .ok_or_else(|| format!("{}: no length (cut off mid-write?)", path.display()))?;
    Ok(Probe {
        duration_ms: duration.mseconds(),
        width,
        height,
    })
}

/// One stream's place in the encode, carried from piece to piece.
struct Track {
    src: gst_app::AppSrc,
    caps: Option<gst::Caps>,
    /// The last buffer's time in the output.
    last: Option<gst::ClockTime>,
}

/// Moves one stream's buffers of one piece from the decode side to the encode side, stamped
/// with their running time in the piece plus `offset` (where the piece starts in the output).
/// `at` follows the last buffer's time in the output, in ms, for progress. Hands the track
/// back for the next piece; the caller ends the stream after the last.
fn pump(
    sink: gst_app::AppSink,
    mut track: Track,
    offset: gst::ClockTime,
    at: Arc<AtomicU64>,
) -> std::thread::JoinHandle<Track> {
    std::thread::spawn(move || {
        while let Ok(sample) = sink.pull_sample() {
            if let Some(c) = sample.caps()
                && track.caps.as_ref().is_none_or(|t| t != c)
            {
                track.src.set_caps(Some(&c.to_owned()));
                track.caps = Some(c.to_owned());
            }
            let Some(mut buf) = sample.buffer_owned() else {
                continue;
            };
            let running = sample
                .segment()
                .and_then(|s| s.downcast_ref::<gst::ClockTime>())
                .and_then(|s| s.to_running_time(buf.pts()));
            // Outside the cut: the seek's edges.
            let Some(running) = running else { continue };
            let running = running + offset;
            // The frame that straddles the in point comes out clipped to it, and then the
            // frame that starts there has the same timestamp (millisecond Matroska times
            // round them together). Two frames at one time breaks VideoToolbox's output
            // timestamps, so only the first is kept. The same goes where two pieces meet.
            if track.last.is_some_and(|l| running <= l) {
                continue;
            }
            track.last = Some(running);
            at.store(running.mseconds(), Ordering::Relaxed);
            {
                let b = buf.make_mut();
                b.set_pts(running);
                b.set_dts(gst::ClockTime::NONE);
            }
            if track.src.push_buffer(buf).is_err() {
                break;
            }
        }
        track
    })
}

/// What a render stopped by `stop` says.
pub const STOPPED: &str = "stopped: the stream comes first";

/// Cuts `job`'s pieces of their recordings into `job.out` (MP4), joined end to end in order,
/// vertical when the job says so. Blocks until the file is written. `stop` is checked every
/// 100 ms: once it's true the pipelines are torn down and the render fails with [`STOPPED`].
/// On failure the output may be left half written; [`castwright_core::clips`] renders into a
/// `.part` and removes it.
pub fn render(job: &RenderJob, caps: MediaCaps, stop: &dyn Fn() -> bool) -> Result<(), String> {
    render_with_progress(job, caps, stop, &|_| {})
}

/// Opens `piece`'s file and seeks it to the piece, prerolled and ready to play.
fn open_piece(piece: &Piece) -> Result<Decode, String> {
    let d = open(&piece.source)?;
    d.pipeline
        .0
        .seek(
            1.0,
            gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
            gst::SeekType::Set,
            gst::ClockTime::from_mseconds(piece.in_ms),
            gst::SeekType::Set,
            gst::ClockTime::from_mseconds(piece.out_ms),
        )
        .map_err(|e| format!("couldn't seek to the cut: {e}"))?;
    wait_async_done(&d.pipeline.0, "seeking to the cut")?;
    Ok(d)
}

/// How a step of the render loop ended.
enum Step {
    /// What it was waiting for happened.
    Done,
    Failed(String),
}

/// Watches the pipelines until `done` says so, the encode ends or fails, or `stop` or the
/// deadline comes. Reports progress as it goes.
fn watch(
    encode: &gst::Pipeline,
    decode: Option<&gst::Pipeline>,
    deadline: Instant,
    stop: &dyn Fn() -> bool,
    progress: &dyn Fn(u64),
    at: &AtomicU64,
    done: &dyn Fn() -> bool,
) -> Step {
    let Some(ebus) = encode.bus() else {
        return Step::Failed("no bus".into());
    };
    let dbus = decode.and_then(|d| d.bus());
    loop {
        if stop() {
            return Step::Failed(STOPPED.to_string());
        }
        progress(at.load(Ordering::Relaxed));
        if let Some(m) = dbus
            .as_ref()
            .and_then(|b| b.pop_filtered(&[gst::MessageType::Error]))
            && let Some(e) = error_of(&m)
        {
            return Step::Failed(format!("decoding: {e}"));
        }
        if done() {
            return Step::Done;
        }
        match ebus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(100),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) {
            Some(m) if m.type_() == gst::MessageType::Eos => return Step::Done,
            Some(m) => {
                return Step::Failed(format!("encoding: {}", error_of(&m).unwrap_or_default()));
            }
            None if Instant::now() > deadline => {
                return Step::Failed("the clip took too long".into());
            }
            None => {}
        }
    }
}

/// [`render`], telling `progress` how far into the output the video is, in ms, about every
/// 100 ms while it runs.
///
/// Each piece is decoded in turn into the one encode: its buffers are stamped from where the
/// pieces before it end, so the output is one timeline with no seam. Pieces of one recording
/// share caps; if a later one's differ, the encode is told and converts.
pub fn render_with_progress(
    job: &RenderJob,
    caps: MediaCaps,
    stop: &dyn Fn() -> bool,
    progress: &dyn Fn(u64),
) -> Result<(), String> {
    let pieces: Vec<&Piece> = job.pieces.iter().filter(|p| p.out_ms > p.in_ms).collect();
    let Some(first) = pieces.first() else {
        return Err("the cut is empty".into());
    };
    if stop() {
        return Err(STOPPED.into());
    }
    let mut decode = Some(open_piece(first)?);
    if stop() {
        return Err(STOPPED.into());
    }
    let d = decode.as_ref().expect("just opened");
    let video = d
        .video
        .clone()
        .ok_or_else(|| format!("{} has no video", first.source.display()))?;
    let source = video_size(&video).ok_or("no video size")?;
    let has_audio = d.audio.is_some();

    let mut desc = format!(
        "{} mp4mux name=mux faststart=true ! filesink name=out",
        video_description(job.vertical.as_ref(), source, &encoder(caps, CLIP_KBPS))
    );
    if has_audio {
        desc = format!("{desc} {}", audio_description());
    }
    let encode = gst::parse::launch(&desc)
        .map_err(|e| format!("the clip encode didn't build: {e}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "the clip encode isn't a pipeline")?;
    let encode = Running(encode);
    let by_name = |n: &str| encode.0.by_name(n);
    by_name("out")
        .ok_or("no filesink")?
        .set_property("location", job.out.to_string_lossy().as_ref());
    let track = |n: &str| {
        by_name(n)
            .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
            .map(|src| Track {
                src,
                caps: None,
                last: None,
            })
            .ok_or_else(|| format!("no appsrc `{n}`"))
    };
    let mut vtrack = Some(track("v")?);
    let mut atrack = if has_audio { Some(track("a")?) } else { None };
    encode
        .0
        .set_state(gst::State::Playing)
        .map_err(|e| format!("the clip encode didn't start: {e}"))?;

    // Generous: software x264 on a slow CPU runs well under real time for 1080×1920.
    let len = Duration::from_millis(job.len_ms());
    let deadline = Instant::now()
        + Duration::from_secs(60)
        + Duration::from_secs(10) * pieces.len() as u32
        + len * 10;
    let video_at = Arc::new(AtomicU64::new(0));
    let mut offset = gst::ClockTime::ZERO;
    for piece in &pieces {
        let d = match decode.take() {
            Some(d) => d,
            None => {
                if stop() {
                    return Err(STOPPED.into());
                }
                open_piece(piece)?
            }
        };
        let video = d
            .video
            .clone()
            .ok_or_else(|| format!("{} has no video", piece.source.display()))?;
        let mut pumps = vec![(
            true,
            pump(
                video,
                vtrack.take().expect("the video track is back"),
                offset,
                video_at.clone(),
            ),
        )];
        // A piece without audio leaves the audio short; one with audio the first lacked
        // has nowhere to put it.
        if let (Some(a), Some(t)) = (d.audio.clone(), atrack.take()) {
            pumps.push((false, pump(a, t, offset, Arc::new(AtomicU64::new(0)))));
        }
        let started = d.pipeline.0.set_state(gst::State::Playing);
        let step = match started {
            Err(e) => Step::Failed(format!("the decode didn't start: {e}")),
            Ok(_) => watch(
                &encode.0,
                Some(&d.pipeline.0),
                deadline,
                stop,
                progress,
                &video_at,
                &|| pumps.iter().all(|(_, p)| p.is_finished()),
            ),
        };
        // An encode that ended before its input did is an error too.
        let step = match step {
            Step::Done if !pumps.iter().all(|(_, p)| p.is_finished()) => {
                Step::Failed("the encode ended early".into())
            }
            s => s,
        };
        drop(d);
        for (is_video, p) in pumps {
            let t = p.join().map_err(|_| "a clip pump panicked")?;
            if is_video {
                vtrack = Some(t);
            } else {
                atrack = Some(t);
            }
        }
        if let Step::Failed(e) = step {
            return Err(e);
        }
        offset += gst::ClockTime::from_mseconds(piece.out_ms - piece.in_ms);
    }
    for t in [vtrack, atrack].into_iter().flatten() {
        let _ = t.src.end_of_stream();
    }
    match watch(
        &encode.0,
        None,
        deadline,
        stop,
        progress,
        &video_at,
        &|| false,
    ) {
        Step::Done => Ok(()),
        Step::Failed(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use castwright_core::clips::{Rect, VERTICAL};

    #[test]
    fn the_encoder_follows_the_hardware_found() {
        let none = MediaCaps::default();
        assert!(encoder(none, 8000).starts_with("x264enc bitrate=8000 "));
        let va = MediaCaps {
            va: true,
            ..Default::default()
        };
        assert!(encoder(va, 8000).starts_with("vah264enc bitrate=8000 "));
        let vt = MediaCaps {
            videotoolbox: true,
            ..Default::default()
        };
        assert!(encoder(vt, 8000).starts_with("vtenc_h264_hw bitrate=8000 "));
    }

    #[test]
    fn a_vertical_clip_crops_each_region_into_its_slot() {
        let v = Vertical {
            size: VERTICAL,
            placements: vec![
                Placement {
                    crop: Rect {
                        x: 235,
                        y: 0,
                        w: 810,
                        h: 720,
                    },
                    out_y: 0,
                    out_h: 960,
                },
                Placement {
                    crop: Rect {
                        x: 1397,
                        y: 0,
                        w: 406,
                        h: 360,
                    },
                    out_y: 960,
                    out_h: 960,
                },
            ],
        };
        assert_eq!(
            crop_edges(&v.placements[1], (1920, 1080)),
            (1397, 117, 0, 720)
        );
        let d = video_description(Some(&v), (1920, 1080), "x264enc");
        assert!(d.contains("sink_1::ypos=960"), "{d}");
        assert!(
            d.contains("videocrop left=235 right=875 top=0 bottom=360"),
            "{d}"
        );
        assert!(
            d.contains("width=1080,height=960,pixel-aspect-ratio=1/1 ! comp.sink_1"),
            "{d}"
        );
        assert!(d.contains("width=1080,height=1920"), "{d}");
        let flat = video_description(None, (1920, 1080), "x264enc");
        assert!(!flat.contains("compositor") && flat.contains("x264enc"));
    }
}
