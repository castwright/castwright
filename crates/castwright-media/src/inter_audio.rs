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
//! - the writer stalls and then catches up in a burst (a hitch in the mixer or a device);
//! - the two ends run on clocks a few ppm apart, so the writer slowly outruns the reader.
//!
//! Measured on the defaults, each of the first three left exactly +1 s on the channel for
//! good, and audio crosses two channels on its way to the stream (#615).
//!
//! So every channel here
//! - is capped at [`BUFFER_TIME`] (`interaudiosink` drops the oldest audio past it), and
//! - is trimmed back to [`TARGET`] once it has held more than [`TRIM_ABOVE`] for a whole
//!   second. Normal running never trims: a device that delivers in big bursts still runs the
//!   channel nearly dry once per burst.
//!
//! A trim must never be heard — a run of chopped buffers is exactly the dropout #630 fixed. So
//! the writer leaves the excess out a little at a time:
//! - from a buffer with sound in it, at most [`MAX_SOUND_TRIM`] per 10 ms of audio (1 ms, 48
//!   frames at 48 kHz), spliced with a [`FADE`] crossfade — a 0.1 % … 10 % time squeeze over a
//!   few periods, nothing a listener picks out. A 190 ms backlog clears in about 1.5 s after
//!   it's noticed; a ppm drift is shaved off 1 ms at a time every few minutes;
//! - from a near-silent buffer (RMS under [`SILENCE_DBFS`]), up to three quarters of it,
//!   since cutting silence can't be heard. The same 190 ms clears in a fifth of a second of
//!   quiet.
//!
//! [`TARGET`] is four reader periods, not one: trimmed down to a single period, the writer's
//! ordinary jitter would run the channel dry and the reader would pad silence (a dropout).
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
/// What a trim leaves in the channel: four reader periods, so writer jitter never runs it dry.
pub const TARGET: Duration = Duration::from_millis(40);
/// A channel that never held less than this for a whole second is trimmed back to [`TARGET`].
pub const TRIM_ABOVE: Duration = Duration::from_millis(80);
/// The most a trim takes from a buffer with sound in it, per 10 ms of that buffer (and never
/// more than this from one buffer).
pub const MAX_SOUND_TRIM: Duration = Duration::from_millis(1);
/// The crossfade over a splice (shorter when the buffer is).
pub const FADE: Duration = Duration::from_millis(5);
/// A buffer whose RMS is under this is near-silent, and a trim may take most of it.
pub const SILENCE_DBFS: f32 = -50.0;
/// `interaudiosrc`'s own defaults, which hold until a reader set up here has started.
const DEFAULT_BUFFER_TIME: Duration = Duration::from_secs(1);
const DEFAULT_PERIOD_TIME: Duration = Duration::from_millis(25);

fn frames(d: Duration, rate: u64) -> u64 {
    (d.as_nanos() * u128::from(rate) / 1_000_000_000) as u64
}

/// What a written buffer holds, which decides how much of it a trim may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audio {
    /// A format a trim can't splice: it's never trimmed.
    Opaque,
    /// Sound: at most [`MAX_SOUND_TRIM`] per 10 ms.
    Sound,
    /// Near-silence: up to three quarters of it.
    Silence,
}

impl Audio {
    /// Interleaved F32 `samples`: [`Audio::Silence`] when their RMS is under [`SILENCE_DBFS`].
    pub fn of(samples: &[f32]) -> Self {
        if samples.is_empty() {
            return Self::Silence;
        }
        let power = samples
            .iter()
            .map(|s| f64::from(*s) * f64::from(*s))
            .sum::<f64>()
            / samples.len() as f64;
        let floor = 10f64.powf(f64::from(SILENCE_DBFS) / 10.0);
        if power < floor {
            Self::Silence
        } else {
            Self::Sound
        }
    }
}

/// The most a trim takes from `n` frames at `rate` holding `audio`.
pub fn max_trim(n: u64, rate: u64, audio: Audio) -> u64 {
    match audio {
        Audio::Opaque => 0,
        // MAX_SOUND_TRIM is a tenth of 10 ms.
        Audio::Sound => (n / 10).min(frames(MAX_SOUND_TRIM, rate)),
        Audio::Silence => n - n / 4,
    }
}

/// The crossfade over a splice of `cut` frames out of `n` at `rate`: [`FADE`], or what's left.
pub fn fade(n: u64, cut: u64, rate: u64) -> u64 {
    frames(FADE, rate).min(n.saturating_sub(cut))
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
    /// The least the channel held after a read, in this window.
    low: u64,
    /// What each reader (by id) has read in this window. The window is a second of the
    /// busiest reader's: a channel read twice still closes it once a second, and a reader that
    /// went away doesn't stop it. (Two readers split a channel's audio between them, so Program
    /// gives each reader its own, #619.)
    reads: Vec<(usize, u64)>,
    /// The least it held over the last whole window: its standing delay.
    standing: Option<u64>,
    /// Frames still to leave out of what the writer sends.
    debt: u64,
    /// Trimming back to [`TARGET`]: started above [`TRIM_ABOVE`], runs until the debt's paid.
    trimming: bool,
    /// Everything trimmed since the channel started.
    trimmed: u64,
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
            reads: Vec::new(),
            standing: None,
            debt: 0,
            trimming: false,
            trimmed: 0,
            reader: false,
        }
    }

    /// Frames a second.
    pub fn rate(&self) -> u64 {
        self.rate
    }

    /// A reader set up here has started: [`BUFFER_TIME`] and [`PERIOD_TIME`] apply.
    pub fn reader_started(&mut self) {
        self.reader = true;
        self.buffer = frames(BUFFER_TIME, self.rate);
        self.period = frames(PERIOD_TIME, self.rate).max(1);
    }

    /// The writer's format changed: `interaudiosink` empties the buffer. What was trimmed
    /// stays counted.
    pub fn reset(&mut self, rate: u64) {
        let (reader, trimmed) = (self.reader, self.trimmed);
        *self = Self::new(rate);
        self.trimmed = trimmed;
        if reader {
            self.reader_started();
        }
    }

    /// Something is waiting to be trimmed: the writer should look at what it sends next.
    pub fn wants_trim(&self) -> bool {
        self.debt > 0
    }

    /// The writer sends `n` frames holding `audio`. Returns how many of them to leave out (a
    /// trim, at most [`max_trim`]); the rest go into the channel.
    pub fn write(&mut self, n: u64, audio: Audio) -> u64 {
        let cut = self.debt.min(max_trim(n, self.rate, audio));
        self.debt -= cut;
        self.trimmed += cut;
        if self.debt == 0 {
            self.trimming = false;
        }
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

    /// Reader `reader` takes a period (`interaudiosrc`'s create, silence for what's missing).
    /// Every reader takes from the same buffer, so every read counts against it.
    pub fn read(&mut self, reader: usize, n: u64) {
        self.fill = self.fill.saturating_sub(n.min(self.period));
        self.low = self.low.min(self.fill);
        let read = match self.reads.iter_mut().find(|(r, _)| *r == reader) {
            Some((_, read)) => read,
            None => {
                self.reads.push((reader, 0));
                &mut self.reads.last_mut().unwrap().1
            }
        };
        *read += n;
        if *read >= self.rate {
            self.close_window();
        }
    }

    fn close_window(&mut self) {
        self.standing = Some(self.low);
        if self.low > frames(TRIM_ABOVE, self.rate) {
            self.trimming = true;
        }
        // The low point already counts what was trimmed in this window, so this replaces the
        // debt rather than adding to it.
        self.debt = if self.trimming {
            self.low.saturating_sub(frames(TARGET, self.rate))
        } else {
            0
        };
        self.trimming = self.debt > 0;
        self.low = u64::MAX;
        self.reads.clear();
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

    /// Everything trimmed since the channel started.
    pub fn trimmed(&self) -> Duration {
        self.duration(self.trimmed)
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
pub use watch::{buffered, metrics, standing, trimmed, watch};

#[cfg(feature = "gst")]
mod watch {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant};

    use gstreamer as gst;
    use gstreamer::prelude::*;

    use super::{Audio, BUFFER_TIME, Fill, LATENCY_TIME, PERIOD_TIME, fade, splice};

    /// How often a channel that was trimmed says how much.
    const LOG_EVERY: Duration = Duration::from_secs(60);

    /// Every channel a live element here reads or writes, by name.
    static CHANNELS: LazyLock<Mutex<HashMap<String, Arc<Mutex<Channel>>>>> =
        LazyLock::new(Mutex::default);

    /// A lock that a panic elsewhere doesn't turn into a panic here: these run in pad probes,
    /// on streaming threads, and the counts they guard are fine to use after one.
    fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[derive(Debug)]
    struct Channel {
        fill: Fill,
        /// Bytes per frame and channels of what the writer sends.
        bpf: usize,
        channels: usize,
        /// The writer sends interleaved F32, which a trim can splice.
        f32: bool,
        /// Frames trimmed since `logged_at`, for the once-a-minute log line.
        unlogged: u64,
        logged_at: Instant,
    }

    fn channel(name: &str) -> Arc<Mutex<Channel>> {
        lock(&CHANNELS)
            .entry(name.to_string())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Channel {
                    fill: Fill::new(48_000),
                    bpf: 0,
                    channels: 0,
                    f32: false,
                    unlogged: 0,
                    logged_at: Instant::now(),
                }))
            })
            .clone()
    }

    fn with<R>(name: &str, f: impl FnOnce(&Channel) -> R) -> Option<R> {
        let ch = lock(&CHANNELS).get(name).cloned()?;
        let c = lock(&ch);
        Some(f(&c))
    }

    /// What channel `name` holds now, if anything here has written or read it.
    pub fn buffered(name: &str) -> Option<Duration> {
        with(name, |c| c.fill.buffered())
    }

    /// Channel `name`'s standing delay ([`Fill::standing`]).
    pub fn standing(name: &str) -> Option<Duration> {
        with(name, |c| c.fill.standing()).flatten()
    }

    /// Everything trimmed from channel `name` since it started ([`Fill::trimmed`]).
    pub fn trimmed(name: &str) -> Option<Duration> {
        with(name, |c| c.fill.trimmed())
    }

    fn millis(d: Duration) -> f64 {
        (d.as_secs_f64() * 10_000.0).round() / 10.0
    }

    /// The mixer's audio readings for `stats.get` (#615), from its strips' sources and its
    /// `audiomixer`:
    /// - `strip_audio_ms`: the most any strip's channel holds (its standing delay);
    /// - `mix_latency_ms`: how long the mix waits for its strips;
    /// - `program_audio_ms`: what Program's channels to the encoders hold, the fullest one's
    ///   (each reader has its own, [`crate::program_tap`]);
    /// - `audio_latency_ms`: from a source's audio arriving to the encoder taking it, the
    ///   slowest strip's: both channels, the mix and a period read on each side;
    /// - `strip_trimmed_ms`, `program_trimmed_ms`: everything trimmed from the strips'
    ///   channels (together) and the most from any one of Program's since it started — how
    ///   fast that grows on a steady run is the clock drift between the pipelines.
    pub fn metrics(
        strips: impl IntoIterator<Item = String>,
        mix: Option<&gst::Element>,
    ) -> Vec<(&'static str, f64)> {
        prune();
        let names: Vec<String> = strips
            .into_iter()
            .map(|s| crate::audio_channel(&s))
            .collect();
        let strip = names.iter().filter_map(|n| standing(n)).max();
        let strip_trimmed: Option<Duration> =
            names.iter().filter_map(|n| trimmed(n)).reduce(|a, b| a + b);
        let taps = crate::program_tap::channels();
        let program = taps.iter().filter_map(|n| standing(n)).max();
        let program_trimmed = taps.iter().filter_map(|n| trimmed(n)).max();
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
        if let Some(t) = strip_trimmed {
            out.push(("strip_trimmed_ms", millis(t)));
        }
        if let Some(t) = program_trimmed {
            out.push(("program_trimmed_ms", millis(t)));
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

    /// The elements hooked, so one added twice (by itself and with its bin) isn't, and so a
    /// channel no live element uses any more can be forgotten.
    static HOOKED: LazyLock<Mutex<Vec<gst::glib::WeakRef<gst::Element>>>> =
        LazyLock::new(Mutex::default);

    /// Forget the channels no live hooked element reads or writes (a strip removed, a source
    /// gone). Its count starts again from nothing if it comes back.
    fn prune() {
        let live: HashSet<String> = {
            let mut hooked = lock(&HOOKED);
            hooked.retain(|w| w.upgrade().is_some());
            hooked
                .iter()
                .filter_map(|w| w.upgrade())
                .map(|e| element_channel(&e))
                .collect()
        };
        lock(&CHANNELS).retain(|name, _| live.contains(name));
    }

    fn hook(e: &gst::Element) {
        let Some(factory) = e.factory() else { return };
        let name = factory.name();
        if name != "interaudiosrc" && name != "interaudiosink" {
            return;
        }
        {
            let mut hooked = lock(&HOOKED);
            if hooked.iter().any(|w| w.upgrade().as_ref() == Some(e)) {
                return;
            }
            hooked.push(e.downgrade());
        }
        prune();
        if name == "interaudiosrc" {
            e.set_property("buffer-time", BUFFER_TIME.as_nanos() as u64);
            e.set_property("period-time", PERIOD_TIME.as_nanos() as u64);
            e.set_property("latency-time", LATENCY_TIME.as_nanos() as u64);
            if let Some(pad) = e.static_pad("src") {
                pad.add_probe(gst::PadProbeType::BUFFER, |pad, info| {
                    if let (Some(e), Some(buf)) = (pad.parent_element(), info.buffer()) {
                        let ch = channel(&element_channel(&e));
                        let mut c = lock(&ch);
                        c.fill.reader_started();
                        if let Some(n) = buf.size().checked_div(c.bpf) {
                            // The element's address tells its reads from another reader's.
                            let id = e.as_ptr() as usize;
                            c.fill.read(id, n as u64);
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

    fn samples(buf: &gst::BufferRef) -> Option<Vec<f32>> {
        let map = buf.map_readable().ok()?;
        Some(
            map.as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect(),
        )
    }

    /// The writer's side: follow its format, count what it sends and trim it when the channel
    /// holds too much.
    fn written(pad: &gst::Pad, info: &mut gst::PadProbeInfo) -> gst::PadProbeReturn {
        let Some(e) = pad.parent_element() else {
            return gst::PadProbeReturn::Ok;
        };
        let name = element_channel(&e);
        let ch = channel(&name);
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
                let mut c = lock(&ch);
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
        let mut c = lock(&ch);
        let Some(n) = buf.size().checked_div(c.bpf) else {
            return gst::PadProbeReturn::Ok;
        };
        let n = n as u64;
        // Only a buffer that may be trimmed is looked at.
        let mut pcm = None;
        let audio = if !c.f32 {
            Audio::Opaque
        } else if c.fill.wants_trim() {
            match samples(buf) {
                Some(s) => {
                    let a = Audio::of(&s);
                    pcm = Some(s);
                    a
                }
                None => Audio::Opaque,
            }
        } else {
            Audio::Sound
        };
        let cut = c.fill.write(n, audio);
        c.unlogged += cut;
        if c.logged_at.elapsed() >= LOG_EVERY {
            if c.unlogged > 0 {
                let ms = c.unlogged as f64 * 1000.0 / c.fill.rate() as f64;
                tracing::info!(
                    channel = %name,
                    trimmed_ms = ms,
                    total_ms = c.fill.trimmed().as_secs_f64() * 1000.0,
                    "trimmed {ms:.1} ms from {name} in the last minute"
                );
            }
            c.unlogged = 0;
            c.logged_at = Instant::now();
        }
        let (Some(samples), true) = (pcm, cut > 0) else {
            return gst::PadProbeReturn::Ok;
        };
        let fade = fade(n, cut, c.fill.rate());
        let channels = c.channels;
        drop(c);
        let out = splice(&samples, channels, cut as usize, fade as usize);
        let bytes: Vec<u8> = out.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut trimmed = gst::Buffer::from_mut_slice(bytes);
        {
            let t = trimmed.get_mut().unwrap();
            t.set_pts(buf.pts());
            t.set_flags(buf.flags());
            if let (Some(d), true) = (buf.duration(), n > 0) {
                t.set_duration(d.mul_div_floor(n - cut, n));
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
    const R: usize = 1;

    /// Run `ms` of a 10 ms writer sending `audio` and the reader in lockstep. Returns what was
    /// trimmed and the most from any one buffer.
    fn run_with(f: &mut Fill, ms: u64, audio: Audio) -> (u64, u64) {
        let (mut cut, mut most) = (0, 0);
        for _ in 0..ms / 10 {
            let c = f.write(10 * MS, audio);
            cut += c;
            most = most.max(c);
            f.read(R, 10 * MS);
        }
        (cut, most)
    }

    fn run(f: &mut Fill, ms: u64) -> u64 {
        run_with(f, ms, Audio::Sound).0
    }

    /// A channel holding `ms` of backlog, with a reader running.
    fn backlogged(ms: u64) -> Fill {
        let mut f = Fill::new(RATE);
        f.reader_started();
        run(&mut f, 1000);
        for _ in 0..ms / 10 {
            f.write(10 * MS, Audio::Sound);
        }
        f
    }

    fn close(a: Duration, b: Duration) -> bool {
        a.abs_diff(b) <= PERIOD_TIME
    }

    #[test]
    fn a_late_reader_inherits_the_whole_buffer_without_a_trim() {
        // What GStreamer did on its own: the writer filled a second before anyone read.
        let mut f = Fill::new(RATE);
        for _ in 0..200 {
            f.write(10 * MS, Audio::Opaque);
        }
        assert!(
            f.buffered() >= Duration::from_millis(950),
            "{:?}",
            f.buffered()
        );
    }

    #[test]
    fn sound_loses_at_most_a_millisecond_per_10_ms_buffer() {
        let mut f = backlogged(190);
        let (cut, most) = run_with(&mut f, 5000, Audio::Sound);
        assert!(cut > 0);
        assert!(most <= 48, "{most} frames from one buffer");
    }

    #[test]
    fn a_190_ms_backlog_clears_to_the_target_within_3_s() {
        let mut f = backlogged(190);
        run(&mut f, 1000);
        assert!(
            f.buffered() > TRIM_ABOVE,
            "not trimmed before a whole second"
        );
        run(&mut f, 2000);
        assert!(close(f.buffered(), TARGET), "{:?}", f.buffered());
        assert!(close(f.standing().unwrap(), TARGET));
        // And it stays there: nothing more is trimmed once it's settled.
        let total = f.trimmed();
        assert_eq!(run(&mut f, 10_000), 0);
        assert_eq!(f.trimmed(), total);
        assert!(close(f.buffered(), TARGET));
    }

    #[test]
    fn a_late_reader_is_cut_to_the_cap_then_trimmed_to_the_target() {
        let mut f = Fill::new(RATE);
        for _ in 0..200 {
            f.write(10 * MS, Audio::Sound);
        }
        f.reader_started();
        run(&mut f, 100);
        assert!(f.buffered() <= BUFFER_TIME + Duration::from_millis(10));
        run(&mut f, 4000);
        assert!(close(f.buffered(), TARGET), "{:?}", f.buffered());
    }

    #[test]
    fn silence_is_trimmed_first_and_fast() {
        let mut f = backlogged(190);
        // The first whole window notices it; 7.5 ms off every silent buffer clears the
        // 150 ms excess in a fifth of a second, against 1.5 s for sound.
        run_with(&mut f, 1000, Audio::Silence);
        let (_, most) = run_with(&mut f, 200, Audio::Silence);
        assert!(most > 48, "silence takes big cuts: {most}");
        assert!(most <= 10 * MS * 3 / 4, "{most}");
        assert!(close(f.buffered(), TARGET), "{:?}", f.buffered());
    }

    #[test]
    fn sound_after_silence_goes_back_to_small_cuts() {
        let mut f = backlogged(190);
        run_with(&mut f, 1000, Audio::Sound);
        assert!(f.wants_trim());
        assert_eq!(f.write(10 * MS, Audio::Silence), 360);
        assert_eq!(f.write(10 * MS, Audio::Sound), 48);
        assert_eq!(f.write(10 * MS, Audio::Opaque), 0);
    }

    #[test]
    fn nothing_is_trimmed_below_the_threshold() {
        // 70 ms held for good: over the target, under the threshold — left alone.
        let mut f = backlogged(70);
        let (cut, _) = run_with(&mut f, 10_000, Audio::Silence);
        assert_eq!(cut, 0);
        assert!(close(f.standing().unwrap(), Duration::from_millis(70)));
    }

    #[test]
    fn a_short_spike_over_the_threshold_isnt_trimmed() {
        // Over the threshold for half a second, then drained: the window's low point is low.
        let mut f = Fill::new(RATE);
        f.reader_started();
        run(&mut f, 1000);
        for _ in 0..12 {
            f.write(10 * MS, Audio::Sound);
        }
        run(&mut f, 500);
        for _ in 0..12 {
            f.read(R, 10 * MS);
        }
        assert_eq!(run(&mut f, 5000), 0);
    }

    #[test]
    fn clock_drift_is_shaved_off_smoothly() {
        // The writer runs 200 ppm fast: an extra frame every 5000 written. Over 20 minutes
        // that's 240 ms; the channel never holds much more than the threshold, and every cut
        // is a small one.
        let mut f = Fill::new(RATE);
        f.reader_started();
        let (mut extra, mut most, mut worst) = (0u64, 0, Duration::ZERO);
        for _ in 0..20 * 60 * 100 {
            extra += 10 * MS;
            let n = 10 * MS + extra / 5000;
            extra %= 5000;
            most = most.max(f.write(n, Audio::Sound));
            f.read(R, 10 * MS);
            worst = worst.max(f.buffered());
        }
        assert!(most <= 48, "{most}");
        assert!(worst <= TRIM_ABOVE + 2 * PERIOD_TIME, "{worst:?}");
        let t = f.trimmed();
        assert!(
            t > Duration::from_millis(150) && t < Duration::from_millis(250),
            "{t:?}"
        );
    }

    #[test]
    fn two_readers_close_the_window_once_a_second() {
        // Program read by a stream's encoder and a recording's: both take from the one buffer,
        // and the standing delay still updates once a second, not twice.
        let mut f = Fill::new(RATE);
        f.reader_started();
        for _ in 0..50 {
            f.write(20 * MS, Audio::Sound);
            f.read(1, 10 * MS);
            f.read(2, 10 * MS);
        }
        assert!(f.standing().is_none(), "half a second of each reader");
        for _ in 0..50 {
            f.write(20 * MS, Audio::Sound);
            f.read(1, 10 * MS);
            f.read(2, 10 * MS);
        }
        assert!(f.standing().is_some());
        // One reader going away doesn't stop the windows.
        let mut f2 = f.clone();
        for _ in 0..200 {
            f2.write(10 * MS, Audio::Sound);
            f2.read(1, 10 * MS);
        }
        assert!(f2.standing().is_some());
    }

    #[test]
    fn bursty_writers_are_never_trimmed() {
        // A device delivering 170 ms at a time runs the channel nearly dry once per burst.
        let mut f = Fill::new(RATE);
        f.reader_started();
        let mut cut = 0;
        for _ in 0..60 {
            cut += f.write(170 * MS, Audio::Sound);
            for _ in 0..17 {
                f.read(R, 10 * MS);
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
        f.write(4 * MS, Audio::Opaque);
        assert_eq!(f.buffered(), Duration::ZERO);
        f.write(8 * MS, Audio::Opaque);
        assert_eq!(f.buffered(), Duration::from_millis(12));
    }

    #[test]
    fn trims_scale_with_the_buffer_and_never_pass_a_millisecond() {
        assert_eq!(max_trim(480, RATE, Audio::Sound), 48);
        assert_eq!(max_trim(256, RATE, Audio::Sound), 25);
        assert_eq!(max_trim(8192, RATE, Audio::Sound), 48);
        assert_eq!(max_trim(480, RATE, Audio::Silence), 360);
        assert_eq!(max_trim(480, RATE, Audio::Opaque), 0);
        assert_eq!(fade(480, 48, RATE), 240);
        assert_eq!(fade(480, 360, RATE), 120);
    }

    #[test]
    fn near_silence_is_told_from_sound() {
        let quiet: Vec<f32> = (0..960).map(|i| 0.002 * (i as f32 * 0.1).sin()).collect(); // ≈ -57 dBFS
        let soft: Vec<f32> = (0..960).map(|i| 0.01 * (i as f32 * 0.1).sin()).collect(); // ≈ -43 dBFS
        assert_eq!(Audio::of(&quiet), Audio::Silence);
        assert_eq!(Audio::of(&soft), Audio::Sound);
        assert_eq!(Audio::of(&[0.0; 960]), Audio::Silence);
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
    fn a_1_ms_splice_of_a_tone_has_no_click() {
        // 440 Hz at full scale, 10 ms; take 48 frames out over a 5 ms crossfade. No step is
        // much bigger than the tone's own steepest step.
        let tone: Vec<f32> = (0..480)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin())
            .collect();
        let own = tone
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        let out = splice(&tone, 1, 48, 240);
        assert_eq!(out.len(), 432);
        assert_eq!(out[0].to_bits(), {
            let w = 0.5 / 240.0;
            (tone[0] * (1.0 - w) + tone[48] * w).to_bits()
        });
        let worst = out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(worst <= own * 1.5, "{worst} vs {own}");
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
