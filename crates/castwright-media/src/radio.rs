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
//!
//! Now Playing on Ogg ends the current chain and starts a new one whose comment header
//! carries the title, on the same encode and connection ([`RadioEncoder::set_title`]).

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

/// The encode up to the encoder: `src` (Program's inter audio channel in the engine) to raw
/// audio at the spec's rate and channels, ending in an element named [`HEAD`]. The appsink
/// named [`SINK`] stands apart: the encoder bin is linked in between, so an Ogg encode can
/// swap it for a new chain.
pub fn head(spec: &RadioSpec, src: &str) -> String {
    format!(
        "{src} ! audioconvert ! audioresample \
         ! capsfilter name={HEAD} caps=\"audio/x-raw,rate={},channels={}\" \
         appsink name={SINK} sync=false max-buffers=256 drop=false",
        spec.sample_rate, spec.channels,
    )
}

/// The element the encoder bin hangs off.
pub const HEAD: &str = "cw-radio-head";

/// Whether Now Playing goes inside the stream: a new Ogg chain whose comment header carries
/// the title. Icecast reads an Ogg mount's title from there (an Opus mount takes it from
/// nowhere else); MP3 has no headers to carry it, so it goes through the server's admin
/// endpoint instead.
pub fn titles_in_stream(codec: RadioCodec) -> bool {
    codec != RadioCodec::Mp3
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

    use super::{HEAD, RadioSpec, SINK, encoder, head, titles_in_stream};
    use crate::program_tap::ProgramTap;

    /// Chunks waiting for the sender: about 10 s of a 128 kbps stream in 4 kB buffers. A
    /// server that takes longer than that is too slow, and the chunks after are dropped.
    const QUEUE: usize = 512;

    /// How long a chain change waits for the audio to reach the cut, and for the old chain
    /// to drain. Program's tap hands out a buffer every few tens of milliseconds.
    const CUT_WAIT: Duration = Duration::from_secs(2);

    /// A running encode of Program. Dropping it stops it.
    pub struct RadioEncoder {
        pipeline: gst::Pipeline,
        head: gst::Element,
        sink: gst::Element,
        /// The encoder and, for Ogg, its muxer: swapped whole for a new chain.
        bin: gst::Bin,
        spec: RadioSpec,
        rx: Receiver<Vec<u8>>,
        dropped: Arc<AtomicU64>,
        errors: Receiver<String>,
        _tap: Option<ProgramTap>,
    }

    impl RadioEncoder {
        /// Start encoding Program to `spec`, with `title` in an Ogg stream's first comment
        /// header.
        pub fn start(spec: &RadioSpec, title: Option<&str>) -> Result<Self, String> {
            gst::init().map_err(|e| format!("GStreamer: {e}"))?;
            let tap = ProgramTap::open();
            let src = format!("interaudiosrc channel={}", tap.channel());
            Self::start_from(spec, &src, title, Some(tap))
        }

        /// Start encoding from the source `src` (a launch-line fragment): Program's tap, or a
        /// test tone.
        pub(crate) fn start_from(
            spec: &RadioSpec,
            src: &str,
            title: Option<&str>,
            tap: Option<ProgramTap>,
        ) -> Result<Self, String> {
            gst::init().map_err(|e| format!("GStreamer: {e}"))?;
            let pipeline = gst::parse::launch(&head(spec, src))
                .map_err(|e| format!("radio encode: {e}"))?
                .downcast::<gst::Pipeline>()
                .map_err(|_| "radio encode: not a pipeline".to_string())?;
            let head = pipeline.by_name(HEAD).ok_or("radio encode: no head")?;
            let sink = pipeline.by_name(SINK).ok_or("radio encode: no appsink")?;
            let appsink = sink
                .clone()
                .downcast::<gst_app::AppSink>()
                .map_err(|_| "radio encode: no appsink")?;
            let bin = encoder_bin(spec, title)?;
            pipeline
                .add(&bin)
                .map_err(|e| format!("radio encode: {e}"))?;
            gst::Element::link_many([&head, bin.upcast_ref(), &sink])
                .map_err(|e| format!("radio encode: {e}"))?;
            let (tx, rx): (SyncSender<Vec<u8>>, _) = sync_channel(QUEUE);
            let dropped = Arc::new(AtomicU64::new(0));
            let lost = dropped.clone();
            appsink.set_callbacks(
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
                head,
                sink,
                bin,
                spec: spec.clone(),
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

        /// Now Playing changed. An Ogg stream ends its chain and starts a new one whose
        /// comment header carries `title`, on the same connection; MP3 does nothing here.
        ///
        /// The audio is held at the cut while the old encoder drains (its last page carries
        /// the end-of-stream flag), then the held buffer goes to a fresh encoder and muxer:
        /// new serial, new headers. Nothing is dropped or sent twice, and a server and its
        /// listeners see an ordinary chained Ogg stream.
        pub fn set_title(&mut self, title: &str) -> Result<(), String> {
            if !titles_in_stream(self.spec.codec) {
                return Ok(());
            }
            let new = encoder_bin(&self.spec, Some(title))?;
            let head_src = self
                .head
                .static_pad("src")
                .ok_or("radio encode: no head pad")?;
            // Hold the audio at the cut, noting where in the stream it is.
            let (btx, brx) = sync_channel::<Option<gst::ClockTime>>(1);
            let block = head_src
                .add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, move |_, info| {
                    let _ = btx.try_send(info.buffer().and_then(|b| b.pts()));
                    gst::PadProbeReturn::Ok
                })
                .ok_or("radio encode: can't hold the audio")?;
            let Ok(cut) = brx.recv_timeout(CUT_WAIT) else {
                head_src.remove_probe(block);
                return Err("radio encode: no audio reached the cut".into());
            };
            let result = self.swap(new, cut);
            head_src.remove_probe(block);
            result
        }

        /// With the audio held at `cut`: drain the old chain, put `new` in its place.
        fn swap(&mut self, new: gst::Bin, cut: Option<gst::ClockTime>) -> Result<(), String> {
            let old = self.bin.clone();
            let old_src = old.static_pad("src").ok_or("radio encode: no bin pad")?;
            let old_sink = old.static_pad("sink").ok_or("radio encode: no bin pad")?;
            // The old chain's end-of-stream stops here: the appsink carries on.
            let (etx, erx) = sync_channel::<()>(1);
            old_src.add_probe(
                gst::PadProbeType::EVENT_DOWNSTREAM,
                move |_, info| match &info.data {
                    Some(gst::PadProbeData::Event(e)) if e.type_() == gst::EventType::Eos => {
                        let _ = etx.try_send(());
                        gst::PadProbeReturn::Drop
                    }
                    _ => gst::PadProbeReturn::Ok,
                },
            );
            old_sink.send_event(gst::event::Eos::new());
            if erx.recv_timeout(CUT_WAIT).is_err() {
                return Err("radio encode: the old chain didn't end".into());
            }
            self.head.unlink(&old);
            old.unlink(&self.sink);
            let _ = old.set_state(gst::State::Null);
            let _ = self.pipeline.remove(&old);
            if let Some(cut) = cut {
                starts_at(&new, cut)?;
            }
            self.pipeline
                .add(&new)
                .map_err(|e| format!("radio encode: {e}"))?;
            gst::Element::link_many([&self.head, new.upcast_ref(), &self.sink])
                .map_err(|e| format!("radio encode: {e}"))?;
            new.sync_state_with_parent()
                .map_err(|e| format!("radio encode: the new chain won't play: {e}"))?;
            self.bin = new;
            Ok(())
        }
    }

    /// Start `bin`'s timeline at `cut`: a fresh segment, and timestamps less `cut`. The muxer
    /// counts the granule position from running time, so without this a new chain would
    /// count on from where the encode began, and a decoder starting it would treat it as a
    /// stream joined midway and keep its priming samples (Opus's pre-skip). Nothing after
    /// the bin syncs to the clock (the appsink is `sync=false`), so its times are free.
    fn starts_at(bin: &gst::Bin, cut: gst::ClockTime) -> Result<(), String> {
        let pad = bin.static_pad("sink").ok_or("radio encode: no bin pad")?;
        pad.add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::BUFFER,
            move |_, info| {
                match &mut info.data {
                    Some(gst::PadProbeData::Buffer(buf)) => {
                        let b = buf.make_mut();
                        b.set_pts(b.pts().map(|t| t.saturating_sub(cut)));
                        b.set_dts(b.dts().map(|t| t.saturating_sub(cut)));
                    }
                    Some(gst::PadProbeData::Event(e)) if e.type_() == gst::EventType::Segment => {
                        let seg = gst::FormattedSegment::<gst::ClockTime>::new();
                        *e = gst::event::Segment::builder(&seg)
                            .seqnum(e.seqnum())
                            .build();
                    }
                    _ => {}
                }
                gst::PadProbeReturn::Ok
            },
        );
        Ok(())
    }

    /// The encoder (and muxer) for `spec` in a bin of its own, with `title` set on an Ogg
    /// encoder so its comment header (OpusTags, or Vorbis's comment packet) carries it.
    fn encoder_bin(spec: &RadioSpec, title: Option<&str>) -> Result<gst::Bin, String> {
        let bin = gst::parse::bin_from_description(&encoder(spec), true).map_err(|e| {
            format!("radio encode: {e} (are the lame, opus, vorbis and ogg plugins installed?)")
        })?;
        if let Some(title) = title.filter(|_| titles_in_stream(spec.codec)) {
            let setter = bin
                .by_interface(gst::TagSetter::static_type())
                .and_then(|e| e.dynamic_cast::<gst::TagSetter>().ok())
                .ok_or("radio encode: the encoder takes no tags")?;
            let mut tags = gst::TagList::new();
            tags.get_mut()
                .expect("a new tag list")
                .add::<gst::tags::Title>(&title, gst::TagMergeMode::Replace);
            setter.merge_tags(&tags, gst::TagMergeMode::Replace);
        }
        Ok(bin)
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
        let mp3 = head(
            &spec(RadioCodec::Mp3, RateMode::Cbr),
            "interaudiosrc channel=cw-program-audio-7",
        );
        assert!(mp3.starts_with("interaudiosrc channel=cw-program-audio-7 "));
        assert!(
            mp3.contains(
                "capsfilter name=cw-radio-head caps=\"audio/x-raw,rate=44100,channels=2\""
            )
        );
        assert!(mp3.ends_with("appsink name=cw-radio sync=false max-buffers=256 drop=false"));
        let mp3 = encoder(&spec(RadioCodec::Mp3, RateMode::Cbr));
        assert!(mp3.contains("lamemp3enc target=bitrate bitrate=128 cbr=true"));
        assert!(!mp3.contains("oggmux"));
        assert!(encoder(&spec(RadioCodec::Mp3, RateMode::Vbr)).contains("cbr=false"));

        let opus = encoder(&spec(RadioCodec::Opus, RateMode::Vbr));
        assert!(opus.starts_with("opusenc bitrate=128000 bitrate-type=vbr ! oggmux"));
        let vorbis = encoder(&spec(RadioCodec::Vorbis, RateMode::Cbr));
        assert!(vorbis.starts_with("vorbisenc bitrate=128000 managed=true ! oggmux"));

        assert!(!titles_in_stream(RadioCodec::Mp3));
        assert!(titles_in_stream(RadioCodec::Opus));
        assert!(titles_in_stream(RadioCodec::Vorbis));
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
        let enc = RadioEncoder::start(&spec(RadioCodec::Opus, RateMode::Cbr), None).unwrap();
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

    /// One Ogg page: its flags, serial and granule position, and its packets (a packet cut
    /// across pages comes out whole on the page it ends on).
    #[cfg(feature = "gst")]
    #[derive(Debug)]
    struct Page {
        bos: bool,
        eos: bool,
        serial: u32,
        granule: i64,
        packets: Vec<Vec<u8>>,
    }

    /// Every page in `bytes`, which must be nothing but whole Ogg pages.
    #[cfg(feature = "gst")]
    fn pages(bytes: &[u8]) -> Vec<Page> {
        let mut out = Vec::new();
        let mut at = 0;
        let mut partial: Vec<u8> = Vec::new();
        while at < bytes.len() {
            let p = &bytes[at..];
            assert!(p.starts_with(b"OggS"), "an Ogg page at byte {at}");
            let flags = p[5];
            let granule = i64::from_le_bytes(p[6..14].try_into().unwrap());
            let serial = u32::from_le_bytes(p[14..18].try_into().unwrap());
            let segments = p[26] as usize;
            let table = &p[27..27 + segments];
            let mut body = 27 + segments;
            let mut packets = Vec::new();
            if flags & 1 == 0 {
                partial.clear();
            }
            for &len in table {
                partial.extend_from_slice(&p[body..body + len as usize]);
                body += len as usize;
                if len < 255 {
                    packets.push(std::mem::take(&mut partial));
                }
            }
            out.push(Page {
                bos: flags & 2 != 0,
                eos: flags & 4 != 0,
                serial,
                granule,
                packets,
            });
            at += body;
        }
        out
    }

    /// One logical stream of a chained Ogg file, in order.
    #[cfg(feature = "gst")]
    #[derive(Debug, Default)]
    struct Chain {
        serial: u32,
        ended: bool,
        last_granule: i64,
        packets: Vec<Vec<u8>>,
        bytes: Vec<u8>,
    }

    /// Split `bytes` into its chains, checking each starts with a BOS page and one ends
    /// (an EOS page) before the next starts.
    #[cfg(feature = "gst")]
    fn chains(bytes: &[u8]) -> Vec<Chain> {
        let mut out: Vec<Chain> = Vec::new();
        let mut at = 0;
        for page in pages(bytes) {
            let len = {
                let p = &bytes[at..];
                27 + p[26] as usize
                    + p[27..27 + p[26] as usize]
                        .iter()
                        .map(|&l| l as usize)
                        .sum::<usize>()
            };
            if page.bos {
                if let Some(last) = out.last() {
                    assert!(
                        last.ended,
                        "chain {:08x} ended before a new one",
                        last.serial
                    );
                }
                out.push(Chain {
                    serial: page.serial,
                    ..Chain::default()
                });
            }
            let c = out.last_mut().expect("the stream starts with a BOS page");
            assert_eq!(page.serial, c.serial, "one logical stream at a time");
            assert!(!c.ended, "no pages after a chain's EOS");
            assert!(page.granule >= -1);
            c.ended = page.eos;
            if page.granule >= 0 {
                c.last_granule = page.granule;
            }
            c.packets.extend(page.packets);
            c.bytes.extend_from_slice(&bytes[at..at + len]);
            at += len;
        }
        out
    }

    /// The comment header's `TITLE=`, from OpusTags or Vorbis's comment packet.
    #[cfg(feature = "gst")]
    fn title_of(packet: &[u8]) -> Option<String> {
        let mut rest = if let Some(r) = packet.strip_prefix(b"OpusTags") {
            r
        } else {
            packet.strip_prefix(b"\x03vorbis")?
        };
        let u32_at = |r: &mut &[u8]| {
            let n = u32::from_le_bytes(r[..4].try_into().unwrap()) as usize;
            *r = &r[4..];
            n
        };
        let vendor = u32_at(&mut rest);
        rest = &rest[vendor..];
        let count = u32_at(&mut rest);
        for _ in 0..count {
            let n = u32_at(&mut rest);
            let c = std::str::from_utf8(&rest[..n]).unwrap();
            rest = &rest[n..];
            if let Some((k, v)) = c.split_once('=')
                && k.eq_ignore_ascii_case("TITLE")
            {
                return Some(v.to_string());
            }
        }
        None
    }

    /// A 440 Hz test tone in 10 ms buffers, at the pace of the clock like Program's tap.
    #[cfg(feature = "gst")]
    fn tone(buffers: u32, rate: u32) -> String {
        format!(
            "audiotestsrc is-live=true wave=sine freq=440 num-buffers={buffers} samplesperbuffer={}",
            rate / 100
        )
    }

    /// Run `enc` until its source ends, changing the title at each of `changes` (seconds in).
    #[cfg(feature = "gst")]
    fn run_with_changes(enc: &mut RadioEncoder, changes: &[(f64, &str)]) -> Vec<u8> {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let mut bytes = Vec::new();
        let mut todo = changes.iter();
        let mut next = todo.next();
        let mut quiet = 0;
        while quiet < 10 {
            if let Some((at, title)) = next
                && t0.elapsed().as_secs_f64() >= *at
            {
                let held = Instant::now();
                enc.set_title(title).unwrap();
                eprintln!("chain change held the audio {:?}", held.elapsed());
                next = todo.next();
            }
            match enc.next(Duration::from_millis(100)).unwrap() {
                Some(b) => {
                    bytes.extend(b);
                    quiet = 0;
                }
                None => quiet += 1,
            }
        }
        assert!(
            next.is_none(),
            "every change happened before the tone ended"
        );
        bytes
    }

    /// Decode one chain as a listener's player would, and count the audio frames out.
    #[cfg(feature = "gst")]
    fn decoded_frames(codec: RadioCodec, chain: &[u8]) -> u64 {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        use gstreamer_app as gst_app;
        let dec = if codec == RadioCodec::Opus {
            "opusdec"
        } else {
            "vorbisdec"
        };
        let p = gst::parse::launch(&format!(
            "appsrc name=in caps=application/ogg ! oggdemux ! {dec} ! audioconvert \
             ! audio/x-raw,format=S16LE ! appsink name=out sync=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let src = p
            .by_name("in")
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let sink = p
            .by_name("out")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        p.set_state(gst::State::Playing).unwrap();
        src.push_buffer(gst::Buffer::from_slice(chain.to_vec()))
            .unwrap();
        src.end_of_stream().unwrap();
        let mut frames = 0;
        while let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(5)) {
            let info = gstreamer_audio_info_bpf(s.caps().unwrap());
            frames += s.buffer().unwrap().size() as u64 / info;
        }
        p.set_state(gst::State::Null).unwrap();
        frames
    }

    /// Bytes per frame of raw S16 audio caps.
    #[cfg(feature = "gst")]
    fn gstreamer_audio_info_bpf(caps: &gstreamer::CapsRef) -> u64 {
        let channels = caps.structure(0).unwrap().get::<i32>("channels").unwrap();
        2 * channels as u64
    }

    /// Now Playing on an Ogg stream: the old chain ends (an EOS page), a new one starts (a
    /// BOS page with a fresh serial) whose comment header carries the title, and audio goes
    /// on in it. Decoding every chain gives the tone's length back: the cut drops and
    /// repeats nothing: the granule positions add up to the tone exactly, and a decoder gives
    /// back the tone's length to within a few milliseconds of codec edge.
    #[cfg(feature = "gst")]
    #[test]
    fn a_title_change_on_ogg_starts_a_new_chain_with_the_title_in_its_headers() {
        for codec in [RadioCodec::Opus, RadioCodec::Vorbis] {
            let s = spec(codec, RateMode::Cbr);
            let buffers = 200; // 2 s
            let sent = u64::from(buffers) * u64::from(s.sample_rate / 100);

            let mut plain =
                RadioEncoder::start_from(&s, &tone(buffers, s.sample_rate), None, None).unwrap();
            let plain = run_with_changes(&mut plain, &[]);
            let base = chains(&plain);
            assert_eq!(base.len(), 1, "{codec:?}: no title change, one chain");
            assert_eq!(title_of(&base[0].packets[1]), None);
            let base_frames = decoded_frames(codec, &base[0].bytes);

            let mut enc =
                RadioEncoder::start_from(&s, &tone(buffers, s.sample_rate), Some("First"), None)
                    .unwrap();
            let bytes = run_with_changes(&mut enc, &[(0.6, "Ärtist – Second ♫"), (1.2, "Third")]);
            let got = chains(&bytes);
            assert_eq!(got.len(), 3, "{codec:?}: a chain per title");
            let serials: std::collections::HashSet<_> = got.iter().map(|c| c.serial).collect();
            assert_eq!(serials.len(), 3, "{codec:?}: each chain has a fresh serial");
            for (c, want) in got.iter().zip(["First", "Ärtist – Second ♫", "Third"]) {
                assert!(c.ended, "{codec:?}: every chain ends with an EOS page");
                let head: &[u8] = if codec == RadioCodec::Opus {
                    b"OpusHead"
                } else {
                    b"\x01vorbis"
                };
                assert!(
                    c.packets[0].starts_with(head),
                    "{codec:?}: the chain's own ID header"
                );
                assert_eq!(title_of(&c.packets[1]).as_deref(), Some(want), "{codec:?}");
                assert!(c.packets.len() > 20, "{codec:?}: audio in chain {want}");
            }
            // Each chain's length by its last granule position, less Opus's pre-skip: the
            // chains add up to exactly the tone sent.
            let length: i64 = got
                .iter()
                .map(|c| {
                    let skip = if codec == RadioCodec::Opus {
                        i64::from(u16::from_le_bytes(c.packets[0][10..12].try_into().unwrap()))
                    } else {
                        0
                    };
                    c.last_granule - skip
                })
                .sum();
            assert_eq!(
                length, sent as i64,
                "{codec:?}: no audio lost or repeated at a cut"
            );
            let frames: u64 = got.iter().map(|c| decoded_frames(codec, &c.bytes)).sum();
            let per_cut = (frames as i64 - base_frames as i64) as f64 / 2.0;
            let ms = per_cut * 1000.0 / f64::from(s.sample_rate);
            eprintln!(
                "{codec:?}: sent {sent} frames; one chain decodes to {base_frames}, three to {frames}: {ms:+.2} ms per cut"
            );
            // The granule check above is the exact one. A decoder's count is looser at a
            // chain's edges: vorbisdec gives back the tail of the last block whole instead of
            // trimming it to the final granule, so a cut can add up to one long block (2048
            // frames, 46 ms at 44.1 kHz), depending on where the cut fell in the block
            // pattern. +1.5, +14.5 and +26.1 ms have all been seen. opusdec trims exactly.
            let limit = if codec == RadioCodec::Opus {
                25.0
            } else {
                2048.0 * 1000.0 / f64::from(s.sample_rate)
            };
            assert!(
                ms.abs() <= limit,
                "{codec:?}: {ms:+.2} ms per cut, over {limit:.1}"
            );
            assert_eq!(enc.dropped(), 0);
        }
    }

    /// MP3 has no headers to carry a title: a title change leaves the stream alone.
    #[cfg(feature = "gst")]
    #[test]
    fn a_title_change_on_mp3_leaves_the_stream_alone() {
        let s = spec(RadioCodec::Mp3, RateMode::Cbr);
        let mut enc =
            RadioEncoder::start_from(&s, &tone(100, s.sample_rate), Some("First"), None).unwrap();
        let bytes = run_with_changes(&mut enc, &[(0.4, "Second")]);
        assert!(bytes.len() > 10_000);
        assert!(!bytes.windows(4).any(|w| w == b"OggS"));
        assert!(
            !bytes.windows(6).any(|w| w == b"Second"),
            "no title in an MP3 stream"
        );
    }
}
