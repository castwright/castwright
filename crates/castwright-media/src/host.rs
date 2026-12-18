// SPDX-License-Identifier: AGPL-3.0-or-later
//! Sources in their own processes (§2.9): a source host runs one source's pipeline and hands
//! its frames to the engine over a Unix socket [R17], so a source that crashes inside
//! GStreamer or a driver takes only its own process down. The program keeps rolling and the
//! supervisor restarts the host like any other unit.
//!
//! The engine side is [`HostUnit`]: it starts the host, turns the frames it receives back into
//! samples in the source's mailbox (the compositor reads them as before), and lets each one go
//! when the compositor does.

pub mod transport;
pub mod wire;

#[cfg(all(feature = "gst", any(target_os = "linux", target_os = "macos")))]
mod process;
#[cfg(all(feature = "gst", any(target_os = "linux", target_os = "macos")))]
pub use process::{HostUnit, serve};

use castwright_core::model::{Source, SourceKind};

/// Whether a source runs in a source host: every kind but browser sources, which already run
/// in their own helper process, data-bound text and images, which read the engine's data
/// channel and touch no device or decoder, image files, decoded once in the engine when
/// they change (#403), and audio captures (#628). Captured audio sent through the host's
/// socket reached the mixer with whole periods missing: the strip found its channel short on
/// about 40% of its reads and padded them with silence, which chopped live audio on air. In
/// the engine the same capture plays clean, and an audio capture has no decoder to crash.
pub fn hostable(source: &Source) -> bool {
    !matches!(
        source.kind,
        SourceKind::Browser { .. }
            | SourceKind::Text { .. }
            | SourceKind::DataImage { .. }
            | SourceKind::Image { .. }
            | SourceKind::PipewireAudio { .. }
            | SourceKind::AudioInput { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use castwright_core::model::{AudioPolicy, Id};

    fn source(kind: SourceKind) -> Source {
        Source {
            fallback: None,
            id: Id::new("s"),
            name: "s".into(),
            kind,
            audio: AudioPolicy::Use,
            volume: 1.0,
            mute: false,
            offset_ms: 0,
            profiles: Vec::new(),
            extra: Default::default(),
        }
    }

    #[test]
    fn audio_captures_run_in_the_engine() {
        let system = source(SourceKind::PipewireAudio {
            node: "@DEFAULT_MONITOR@".into(),
        });
        let input = source(SourceKind::AudioInput { device: None });
        assert!(!hostable(&system));
        assert!(!hostable(&input));
    }
}
