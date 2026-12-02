// SPDX-License-Identifier: AGPL-3.0-or-later
//! Castwright's media layer: GStreamer pipelines for sources, the compositor and outputs,
//! each wrapped as a supervised [`Unit`](castwright_core::unit::Unit).
//!
//! GStreamer support is behind the `gst` feature (on for Linux builds of the engine).

use castwright_core::model::{Source, SourceKind};

#[cfg(feature = "gst")]
pub mod pipeline;

/// The GStreamer pipeline description for a source, if this build can run it yet.
/// Every description ends in a tap named `cw-tap` that the unit counts frames at.
pub fn source_pipeline(source: &Source) -> Option<String> {
    match &source.kind {
        SourceKind::TestPattern {
            pattern,
            width,
            height,
            fps,
        } => Some(format!(
            "videotestsrc is-live=true pattern={pattern} ! video/x-raw,width={width},height={height},framerate={fps}/1 \
             ! identity name=cw-tap silent=true ! fakesink sync=true"
        )),
        _ => None,
    }
}

/// A supervised unit for a source, or `None` if this build can't run that kind yet.
#[cfg(feature = "gst")]
pub fn source_unit(source: &Source) -> Option<Box<dyn castwright_core::unit::Unit>> {
    let desc = source_pipeline(source)?;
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

    #[test]
    fn test_pattern_pipeline_has_a_tap() {
        let s = Source {
            id: Id::new("bars"),
            name: "Bars".into(),
            kind: SourceKind::TestPattern {
                pattern: "smpte".into(),
                width: 640,
                height: 360,
                fps: 30,
            },
            audio: AudioPolicy::Use,
            extra: Default::default(),
        };
        let d = source_pipeline(&s).unwrap();
        assert!(
            d.contains("pattern=smpte")
                && d.contains("framerate=30/1")
                && d.contains("name=cw-tap"),
            "{d}"
        );
    }
}
