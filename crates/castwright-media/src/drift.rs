// SPDX-License-Identifier: AGPL-3.0-or-later
//! Clock drift compensation for live audio inputs (#363, R7).
//!
//! Every audio interface runs on its own crystal. A RØDECaster and a Scarlett in one mix each
//! deliver "48 kHz" that is really 48 kHz ± some tens of ppm, while the mixer and the encoders
//! consume exactly 48 kHz of the engine's monotonic clock. Left alone, the difference piles up
//! in the inter-pipeline channel until it overflows (a chunk of audio dropped) or runs dry (a
//! gap): about 5 ms a minute at 100 ppm, a click every few minutes over a multi-hour set.
//!
//! The fix is to resample each input by its own measured rate. A source pipeline that has an
//! element named [`ELEMENT`] (an `identity` just before `audioresample`) gets a probe that
//! counts the samples the device delivers against the monotonic clock. Once a second,
//! [`DriftEstimator`] picks the rate to *declare* to `audioresample`, and the probe pushes new
//! caps with that rate. `audioresample` takes a rate change without a reset and converts to
//! exactly 48 kHz of engine time. The change is a fraction of a cent of pitch, far below
//! hearing, and there are no dropped or repeated samples.
//!
//! The estimator is a slow control loop:
//! - the device's measured rate since it settled, as the feed-forward;
//! - plus a correction for the output samples already over or under the clock, so that
//!   surplus is paid back over about a minute.
//!
//! Integer rates in caps (1 Hz ≈ 21 ppm at 48 kHz) are dithered between the two neighbours,
//! so the average is exact.

use std::time::Duration;

/// The element a source pipeline names to have its drift compensated: an `identity` between
/// an F32 `audioconvert` and the `audioresample` that makes the mix rate.
pub const ELEMENT: &str = "cw-drift";

/// No correction until the device has run this long: start-up bursts aren't the clock.
const WARMUP: Duration = Duration::from_secs(5);
/// The shortest measurement window the rate is taken from.
const MIN_WINDOW: Duration = Duration::from_secs(10);
/// How often the declared rate may change.
const UPDATE: Duration = Duration::from_secs(1);
/// How quickly output already over or under the clock is paid back.
const PAYBACK: f64 = 60.0;
/// The widest correction there is: 0.5 %. Real crystals are within 0.01 %. Anything more is a
/// stalled or bursting device, and resampling would only make it sound wrong.
const MAX_CORRECTION: f64 = 0.005;

/// Picks the rate to declare for a device's samples from how many it delivered by when.
pub trait RateControl: Send {
    /// `total` samples (per channel) had arrived `at` (on the monotonic clock, from any fixed
    /// start). Returns the rate to declare for the samples that follow.
    fn observe(&mut self, at: Duration, total: u64) -> u32;
}

/// One observation: when, input samples, output samples (in nominal units).
#[derive(Debug, Clone, Copy)]
struct Point {
    at: Duration,
    input: u64,
    out: f64,
}

/// The drift loop for one device at nominal rate `nominal`. See the module docs.
///
/// Buffers reach the probe late by scheduling jitter (milliseconds), never early, so each
/// second's least-late buffer stands for that second: the one furthest ahead of the nominal
/// clock. Rates and surplus are measured between those points, not raw arrivals.
#[derive(Debug, Clone)]
pub struct DriftEstimator {
    nominal: u32,
    /// The first observation: when warm-up started.
    first: Option<Duration>,
    /// The first clean point after warm-up.
    anchor: Option<Point>,
    /// This update period's least-late point so far.
    best: Option<Point>,
    /// Output samples so far, in the nominal rate's units: input × nominal / declared.
    out: f64,
    last_in: u64,
    declared: u32,
    next_update: Duration,
    /// The dither's carried fraction of a hertz.
    carry: f64,
}

impl DriftEstimator {
    pub fn new(nominal: u32) -> Self {
        Self {
            nominal,
            first: None,
            anchor: None,
            best: None,
            out: 0.0,
            last_in: 0,
            declared: nominal,
            next_update: Duration::ZERO,
            carry: 0.0,
        }
    }

    pub fn nominal(&self) -> u32 {
        self.nominal
    }

    /// How far a point is ahead of the nominal clock, in samples: larger is less late.
    fn lead(&self, p: &Point) -> f64 {
        p.input as f64 - f64::from(self.nominal) * p.at.as_secs_f64()
    }

    /// The rate the loop wants at clean point `p`, before dithering to whole hertz.
    fn target(&self, p: Point) -> Option<f64> {
        let a = self.anchor?;
        let elapsed = p.at.checked_sub(a.at)?;
        if elapsed < MIN_WINDOW {
            return None;
        }
        let secs = elapsed.as_secs_f64();
        let nominal = f64::from(self.nominal);
        let measured = (p.input - a.input) as f64 / secs;
        // Output produced beyond what the clock has consumed since the anchor.
        let surplus = (p.out - a.out) - nominal * secs;
        let target = measured * (1.0 + surplus / (nominal * PAYBACK));
        let (lo, hi) = (
            nominal * (1.0 - MAX_CORRECTION),
            nominal * (1.0 + MAX_CORRECTION),
        );
        Some(target.clamp(lo, hi))
    }
}

impl RateControl for DriftEstimator {
    fn observe(&mut self, at: Duration, total: u64) -> u32 {
        let first = *self.first.get_or_insert(at);
        let new = total.saturating_sub(self.last_in);
        self.last_in = total;
        self.out += new as f64 * f64::from(self.nominal) / f64::from(self.declared);
        if at.saturating_sub(first) < WARMUP {
            self.next_update = at + UPDATE;
            return self.declared;
        }
        let point = Point {
            at,
            input: total,
            out: self.out,
        };
        if self.best.is_none_or(|b| self.lead(&point) > self.lead(&b)) {
            self.best = Some(point);
        }
        if at < self.next_update {
            return self.declared;
        }
        self.next_update = at + UPDATE;
        let Some(best) = self.best.take() else {
            return self.declared;
        };
        if self.anchor.is_none() {
            self.anchor = Some(best);
            return self.declared;
        }
        let Some(target) = self.target(best) else {
            return self.declared;
        };
        let whole = target.floor();
        self.carry += target - whole;
        let mut rate = whole as u32;
        if self.carry >= 1.0 {
            self.carry -= 1.0;
            rate += 1;
        }
        self.declared = rate;
        rate
    }
}

#[cfg(feature = "gst")]
pub use self::gst_probe::{install, install_with};

#[cfg(feature = "gst")]
mod gst_probe {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use gstreamer as gst;
    use gstreamer::prelude::*;

    use super::{DriftEstimator, ELEMENT, RateControl};

    struct State {
        control: Option<Box<dyn RateControl>>,
        /// The caps from upstream: the device's own rate.
        caps: Option<gst::Caps>,
        /// Bytes per sample frame (F32 × channels).
        bpf: u64,
        total: u64,
        applied: i32,
    }

    /// Compensate drift on `pipeline`'s [`ELEMENT`], if it has one.
    pub fn install(pipeline: &gst::Pipeline) -> Result<(), String> {
        install_with(pipeline, |rate| Box::new(DriftEstimator::new(rate)))
    }

    /// [`install`] with another rate control (tests).
    pub fn install_with(
        pipeline: &gst::Pipeline,
        make: impl Fn(u32) -> Box<dyn RateControl> + Send + Sync + 'static,
    ) -> Result<(), String> {
        let Some(el) = pipeline.by_name(ELEMENT) else {
            return Ok(());
        };
        let pad = el
            .static_pad("src")
            .ok_or_else(|| format!("`{ELEMENT}` has no src pad"))?;
        let start = Instant::now();
        let ours = Arc::new(AtomicBool::new(false));
        let state = Mutex::new(State {
            control: None,
            caps: None,
            bpf: 0,
            total: 0,
            applied: 0,
        });
        pad.add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |pad, info| {
                match &info.data {
                    Some(gst::PadProbeData::Event(ev)) => {
                        if let gst::EventView::Caps(c) = ev.view()
                            && !ours.load(Ordering::Relaxed)
                        {
                            // New caps from upstream (a start, or the device changed rate):
                            // start over from its own rate.
                            let caps = c.caps_owned();
                            let s = caps.structure(0);
                            let rate = s.and_then(|s| s.get::<i32>("rate").ok()).unwrap_or(0);
                            let channels =
                                s.and_then(|s| s.get::<i32>("channels").ok()).unwrap_or(0);
                            let mut st = state.lock().unwrap();
                            *st = State {
                                control: (rate > 0 && channels > 0)
                                    .then(|| make(rate.unsigned_abs())),
                                caps: Some(caps),
                                bpf: 4 * u64::from(channels.unsigned_abs()),
                                total: 0,
                                applied: rate,
                            };
                        }
                    }
                    Some(gst::PadProbeData::Buffer(buf)) => {
                        let push = {
                            let mut st = state.lock().unwrap();
                            let bpf = st.bpf;
                            if bpf == 0 {
                                return gst::PadProbeReturn::Ok;
                            }
                            st.total += buf.size() as u64 / bpf;
                            let total = st.total;
                            let Some(control) = st.control.as_mut() else {
                                return gst::PadProbeReturn::Ok;
                            };
                            let want = control.observe(start.elapsed(), total) as i32;
                            if want == st.applied {
                                None
                            } else {
                                st.applied = want;
                                st.caps.as_ref().map(|c| {
                                    let mut c = c.copy();
                                    c.make_mut().set("rate", want);
                                    c
                                })
                            }
                        };
                        if let Some(caps) = push {
                            // Ahead of this buffer, so it's resampled at the new rate.
                            ours.store(true, Ordering::Relaxed);
                            let _ = pad.push_event(gst::event::Caps::new(&caps));
                            ours.store(false, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                }
                gst::PadProbeReturn::Ok
            },
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A device at `ppm` off nominal, delivering 10 ms buffers that arrive up to `jitter_ms`
    /// late, run through the loop for `minutes`. Returns the output's offset from the clock
    /// (ms, + = ahead) after each simulated second, and the declared rates.
    fn simulate(nominal: u32, ppm: f64, jitter_ms: f64, minutes: u64) -> (Vec<f64>, Vec<u32>) {
        let true_rate = f64::from(nominal) * (1.0 + ppm * 1e-6);
        let mut est = DriftEstimator::new(nominal);
        let mut total = 0u64;
        let mut produced = 0.0f64; // in nominal units
        let mut declared = nominal;
        let mut offsets = Vec::new();
        let mut rates = Vec::new();
        // A cheap deterministic jitter.
        let mut seed = 0x2545_f491_u64;
        let steps = minutes * 60 * 100;
        for step in 1..=steps {
            let t = step as f64 * 0.01;
            let new_total = (true_rate * t) as u64;
            produced += (new_total - total) as f64 * f64::from(nominal) / f64::from(declared);
            total = new_total;
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let late = (seed % 1000) as f64 / 1000.0 * jitter_ms / 1000.0;
            declared = est.observe(Duration::from_secs_f64(t + late), total);
            if step % 100 == 0 {
                offsets.push((produced - f64::from(nominal) * t) / f64::from(nominal) * 1000.0);
                rates.push(declared);
            }
        }
        (offsets, rates)
    }

    #[test]
    fn a_fast_device_is_held_to_the_clock() {
        // 100 ppm fast: uncorrected, 6 ms ahead every minute, 1.4 s over a 4-hour set.
        let (offsets, rates) = simulate(48_000, 100.0, 8.0, 30);
        let after_warmup = &offsets[120..];
        let worst = after_warmup.iter().fold(0.0f64, |m, o| m.max(o.abs()));
        assert!(worst < 15.0, "drifted {worst:.1} ms from the clock");
        let last = offsets.last().unwrap();
        assert!(last.abs() < 5.0, "ended {last:.2} ms off");
        // Declared around 48 004.8 Hz: dithered between 48 004 and 48 005.
        let tail = &rates[rates.len() - 600..];
        let mean = tail.iter().map(|&r| f64::from(r)).sum::<f64>() / tail.len() as f64;
        assert!((mean - 48_004.8).abs() < 0.3, "mean declared {mean}");
        assert!(
            tail.iter().all(|&r| (48_003..=48_006).contains(&r)),
            "{tail:?}"
        );
    }

    #[test]
    fn slow_devices_and_other_rates_too() {
        for (nominal, ppm) in [(48_000, -80.0), (44_100, 60.0), (96_000, -35.0)] {
            let (offsets, _) = simulate(nominal, ppm, 8.0, 20);
            let worst = offsets[120..].iter().fold(0.0f64, |m, o| m.max(o.abs()));
            assert!(worst < 15.0, "{nominal} Hz at {ppm} ppm: {worst:.1} ms");
        }
    }

    #[test]
    fn a_device_on_time_stays_at_its_rate() {
        let (offsets, rates) = simulate(48_000, 0.0, 8.0, 10);
        assert!(
            rates.iter().all(|&r| (47_999..=48_001).contains(&r)),
            "{rates:?}"
        );
        let worst = offsets.iter().fold(0.0f64, |m, o| m.max(o.abs()));
        assert!(worst < 10.0, "{worst:.1} ms");
    }

    #[test]
    fn nothing_changes_during_warm_up_and_the_first_window() {
        let mut est = DriftEstimator::new(48_000);
        // A start-up burst: a second of audio in the first 100 ms.
        assert_eq!(est.observe(Duration::from_millis(100), 48_000), 48_000);
        for s in 1..15u64 {
            let r = est.observe(Duration::from_secs(s), 48_000 + s * 48_100);
            assert_eq!(r, 48_000, "changed at {s} s");
        }
    }

    #[test]
    fn a_runaway_device_is_clamped() {
        let (_, rates) = simulate(48_000, 20_000.0, 0.0, 2);
        let max = *rates.iter().max().unwrap();
        assert!(max <= 48_240, "{max}");
    }

    #[cfg(feature = "gst")]
    #[test]
    fn a_declared_rate_resamples_the_stream() {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        struct Fixed(u32);
        impl RateControl for Fixed {
            fn observe(&mut self, _: Duration, _: u64) -> u32 {
                self.0
            }
        }

        gst::init().unwrap();
        let desc = format!(
            "audiotestsrc is-live=true samplesperbuffer=480 num-buffers=200 \
             ! audio/x-raw,format=F32LE,layout=interleaved,channels=2,rate=48000 \
             ! identity name={ELEMENT} silent=true ! audioresample ! {} \
             ! identity name=out silent=true ! fakesink sync=false",
            crate::MIX_CAPS
        );
        let p = gst::parse::launch(&desc)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        // Declared 1 % fast: 1 % fewer samples come out.
        install_with(&p, |_| Box::new(Fixed(48_480))).unwrap();
        let count = |name: &str| {
            let n = Arc::new(AtomicU64::new(0));
            let c = n.clone();
            p.by_name(name)
                .unwrap()
                .static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    if let Some(gst::PadProbeData::Buffer(b)) = &info.data {
                        c.fetch_add(b.size() as u64 / 8, Ordering::Relaxed);
                    }
                    gst::PadProbeReturn::Ok
                });
            n
        };
        let (input, output) = (count(ELEMENT), count("out"));
        // Count after EOS, so samples still in the resampler when the source
        // stops are counted too: a slow runner read them as lost (#413).
        p.set_state(gst::State::Playing).unwrap();
        let bus = p.bus().unwrap();
        let msg = bus
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(20),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("no EOS within 20 s");
        p.set_state(gst::State::Null).unwrap();
        assert!(
            matches!(msg.view(), gst::MessageView::Eos(_)),
            "pipeline error: {msg:?}"
        );
        let (i, o) = (
            input.load(Ordering::Relaxed) as f64,
            output.load(Ordering::Relaxed) as f64,
        );
        let ratio = o / i;
        assert!(
            (ratio - 48_000.0 / 48_480.0).abs() < 0.004,
            "in {i}, out {o}, ratio {ratio}"
        );
    }
}
