// SPDX-License-Identifier: AGPL-3.0-or-later
//! Inter-pipeline audio channels with a bounded, self-correcting latency (#615).
//!
//! Audio crosses pipelines through `interaudiosink` → `interaudiosrc`: a source into its strip,
//! the mix into the encoders, a bus into its device. The two ends share one buffer (a
//! `GstAdapter`) per channel, and the reader takes a fixed slice of it every period of the
//! clock. It ignores the writer's timestamps — whatever sits in the buffer is delay.
//!
//! Left at GStreamer's defaults that buffer holds up to a second, and nothing ever drains it:
//! reader and writer both run at the clock's rate, so audio that piled up stays as added
//! latency for good. It piles up when
//! - the reader starts after the writer (an encoder starting when the stream goes live, a
//!   strip joining a running mix): it inherits everything the writer sent before — a full
//!   second;
//! - the reader pauses or restarts;
//! - the writer stalls and then catches up in a burst (a hitch in the mixer or a device).
//!
//! Measured on the defaults, each of those left exactly +1 s on the channel for good, and
//! audio crosses two channels on its way to the stream (#615).
//!
//! So every channel here
//! - is capped at [`BUFFER_TIME`] (`interaudiosink` drops the oldest audio past it), and
//! - is trimmed back to [`TARGET`]: when it has held more than [`TRIM_ABOVE`] for a whole
//!   second, the writer leaves the excess out of what it sends next, spliced with a short
//!   crossfade. Normal running never trims: a device that delivers in big bursts still runs the
//!   channel nearly dry once per burst.
//!
//! GStreamer doesn't say how full a channel is, so [`Fill`] models the adapter from what both
//! ends pass, the same way `interaudiosink`'s render and `interaudiosrc`'s create change it.
//! The model can only under-count (the writer is counted before its audio lands, the reader
//! after its read), and the next time the channel runs dry puts it right again.

use std::time::Duration;

/// The most a channel holds. More than PipeWire's largest quantum (8192 frames, 171 ms at
/// 48 kHz), so a device that delivers in big bursts is never cut short.
pub const BUFFER_TIME: Duration = Duration::from_millis(200);
/// How much the reader takes each time, and so the finest step of its delay.
pub const PERIOD_TIME: Duration = Duration::from_millis(10);
/// The latency the reader reports to its pipeline: how late its audio may be and still make
/// it into a mix.
pub const LATENCY_TIME: Duration = Duration::from_millis(20);
/// What a trim leaves in the channel.
pub const TARGET: Duration = Duration::from_millis(10);
/// A channel that never held less than this for a whole second is trimmed back to [`TARGET`].
pub const TRIM_ABOVE: Duration = Duration::from_millis(60);
/// `interaudiosrc`'s own defaults, which hold until a reader set up here has started.
const DEFAULT_BUFFER_TIME: Duration = Duration::from_secs(1);
const DEFAULT_PERIOD_TIME: Duration = Duration::from_millis(25);

fn frames(d: Duration, rate: u64) -> u64 {
    (d.as_nanos() * u128::from(rate) / 1_000_000_000) as u64
}

/// One channel's buffer, as both ends see it. All counts are in frames.
#[derive(Debug, Clone)]
pub struct Fill {
    rate: u64,
    /// In the shared buffer.
    fill: u64,
    /// Held back by the writer until it has a whole period.
    pending: u64,
    buffer: u64,
    period: u64,
    /// The least the channel held after a read, since `window` frames ago.
    low: u64,
    window: u64,
    /// The least it held over the last whole window: its standing delay.
    standing: Option<u64>,
    /// Frames still to leave out of what the writer sends.
    debt: u64,
    /// A reader set up here has started.
    reader: bool,
}

impl Fill {
    /// A channel at `rate` frames a second, before a reader has set it up.
    pub fn new(rate: u64) -> Self {
        let rate = rate.max(1);
        Self {
            rate,
            fill: 0,
            pending: 0,
            buffer: frames(DEFAULT_BUFFER_TIME, rate),
            period: frames(DEFAULT_PERIOD_TIME, rate).max(1),
            low: u64::MAX,
            window: 0,
            standing: None,
            debt: 0,
            reader: false,
        }
    }

    /// A reader set up here has started: [`BUFFER_TIME`] and [`PERIOD_TIME`] apply.
    pub fn reader_started(&mut self) {
        self.reader = true;
        self.buffer = frames(BUFFER_TIME, self.rate);
        self.period = frames(PERIOD_TIME, self.rate).max(1);
    }

    /// The writer's format changed: `interaudiosink` empties the buffer.
    pub fn reset(&mut self, rate: u64) {
        let reader = self.reader;
        *self = Self::new(rate);
        if reader {
            self.reader_started();
        }
    }

    /// The writer sends `n` frames. Returns how many of them to leave out (a trim); the rest
    /// go into the channel. Only trims when `can_trim` (it can splice this format) and leaves
    /// `keep` frames of every buffer for the crossfade.
    pub fn write(&mut self, n: u64, can_trim: bool, keep: u64) -> u64 {
        let cut = if can_trim {
            self.debt.min(n.saturating_sub(keep))
        } else {
            0
        };
        self.debt -= cut;
        let n = n - cut;
        // interaudiosink's render: drop the oldest periods past the buffer time, then add.
        while self.fill > self.buffer {
            self.fill = self.fill.saturating_sub(self.period);
        }
        if self.period > n + self.pending {
            self.pending += n;
        } else {
            self.fill += self.pending + n;
            self.pending = 0;
        }
        cut
    }

    /// The reader takes a period (`interaudiosrc`'s create, silence for what's missing).
    pub fn read(&mut self, n: u64) {
        self.fill = self.fill.saturating_sub(n.min(self.period));
        self.low = self.low.min(self.fill);
        self.window += n;
        if self.window >= self.rate {
            self.standing = Some(self.low);
            if self.low > frames(TRIM_ABOVE, self.rate) {
                self.debt = self.low - frames(TARGET, self.rate);
            }
            self.low = u64::MAX;
            self.window = 0;
        }
    }

    /// What the channel holds now.
    pub fn buffered(&self) -> Duration {
        self.duration(self.fill)
    }

    /// The least it held over the last whole second: the delay it adds, without the jitter of
    /// a writer that delivers in bursts. `None` until a reader has read for a second.
    pub fn standing(&self) -> Option<Duration> {
        self.standing.map(|f| self.duration(f))
    }

    fn duration(&self, f: u64) -> Duration {
        Duration::from_nanos((u128::from(f) * 1_000_000_000 / u128::from(self.rate)) as u64)
    }
}

/// Splice `cut` frames out of interleaved `samples` (`channels` per frame), starting at the
/// first frame and crossfading over `fade` frames: the result starts where the buffer started,
/// so it joins the last one without a step, and ends where it ended.
pub fn splice(samples: &[f32], channels: usize, cut: usize, fade: usize) -> Vec<f32> {
    let channels = channels.max(1);
    let n = samples.len() / channels;
    if cut == 0 || cut + fade > n {
        return samples.to_vec();
    }
    let mut out = Vec::with_capacity((n - cut) * channels);
    for i in 0..fade {
        let w = (i as f32 + 0.5) / fade as f32;
        for c in 0..channels {
            let old = samples[i * channels + c];
            let new = samples[(i + cut) * channels + c];
            out.push(old * (1.0 - w) + new * w);
        }
    }
    out.extend_from_slice(&samples[(fade + cut) * channels..n * channels]);
    out
}

#[cfg(feature = "gst")]
pub use watch::{buffered, metrics, standing, watch};

#[cfg(feature = "gst")]
mod watch {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex};
    use std::time::Duration;

    use gstreamer as gst;
    use gstreamer::prelude::*;

    use super::{BUFFER_TIME, Fill, LATENCY_TIME, PERIOD_TIME, splice};

    /// Every channel this process has seen, by name.
    static CHANNELS: LazyLock<Mutex<HashMap<String, Arc<Mutex<Channel>>>>> =
        LazyLock::new(Mutex::default);

    #[derive(Debug)]
    struct Channel {
        fill: Fill,
        /// Bytes per frame and channels of what the writer sends.
        bpf: usize,
        channels: usize,
        /// The writer sends interleaved F32, which a trim can splice.
        f32: bool,
    }

    fn channel(name: &str) -> Arc<Mutex<Channel>> {
        CHANNELS
            .lock()
            .unwrap()
            .entry(name.to_string())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Channel {
                    fill: Fill::new(48_000),
                    bpf: 0,
                    channels: 0,
                    f32: false,
                }))
            })
            .clone()
    }

    /// What channel `name` holds now, if anything here has written or read it.
    pub fn buffered(name: &str) -> Option<Duration> {
        let ch = CHANNELS.lock().unwrap().get(name).cloned()?;
        let c = ch.lock().unwrap();
        Some(c.fill.buffered())
    }

    /// Channel `name`'s standing delay ([`Fill::standing`]).
    pub fn standing(name: &str) -> Option<Duration> {
        let ch = CHANNELS.lock().unwrap().get(name).cloned()?;
        let c = ch.lock().unwrap();
        c.fill.standing()
    }

    fn millis(d: Duration) -> f64 {
        (d.as_secs_f64() * 10_000.0).round() / 10.0
    }

    /// The mixer's audio readings for `stats.get` (#615), from its strips' sources and its
    /// `audiomixer`:
    /// - `strip_audio_ms`: the most any strip's channel holds (its standing delay);
    /// - `mix_latency_ms`: how long the mix waits for its strips;
    /// - `program_audio_ms`: what Program's channel to the encoders holds;
    /// - `audio_latency_ms`: from a source's audio arriving to the encoder taking it, the
    ///   slowest strip's: both channels, the mix and a period read on each side.
    pub fn metrics(
        strips: impl IntoIterator<Item = String>,
        mix: Option<&gst::Element>,
    ) -> Vec<(&'static str, f64)> {
        let strip = strips
            .into_iter()
            .filter_map(|s| standing(&crate::audio_channel(&s)))
            .max();
        let program = standing(crate::PROGRAM_AUDIO_CHANNEL);
        let mix = mix.and_then(|m| {
            let mut q = gst::query::Latency::new();
            (m.static_pad("src")?.query(&mut q) && q.result().0).then(|| q.result().1)
        });
        let mut out = Vec::new();
        if let Some(s) = strip {
            out.push(("strip_audio_ms", millis(s)));
        }
        if let Some(m) = mix {
            out.push(("mix_latency_ms", millis(Duration::from(m))));
        }
        if let Some(p) = program {
            out.push(("program_audio_ms", millis(p)));
        }
        if let (Some(s), Some(m), Some(p)) = (strip, mix, program) {
            let total = s + Duration::from(m) + p + 2 * PERIOD_TIME;
            out.push(("audio_latency_ms", millis(total)));
        }
        out
    }

    fn element_channel(e: &gst::Element) -> String {
        e.property::<String>("channel")
    }

    /// Bound and measure every inter audio channel `bin` reads or writes, including those of
    /// elements added to it later (strips and buses join a running mix). Call before it plays.
    pub fn watch(bin: &gst::Bin) {
        let mut it = bin.iterate_recurse();
        while let Ok(Some(e)) = it.next() {
            hook(&e);
        }
        bin.connect_deep_element_added(|_, _, e| {
            hook(e);
            if let Some(b) = e.downcast_ref::<gst::Bin>() {
                let mut it = b.iterate_recurse();
                while let Ok(Some(e)) = it.next() {
                    hook(&e);
                }
            }
        });
    }

    /// The elements already hooked, so one added twice (by itself and with its bin) isn't.
    static HOOKED: LazyLock<Mutex<Vec<gst::glib::WeakRef<gst::Element>>>> =
        LazyLock::new(Mutex::default);

    fn hook(e: &gst::Element) {
        let Some(factory) = e.factory() else { return };
        let name = factory.name();
        if name != "interaudiosrc" && name != "interaudiosink" {
            return;
        }
        {
            let mut hooked = HOOKED.lock().unwrap();
            hooked.retain(|w| w.upgrade().is_some());
            if hooked.iter().any(|w| w.upgrade().as_ref() == Some(e)) {
                return;
            }
            hooked.push(e.downgrade());
        }
        if name == "interaudiosrc" {
            e.set_property("buffer-time", BUFFER_TIME.as_nanos() as u64);
            e.set_property("period-time", PERIOD_TIME.as_nanos() as u64);
            e.set_property("latency-time", LATENCY_TIME.as_nanos() as u64);
            if let Some(pad) = e.static_pad("src") {
                pad.add_probe(gst::PadProbeType::BUFFER, |pad, info| {
                    if let (Some(e), Some(buf)) = (pad.parent_element(), info.buffer()) {
                        let ch = channel(&element_channel(&e));
                        let mut c = ch.lock().unwrap();
                        c.fill.reader_started();
                        if let Some(n) = buf.size().checked_div(c.bpf) {
                            c.fill.read(n as u64);
                        }
                    }
                    gst::PadProbeReturn::Ok
                });
            }
        } else if let Some(pad) = e.static_pad("sink") {
            pad.add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
                written,
            );
        }
    }

    /// The writer's side: follow its format, count what it sends and trim it when the channel
    /// holds too much.
    fn written(pad: &gst::Pad, info: &mut gst::PadProbeInfo) -> gst::PadProbeReturn {
        let Some(e) = pad.parent_element() else {
            return gst::PadProbeReturn::Ok;
        };
        let ch = channel(&element_channel(&e));
        if let Some(gst::PadProbeData::Event(ev)) = &info.data {
            if let gst::EventView::Caps(c) = ev.view()
                && let Some(s) = c.caps().structure(0)
            {
                let rate = s.get::<i32>("rate").unwrap_or(48_000).max(1) as u64;
                let channels = s.get::<i32>("channels").unwrap_or(2).max(1) as usize;
                let format = s.get::<&str>("format").unwrap_or("");
                let width = match format {
                    "F32LE" | "F32BE" | "S32LE" | "S32BE" => 4,
                    "S16LE" | "S16BE" => 2,
                    "S24LE" | "S24BE" => 3,
                    "F64LE" | "F64BE" => 8,
                    _ => 4,
                };
                let interleaved = s.get::<&str>("layout").unwrap_or("interleaved") == "interleaved";
                let mut c = ch.lock().unwrap();
                c.fill.reset(rate);
                c.bpf = width * channels;
                c.channels = channels;
                c.f32 = format == "F32LE" && interleaved && cfg!(target_endian = "little");
            }
            return gst::PadProbeReturn::Ok;
        }
        let Some(buf) = info.buffer() else {
            return gst::PadProbeReturn::Ok;
        };
        let mut c = ch.lock().unwrap();
        let Some(n) = buf.size().checked_div(c.bpf) else {
            return gst::PadProbeReturn::Ok;
        };
        let n = n as u64;
        // A 2.5 ms crossfade over each splice.
        let fade = c.fill.rate / 400;
        let can_trim = c.f32;
        let cut = c.fill.write(n, can_trim, fade) as usize;
        if cut == 0 {
            return gst::PadProbeReturn::Ok;
        }
        let channels = c.channels;
        drop(c);
        let Ok(map) = buf.map_readable() else {
            return gst::PadProbeReturn::Ok;
        };
        let samples: Vec<f32> = map
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        drop(map);
        let out = splice(&samples, channels, cut, fade as usize);
        let bytes: Vec<u8> = out.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut trimmed = gst::Buffer::from_mut_slice(bytes);
        {
            let old = info.buffer().unwrap();
            let t = trimmed.get_mut().unwrap();
            t.set_pts(old.pts());
            t.set_flags(old.flags());
            if let (Some(d), true) = (old.duration(), n > 0) {
                t.set_duration(d.mul_div_floor(n - cut as u64, n));
            }
        }
        info.data = Some(gst::PadProbeData::Buffer(trimmed));
        gst::PadProbeReturn::Ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u64 = 48_000;
    const MS: u64 = RATE / 1000;

    /// Run `ms` of a 10 ms writer and the reader in lockstep.
    fn run(f: &mut Fill, ms: u64) -> u64 {
        let mut cut = 0;
        for _ in 0..ms / 10 {
            cut += f.write(10 * MS, true, 120);
            f.read(10 * MS);
        }
        cut
    }

    #[test]
    fn a_late_reader_inherits_the_whole_buffer_without_a_trim() {
        // What GStreamer did on its own: the writer filled a second before anyone read.
        let mut f = Fill::new(RATE);
        for _ in 0..200 {
            f.write(10 * MS, false, 0);
        }
        assert!(
            f.buffered() >= Duration::from_millis(950),
            "{:?}",
            f.buffered()
        );
    }

    #[test]
    fn a_late_reader_is_cut_to_the_cap_then_trimmed_to_the_target() {
        let mut f = Fill::new(RATE);
        for _ in 0..200 {
            f.write(10 * MS, true, 120);
        }
        f.reader_started();
        run(&mut f, 100);
        assert!(f.buffered() <= BUFFER_TIME + Duration::from_millis(10));
        run(&mut f, 2000);
        let held = f.buffered();
        assert!(held <= TARGET + Duration::from_millis(10), "{held:?}");
        assert!(f.standing().unwrap() <= TARGET + Duration::from_millis(10));
    }

    #[test]
    fn a_reader_pause_is_trimmed_back() {
        let mut f = Fill::new(RATE);
        f.reader_started();
        run(&mut f, 1000);
        for _ in 0..300 {
            f.write(10 * MS, true, 120); // the reader paused for 3 s
        }
        run(&mut f, 1000);
        assert!(
            f.buffered() > TRIM_ABOVE,
            "not trimmed before a whole second"
        );
        run(&mut f, 1000);
        assert!(f.buffered() <= TARGET + Duration::from_millis(10));
    }

    #[test]
    fn bursty_writers_are_never_trimmed() {
        // A device delivering 170 ms at a time runs the channel nearly dry once per burst.
        let mut f = Fill::new(RATE);
        f.reader_started();
        let mut cut = 0;
        for _ in 0..60 {
            cut += f.write(170 * MS, true, 120);
            for _ in 0..17 {
                f.read(10 * MS);
            }
        }
        assert_eq!(cut, 0);
        assert!(f.standing().unwrap() < TRIM_ABOVE);
    }

    #[test]
    fn a_steady_writer_is_never_trimmed() {
        let mut f = Fill::new(RATE);
        f.reader_started();
        assert_eq!(run(&mut f, 60_000), 0);
    }

    #[test]
    fn small_writes_wait_for_a_whole_period() {
        let mut f = Fill::new(RATE);
        f.reader_started();
        f.write(4 * MS, false, 0);
        assert_eq!(f.buffered(), Duration::ZERO);
        f.write(8 * MS, false, 0);
        assert_eq!(f.buffered(), Duration::from_millis(12));
    }

    #[test]
    fn a_splice_keeps_both_ends_and_crossfades_the_join() {
        // Mono ramp 0..100: cut 30 frames after a 10-frame crossfade.
        let s: Vec<f32> = (0..100).map(|i| i as f32).collect();
        let out = splice(&s, 1, 30, 10);
        assert_eq!(out.len(), 70);
        assert!((out[0] - (0.0 * 0.95 + 30.0 * 0.05)).abs() < 1e-4);
        assert_eq!(out[10], 40.0, "after the fade it plays on from the cut");
        assert_eq!(*out.last().unwrap(), 99.0);
        // Every step is small: no click at the join.
        let worst = out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(worst <= 4.0, "{worst}");
    }

    #[test]
    fn a_splice_keeps_channels_apart() {
        let s: Vec<f32> = (0..50).flat_map(|_| [1.0, -1.0]).collect();
        let out = splice(&s, 2, 20, 5);
        assert_eq!(out.len(), 60);
        assert!(out.chunks(2).all(|f| f == [1.0, -1.0]));
    }

    #[test]
    fn a_buffer_too_short_to_splice_is_left_alone() {
        let s = vec![0.5; 20];
        assert_eq!(splice(&s, 2, 8, 5), s);
    }
}
