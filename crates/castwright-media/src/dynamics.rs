// SPDX-License-Identifier: AGPL-3.0-or-later
//! Loudness and dynamics on interleaved stereo F32 at 48 kHz, the mixer's format (#609).
//!
//! Plain Rust, no GStreamer, so it's tested without a pipeline and costs no new system
//! packages:
//!
//! - [`LoudnessMeter`]: ITU-R BS.1770-4 / EBU R128 — K-weighting, 100 ms blocks, momentary
//!   (400 ms) and short-term (3 s) LUFS.
//! - [`TruePeak`]: 4× oversampled peak (a 48-tap windowed-sinc interpolator, as BS.1770-4
//!   Annex 2 describes), so peaks between samples count.
//! - [`Limiter`]: a lookahead limiter on that true peak. The gain is already down when the
//!   peak arrives, so nothing passes over the ceiling.
//! - [`AutoGain`]: the slow loudness control toward a target.
//! - [`Compressor`]: a strip filter.
//! - [`ProgramDsp`]: Program's master section — gain → loudness → limiter, metered after.

use std::collections::VecDeque;

use castwright_core::audio::{AudioFilter, ProgramAudio};

/// The mixer's sample rate. Everything here assumes it.
pub const RATE: f64 = 48_000.0;
/// Frames per loudness block: 100 ms.
const BLOCK: usize = 4_800;
/// Blocks in the momentary (400 ms) and short-term (3 s) windows.
const MOMENTARY_BLOCKS: usize = 4;
const SHORT_TERM_BLOCKS: usize = 30;
/// Blocks the loudness control's estimate looks back over: 10 s.
const ESTIMATE_BLOCKS: usize = 100;
/// R128's gates for that estimate: blocks under -70 LUFS are silence, and of the rest, those
/// more than 10 LU under their mean are pauses.
const ABSOLUTE_GATE_LUFS: f64 = -70.0;
const RELATIVE_GATE_LU: f64 = 10.0;
/// Filter state this close to zero is zero: left alone, a decaying IIR goes subnormal in
/// digital silence and every sample after costs a hundred times more CPU.
const FLUSH: f64 = 1e-30;
/// The most the loudness control takes off, dB.
pub const MAX_CUT_DB: f64 = 20.0;
/// How far under the ceiling the limiter aims, dB, for interpolators that read a hair higher.
const LIMITER_MARGIN_DB: f64 = 0.1;
/// The limiter's lookahead: its attack, 5 ms.
pub const LOOKAHEAD: usize = 240;
/// The limiter's release time constant.
const LIMITER_RELEASE_S: f64 = 0.15;

pub fn db_to_lin(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

pub fn lin_to_db(lin: f64) -> f64 {
    if lin > 0.0 {
        20.0 * lin.log10()
    } else {
        f64::NEG_INFINITY
    }
}

/// Loudness of a mean square (summed over channels), LUFS.
fn lufs(mean_square: f64) -> f64 {
    if mean_square > 0.0 {
        -0.691 + 10.0 * mean_square.log10()
    } else {
        f64::NEG_INFINITY
    }
}

/// One biquad, direct form I.
#[derive(Debug, Clone, Copy, Default)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    x: [f64; 2],
    y: [f64; 2],
}

impl Biquad {
    fn new(b: [f64; 3], a: [f64; 2]) -> Self {
        Self {
            b,
            a,
            ..Default::default()
        }
    }

    fn run(&mut self, x: f64) -> f64 {
        let mut y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
            - self.a[0] * self.y[0]
            - self.a[1] * self.y[1];
        if !y.is_finite() {
            // Feedback would keep it forever: start the filter over.
            self.x = [0.0; 2];
            self.y = [0.0; 2];
            return 0.0;
        }
        if y.abs() < FLUSH {
            y = 0.0;
        }
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

/// BS.1770's K-weighting at 48 kHz: a high shelf for the head, then a high pass.
#[derive(Debug, Clone, Copy)]
struct KWeighting {
    shelf: Biquad,
    high_pass: Biquad,
}

impl KWeighting {
    fn new() -> Self {
        Self {
            shelf: Biquad::new(
                [
                    1.535_124_859_586_97,
                    -2.691_696_189_406_38,
                    1.198_392_810_852_85,
                ],
                [-1.690_659_293_182_41, 0.732_480_774_215_85],
            ),
            high_pass: Biquad::new(
                [1.0, -2.0, 1.0],
                [-1.990_047_454_833_98, 0.990_072_250_366_21],
            ),
        }
    }

    fn run(&mut self, x: f64) -> f64 {
        self.high_pass.run(self.shelf.run(x))
    }
}

/// A BS.1770 meter: momentary and short-term loudness, updated every 100 ms.
#[derive(Debug, Clone)]
pub struct LoudnessMeter {
    k: [KWeighting; 2],
    sum: f64,
    frames: usize,
    /// Mean square of each finished block, newest last; the short-term window's worth.
    blocks: VecDeque<f64>,
}

impl Default for LoudnessMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl LoudnessMeter {
    pub fn new() -> Self {
        Self {
            k: [KWeighting::new(); 2],
            sum: 0.0,
            frames: 0,
            blocks: VecDeque::with_capacity(SHORT_TERM_BLOCKS),
        }
    }

    /// Add one stereo frame. True when it finished a 100 ms block.
    pub fn push(&mut self, l: f32, r: f32) -> bool {
        let (l, r) = (self.k[0].run(l.into()), self.k[1].run(r.into()));
        self.sum += l * l + r * r;
        self.frames += 1;
        if self.frames < BLOCK {
            return false;
        }
        if self.blocks.len() == SHORT_TERM_BLOCKS {
            self.blocks.pop_front();
        }
        self.blocks.push_back(self.sum / BLOCK as f64);
        self.sum = 0.0;
        self.frames = 0;
        true
    }

    /// Mean square of the last finished block.
    pub fn last_block(&self) -> Option<f64> {
        self.blocks.back().copied()
    }

    fn over(&self, n: usize) -> f64 {
        let n = n.min(self.blocks.len());
        if n == 0 {
            return f64::NEG_INFINITY;
        }
        lufs(self.blocks.iter().rev().take(n).sum::<f64>() / n as f64)
    }

    /// Momentary loudness, LUFS: the last 400 ms (less, until that much has played).
    pub fn momentary(&self) -> f64 {
        self.over(MOMENTARY_BLOCKS)
    }

    /// Short-term loudness, LUFS: the last 3 s (less, until that much has played).
    pub fn short_term(&self) -> f64 {
        self.over(SHORT_TERM_BLOCKS)
    }
}

/// Half the interpolator's taps: it reads 6 samples either side.
const HALF_TAPS: usize = 6;
const TAPS: usize = 2 * HALF_TAPS;

/// The three in-between phases of a 4× interpolator: windowed sinc, 12 taps each, each phase
/// normalized to unity gain at DC.
fn interpolator() -> [[f64; TAPS]; 3] {
    let mut h = [[0.0; TAPS]; 3];
    for (k, phase) in h.iter_mut().enumerate() {
        let frac = (k + 1) as f64 / 4.0;
        for (j, c) in phase.iter_mut().enumerate() {
            // Tap j reads sample q - 5 + j; the point is q + frac.
            let t = frac - (j as f64 - (HALF_TAPS as f64 - 1.0));
            let sinc = if t == 0.0 {
                1.0
            } else {
                (std::f64::consts::PI * t).sin() / (std::f64::consts::PI * t)
            };
            let w = 0.5 * (1.0 + (std::f64::consts::PI * t / HALF_TAPS as f64).cos());
            *c = sinc * w;
        }
        let sum: f64 = phase.iter().sum();
        phase.iter_mut().for_each(|c| *c /= sum);
    }
    h
}

/// A true-peak detector: for each sample, the largest of it and the points around it at 4×
/// oversampling, over both channels. It runs `HALF_TAPS` frames behind its input.
#[derive(Debug, Clone)]
pub struct TruePeak {
    h: [[f64; TAPS]; 3],
    hist: [[f64; TAPS]; 2],
    /// The peak of the interval before the one just measured.
    prev_interval: f64,
}

impl Default for TruePeak {
    fn default() -> Self {
        Self::new()
    }
}

impl TruePeak {
    /// Frames between a sample going in and its peak coming out.
    pub const DELAY: usize = HALF_TAPS;

    pub fn new() -> Self {
        Self {
            h: interpolator(),
            hist: [[0.0; TAPS]; 2],
            prev_interval: 0.0,
        }
    }

    /// Add a frame; the true peak around the frame `DELAY` frames back.
    pub fn push(&mut self, l: f32, r: f32) -> f64 {
        let mut interval: f64 = 0.0;
        let mut at = 0.0f64;
        for (c, x) in [l, r].into_iter().enumerate() {
            let hist = &mut self.hist[c];
            hist.copy_within(1.., 0);
            hist[TAPS - 1] = x.into();
            // The sample in question, q, is hist[HALF_TAPS - 1].
            at = at.max(hist[HALF_TAPS - 1].abs());
            interval = interval.max(hist[HALF_TAPS].abs());
            for phase in &self.h {
                let v: f64 = phase.iter().zip(hist.iter()).map(|(c, x)| c * x).sum();
                interval = interval.max(v.abs());
            }
        }
        let peak = at.max(interval).max(self.prev_interval);
        self.prev_interval = interval;
        peak
    }
}

/// The true peak of a whole stereo buffer, in one go: for tests and checks.
pub fn true_peak_of(frames: &[[f32; 2]]) -> f64 {
    let mut tp = TruePeak::new();
    frames
        .iter()
        .chain(std::iter::repeat_n(&[0.0, 0.0], TruePeak::DELAY + 1))
        .map(|f| tp.push(f[0], f[1]))
        .fold(0.0, f64::max)
}

/// A lookahead limiter on the true peak, both channels at one gain.
///
/// Each sample's needed gain (ceiling over its true peak) goes through an instant-attack,
/// slow-release follower, then a minimum over the lookahead window, then an average over the
/// same window. Every value in that average is at or under the needed gain of the sample it
/// lands on, so the peak is down to the ceiling exactly when it arrives, reached by a smooth
/// ramp rather than a jump.
#[derive(Debug, Clone)]
pub struct Limiter {
    tp: TruePeak,
    release: f64,
    follower: f64,
    /// (index, value) of the window's minimum candidates, increasing.
    mins: VecDeque<(u64, f64)>,
    /// The window's minima, for the running average.
    avg: VecDeque<f64>,
    avg_sum: f64,
    n: u64,
    /// The audio, delayed to meet its gain.
    delay: VecDeque<[f32; 2]>,
    /// The gain applied to the last frame out.
    pub gain: f64,
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new()
    }
}

impl Limiter {
    /// Frames of delay it adds: the lookahead plus the true-peak detector's.
    pub const LATENCY: usize = LOOKAHEAD - 1 + TruePeak::DELAY;

    pub fn new() -> Self {
        let mut delay = VecDeque::with_capacity(Self::LATENCY + 1);
        delay.extend(std::iter::repeat_n([0.0f32; 2], Self::LATENCY));
        let mut avg = VecDeque::with_capacity(LOOKAHEAD + 1);
        avg.extend(std::iter::repeat_n(1.0, LOOKAHEAD));
        Self {
            tp: TruePeak::new(),
            release: 1.0 - (-1.0 / (LIMITER_RELEASE_S * RATE)).exp(),
            follower: 1.0,
            mins: VecDeque::with_capacity(LOOKAHEAD + 1),
            avg,
            avg_sum: LOOKAHEAD as f64,
            n: 0,
            delay,
            gain: 1.0,
        }
    }

    /// One frame in, the frame `LATENCY` back out, limited to `ceiling` (linear) true peak.
    /// Off (`on` false), it still delays by the same amount and its gain lets go to unity at
    /// the release rate, so switching it never skips or clicks.
    pub fn push(&mut self, frame: [f32; 2], ceiling: f64, on: bool) -> [f32; 2] {
        let peak = self.tp.push(frame[0], frame[1]);
        let need = if on && peak > ceiling {
            ceiling / peak
        } else {
            1.0
        };
        self.follower = (self.follower + (1.0 - self.follower) * self.release).min(need);
        let v = self.follower;
        while self.mins.back().is_some_and(|&(_, m)| m >= v) {
            self.mins.pop_back();
        }
        self.mins.push_back((self.n, v));
        while self
            .mins
            .front()
            .is_some_and(|&(i, _)| i + (LOOKAHEAD as u64) <= self.n)
        {
            self.mins.pop_front();
        }
        self.n += 1;
        let min = self.mins.front().map_or(1.0, |&(_, m)| m);
        self.avg.push_back(min);
        self.avg_sum += min - self.avg.pop_front().unwrap_or(1.0);
        // Rebuild the sum now and then so rounding never drifts.
        if self.n.is_multiple_of(1 << 16) {
            self.avg_sum = self.avg.iter().sum();
        }
        self.gain = (self.avg_sum / LOOKAHEAD as f64).min(1.0);
        self.delay.push_back(frame);
        let out = self.delay.pop_front().unwrap_or_default();
        let g = self.gain as f32;
        [out[0] * g, out[1] * g]
    }
}

/// The slow loudness control: once per 100 ms block, a gain toward `target_lufs`, moving with
/// a time constant of `speed_s` going up and a quarter of that coming down.
///
/// What it steers by is the loudness of the last 10 s, gated the R128 way: blocks under
/// -70 LUFS don't count, nor do blocks more than 10 LU under the mean of the rest — the pauses
/// between sentences. While the momentary loudness is under `gate_lufs` it holds where it is,
/// so a long pause or room tone never gets pumped up.
#[derive(Debug, Clone, Default)]
pub struct AutoGain {
    /// Mean squares of the recent blocks.
    blocks: VecDeque<f64>,
    /// The gain now, dB.
    pub gain_db: f64,
}

/// The R128-gated loudness of these blocks' mean squares, LUFS; `None` when all are silence.
fn gated_loudness(blocks: impl Iterator<Item = f64> + Clone) -> Option<f64> {
    let mean = |it: &mut dyn Iterator<Item = f64>| {
        let (sum, n) = it.fold((0.0, 0usize), |(s, n), v| (s + v, n + 1));
        (n > 0).then_some(sum / n as f64)
    };
    let heard = blocks.filter(|&ms| lufs(ms) > ABSOLUTE_GATE_LUFS);
    let ungated = lufs(mean(&mut heard.clone())?);
    let floor = ungated - RELATIVE_GATE_LU;
    mean(&mut heard.filter(|&ms| lufs(ms) > floor)).map(lufs)
}

impl AutoGain {
    /// One 100 ms block's mean square and the momentary loudness to its end. Returns the new
    /// gain, dB.
    pub fn block(&mut self, s: &ProgramAudio, block_ms: f64, momentary: f64) -> f64 {
        if !s.loudness {
            self.blocks.clear();
            self.gain_db = 0.0;
            return 0.0;
        }
        if self.blocks.len() == ESTIMATE_BLOCKS {
            self.blocks.pop_front();
        }
        self.blocks
            .push_back(if block_ms.is_finite() { block_ms } else { 0.0 });
        if momentary.is_nan() || momentary < s.gate_lufs {
            return self.gain_db;
        }
        let Some(loudness) = gated_loudness(self.blocks.iter().copied()) else {
            return self.gain_db;
        };
        let want = (s.target_lufs - loudness).clamp(-MAX_CUT_DB, s.max_boost_db);
        let tau = if want < self.gain_db {
            s.speed_s / 4.0
        } else {
            s.speed_s
        };
        let step = BLOCK as f64 / RATE;
        self.gain_db += (want - self.gain_db) * (1.0 - (-step / tau).exp());
        self.gain_db
    }
}

/// Program loudness and gain right now, for the API.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProgramMeter {
    /// What goes out, after the limiter: momentary and short-term LUFS (-inf in silence).
    pub momentary_lufs: f64,
    pub short_term_lufs: f64,
    /// The loudest true peak out over the last 3 s, dBTP (-inf in silence).
    pub true_peak_db: f64,
    /// The loudness control's gain right now, dB.
    pub auto_gain_db: f64,
    /// How far the limiter has it down right now, dB (0 or below).
    pub limiter_db: f64,
}

/// Program's master section: master gain → loudness control → true-peak limiter, with a
/// meter on what leaves.
///
/// It always runs, at a constant [`Limiter::LATENCY`] (about 5 ms): with everything off the
/// audio comes out unchanged, only delayed, and switching any of it on or off never skips.
#[derive(Debug, Clone)]
pub struct ProgramDsp {
    pub settings: ProgramAudio,
    /// Master gain applied at the end of the last buffer, linear: ramped from on the next.
    master: f64,
    input: LoudnessMeter,
    pub auto: AutoGain,
    /// The loudness gain being applied, linear, and its per-frame step toward the latest.
    auto_lin: f64,
    auto_step: f64,
    limiter: Limiter,
    output: LoudnessMeter,
    out_tp: TruePeak,
    /// Max true peak of each recent block out, and of the block being measured.
    peaks: VecDeque<f64>,
    block_peak: f64,
    /// Samples that came in as NaN or infinity, and went out as silence.
    pub nonfinite: u64,
}

impl Default for ProgramDsp {
    fn default() -> Self {
        Self::new(ProgramAudio::default())
    }
}

/// One frame of interleaved stereo F32 as two samples.
fn read_frame(f: &[u8; 8]) -> [f32; 2] {
    let (s, _) = f.as_chunks::<4>();
    [f32::from_le_bytes(s[0]), f32::from_le_bytes(s[1])]
}

fn write_frame(f: &mut [u8; 8], v: [f32; 2]) {
    f[..4].copy_from_slice(&v[0].to_le_bytes());
    f[4..].copy_from_slice(&v[1].to_le_bytes());
}

impl ProgramDsp {
    pub fn new(settings: ProgramAudio) -> Self {
        let settings = settings.clamped();
        Self {
            master: db_to_lin(settings.gain_db),
            settings,
            input: LoudnessMeter::new(),
            auto: AutoGain::default(),
            auto_lin: 1.0,
            auto_step: 0.0,
            limiter: Limiter::new(),
            output: LoudnessMeter::new(),
            out_tp: TruePeak::new(),
            peaks: VecDeque::with_capacity(SHORT_TERM_BLOCKS),
            block_peak: 0.0,
            nonfinite: 0,
        }
    }

    pub fn set(&mut self, settings: ProgramAudio) {
        self.settings = settings.clamped();
    }

    /// Start over for a new run of the mixer: the delay line and the meters empty, so nothing
    /// from the last run plays or reads. The settings and the loudness control's gain stay, so
    /// a restart doesn't drop the program back to quiet.
    pub fn reset(&mut self) {
        let auto = self.auto.gain_db;
        *self = Self::new(self.settings.clone());
        if self.settings.loudness {
            self.auto.gain_db = auto;
            self.auto_lin = db_to_lin(auto);
        }
    }

    /// Run a buffer of stereo frames through in place.
    pub fn process(&mut self, frames: &mut [[f32; 2]]) {
        let (master_step, ceiling) = self.begin(frames.len());
        for f in frames.iter_mut() {
            *f = self.frame(*f, master_step, ceiling);
        }
        self.master = db_to_lin(self.settings.gain_db);
    }

    /// [`Self::process`] on interleaved stereo F32 bytes, in place.
    pub fn process_bytes(&mut self, bytes: &mut [u8]) {
        let (frames, _) = bytes.as_chunks_mut::<8>();
        let (master_step, ceiling) = self.begin(frames.len());
        for f in frames {
            let out = self.frame(read_frame(f), master_step, ceiling);
            write_frame(f, out);
        }
        self.master = db_to_lin(self.settings.gain_db);
    }

    /// The master gain's per-frame step across a buffer of `n` frames, and the ceiling.
    fn begin(&self, n: usize) -> (f64, f64) {
        let target = db_to_lin(self.settings.gain_db);
        let step = if n == 0 {
            0.0
        } else {
            (target - self.master) / n as f64
        };
        (
            step,
            db_to_lin(self.settings.ceiling_dbtp - LIMITER_MARGIN_DB),
        )
    }

    fn frame(&mut self, f: [f32; 2], master_step: f64, ceiling: f64) -> [f32; 2] {
        let f = f.map(|v| {
            if v.is_finite() {
                v
            } else {
                self.nonfinite += 1;
                0.0
            }
        });
        self.master += master_step;
        let m = self.master as f32;
        let (l, r) = (f[0] * m, f[1] * m);
        if self.input.push(l, r) {
            let ms = self.input.last_block().unwrap_or(0.0);
            let db = self.auto.block(&self.settings, ms, self.input.momentary());
            let to = db_to_lin(db);
            self.auto_step = (to - self.auto_lin) / BLOCK as f64;
            if self.auto_step.abs() < 1e-12 {
                self.auto_step = 0.0;
                self.auto_lin = to;
            }
        }
        self.auto_lin += self.auto_step;
        let a = self.auto_lin as f32;
        let out = self
            .limiter
            .push([l * a, r * a], ceiling, self.settings.limiter_on());
        self.block_peak = self.block_peak.max(self.out_tp.push(out[0], out[1]));
        if self.output.push(out[0], out[1]) {
            if self.peaks.len() == SHORT_TERM_BLOCKS {
                self.peaks.pop_front();
            }
            self.peaks.push_back(self.block_peak);
            self.block_peak = 0.0;
        }
        out
    }

    pub fn meter_now(&self) -> ProgramMeter {
        ProgramMeter {
            momentary_lufs: self.output.momentary(),
            short_term_lufs: self.output.short_term(),
            true_peak_db: lin_to_db(self.peaks.iter().copied().fold(0.0, f64::max)),
            auto_gain_db: self.auto.gain_db,
            limiter_db: lin_to_db(self.limiter.gain).min(0.0),
        }
    }
}

/// A feed-forward compressor, both channels at one gain: a hard-knee gain computer on the
/// peak level, smoothed in dB at the attack and release rates. The release is never under
/// [`Compressor::MIN_RELEASE_MS`]: faster, it follows a low voice's waveform and distorts it.
#[derive(Debug, Clone, Default)]
pub struct Compressor {
    /// Gain reduction now, dB (0 or above).
    pub reduction_db: f32,
}

impl Compressor {
    pub const MIN_RELEASE_MS: u32 = 20;

    /// The gain reduction a steady level (dBFS) settles at.
    pub fn static_reduction(level_db: f32, threshold_db: f32, ratio: f32) -> f32 {
        if level_db <= threshold_db {
            0.0
        } else {
            (level_db - threshold_db) * (1.0 - 1.0 / ratio.max(1.0))
        }
    }

    /// Compress interleaved stereo F32 in place by `settings` (a compressor; anything else
    /// passes).
    pub fn process(&mut self, bytes: &mut [u8], settings: &AudioFilter) {
        let AudioFilter::Compressor {
            threshold_db,
            ratio,
            attack_ms,
            release_ms,
            makeup_db,
        } = *settings
        else {
            return;
        };
        let coef = |ms: u32| (-1.0 / (ms.max(1) as f32 * 48.0)).exp();
        let (att, rel) = (coef(attack_ms), coef(release_ms.max(Self::MIN_RELEASE_MS)));
        if !self.reduction_db.is_finite() {
            self.reduction_db = 0.0;
        }
        for frame in bytes.as_chunks_mut::<8>().0 {
            let (s, _) = frame.as_chunks_mut::<4>();
            let level = s
                .iter()
                .map(|b| f32::from_le_bytes(*b).abs())
                .fold(0.0, f32::max);
            let level_db = if level > 1e-9 {
                20.0 * level.log10()
            } else {
                -180.0
            };
            let want = Self::static_reduction(level_db, threshold_db, ratio);
            let c = if want > self.reduction_db { att } else { rel };
            self.reduction_db = c * self.reduction_db + (1.0 - c) * want;
            // Let go all the way rather than decay into subnormals.
            if self.reduction_db < 1e-6 {
                self.reduction_db = 0.0;
            }
            let g = 10f32.powf((makeup_db - self.reduction_db) / 20.0);
            for b in s {
                *b = (f32::from_le_bytes(*b) * g).to_le_bytes();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `secs` of a stereo sine, same on both channels.
    fn sine(freq: f64, amp: f64, phase: f64, secs: f64) -> Vec<[f32; 2]> {
        (0..(secs * RATE) as usize)
            .map(|i| {
                let v = (amp * (2.0 * std::f64::consts::PI * freq * i as f64 / RATE + phase).sin())
                    as f32;
                [v, v]
            })
            .collect()
    }

    fn measure(frames: &[[f32; 2]]) -> LoudnessMeter {
        let mut m = LoudnessMeter::new();
        frames.iter().for_each(|f| {
            m.push(f[0], f[1]);
        });
        m
    }

    #[test]
    fn a_stereo_1k_sine_reads_its_level_in_lufs() {
        // EBU Tech 3341: a 1 kHz sine at -23 dBFS on both channels reads -23 LUFS.
        let m = measure(&sine(1000.0, db_to_lin(-23.0), 0.0, 3.0));
        assert!((m.momentary() + 23.0).abs() < 0.1, "{}", m.momentary());
        assert!((m.short_term() + 23.0).abs() < 0.1, "{}", m.short_term());
        // -20 dBFS: 3 dB louder, still within 0.1 LU.
        let m = measure(&sine(1000.0, db_to_lin(-20.0), 0.0, 1.0));
        assert!((m.momentary() + 20.0).abs() < 0.1, "{}", m.momentary());
        assert_eq!(LoudnessMeter::new().momentary(), f64::NEG_INFINITY);
    }

    #[test]
    fn k_weighting_hears_lows_less_and_highs_more() {
        let low = measure(&sine(50.0, 0.1, 0.0, 1.0)).momentary();
        let mid = measure(&sine(1000.0, 0.1, 0.0, 1.0)).momentary();
        let high = measure(&sine(8000.0, 0.1, 0.0, 1.0)).momentary();
        assert!(low < mid - 1.0, "{low} vs {mid}");
        assert!(high > mid + 3.0, "{high} vs {mid}");
    }

    #[test]
    fn true_peak_finds_the_peak_between_samples() {
        // A quarter-rate sine 45° off: every sample at 0.707, the wave itself at 1.0.
        let x = sine(12_000.0, 1.0, std::f64::consts::FRAC_PI_4, 0.05);
        let sample_peak = x.iter().map(|f| f[0].abs()).fold(0.0, f32::max);
        assert!((lin_to_db(sample_peak.into()) + 3.01).abs() < 0.05);
        let tp = lin_to_db(true_peak_of(&x));
        assert!(tp > -0.5 && tp < 0.3, "true peak {tp} dBTP");
        // An ordinary tone's true peak is its sample peak.
        let tp = lin_to_db(true_peak_of(&sine(997.0, 0.5, 0.0, 0.1)));
        assert!((tp - lin_to_db(0.5)).abs() < 0.05, "{tp}");
    }

    #[test]
    fn the_limiter_holds_the_ceiling_and_leaves_quiet_audio_alone() {
        let ceiling = db_to_lin(-1.0);
        // A burst 12 dB over full scale between two quiet stretches, plus inter-sample peaks.
        let mut x = sine(997.0, 0.1, 0.0, 0.2);
        x.extend(sine(12_000.0, 4.0, std::f64::consts::FRAC_PI_4, 0.1));
        x.extend(sine(1000.0, 4.0, 0.0, 0.1));
        x.extend(sine(997.0, 0.1, 0.0, 1.0));
        let mut lim = Limiter::new();
        let out: Vec<_> = x
            .iter()
            .chain(std::iter::repeat_n(&[0.0, 0.0], Limiter::LATENCY))
            .map(|f| lim.push(*f, ceiling, true))
            .collect();
        let tp = lin_to_db(true_peak_of(&out));
        assert!(tp <= -1.0 + 0.01, "true peak {tp} dBTP over the -1 ceiling");
        // The output is the input, delayed.
        let out = &out[Limiter::LATENCY..];
        // Quiet before the burst passes untouched.
        for (a, b) in x[..4800].iter().zip(&out[..4800]) {
            assert!((a[0] - b[0]).abs() < 1e-6);
        }
        // Long after it, released back to unity.
        let end = x.len() - 100;
        assert!((x[end][0] - out[end][0]).abs() < 1e-3, "released");
        assert!(lim.gain > 0.99, "{}", lim.gain);
        // No step anywhere: the gain moves at most a little between neighbouring frames.
        let mut lim = Limiter::new();
        let mut last = 1.0;
        for f in &x {
            lim.push(*f, ceiling, true);
            assert!((lim.gain - last).abs() < 0.01, "a jump in gain");
            last = lim.gain;
        }
    }

    fn ramped(s: &ProgramAudio, blocks: usize, block_lufs: f64) -> AutoGain {
        let mut g = AutoGain::default();
        let ms = 10f64.powf((block_lufs + 0.691) / 10.0);
        for _ in 0..blocks {
            g.block(s, ms, block_lufs);
        }
        g
    }

    #[test]
    fn auto_gain_climbs_slowly_to_the_target_and_stops_at_the_max_boost() {
        let s = ProgramAudio {
            loudness: true,
            ..Default::default()
        };
        // -24 LUFS wants +10 dB. After one time constant (20 s = 200 blocks) it's 63% there.
        let g = ramped(&s, 200, -24.0);
        assert!((g.gain_db - 6.32).abs() < 0.1, "{}", g.gain_db);
        // After five it's there.
        let g = ramped(&s, 1000, -24.0);
        assert!((g.gain_db - 10.0).abs() < 0.1, "{}", g.gain_db);
        // -45 LUFS wants +31 dB: it stops at +20.
        let g = ramped(&s, 2000, -45.0);
        assert!((g.gain_db - 20.0).abs() < 0.1, "{}", g.gain_db);
        // Too loud comes down four times as fast, and no further than the max cut.
        let g = ramped(&s, 50, -4.0);
        assert!((g.gain_db + 6.32).abs() < 0.1, "{}", g.gain_db);
        let g = ramped(&s, 2000, 20.0);
        assert!((g.gain_db + MAX_CUT_DB).abs() < 0.1, "{}", g.gain_db);
    }

    #[test]
    fn auto_gain_holds_through_silence_and_resets_when_off() {
        let s = ProgramAudio {
            loudness: true,
            ..Default::default()
        };
        let mut g = ramped(&s, 300, -24.0);
        let before = g.gain_db;
        // A minute of near silence: under the -50 gate, so nothing moves.
        for _ in 0..600 {
            g.block(&s, 1e-7, -65.0);
        }
        assert_eq!(g.gain_db, before);
        let off = ProgramAudio::default();
        assert_eq!(g.block(&off, 1.0, -10.0), 0.0);
    }

    #[test]
    fn program_dsp_changes_nothing_by_default_and_meters() {
        let mut dsp = ProgramDsp::default();
        let x = sine(1000.0, db_to_lin(-23.0), 0.0, 1.0);
        let mut y = x.clone();
        dsp.process(&mut y);
        // The same audio, a constant latency later.
        let d = Limiter::LATENCY;
        assert!(y[..d].iter().all(|f| *f == [0.0, 0.0]));
        assert_eq!(x[..x.len() - d], y[d..]);
        let m = dsp.meter_now();
        assert!((m.momentary_lufs + 23.0).abs() < 0.1, "{m:?}");
        assert!((m.true_peak_db + 23.0).abs() < 0.1, "{m:?}");
        assert_eq!((m.auto_gain_db, m.limiter_db), (0.0, 0.0));
    }

    /// `x` through `dsp` in 10 ms buffers, `settings(i)` applied before buffer `i`.
    fn run_through(
        dsp: &mut ProgramDsp,
        x: &[[f32; 2]],
        settings: impl Fn(usize) -> Option<ProgramAudio>,
    ) -> Vec<[f32; 2]> {
        let mut out = Vec::with_capacity(x.len());
        for (i, chunk) in x.chunks(480).enumerate() {
            if let Some(s) = settings(i) {
                dsp.set(s);
            }
            let mut c = chunk.to_vec();
            dsp.process(&mut c);
            out.extend(c);
        }
        out
    }

    #[test]
    fn switching_the_limiter_and_gain_on_and_off_never_skips() {
        // A tone the limiter has nothing to do to: every setting below must give back the
        // input exactly, delayed, however often it flips. Dropping or restarting the delay
        // line would show as a jump of 5 ms.
        let x = sine(440.0, db_to_lin(-20.0), 0.0, 2.0);
        let flips = |i: usize| {
            Some(match i % 4 {
                0 => ProgramAudio::default(),
                1 => ProgramAudio {
                    limiter: Some(true),
                    ..Default::default()
                },
                2 => ProgramAudio {
                    limiter: Some(false),
                    ..Default::default()
                },
                _ => ProgramAudio {
                    // Gain at exactly 0 dB with the limiter automatic: it goes off.
                    gain_db: 0.0,
                    ..Default::default()
                },
            })
        };
        let y = run_through(&mut ProgramDsp::default(), &x, flips);
        let d = Limiter::LATENCY;
        for (i, (a, b)) in x.iter().zip(&y[d..]).enumerate() {
            assert!((a[0] - b[0]).abs() < 1e-6, "frame {i}: {a:?} vs {b:?}");
        }

        // A tone the limiter is holding down, the limiter switched off mid-stream: its gain
        // lets go over the release, a little each frame, never a step.
        let x = sine(440.0, 2.0, 0.0, 1.0);
        let mut dsp = ProgramDsp::new(ProgramAudio {
            limiter: Some(true),
            ..Default::default()
        });
        let mut last = 1.0;
        let mut biggest: f64 = 0.0;
        for (i, chunk) in x.chunks(480).enumerate() {
            if i == 50 {
                dsp.set(ProgramAudio {
                    limiter: Some(false),
                    ..Default::default()
                });
            }
            for f in chunk {
                let mut one = [*f];
                dsp.process(&mut one);
                if i > 5 {
                    biggest = biggest.max((dsp.limiter.gain - last).abs());
                }
                last = dsp.limiter.gain;
            }
        }
        assert!(biggest < 0.001, "the gain stepped by {biggest}");
        assert!(dsp.limiter.gain > 0.95, "let go: {}", dsp.limiter.gain);
    }

    #[test]
    fn nan_and_infinity_go_out_as_silence_and_dont_stick() {
        let mut dsp = ProgramDsp::new(ProgramAudio {
            loudness: true,
            ..Default::default()
        });
        let mut bad = vec![[f32::NAN, f32::INFINITY]; 480];
        bad.extend(vec![[f32::NEG_INFINITY, 0.1]; 480]);
        dsp.process(&mut bad);
        assert_eq!(dsp.nonfinite, 1440);
        let mut x = sine(1000.0, db_to_lin(-23.0), 0.0, 1.0);
        dsp.process(&mut x);
        assert!(x.iter().flatten().all(|v| v.is_finite()));
        let m = dsp.meter_now();
        assert!(m.momentary_lufs.is_finite(), "{m:?}");
        assert!(m.auto_gain_db.is_finite(), "{m:?}");
        // And even a filter fed NaN directly starts over rather than staying NaN.
        let mut meter = LoudnessMeter::new();
        meter.push(f32::NAN, f32::NAN);
        for f in sine(1000.0, db_to_lin(-23.0), 0.0, 0.5) {
            meter.push(f[0], f[1]);
        }
        assert!(
            (meter.momentary() + 23.0).abs() < 0.2,
            "{}",
            meter.momentary()
        );
    }

    fn settled(v: f64) -> bool {
        v == 0.0 || v.is_normal()
    }

    fn filters_settled(m: &LoudnessMeter) -> bool {
        m.k.iter()
            .flat_map(|k| [k.shelf, k.high_pass])
            .flat_map(|b| b.x.into_iter().chain(b.y))
            .all(settled)
    }

    #[test]
    fn digital_silence_never_leaves_filters_subnormal() {
        let mut x = sine(1000.0, 0.5, 0.0, 1.0);
        x.extend(vec![[0.0, 0.0]; 10 * 48_000]);
        let mut meter = LoudnessMeter::new();
        for f in &x {
            meter.push(f[0], f[1]);
        }
        assert!(filters_settled(&meter), "{:?}", meter.k);
        let mut dsp = ProgramDsp::new(ProgramAudio {
            gain_db: 6.0,
            loudness: true,
            ..Default::default()
        });
        run_through(&mut dsp, &x, |_| None);
        assert!(filters_settled(&dsp.input) && filters_settled(&dsp.output));
        let mut c = Compressor::default();
        let mut bytes: Vec<u8> = x
            .iter()
            .flat_map(|f| [f[0].to_le_bytes(), f[1].to_le_bytes()].concat())
            .collect();
        c.process(&mut bytes, &AudioFilter::compressor());
        assert_eq!(c.reduction_db, 0.0);
    }

    #[test]
    fn auto_gain_steers_by_speech_not_the_pauses_between() {
        let s = ProgramAudio {
            loudness: true,
            ..Default::default()
        };
        // Talking at -24 LUFS with pauses at -45 in between: R128's relative gate drops the
        // pauses, so it aims from -24 (+10 dB), not from the average with the pauses in.
        let ms = |lufs: f64| 10f64.powf((lufs + 0.691) / 10.0);
        let mut g = AutoGain::default();
        for i in 0..2000 {
            let l = if i % 3 == 0 { -45.0 } else { -24.0 };
            g.block(&s, ms(l), -30.0);
        }
        assert!((g.gain_db - 10.0).abs() < 0.2, "{}", g.gain_db);
        // A bench-level program, -55 LUFS: above the -60 hold, so it boosts (to the max).
        let g = ramped(&s, 2000, -55.0);
        assert!((g.gain_db - 20.0).abs() < 0.1, "{}", g.gain_db);
    }

    #[test]
    fn a_restart_empties_the_delay_line_and_keeps_the_loudness_gain() {
        let mut dsp = ProgramDsp::new(ProgramAudio {
            loudness: true,
            ..Default::default()
        });
        run_through(&mut dsp, &sine(440.0, 0.05, 0.0, 30.0), |_| None);
        let gain = dsp.auto.gain_db;
        assert!(gain > 5.0, "{gain}");
        dsp.reset();
        let mut quiet = vec![[0.0, 0.0]; 480];
        dsp.process(&mut quiet);
        assert!(
            quiet.iter().all(|f| *f == [0.0, 0.0]),
            "stale audio replayed"
        );
        assert_eq!(dsp.auto.gain_db, gain);
        assert_eq!(dsp.meter_now().momentary_lufs, f64::NEG_INFINITY);
    }

    #[test]
    fn program_dsp_gain_and_limiter_together_never_pass_the_ceiling() {
        let mut dsp = ProgramDsp::new(ProgramAudio {
            gain_db: 30.0,
            ..Default::default()
        });
        let mut out = Vec::new();
        let mut run = |x: Vec<[f32; 2]>, out: &mut Vec<[f32; 2]>| {
            for chunk in x.chunks(480) {
                let mut c = chunk.to_vec();
                dsp.process(&mut c);
                out.extend(c);
            }
            dsp.meter_now()
        };
        // +30 dB on a 0.3 tone is 9.49 (+19.5 dBFS): 20.6 dB of limiting to reach -1.1 dBTP.
        let m = run(sine(440.0, 0.3, 0.0, 2.0), &mut out);
        assert!((m.limiter_db + 20.64).abs() < 0.2, "{m:?}");
        // Then silence, so the end comes out through the limiter rather than cut off.
        run(sine(440.0, 0.0, 0.0, 0.1), &mut out);
        let tp = lin_to_db(true_peak_of(&out));
        assert!(tp <= -1.0 + 0.01, "{tp}");
    }

    #[test]
    fn the_compressor_settles_at_its_ratio_and_adds_makeup() {
        assert_eq!(Compressor::static_reduction(-30.0, -20.0, 4.0), 0.0);
        assert_eq!(Compressor::static_reduction(-8.0, -20.0, 4.0), 9.0);
        let settings = AudioFilter::Compressor {
            threshold_db: -20.0,
            ratio: 4.0,
            attack_ms: 5,
            release_ms: 100,
            makeup_db: 3.0,
        };
        let mut c = Compressor::default();
        // A steady -8 dBFS level (a square wave, so the peak is the level every sample).
        let mut bytes: Vec<u8> = (0..48_000)
            .flat_map(|i| {
                let v: f32 = if i % 2 == 0 { 0.398 } else { -0.398 };
                [v.to_le_bytes(), v.to_le_bytes()].concat()
            })
            .collect();
        c.process(&mut bytes, &settings);
        assert!((c.reduction_db - 9.0).abs() < 0.05, "{}", c.reduction_db);
        let out = f32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap()).abs();
        // -8 dBFS in, 9 dB off, 3 back: -14 dBFS out.
        assert!(
            (lin_to_db(out.into()) + 14.0).abs() < 0.1,
            "{}",
            lin_to_db(out.into())
        );
        // Quiet: it lets go over the release.
        let mut quiet = vec![0u8; 8 * 48_000];
        c.process(&mut quiet, &settings);
        assert!(c.reduction_db < 0.01, "{}", c.reduction_db);
        // A 1 ms release counts as 20 ms: 1 ms after the level drops, most of the 9 dB is
        // still on (e^-1/20 of it), rather than a third (e^-1).
        let fast = AudioFilter::Compressor {
            threshold_db: -20.0,
            ratio: 4.0,
            attack_ms: 1,
            release_ms: 1,
            makeup_db: 0.0,
        };
        let mut c = Compressor { reduction_db: 9.0 };
        let mut one_ms = vec![0u8; 8 * 48];
        c.process(&mut one_ms, &fast);
        assert!(
            (c.reduction_db - 9.0 * (-1.0f32 / 20.0).exp()).abs() < 0.05,
            "{}",
            c.reduction_db
        );
    }
}
