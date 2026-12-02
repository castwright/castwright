// SPDX-License-Identifier: AGPL-3.0-or-later
//! Castwright's media layer: GStreamer pipelines for sources, the compositor and outputs,
//! each wrapped as a supervised [`Unit`](castwright_core::unit::Unit).
//!
//! GStreamer support is behind the `gst` feature (on for Linux builds of the engine).

use castwright_core::model::{Source, SourceKind, V4l2Format};

#[cfg(feature = "gst")]
pub mod pipeline;

/// What this machine's GStreamer can do, which decides how pipelines are built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MediaCaps {
    /// VA-API elements (`vapostproc`, `vajpegdec`, `vah265dec`, …) are available. On the G11
    /// they are; on CI runners they aren't, and pipelines fall back to software.
    pub va: bool,
}

impl MediaCaps {
    /// Probe the installed GStreamer plugins.
    #[cfg(feature = "gst")]
    pub fn detect() -> Self {
        let _ = gstreamer::init();
        let has = |name| gstreamer::ElementFactory::find(name).is_some();
        Self {
            va: has("vapostproc") && has("vajpegdec"),
        }
    }
}

/// The frame that ends every source pipeline: a tap the unit counts frames at, then (for now)
/// a sink. The compositor (castwright/castwright#37) replaces the sink with an `appsink`.
fn tail(caps: MediaCaps) -> &'static str {
    if caps.va {
        "vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! identity name=cw-tap silent=true ! fakesink sync=false"
    } else {
        "videoconvert ! video/x-raw,format=NV12 ! identity name=cw-tap silent=true ! fakesink sync=false"
    }
}

fn raw_caps(width: Option<u32>, height: Option<u32>, fps: Option<u32>) -> String {
    let mut c = String::new();
    if let Some(w) = width {
        c.push_str(&format!(",width={w}"));
    }
    if let Some(h) = height {
        c.push_str(&format!(",height={h}"));
    }
    if let Some(f) = fps {
        c.push_str(&format!(",framerate={f}/1"));
    }
    c
}

/// The GStreamer pipeline description for a source, if this build can run it yet.
/// Every description ends in a tap named `cw-tap` that the unit counts frames at.
pub fn source_pipeline(source: &Source, caps: MediaCaps) -> Option<String> {
    match &source.kind {
        SourceKind::TestPattern {
            pattern,
            width,
            height,
            fps,
        } => Some(format!(
            "videotestsrc is-live=true pattern={pattern} ! video/x-raw,width={width},height={height},framerate={fps}/1 ! {}",
            tail(MediaCaps { va: false })
        )),
        SourceKind::V4l2 {
            device,
            format,
            width,
            height,
            fps,
        } => {
            let dims = raw_caps(*width, *height, *fps);
            let decode = match format {
                // MJPEG webcams (PIXY): hardware JPEG decode on the G11, libjpeg elsewhere.
                Some(V4l2Format::Mjpeg) if caps.va => {
                    format!("image/jpeg{dims} ! jpegparse ! vajpegdec")
                }
                Some(V4l2Format::Mjpeg) => format!("image/jpeg{dims} ! jpegparse ! jpegdec"),
                // Raw formats, including benchhud's BGR24 loopback feeds.
                _ => format!("video/x-raw{dims} ! videoconvert"),
            };
            Some(format!(
                "v4l2src device={device} do-timestamp=true ! {decode} ! queue max-size-buffers=2 leaky=downstream ! {}",
                tail(caps)
            ))
        }
        _ => None,
    }
}

/// A supervised unit for a source, or `None` if this build can't run that kind yet.
#[cfg(feature = "gst")]
pub fn source_unit(
    source: &Source,
    caps: MediaCaps,
) -> Option<Box<dyn castwright_core::unit::Unit>> {
    let desc = source_pipeline(source, caps)?;
    let stall = match &source.kind {
        SourceKind::Srt {
            stall_timeout_s, ..
        } => std::time::Duration::from_secs(u64::from(*stall_timeout_s)),
        _ => std::time::Duration::from_secs(3),
    };
    Some(Box::new(pipeline::PipelineUnit::new(desc, stall)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use castwright_core::model::{AudioPolicy, Id};

    fn src(kind: SourceKind) -> Source {
        Source {
            id: Id::new("s"),
            name: "S".into(),
            kind,
            audio: AudioPolicy::Use,
            extra: Default::default(),
        }
    }

    const VA: MediaCaps = MediaCaps { va: true };
    const SW: MediaCaps = MediaCaps { va: false };

    #[test]
    fn test_pattern_pipeline_has_a_tap() {
        let d = source_pipeline(
            &src(SourceKind::TestPattern {
                pattern: "smpte".into(),
                width: 640,
                height: 360,
                fps: 30,
            }),
            VA,
        )
        .unwrap();
        assert!(
            d.contains("pattern=smpte")
                && d.contains("framerate=30/1")
                && d.contains("name=cw-tap"),
            "{d}"
        );
    }

    #[test]
    fn mjpeg_camera_uses_hardware_jpeg_decode_when_available() {
        let pixy = src(SourceKind::V4l2 {
            device: "/dev/video0".into(),
            format: Some(V4l2Format::Mjpeg),
            width: Some(1280),
            height: Some(720),
            fps: Some(30),
        });
        let va = source_pipeline(&pixy, VA).unwrap();
        assert!(va.starts_with("v4l2src device=/dev/video0"), "{va}");
        assert!(
            va.contains("image/jpeg,width=1280,height=720,framerate=30/1 ! jpegparse ! vajpegdec"),
            "{va}"
        );
        assert!(
            va.contains("video/x-raw(memory:VAMemory)") && va.contains("cw-tap"),
            "{va}"
        );
        let sw = source_pipeline(&pixy, SW).unwrap();
        assert!(
            sw.contains("jpegdec") && !sw.contains("vajpegdec") && !sw.contains("VAMemory"),
            "{sw}"
        );
    }

    #[test]
    fn raw_loopback_feed_converts_without_forcing_a_size() {
        let hud = src(SourceKind::V4l2 {
            device: "/dev/video10".into(),
            format: None,
            width: None,
            height: None,
            fps: None,
        });
        let d = source_pipeline(&hud, VA).unwrap();
        assert!(
            d.contains(
                "v4l2src device=/dev/video10 do-timestamp=true ! video/x-raw ! videoconvert"
            ),
            "{d}"
        );
        assert!(
            d.contains("leaky=downstream"),
            "a slow consumer drops frames instead of blocking the camera: {d}"
        );
    }

    #[test]
    fn unsupported_kinds_return_none() {
        assert!(
            source_pipeline(&src(SourceKind::WindowCapture { title_hint: None }), VA).is_none()
        );
    }
}
