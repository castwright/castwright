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
//! `stop` is checked every 100 ms; once it says true the pipeline is torn down and the call
//! fails with [`STOPPED`]. On failure `out` may be left half written: the caller writes to a
//! `.part` and removes it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;

/// What a join stopped by `stop` says.
pub const STOPPED: &str = "stopped: the stream comes first";

/// The longest a join may take before it's given up on: far more than copying a day of
/// recording takes.
const TIMEOUT: Duration = Duration::from_secs(6 * 3600);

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
/// M4A with `audio_only`, else video and audio into Matroska. Blocks.
pub fn join(
    files: &[PathBuf],
    out: &Path,
    audio_only: bool,
    stop: &dyn Fn() -> bool,
) -> Result<(), String> {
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
    pipeline
        .add_many([&src, &mux, &sink])
        .map_err(|e| e.to_string())?;
    mux.link(&sink).map_err(|e| e.to_string())?;
    let problem: Arc<Mutex<Option<String>>> = Arc::default();
    let weak = pipeline.downgrade();
    let p = problem.clone();
    let mux_w = mux.downgrade();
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
        let _ = bin.sync_state_with_parent();
        if let Some(sink) = bin.static_pad("sink")
            && pad.link(&sink).is_err()
        {
            *p.lock().unwrap() = Some(format!("couldn't link the recording's {name}"));
        }
    });
    running
        .0
        .set_state(gst::State::Playing)
        .map_err(|e| format!("couldn't start the join: {e}"))?;
    let bus = running.0.bus().ok_or("the pipeline has no bus")?;
    let started = std::time::Instant::now();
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
    match std::fs::metadata(out) {
        Ok(m) if m.len() > 0 => Ok(()),
        _ => Err("the join wrote nothing".into()),
    }
}
