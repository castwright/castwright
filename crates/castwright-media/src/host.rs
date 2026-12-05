// SPDX-License-Identifier: AGPL-3.0-or-later
//! Sources in their own processes (§2.9): a source host runs one source's pipeline and hands
//! its frames to the engine over a Unix socket [R17], so a source that crashes inside
//! GStreamer or a driver takes only its own process down. The program keeps rolling and the
//! supervisor restarts the host like any other unit.
//!
//! The engine side is [`HostUnit`]: it starts the host, turns the frames it receives back into
//! samples in the source's mailbox (the compositor reads them as before), and lets each one go
//! when the compositor does.

pub mod wire;

#[cfg(all(feature = "gst", target_os = "linux"))]
mod process;
#[cfg(all(feature = "gst", target_os = "linux"))]
pub use process::{HostUnit, serve};

use castwright_core::model::{Source, SourceKind};

/// Whether a source runs in a source host. Window capture (its portal session), PipeWire
/// audio and audio files (the mixer's channels) and browser sources (already in their own
/// helper) stay where they are for now.
pub fn hostable(source: &Source) -> bool {
    match &source.kind {
        SourceKind::TestPattern { .. }
        | SourceKind::V4l2 { .. }
        | SourceKind::Srt { .. }
        | SourceKind::Image { .. }
        | SourceKind::Color { .. } => true,
        SourceKind::Media { path, .. } => !crate::is_audio_file(path),
        _ => false,
    }
}
