// SPDX-License-Identifier: AGPL-3.0-or-later
//! A radio output's encode (#857): Program's mix as MP3, or Opus or Vorbis in Ogg, handed out
//! as bytes for the engine's source client to send to Icecast or SHOUTcast.
//!
//! Not `shout2send`: libshout's TLS mode defaults to "auto", which falls back to plain text,
//! and `shout2send` has no property to change it. A radio output with TLS on must be TLS or
//! nothing, so the engine sends the bytes itself.
//!
//! The encode reads its own [`ProgramTap`](crate::program_tap::ProgramTap), like a recording
//! does, so it never splits Program with another reader. Each connection gets a fresh encode:
//! an Ogg stream has to start with its headers, and a listener joining after a reconnect
//! needs them again.

use castwright_core::radio::{RadioCodec, RateMode};

/// What a radio encode makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioSpec {
    pub codec: RadioCodec,
    pub bitrate_kbps: u32,
    pub mode: RateMode,
    pub sample_rate: u32,
    pub channels: u32,
}

impl RadioSpec {
    pub fn of(r: &castwright_core::radio::Radio) -> Self {
        Self {
            codec: r.codec,
            bitrate_kbps: r.bitrate_kbps,
            mode: r.mode,
            sample_rate: r.sample_rate(),
            channels: r.channels,
        }
    }
}

/// The appsink the encoded bytes come out of.
pub const SINK: &str = "cw-radio";

/// The encoder part, from raw audio at the spec's rate and channels to the muxed stream.
pub fn encoder(spec: &RadioSpec) -> String {
    let kbps = spec.bitrate_kbps;
    match (spec.codec, spec.mode) {
        // `target=bitrate`: the bitrate, not a quality, decides. Without `cbr` it's ABR.
        (RadioCodec::Mp3, RateMode::Cbr) => {
            format!("lamemp3enc target=bitrate bitrate={kbps} cbr=true ! mpegaudioparse")
        }
        (RadioCodec::Mp3, RateMode::Vbr) => {
            format!("lamemp3enc target=bitrate bitrate={kbps} cbr=false ! mpegaudioparse")
        }
        (RadioCodec::Opus, mode) => format!(
            "opusenc bitrate={} bitrate-type={} ! oggmux max-delay=500000000 max-page-delay=500000000",
            kbps * 1000,
            if mode == RateMode::Cbr { "cbr" } else { "vbr" }
        ),
        // Managed holds the bitrate; unmanaged lets it float around it.
        (RadioCodec::Vorbis, mode) => format!(
            "vorbisenc bitrate={} managed={} ! oggmux max-delay=500000000 max-page-delay=500000000",
            kbps * 1000,
            mode == RateMode::Cbr
        ),
    }
}

/// The whole encode, reading `channel` (an inter audio channel carrying Program).
pub fn description(spec: &RadioSpec, channel: &str) -> String {
    format!(
        "interaudiosrc channel={channel} ! audioconvert ! audioresample \
         ! audio/x-raw,rate={},channels={} ! {} \
         ! appsink name={SINK} sync=false max-buffers=256 drop=false",
        spec.sample_rate,
        spec.channels,
        encoder(spec),
    )
}

#[cfg(feature = "gst")]
pub use run::RadioEncoder;

#[cfg(feature = "gst")]
mod run {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
    use std::time::Duration;

    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;

    use super::{RadioSpec, SINK, description};
    use crate::program_tap::ProgramTap;

    /// Chunks waiting for the sender: about 10 s of a 128 kbps stream in 4 kB buffers. A
    /// server that takes longer than that is too slow, and the chunks after are dropped.
    const QUEUE: usize = 512;

    /// A running encode of Program. Dropping it stops it.
    pub struct RadioEncoder {
        pipeline: gst::Pipeline,
        rx: Receiver<Vec<u8>>,
        dropped: Arc<AtomicU64>,
        errors: Receiver<String>,
        _tap: ProgramTap,
    }

    impl RadioEncoder {
        /// Start encoding Program to `spec`.
        pub fn start(spec: &RadioSpec) -> Result<Self, String> {
            gst::init().map_err(|e| format!("GStreamer: {e}"))?;
            let tap = ProgramTap::open();
            let desc = description(spec, tap.channel());
            let pipeline = gst::parse::launch(&desc)
                .map_err(|e| {
                    format!(
                        "radio encode: {e} (are the lame, opus, vorbis and ogg plugins installed?)"
                    )
                })?
                .downcast::<gst::Pipeline>()
                .map_err(|_| "radio encode: not a pipeline".to_string())?;
            let sink = pipeline
                .by_name(SINK)
                .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
                .ok_or("radio encode: no appsink")?;
            let (tx, rx): (SyncSender<Vec<u8>>, _) = sync_channel(QUEUE);
            let dropped = Arc::new(AtomicU64::new(0));
            let lost = dropped.clone();
            sink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        let Some(buf) = sample.buffer() else {
                            return Ok(gst::FlowSuccess::Ok);
                        };
                        let Ok(map) = buf.map_readable() else {
                            return Ok(gst::FlowSuccess::Ok);
                        };
                        match tx.try_send(map.as_slice().to_vec()) {
                            Ok(()) => Ok(gst::FlowSuccess::Ok),
                            Err(TrySendError::Full(_)) => {
                                lost.fetch_add(1, Ordering::Relaxed);
                                Ok(gst::FlowSuccess::Ok)
                            }
                            // The sender is gone: this encode is being stopped.
                            Err(TrySendError::Disconnected(_)) => Err(gst::FlowError::Flushing),
                        }
                    })
                    .build(),
            );
            let (etx, errors) = sync_channel(4);
            let bus = pipeline.bus().ok_or("radio encode: no bus")?;
            bus.set_sync_handler(move |_, msg| {
                if let gst::MessageView::Error(e) = msg.view() {
                    let _ = etx.try_send(format!("radio encode: {}", e.error()));
                }
                gst::BusSyncReply::Drop
            });
            crate::inter_audio::watch(pipeline.upcast_ref());
            if let Err(e) = pipeline.set_state(gst::State::Playing) {
                let _ = pipeline.set_state(gst::State::Null);
                return Err(format!("radio encode won't play: {e}"));
            }
            Ok(Self {
                pipeline,
                rx,
                dropped,
                errors,
                _tap: tap,
            })
        }

        /// The next encoded chunk, or `Ok(None)` when none came within `timeout`.
        pub fn next(&self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
            if let Ok(e) = self.errors.try_recv() {
                return Err(e);
            }
            match self.rx.recv_timeout(timeout) {
                Ok(b) => Ok(Some(b)),
                Err(RecvTimeoutError::Timeout) => Ok(None),
                Err(RecvTimeoutError::Disconnected) => Err("radio encode stopped".into()),
            }
        }

        /// Chunks dropped because the sender fell behind.
        pub fn dropped(&self) -> u64 {
            self.dropped.load(Ordering::Relaxed)
        }
    }

    impl Drop for RadioEncoder {
        fn drop(&mut self) {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(codec: RadioCodec, mode: RateMode) -> RadioSpec {
        RadioSpec {
            codec,
            bitrate_kbps: 128,
            mode,
            sample_rate: codec.default_sample_rate(),
            channels: 2,
        }
    }

    #[test]
    fn each_codec_encodes_and_muxes_as_its_content_type_needs() {
        let mp3 = description(&spec(RadioCodec::Mp3, RateMode::Cbr), "cw-program-audio-7");
        assert!(mp3.starts_with("interaudiosrc channel=cw-program-audio-7 "));
        assert!(mp3.contains("rate=44100,channels=2"));
        assert!(mp3.contains("lamemp3enc target=bitrate bitrate=128 cbr=true"));
        assert!(!mp3.contains("oggmux"));
        assert!(mp3.ends_with("appsink name=cw-radio sync=false max-buffers=256 drop=false"));
        assert!(encoder(&spec(RadioCodec::Mp3, RateMode::Vbr)).contains("cbr=false"));

        let opus = encoder(&spec(RadioCodec::Opus, RateMode::Vbr));
        assert!(opus.starts_with("opusenc bitrate=128000 bitrate-type=vbr ! oggmux"));
        let vorbis = encoder(&spec(RadioCodec::Vorbis, RateMode::Cbr));
        assert!(vorbis.starts_with("vorbisenc bitrate=128000 managed=true ! oggmux"));
    }

    /// The encoders are there and make bytes. Needs GStreamer with lame, opus, vorbis and
    /// ogg; the media tests run with `--features gst`.
    #[cfg(feature = "gst")]
    #[test]
    fn each_codec_makes_bytes_from_a_test_tone() {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        use gstreamer_app as gst_app;
        gst::init().unwrap();
        for codec in [RadioCodec::Mp3, RadioCodec::Opus, RadioCodec::Vorbis] {
            let s = spec(codec, RateMode::Cbr);
            let desc = format!(
                "audiotestsrc num-buffers=50 ! audioconvert ! audioresample ! audio/x-raw,rate={},channels=2 ! {} ! appsink name=out sync=false",
                s.sample_rate,
                encoder(&s)
            );
            let p = gst::parse::launch(&desc)
                .unwrap()
                .downcast::<gst::Pipeline>()
                .unwrap();
            let sink = p
                .by_name("out")
                .unwrap()
                .downcast::<gst_app::AppSink>()
                .unwrap();
            p.set_state(gst::State::Playing).unwrap();
            let mut bytes = Vec::new();
            while let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_seconds(5)) {
                bytes.extend_from_slice(&sample.buffer().unwrap().map_readable().unwrap());
            }
            p.set_state(gst::State::Null).unwrap();
            assert!(bytes.len() > 1000, "{codec:?}: {} bytes", bytes.len());
            match codec {
                RadioCodec::Mp3 => assert!(
                    bytes[0] == 0xFF || bytes.starts_with(b"ID3"),
                    "an MP3 frame or ID3 tag first"
                ),
                _ => assert!(
                    bytes.starts_with(b"OggS"),
                    "{codec:?} starts with an Ogg page"
                ),
            }
        }
    }

    /// The real thing: Program's own tap (silence, with no mixer running) through the encode
    /// to bytes, and stopped by a drop.
    #[cfg(feature = "gst")]
    #[test]
    fn an_encode_of_program_hands_out_bytes() {
        let enc = RadioEncoder::start(&spec(RadioCodec::Opus, RateMode::Cbr)).unwrap();
        let mut bytes = Vec::new();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while bytes.len() < 4 && std::time::Instant::now() < until {
            if let Some(b) = enc.next(std::time::Duration::from_millis(200)).unwrap() {
                bytes.extend(b);
            }
        }
        assert!(bytes.starts_with(b"OggS"), "{} bytes", bytes.len());
        assert_eq!(enc.dropped(), 0);
        drop(enc);
    }
}
