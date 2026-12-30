// SPDX-License-Identifier: AGPL-3.0-or-later
//! The audio mixer: per-strip volume, mute and sync offset, peak meters for the control page,
//! and mix buses (#479) — Program plus named buses, each fed by per-strip sends.
//!
//! Each strip reads its source's inter-pipeline channel (`interaudiosrc`), which plays silence
//! while the source is down — so a dead mic is a silent strip, never a stalled mix. A silent
//! live source keeps each mix's clock running with no strips at all. Program goes out to the
//! encoders on a channel per reader ([`ProgramTap`](crate::program_tap::ProgramTap)), and
//! every other bus on its own [`bus_channel`](crate::bus_channel), where a separate [`bus_output`]
//! pipeline plays it to a device. A device that disappears fails that pipeline only; the
//! mixer never waits on it. No processing by default: the hardware mix is the source of truth.
//!
//! A strip's chain, with its two taps:
//!
//! ```text
//! interaudiosrc → convert → hear → tee "pre" → volume → meter → delay → tee "post" → Program
//!                                      └→ pre-fader sends             └→ post-fader sends
//! ```
//!
//! Every tap leaves through its own leaky queue. A bus that stops pulling can never hold up
//! Program, and a Program that falls behind real time can never hold up the strip, so the
//! post-fader sends stay on time (#824): Program drops its own late audio instead.
//!
//! Program's master section (#609) sits between its mix and its channel: master gain, the
//! loudness control and the true-peak limiter ([`crate::dynamics::ProgramDsp`]), metered after.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::prelude::*;

pub use castwright_core::audio::{
    AudioFilter, Ducking, MONITOR_BUS, MonitorMode, ProgramAudio, SendPoint,
};

use crate::dynamics::{Compressor, ProgramDsp, ProgramMeter};

use crate::pipeline::PipelineUnit;
use crate::{MIX_CAPS, audio_channel, bus_channel};

/// One strip's settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Strip {
    pub source: String,
    /// Linear gain, 0.0 – 4.0 (1.0 = unchanged).
    pub volume: f64,
    pub mute: bool,
    /// Delay this strip by this much to line it up with the picture. 0 – 2000 ms.
    pub offset_ms: u32,
    /// Which buses beside Program it feeds, by bus id, and from where. Program always gets it.
    pub sends: BTreeMap<String, SendPoint>,
    /// Dropping under other strips (#483): the music under the mic.
    pub ducking: Option<Ducking>,
    /// Its filter chain (#482), in order, before the volume. Empty: unprocessed.
    pub filters: Vec<AudioFilter>,
    /// Filters switched off, kept with their settings.
    pub filters_off: Vec<AudioFilter>,
    /// Whether Program gets it. Off for a strip that's in the headphones only (#480).
    pub to_program: bool,
}

impl Strip {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            volume: 1.0,
            mute: false,
            offset_ms: 0,
            sends: BTreeMap::new(),
            ducking: None,
            filters: Vec::new(),
            filters_off: Vec::new(),
            to_program: true,
        }
    }

    /// Its monitor mode, read off its Program and monitor sends.
    pub fn monitor_mode(&self) -> MonitorMode {
        match (self.sends.contains_key(MONITOR_BUS), self.to_program) {
            (true, true) => MonitorMode::MonitorAndOutput,
            (true, false) => MonitorMode::MonitorOnly,
            (false, _) => MonitorMode::Off,
        }
    }

    /// In `mode`: a post-fader monitor send, and Program or not.
    pub fn with_monitor_mode(mut self, mode: MonitorMode) -> Self {
        match mode {
            MonitorMode::Off => {
                self.sends.remove(MONITOR_BUS);
            }
            _ => {
                self.sends.insert(MONITOR_BUS.into(), SendPoint::Post);
            }
        }
        self.to_program = mode != MonitorMode::MonitorOnly;
        self
    }

    /// Running these filters, in order.
    pub fn with_filters(mut self, filters: Vec<AudioFilter>) -> Self {
        self.filters = filters;
        self
    }

    /// Ducking under other strips.
    pub fn with_ducking(mut self, ducking: Ducking) -> Self {
        self.ducking = Some(ducking.clamped());
        self
    }

    /// Starting at `volume` (clamped like [`MixerControl::set`]).
    pub fn with_volume(mut self, volume: f64) -> Self {
        self.volume = volume.clamp(0.0, MAX_VOLUME);
        self
    }

    /// Feeding bus `bus` from `point`.
    pub fn with_send(mut self, bus: &str, point: SendPoint) -> Self {
        self.sends.insert(bus.into(), point);
        self
    }
}

/// A strip's settings plus its current peak, for the API.
#[derive(Debug, Clone, PartialEq)]
pub struct StripStatus {
    pub strip: Strip,
    /// Peak level over the last 300-600 ms, dBFS (-inf when silent or down).
    pub peak_db: f64,
    /// How long its source has sent nothing but exact digital zero, before volume and mute;
    /// `None` while the strip isn't running. A real mic's noise floor is never exact zero, so
    /// this growing on a live mic means its signal is gone (#423).
    pub silent_for: Option<Duration>,
    /// How far ducking has it down right now, dB (0 when it isn't ducked).
    pub ducked_db: f64,
    /// Filters in its chain that couldn't run, and why: the strip plays on without them.
    pub filters_dropped: Vec<String>,
    /// Whether its noise gate is letting sound through right now. `None` while the strip
    /// isn't running or has no noise gate running; with more than one, the first in the chain.
    pub gate_open: Option<bool>,
}

/// A bus beside Program, as the mixer gets it: its id and, for a bus new to the mixer, which
/// strips feed it. A bus that was already there keeps the sends it has.
#[derive(Debug, Clone, PartialEq)]
pub struct BusSpec {
    pub id: String,
    pub sends: BTreeMap<String, SendPoint>,
    /// Master level, linear 0 – 4, and mute. Like sends, kept by a bus that stays.
    pub volume: f64,
    pub mute: bool,
}

impl BusSpec {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            sends: BTreeMap::new(),
            volume: 1.0,
            mute: false,
        }
    }

    pub fn with_send(mut self, source: &str, point: SendPoint) -> Self {
        self.sends.insert(source.into(), point);
        self
    }
}

/// A strip's level before its volume and mute since the last read, from
/// [`MixerControl::take_pre_fader`].
#[derive(Debug, Clone, PartialEq)]
pub struct PreFader {
    pub source: String,
    /// dBFS; -inf when it heard nothing or isn't running.
    pub peak_db: f64,
    /// The operator's mute (not whether it's off program).
    pub muted: bool,
}

/// A bus and its current peak, for the API.
#[derive(Debug, Clone, PartialEq)]
pub struct BusStatus {
    pub id: String,
    pub volume: f64,
    pub mute: bool,
    /// Peak of the bus's mix over the last 300-600 ms, dBFS (-inf when silent or not running).
    pub peak_db: f64,
}

const MAX_VOLUME: f64 = 4.0;
const MAX_OFFSET_MS: u32 = 2000;
const PEAK_WINDOW: Duration = Duration::from_millis(300);
/// Extra time a bus's mixer waits for its sends, on top of what upstream reports.
const BUS_LATENCY_NS: u64 = 40_000_000;
/// How much a tap's queue holds before it drops the oldest audio: a send's, or Program's.
/// Program on time keeps its queue all but empty; 200 ms is a hiccup it rides out whole.
const TAP_QUEUE_NS: u64 = 200_000_000;

type Peak = Arc<Mutex<(f32, Instant)>>;

/// A meter's peak hold: the loudest sample of the current window and of the one before, and
/// when it last saw a buffer. Reading both windows keeps a steady level steady: with one
/// window that only moved on a louder sample, a constant tone read -inf for the moment
/// between its window running out and the next buffer, which under load is tens of ms.
#[derive(Debug, Clone, Copy)]
struct PeakHold {
    cur: f32,
    prev: f32,
    start: Instant,
    last: Option<Instant>,
}

impl PeakHold {
    fn new() -> Self {
        Self {
            cur: 0.0,
            prev: 0.0,
            start: Instant::now(),
            last: None,
        }
    }

    fn record(&mut self, value: f32, now: Instant) {
        let age = now.saturating_duration_since(self.start);
        if age >= PEAK_WINDOW {
            self.prev = if age < 2 * PEAK_WINDOW { self.cur } else { 0.0 };
            self.cur = value;
            self.start = now;
        } else {
            self.cur = self.cur.max(value);
        }
        self.last = Some(now);
    }

    /// The loudest sample of the last one to two windows; zero once buffers stop coming.
    fn read(&self, now: Instant) -> f32 {
        match self.last {
            Some(last) if now.saturating_duration_since(last) <= PEAK_WINDOW => {
                if now.saturating_duration_since(self.start) < PEAK_WINDOW {
                    self.cur.max(self.prev)
                } else {
                    self.cur
                }
            }
            _ => 0.0,
        }
    }
}

type Meter = Arc<Mutex<PeakHold>>;

fn new_meter() -> Meter {
    Arc::new(Mutex::new(PeakHold::new()))
}

/// One tap of a strip into a mix: a tee's request pad, through a leaky queue, out of the
/// strip's bin through a ghost pad and into a request pad on the mix's `audiomixer`.
struct Link {
    tee_pad: gst::Pad,
    queue: gst::Element,
    ghost: gst::GhostPad,
    mix_pad: gst::Pad,
    mix: gst::Element,
}

/// A strip while the mixer runs: its own bin, linked to Program and to the buses it sends
/// to, so strips and sends come and go on a running mix without touching the others.
struct LiveStrip {
    bin: gst::Bin,
    hear: gst::Element,
    chain: Vec<LiveFilter>,
    /// Filters its chain couldn't run when it was built.
    dropped: Vec<String>,
    vol: gst::Element,
    delay: gst::Element,
    pre: gst::Element,
    post: gst::Element,
    program: Link,
    sends: BTreeMap<String, Link>,
}

impl LiveStrip {
    fn tee(&self, point: SendPoint) -> &gst::Element {
        match point {
            SendPoint::Pre => &self.pre,
            SendPoint::Post => &self.post,
        }
    }
}

struct Entry {
    strip: Strip,
    /// Whether its source is on program. A strip off program is silent whatever its own mute
    /// says; the API's `mute` stays the operator's.
    on_air: bool,
    /// Peak hold, written by the strip's meter probe.
    peak: Meter,
    /// When the strip last heard a sample that wasn't exact zero (or attached, if never).
    heard: Arc<Mutex<Instant>>,
    /// The latest buffer's peak as metered, for strips this one ducks.
    level: Peak,
    /// The loudest sample since [`MixerControl::take_pre_fader`] last read it, after the
    /// filters and before volume and mute: what a muted mic hears (#874).
    pre_fader: Arc<Mutex<f32>>,
    /// Its ducking, shared with the probe that applies it.
    duck: Arc<Mutex<Duck>>,
    /// Whether Program gets it, shared with the probe on its Program tap.
    to_program: Arc<std::sync::atomic::AtomicBool>,
    live: Option<LiveStrip>,
}

impl Entry {
    fn new(strip: Strip) -> Self {
        let to_program = Arc::new(std::sync::atomic::AtomicBool::new(strip.to_program));
        Self {
            strip,
            on_air: true,
            peak: new_meter(),
            heard: Arc::new(Mutex::new(Instant::now())),
            level: Arc::new(Mutex::new((0.0, Instant::now()))),
            pre_fader: Arc::new(Mutex::new(0.0)),
            duck: Arc::new(Mutex::new(Duck::default())),
            to_program,
            live: None,
        }
    }

    fn silent(&self) -> bool {
        self.strip.mute || !self.on_air
    }

    /// Push the settings into the running strip, if it runs.
    fn apply(&self) {
        self.to_program
            .store(self.strip.to_program, std::sync::atomic::Ordering::Relaxed);
        if let Some(l) = &self.live {
            l.vol.set_property("volume", self.strip.volume);
            l.vol.set_property("mute", self.silent());
            l.delay.set_property(
                "min-threshold-time",
                u64::from(self.strip.offset_ms) * 1_000_000,
            );
        }
    }
}

/// A bus's mix in the running pipeline: elements added straight to it, so strips link to its
/// `audiomixer` the same way they link to Program's.
struct LiveBus {
    mix: gst::Element,
    elements: Vec<gst::Element>,
}

struct BusEntry {
    id: String,
    volume: f64,
    mute: bool,
    peak: Meter,
    /// The master gain its output probe applies (0 when muted), shared with that probe.
    gain: Arc<Mutex<f32>>,
    /// A cue its output probe mixes in, under the master gain (#874).
    cue: Arc<Mutex<Cue>>,
    live: Option<LiveBus>,
}

impl BusEntry {
    fn apply(&self) {
        *self.gain.lock().unwrap() = if self.mute { 0.0 } else { self.volume as f32 };
    }
}

#[derive(Default)]
struct State {
    entries: Vec<Entry>,
    buses: Vec<BusEntry>,
    /// The running pipeline's Program `audiomixer`, while it runs.
    mix: Option<gst::Element>,
}

/// Shared between the mixer and the API. Settings survive mixer restarts.
pub struct MixerControl {
    state: Mutex<State>,
    /// Program's master section, shared with the probe that runs it.
    program: Arc<Mutex<ProgramDsp>>,
}

/// Program's master section as the API sees it: its settings and what it measures.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgramStatus {
    pub settings: ProgramAudio,
    pub meter: ProgramMeter,
    /// Whether the mixer is running, so the meter means something.
    pub running: bool,
}

impl MixerControl {
    pub fn new(strips: Vec<Strip>) -> Self {
        let entries: Vec<_> = strips.into_iter().map(Entry::new).collect();
        rewire_ducking(&entries);
        Self {
            state: Mutex::new(State {
                entries,
                buses: Vec::new(),
                mix: None,
            }),
            program: Arc::new(Mutex::new(ProgramDsp::default())),
        }
    }

    /// Starting with Program's master section set so.
    pub fn with_program(self, settings: ProgramAudio) -> Self {
        self.set_program(settings);
        self
    }

    /// Program's master section: gain, loudness and the limiter, clamped to their ranges.
    /// Takes effect from the next buffer; gain ramps across it rather than jumping.
    pub fn set_program(&self, settings: ProgramAudio) -> ProgramStatus {
        self.program.lock().unwrap().set(settings);
        self.program()
    }

    /// Program's master settings and its loudness, gain and limiting right now.
    pub fn program(&self) -> ProgramStatus {
        let running = self.state.lock().unwrap().mix.is_some();
        let dsp = self.program.lock().unwrap();
        ProgramStatus {
            settings: dsp.settings.clone(),
            meter: dsp.meter_now(),
            running,
        }
    }

    /// Starting with these buses beside Program (see [`Self::replace_buses`]).
    pub fn with_buses(self, buses: Vec<BusSpec>) -> Self {
        // Not running yet: nothing to fail.
        let _ = self.replace_buses(buses);
        self
    }

    /// A new set of strips. A strip for a source that already had one keeps the operator's
    /// volume, mute, offset and sends. While the mixer runs, new strips join the mix and gone
    /// ones leave it; the strips that stay play on untouched, so an edit on air doesn't drop
    /// the stream's sound.
    pub fn replace_strips(&self, strips: Vec<Strip>) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let mut old = std::mem::take(&mut state.entries);
        let mut entries = Vec::with_capacity(strips.len());
        for mut s in strips {
            match old.iter().position(|o| o.strip.source == s.source) {
                Some(i) => entries.push(old.remove(i)),
                None => {
                    s.sends
                        .retain(|bus, _| state.buses.iter().any(|b| &b.id == bus));
                    entries.push(Entry::new(s))
                }
            }
        }
        let mut errors = Vec::new();
        if let Some(mix) = state.mix.clone() {
            for gone in old {
                if let Some(live) = gone.live {
                    detach(live);
                }
            }
            for e in entries.iter_mut().filter(|e| e.live.is_none()) {
                match attach(&mix, &state.buses, e) {
                    Ok(live) => e.live = Some(live),
                    Err(err) => errors.push(err),
                }
            }
        }
        state.entries = entries;
        rewire_ducking(&state.entries);
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// A new set of buses beside Program. A bus new to the mixer starts with the sends its
    /// spec names; one that was already there keeps the sends it has (the operator's). While
    /// the mixer runs, new buses start mixing and gone ones stop; Program and the buses that
    /// stay play on untouched.
    pub fn replace_buses(&self, buses: Vec<BusSpec>) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let pipeline = state
            .mix
            .as_ref()
            .and_then(|m| m.parent())
            .and_downcast::<gst::Bin>();
        let mut errors = Vec::new();

        let (keep, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut state.buses)
            .into_iter()
            .partition(|b| buses.iter().any(|s| s.id == b.id));
        for b in gone {
            for e in &mut state.entries {
                e.strip.sends.remove(&b.id);
                if let Some(live) = &mut e.live
                    && let Some(l) = live.sends.remove(&b.id)
                {
                    unlink_running(&live.bin, l);
                }
            }
            if let Some(live) = b.live {
                detach_bus(live);
            }
        }

        let mut keep = keep;
        for spec in buses {
            if let Some(i) = keep.iter().position(|b| b.id == spec.id) {
                state.buses.push(keep.remove(i));
                continue;
            }
            let mut bus = BusEntry {
                id: spec.id.clone(),
                volume: spec.volume.clamp(0.0, MAX_VOLUME),
                mute: spec.mute,
                peak: new_meter(),
                gain: Arc::new(Mutex::new(1.0)),
                cue: Arc::new(Mutex::new(Cue::default())),
                live: None,
            };
            if let Some(p) = &pipeline {
                match attach_bus(p, &bus.id, &bus.peak, &bus.gain, &bus.cue) {
                    Ok(live) => bus.live = Some(live),
                    Err(err) => errors.push(err),
                }
            }
            bus.apply();
            for e in &mut state.entries {
                let Some(&point) = spec.sends.get(&e.strip.source) else {
                    continue;
                };
                e.strip.sends.insert(spec.id.clone(), point);
                if let (Some(live), Some(lb)) = (&mut e.live, &bus.live) {
                    let name = send_pad_name(&spec.id);
                    match link(&live.bin, live.tee(point), &lb.mix, &name) {
                        Ok(l) => {
                            live.sends.insert(spec.id.clone(), l);
                        }
                        Err(err) => errors.push(format!(
                            "audio strip `{}` → bus `{}`: {err}",
                            e.strip.source, spec.id
                        )),
                    }
                }
            }
            state.buses.push(bus);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Change a strip. `None` leaves a setting as it is. Values are clamped to their range.
    pub fn set(
        &self,
        source: &str,
        volume: Option<f64>,
        mute: Option<bool>,
        offset_ms: Option<u32>,
    ) -> Result<Strip, String> {
        let mut state = self.state.lock().unwrap();
        let e = state
            .entries
            .iter_mut()
            .find(|e| e.strip.source == source)
            .ok_or_else(|| format!("no audio strip `{source}`"))?;
        if let Some(v) = volume {
            e.strip.volume = v.clamp(0.0, MAX_VOLUME);
        }
        if let Some(m) = mute {
            e.strip.mute = m;
        }
        if let Some(o) = offset_ms {
            e.strip.offset_ms = o.min(MAX_OFFSET_MS);
        }
        e.apply();
        Ok(e.strip.clone())
    }

    /// Turn a strip's send to `bus` on (from `point`) or off (`None`). A send that moves
    /// between pre and post is re-tapped; the strip's Program sound isn't touched either way.
    pub fn set_send(
        &self,
        source: &str,
        bus: &str,
        point: Option<SendPoint>,
    ) -> Result<Strip, String> {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let b = state
            .buses
            .iter()
            .find(|b| b.id == bus)
            .ok_or_else(|| format!("no bus `{bus}`"))?;
        let e = state
            .entries
            .iter_mut()
            .find(|e| e.strip.source == source)
            .ok_or_else(|| format!("no audio strip `{source}`"))?;
        if e.strip.sends.get(bus).copied() == point {
            return Ok(e.strip.clone());
        }
        if let Some(live) = &mut e.live
            && let Some(l) = live.sends.remove(bus)
        {
            unlink_running(&live.bin, l);
        }
        match point {
            Some(p) => {
                e.strip.sends.insert(bus.into(), p);
                if let (Some(live), Some(lb)) = (&mut e.live, &b.live) {
                    let l = link(&live.bin, live.tee(p), &lb.mix, &send_pad_name(bus))
                        .map_err(|err| format!("audio strip `{source}` → bus `{bus}`: {err}"))?;
                    live.sends.insert(bus.into(), l);
                }
            }
            None => {
                e.strip.sends.remove(bus);
            }
        }
        Ok(e.strip.clone())
    }

    /// Change a bus's master level or mute. `None` leaves it as it is.
    pub fn set_bus(
        &self,
        bus: &str,
        volume: Option<f64>,
        mute: Option<bool>,
    ) -> Result<BusStatus, String> {
        {
            let mut state = self.state.lock().unwrap();
            let b = state
                .buses
                .iter_mut()
                .find(|b| b.id == bus)
                .ok_or_else(|| format!("no bus `{bus}`"))?;
            if let Some(v) = volume {
                b.volume = v.clamp(0.0, MAX_VOLUME);
            }
            if let Some(m) = mute {
                b.mute = m;
            }
            b.apply();
        }
        self.buses()
            .into_iter()
            .find(|b| b.id == bus)
            .ok_or_else(|| format!("no bus `{bus}`"))
    }

    /// Play the cue in bus `bus` (#874): two short tones, about a third of a second, heard
    /// in that bus only, under its level. Starting it again while it plays starts it over.
    /// `false`, and nothing plays, when there's no such bus or it's muted.
    pub fn cue(&self, bus: &str) -> bool {
        let state = self.state.lock().unwrap();
        let Some(b) = state.buses.iter().find(|b| b.id == bus && !b.mute) else {
            return false;
        };
        b.cue.lock().unwrap().start();
        true
    }

    /// Put a strip in the headphones, on stream, or both (#480): a post-fader send to the
    /// monitor bus, and Program on or off. Program's sound of the strip isn't relinked, only
    /// silenced or let through, so switching on air doesn't drop anything else.
    pub fn set_monitor_mode(&self, source: &str, mode: MonitorMode) -> Result<Strip, String> {
        let send = (mode != MonitorMode::Off).then_some(SendPoint::Post);
        self.set_send(source, MONITOR_BUS, send)?;
        let mut state = self.state.lock().unwrap();
        let e = state
            .entries
            .iter_mut()
            .find(|e| e.strip.source == source)
            .ok_or_else(|| format!("no audio strip `{source}`"))?;
        e.strip.to_program = mode != MonitorMode::MonitorOnly;
        e.apply();
        Ok(e.strip.clone())
    }

    /// Set a strip's ducking, or clear it (`None`). Takes effect at once, ramping at its
    /// attack and release, so a change on air doesn't click.
    pub fn set_ducking(&self, source: &str, ducking: Option<Ducking>) -> Result<Strip, String> {
        let mut state = self.state.lock().unwrap();
        for t in ducking.iter().flat_map(|d| &d.triggers) {
            if t.as_str() == source {
                return Err(format!("audio strip `{source}` can't duck under itself"));
            }
            if !state.entries.iter().any(|e| e.strip.source == t.as_str()) {
                return Err(format!("no audio strip `{t}` to duck under"));
            }
        }
        let e = state
            .entries
            .iter_mut()
            .find(|e| e.strip.source == source)
            .ok_or_else(|| format!("no audio strip `{source}`"))?;
        e.strip.ducking = ducking.map(Ducking::clamped);
        let strip = e.strip.clone();
        rewire_ducking(&state.entries);
        Ok(strip)
    }

    /// Turn a strip's ducking on or off (`None` flips it), keeping its settings. Off brings it
    /// back to its fader level at its release time. `Err` when it has no ducking set up.
    pub fn toggle_ducking(&self, source: &str, enabled: Option<bool>) -> Result<Strip, String> {
        let mut state = self.state.lock().unwrap();
        let e = state
            .entries
            .iter_mut()
            .find(|e| e.strip.source == source)
            .ok_or_else(|| format!("no audio strip `{source}`"))?;
        let d = e
            .strip
            .ducking
            .as_mut()
            .ok_or_else(|| format!("audio strip `{source}` has no ducking set up"))?;
        d.enabled = enabled.unwrap_or(!d.enabled);
        let strip = e.strip.clone();
        rewire_ducking(&state.entries);
        Ok(strip)
    }

    /// Set a strip's filter chain and the filters kept off. Settings change in place; a chain
    /// whose filters or order changed is relinked between two buffers, so the strip never
    /// stops. A filter that can't run is left out and named in [`StripStatus::filters_dropped`].
    pub fn set_filters(
        &self,
        source: &str,
        filters: Option<Vec<AudioFilter>>,
        filters_off: Option<Vec<AudioFilter>>,
    ) -> Result<Strip, String> {
        let mut state = self.state.lock().unwrap();
        let e = state
            .entries
            .iter_mut()
            .find(|e| e.strip.source == source)
            .ok_or_else(|| format!("no audio strip `{source}`"))?;
        if let Some(off) = filters_off {
            e.strip.filters_off = off;
        }
        if let Some(chain) = filters {
            e.strip.filters = chain;
            if let Some(live) = &mut e.live {
                let same_shape = live.chain.len() == e.strip.filters.len()
                    && live
                        .chain
                        .iter()
                        .zip(&e.strip.filters)
                        .all(|(l, f)| l.filter.kind() == f.kind());
                if same_shape {
                    for (l, f) in live.chain.iter_mut().zip(&e.strip.filters) {
                        l.update(f);
                    }
                } else {
                    let (chain, dropped) = build_chain(&e.strip.filters);
                    let old = std::mem::take(&mut live.chain);
                    match relink_chain(&live.bin, &live.hear, &live.pre, old, &chain) {
                        Ok(()) => {
                            live.chain = chain;
                            live.dropped = dropped;
                        }
                        Err(err) => {
                            live.dropped = vec![format!("the whole chain: {err}")];
                        }
                    }
                }
            }
        }
        Ok(e.strip.clone())
    }

    /// Which sources are on program, by id. Strips not named keep their state.
    pub fn set_on_air(&self, sources: &[(&str, bool)]) {
        let mut state = self.state.lock().unwrap();
        for (source, on) in sources {
            if let Some(e) = state.entries.iter_mut().find(|e| e.strip.source == *source)
                && e.on_air != *on
            {
                e.on_air = *on;
                e.apply();
            }
        }
    }

    /// Whether a strip's source is on program.
    pub fn on_air(&self, source: &str) -> Option<bool> {
        let state = self.state.lock().unwrap();
        state
            .entries
            .iter()
            .find(|e| e.strip.source == source)
            .map(|e| e.on_air)
    }

    /// Every strip with its current peak.
    pub fn status(&self) -> Vec<StripStatus> {
        let state = self.state.lock().unwrap();
        state
            .entries
            .iter()
            .map(|e| StripStatus {
                silent_for: e.live.as_ref().map(|_| e.heard.lock().unwrap().elapsed()),
                strip: e.strip.clone(),
                peak_db: peak_db(&e.peak),
                ducked_db: e.duck.lock().unwrap().ducker.gain_db,
                filters_dropped: e
                    .live
                    .as_ref()
                    .map(|l| l.dropped.clone())
                    .unwrap_or_default(),
                gate_open: e.live.as_ref().and_then(|l| gate_open(&l.chain)),
            })
            .collect()
    }

    /// Every strip's loudest level since the last call, dBFS, before its volume and mute (after
    /// its filters), with whether the operator has it muted: what the talk-while-muted
    /// warning reads (#874). -inf for a strip that heard nothing or isn't running. Each call
    /// starts the next stretch, so one reader only.
    pub fn take_pre_fader(&self) -> Vec<PreFader> {
        let state = self.state.lock().unwrap();
        state
            .entries
            .iter()
            .map(|e| {
                let p = std::mem::take(&mut *e.pre_fader.lock().unwrap());
                PreFader {
                    source: e.strip.source.clone(),
                    peak_db: if e.live.is_some() && p > 0.0 {
                        20.0 * f64::from(p).log10()
                    } else {
                        f64::NEG_INFINITY
                    },
                    muted: e.strip.mute,
                }
            })
            .collect()
    }

    /// Every bus beside Program with its current peak.
    pub fn buses(&self) -> Vec<BusStatus> {
        let state = self.state.lock().unwrap();
        state
            .buses
            .iter()
            .map(|b| BusStatus {
                id: b.id.clone(),
                volume: b.volume,
                mute: b.mute,
                peak_db: if b.live.is_some() {
                    peak_db(&b.peak)
                } else {
                    f64::NEG_INFINITY
                },
            })
            .collect()
    }
}

/// Whether the first noise gate running in a chain is open; `None` when none runs.
fn gate_open(chain: &[LiveFilter]) -> Option<bool> {
    chain.iter().find_map(|l| {
        let p = l.probed.as_ref()?.lock().unwrap();
        match &p.1 {
            ProbeDsp::Gate(g) => Some(g.is_open()),
            ProbeDsp::Compressor(_) => None,
        }
    })
}

/// A strip's ducking as its probe sees it: the settings, its triggers' levels, and where the
/// gain is now.
#[derive(Default)]
struct Duck {
    settings: Option<Ducking>,
    triggers: Vec<Peak>,
    ducker: Ducker,
}

/// Point every strip's ducking at its triggers' level meters, after strips or settings change.
fn rewire_ducking(entries: &[Entry]) {
    for e in entries {
        let mut duck = e.duck.lock().unwrap();
        duck.settings = e.strip.ducking.clone();
        duck.triggers = e
            .strip
            .ducking
            .iter()
            .flat_map(|d| &d.triggers)
            .filter_map(|t| entries.iter().find(|o| o.strip.source == t.as_str()))
            .map(|o| o.level.clone())
            .collect();
    }
}

/// A trigger level older than this is from a strip that stopped: it counts as quiet.
const LEVEL_FRESH: Duration = Duration::from_millis(250);

impl Duck {
    /// Whether any trigger is above the threshold right now.
    fn triggered(&self, threshold_db: f64) -> bool {
        let threshold = 10f64.powf(threshold_db / 20.0) as f32;
        self.triggers.iter().any(|l| {
            let (p, at) = *l.lock().unwrap();
            at.elapsed() < LEVEL_FRESH && p > threshold
        })
    }
}

/// A headphone cue (#874): two short tones, high then low, mixed into a bus's own F32
/// stereo audio at 48 kHz. Each tone fades in and out over 5 ms, so it never clicks.
#[derive(Debug, Default)]
pub struct Cue {
    /// Frames played since it started; `None` when it isn't playing.
    at: Option<u64>,
}

impl Cue {
    const RATE: f64 = 48_000.0;
    /// Peak level: -14 dBFS, clear over music without being a jolt.
    const LEVEL: f64 = 0.2;
    const FADE: f64 = 0.005;
    /// (start, length, Hz), in seconds.
    const TONES: [(f64, f64, f64); 2] = [(0.0, 0.12, 880.0), (0.2, 0.16, 660.0)];

    /// Start it, or start it over.
    pub fn start(&mut self) {
        self.at = Some(0);
    }

    pub fn playing(&self) -> bool {
        self.at.is_some()
    }

    /// The cue's length, in frames.
    pub fn frames() -> u64 {
        let (start, len, _) = Self::TONES[Self::TONES.len() - 1];
        ((start + len) * Self::RATE).ceil() as u64
    }

    /// Its sample `n` frames in.
    fn sample(n: u64) -> f32 {
        let t = n as f64 / Self::RATE;
        for (start, len, hz) in Self::TONES {
            let x = t - start;
            if (0.0..len).contains(&x) {
                let fade = (x / Self::FADE).min((len - x) / Self::FADE).min(1.0);
                return (Self::LEVEL * fade * (std::f64::consts::TAU * hz * x).sin()) as f32;
            }
        }
        0.0
    }

    /// Add the next stretch of the cue to interleaved stereo F32 `bytes`.
    pub fn mix_into(&mut self, bytes: &mut [u8]) {
        let Some(mut n) = self.at else { return };
        let end = Self::frames();
        for frame in bytes.as_chunks_mut::<8>().0 {
            if n >= end {
                break;
            }
            let v = Self::sample(n);
            for s in frame.as_chunks_mut::<4>().0 {
                *s = (f32::from_le_bytes(*s) + v).to_le_bytes();
            }
            n += 1;
        }
        self.at = (n < end).then_some(n);
    }
}

/// The ducking envelope: where the gain is (dB, 0 or below) and when a trigger was last
/// heard. It moves toward its target at the attack rate going down and the release rate
/// coming back, so it never jumps.
#[derive(Debug, Default)]
pub struct Ducker {
    pub gain_db: f64,
    last_heard: Option<Instant>,
    /// The last settings it ducked with, so turning ducking off still releases at their rate.
    release_db_per_s: f64,
}

impl Ducker {
    /// Advance by `secs` of audio at `now`: the gain at the start and end of that stretch,
    /// linear, to ramp across it.
    pub fn step(
        &mut self,
        settings: Option<&Ducking>,
        triggered: bool,
        now: Instant,
        secs: f64,
    ) -> (f32, f32) {
        let start = self.gain_db;
        let on = settings.filter(|d| d.enabled && d.amount_db > 0.0);
        match on {
            Some(d) => {
                self.release_db_per_s = d.amount_db * 1000.0 / f64::from(d.release_ms.max(1));
                if triggered {
                    self.last_heard = Some(now);
                }
            }
            None => self.last_heard = None,
        }
        let target = match on {
            Some(d)
                if self.last_heard.is_some_and(|t| {
                    now.duration_since(t) < Duration::from_millis(d.hold_ms.into())
                }) =>
            {
                -d.amount_db
            }
            _ => 0.0,
        };
        if self.gain_db > target {
            let attack = on.map_or(f64::INFINITY, |d| {
                d.amount_db * 1000.0 / f64::from(d.attack_ms.max(1))
            });
            self.gain_db = (self.gain_db - attack * secs).max(target);
        } else if self.gain_db < target {
            // Ducking turned off before any settings were seen: a quick fade, not a jump.
            let release = if self.release_db_per_s > 0.0 {
                self.release_db_per_s
            } else {
                300.0
            };
            self.gain_db = (self.gain_db + release * secs).min(target);
        }
        (db_to_gain(start), db_to_gain(self.gain_db))
    }
}

fn db_to_gain(db: f64) -> f32 {
    if db >= 0.0 {
        1.0
    } else {
        10f64.powf(db / 20.0) as f32
    }
}

/// Multiply interleaved stereo F32 by a gain ramping linearly from `from` to `to`.
fn ramp_gain(bytes: &mut [u8], from: f32, to: f32) {
    let frames = bytes.len() / 8;
    if frames == 0 {
        return;
    }
    let step = (to - from) / frames as f32;
    for (i, frame) in bytes.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        let g = from + step * (i + 1) as f32;
        for s in frame.as_chunks_mut::<4>().0 {
            *s = (f32::from_le_bytes(*s) * g).to_le_bytes();
        }
    }
}

/// Apply `duck` to every buffer leaving `pad`. A strip that isn't ducked passes untouched.
fn duck_pad(pad: &gst::Pad, duck: &Arc<Mutex<Duck>>) {
    let duck = duck.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(buf) = info.buffer_mut() else {
            return gst::PadProbeReturn::Ok;
        };
        let frames = buf.size() / 8;
        let (from, to) = {
            let mut d = duck.lock().unwrap();
            let triggered = d
                .settings
                .as_ref()
                .is_some_and(|s| s.enabled && d.triggered(s.threshold_db));
            let settings = d.settings.clone();
            d.ducker.step(
                settings.as_ref(),
                triggered,
                Instant::now(),
                frames as f64 / 48_000.0,
            )
        };
        if from >= 1.0 && to >= 1.0 {
            return gst::PadProbeReturn::Ok;
        }
        if let Ok(mut map) = buf.make_mut().map_writable() {
            ramp_gain(map.as_mut_slice(), from, to);
        }
        gst::PadProbeReturn::Ok
    });
}

/// A filter that runs in Rust, in a probe: its settings and its state.
type Probed = Arc<Mutex<(AudioFilter, ProbeDsp)>>;

enum ProbeDsp {
    Gate(Gate),
    Compressor(Compressor),
}

/// One filter running in a strip's chain.
struct LiveFilter {
    filter: AudioFilter,
    element: gst::Element,
    /// A gate's or compressor's state, shared with the probe that runs it.
    probed: Option<Probed>,
}

impl LiveFilter {
    /// New settings for the same kind of filter, without relinking.
    fn update(&mut self, f: &AudioFilter) {
        self.filter = f.clone();
        match f {
            AudioFilter::NoiseGate { .. } | AudioFilter::Compressor { .. } => {
                if let Some(g) = &self.probed {
                    g.lock().unwrap().0 = f.clone();
                }
            }
            AudioFilter::NoiseSuppression { voice_threshold } => self
                .element
                .set_property("voice-activity-threshold", voice_threshold.clamp(0.0, 1.0)),
        }
    }
}

/// Build a chain's elements. A filter that can't be built is left out, with the reason: the
/// strip plays on without it rather than going silent.
fn build_chain(filters: &[AudioFilter]) -> (Vec<LiveFilter>, Vec<String>) {
    let mut chain = Vec::new();
    let mut dropped = Vec::new();
    for f in filters {
        match build_filter(f) {
            Ok(l) => chain.push(l),
            Err(err) => {
                tracing::warn!(filter = f.kind(), "audio filter left out: {err}");
                dropped.push(format!("{}: {err}", f.kind()));
            }
        }
    }
    (chain, dropped)
}

fn build_filter(f: &AudioFilter) -> Result<LiveFilter, String> {
    match f {
        AudioFilter::NoiseGate { .. } => probed_filter(f, ProbeDsp::Gate(Gate::default())),
        AudioFilter::Compressor { .. } => {
            probed_filter(f, ProbeDsp::Compressor(Compressor::default()))
        }
        AudioFilter::NoiseSuppression { voice_threshold } => {
            let element = gst::ElementFactory::make("audiornnoise")
                .property("voice-activity-threshold", voice_threshold.clamp(0.0, 1.0))
                .build()
                .map_err(|_| {
                    "RNNoise (audiornnoise, gst-plugins-rs) isn't installed".to_string()
                })?;
            Ok(LiveFilter {
                filter: f.clone(),
                element,
                probed: None,
            })
        }
    }
}

/// A filter that runs in a probe on an `identity`, in the strip's own thread.
fn probed_filter(f: &AudioFilter, dsp: ProbeDsp) -> Result<LiveFilter, String> {
    let element = gst::ElementFactory::make("identity")
        .property("silent", true)
        .build()
        .map_err(|e| e.to_string())?;
    let probed = Arc::new(Mutex::new((f.clone(), dsp)));
    let src = element.static_pad("src").ok_or("identity has no src")?;
    let p = probed.clone();
    src.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(buf) = info.buffer_mut()
            && let Ok(mut map) = buf.make_mut().map_writable()
        {
            let mut p = p.lock().unwrap();
            let (settings, dsp) = &mut *p;
            match dsp {
                ProbeDsp::Gate(g) => g.process(map.as_mut_slice(), settings),
                ProbeDsp::Compressor(c) => c.process(map.as_mut_slice(), settings),
            }
        }
        gst::PadProbeReturn::Ok
    });
    Ok(LiveFilter {
        filter: f.clone(),
        element,
        probed: Some(probed),
    })
}

/// Run Program's master section on every buffer leaving `pad`, in place. It always runs, so
/// Program's latency stays the same whatever is switched on; with nothing on, the audio comes
/// out as it went in.
fn program_pad(pad: &gst::Pad, dsp: &Arc<Mutex<ProgramDsp>>) {
    let dsp = dsp.clone();
    let warned: Mutex<Option<Instant>> = Mutex::new(None);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(buf) = info.buffer_mut() else {
            return gst::PadProbeReturn::Ok;
        };
        let Ok(mut map) = buf.make_mut().map_writable() else {
            return gst::PadProbeReturn::Ok;
        };
        let mut dsp = dsp.lock().unwrap();
        let bad = dsp.nonfinite;
        dsp.process_bytes(map.as_mut_slice());
        let mut warned = warned.lock().unwrap();
        if dsp.nonfinite > bad && warned.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
            tracing::warn!(
                samples = dsp.nonfinite - bad,
                total = dsp.nonfinite,
                "NaN or infinite samples reached Program; sent as silence"
            );
            *warned = Some(Instant::now());
        }
        gst::PadProbeReturn::Ok
    });
}

/// Put `new` between `hear` and `pre` in place of `old`. While the strip runs this happens on
/// an IDLE probe, between two buffers; the chain has no queue, so nothing below is mid-buffer.
/// If the new chain won't link, the strip goes straight through unprocessed.
fn relink_chain(
    bin: &gst::Bin,
    hear: &gst::Element,
    pre: &gst::Element,
    old: Vec<LiveFilter>,
    new: &[LiveFilter],
) -> Result<(), String> {
    let src = hear.static_pad("src").ok_or("no hear output")?;
    let new_elements: Vec<gst::Element> = new.iter().map(|l| l.element.clone()).collect();
    let (bin2, hear2, pre2) = (bin.clone(), hear.clone(), pre.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    let swap = move |src: &gst::Pad| {
        if let Some(peer) = src.peer() {
            let _ = src.unlink(&peer);
        }
        for l in &old {
            let _ = l.element.set_state(gst::State::Null);
            let _ = bin2.remove(&l.element);
        }
        let mut chain = vec![hear2.clone()];
        chain.extend(new_elements.iter().cloned());
        chain.push(pre2.clone());
        let linked = bin2
            .add_many(&new_elements)
            .map_err(|e| e.to_string())
            .and_then(|()| gst::Element::link_many(&chain).map_err(|e| e.to_string()))
            .and_then(|()| {
                new_elements
                    .iter()
                    .try_for_each(|e| e.sync_state_with_parent().map(|_| ()))
                    .map_err(|e| e.to_string())
            });
        if linked.is_err() {
            for e in &new_elements {
                let _ = e.set_state(gst::State::Null);
                let _ = bin2.remove(e);
            }
            if let Some(peer) = src.peer() {
                let _ = src.unlink(&peer);
            }
            let _ = hear2.link(&pre2);
        }
        let _ = tx.send(linked);
    };
    if hear.current_state() < gst::State::Paused && hear.pending_state() < gst::State::Paused {
        swap(&src);
    } else {
        let swap = Mutex::new(Some(swap));
        src.add_probe(gst::PadProbeType::IDLE, move |pad, _| {
            if let Some(f) = swap.lock().unwrap().take() {
                f(pad);
            }
            gst::PadProbeReturn::Remove
        });
    }
    rx.recv_timeout(Duration::from_secs(1))
        .map_err(|_| "the strip didn't come idle to relink".to_string())?
}

/// A noise gate's envelope: open or closed with hysteresis and hold, and a gain that ramps
/// at the attack and release rates so it never clicks.
#[derive(Debug, Default)]
pub struct Gate {
    gain: f32,
    open: bool,
    /// Frames since the level fell below the close threshold.
    quiet_frames: u64,
}

/// Frames per level measurement: 1 ms at 48 kHz.
const GATE_BLOCK: usize = 48;

impl Gate {
    /// Whether it's letting sound through: open, or still fading out after closing.
    pub fn is_open(&self) -> bool {
        self.open || self.gain > 0.0
    }

    /// Gate interleaved stereo F32 in place by `settings` (a noise gate; anything else passes).
    pub fn process(&mut self, bytes: &mut [u8], settings: &AudioFilter) {
        let AudioFilter::NoiseGate {
            open_db,
            close_db,
            attack_ms,
            hold_ms,
            release_ms,
        } = *settings
        else {
            return;
        };
        let open_at = 10f32.powf(open_db / 20.0);
        let close_at = 10f32.powf(close_db.min(open_db) / 20.0);
        let hold = u64::from(hold_ms) * 48;
        let up = 1.0 / (attack_ms.max(1) as f32 * 48.0);
        let down = 1.0 / (release_ms.max(1) as f32 * 48.0);
        let (frames, _) = bytes.as_chunks_mut::<8>();
        for block in frames.chunks_mut(GATE_BLOCK) {
            let level = block
                .iter()
                .flat_map(|f| f.as_chunks::<4>().0)
                .map(|s| f32::from_le_bytes(*s).abs())
                .fold(0.0, f32::max);
            if level >= open_at {
                self.open = true;
                self.quiet_frames = 0;
            } else if level < close_at {
                self.quiet_frames += block.len() as u64;
                if self.quiet_frames >= hold {
                    self.open = false;
                }
            } else {
                self.quiet_frames = 0;
            }
            for frame in block {
                self.gain = if self.open {
                    (self.gain + up).min(1.0)
                } else {
                    (self.gain - down).max(0.0)
                };
                for s in frame.as_chunks_mut::<4>().0 {
                    *s = (f32::from_le_bytes(*s) * self.gain).to_le_bytes();
                }
            }
        }
    }
}

fn peak_db(peak: &Meter) -> f64 {
    let p = peak.lock().unwrap().read(Instant::now());
    if p > 0.0 {
        20.0 * f64::from(p).log10()
    } else {
        f64::NEG_INFINITY
    }
}

/// Whether every byte is zero: exact digital silence. Stops at the first sound, so real audio
/// costs a few bytes; silence costs one pass over a buffer of a few KB.
fn all_zero(bytes: &[u8]) -> bool {
    let (words, rest) = bytes.as_chunks::<8>();
    words.iter().all(|w| u64::from_ne_bytes(*w) == 0) && rest.iter().all(|&b| b == 0)
}

fn record_peak(peak: &Meter, value: f32) {
    peak.lock().unwrap().record(value, Instant::now());
}

/// Meter whatever passes `pad` into `peak`.
fn meter_pad(pad: &gst::Pad, peak: &Meter) {
    let peak = peak.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(buf) = info.buffer()
            && let Ok(map) = buf.map_readable()
        {
            record_peak(&peak, peak_f32(&map));
        }
        gst::PadProbeReturn::Ok
    });
}

/// One strip's chain, from its source's channel to its two taps. Nothing leaves the bin until
/// [`attach`] links the taps to the mixes.
fn strip_description(strip: &Strip, silent: bool) -> String {
    format!(
        "interaudiosrc channel={} ! audioconvert ! audioresample ! {MIX_CAPS} \
         ! identity name=hear silent=true ! tee name=pre allow-not-linked=true \
         ! volume name=vol volume={} mute={silent} ! identity name=meter silent=true \
         ! queue name=delay max-size-time=0 max-size-buffers=0 max-size-bytes=0 min-threshold-time={} \
         ! tee name=post allow-not-linked=true",
        audio_channel(&strip.source),
        strip.volume,
        u64::from(strip.offset_ms) * 1_000_000
    )
}

fn send_pad_name(bus: &str) -> String {
    format!("send-{bus}")
}

/// Tap `tee` (in strip bin `bin`) into `mix` through a leaky queue named `q-{name}`, so the
/// mix it feeds can't hold up the strip, nor the strip's other taps.
fn link(
    bin: &gst::Bin,
    tee: &gst::Element,
    mix: &gst::Element,
    name: &str,
) -> Result<Link, String> {
    let tee_pad = tee
        .request_pad_simple("src_%u")
        .ok_or("the strip's tee has no free output")?;
    // The tee pad is linked last, once everything below it runs: a running tee that pushes
    // into a queue not yet playing gets FLUSHING back, passes it up, and the strip's `delay`
    // queue pauses for good — the strip goes silent on Program until a restart.
    let queue = match gst::ElementFactory::make("queue")
        .name(format!("q-{name}"))
        .property_from_str("leaky", "downstream")
        .property("max-size-buffers", 0u32)
        .property("max-size-bytes", 0u32)
        .property("max-size-time", TAP_QUEUE_NS)
        .build()
    {
        Ok(q) => q,
        Err(e) => {
            tee.release_request_pad(&tee_pad);
            return Err(e.to_string());
        }
    };
    if let Err(e) = bin.add(&queue) {
        tee.release_request_pad(&tee_pad);
        return Err(e.to_string());
    }
    let release_tee = || {
        let _ = queue.set_state(gst::State::Null);
        let _ = bin.remove(&queue);
        tee.release_request_pad(&tee_pad);
    };
    let Some(target) = queue.static_pad("src") else {
        release_tee();
        return Err("queue has no pads".into());
    };
    // The tee forwards serialized queries (allocation, drain) down every branch and waits for
    // each answer. An aggregator holds those until its own thread gets to them, so one slow
    // or stopping mix would stall the strip, and every other tap with it. A tap answers them
    // itself: it carries plain system-memory audio, nothing to negotiate.
    tee_pad.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, |_, info| {
        match info.query().map(|q| q.type_()) {
            Some(gst::QueryType::Allocation | gst::QueryType::Drain) => gst::PadProbeReturn::Drop,
            _ => gst::PadProbeReturn::Ok,
        }
    });
    let ghost = match gst::GhostPad::builder_with_target(&target) {
        Ok(b) => b.name(name).build(),
        Err(e) => {
            release_tee();
            return Err(e.to_string());
        }
    };
    let _ = ghost.set_active(true);
    if let Err(e) = bin.add_pad(&ghost) {
        release_tee();
        return Err(e.to_string());
    }
    let undo_ghost = || {
        let _ = ghost.set_active(false);
        let _ = bin.remove_pad(&ghost);
        release_tee();
    };
    let Some(mix_pad) = mix.request_pad_simple("sink_%u") else {
        undo_ghost();
        return Err("the mix has no free input".into());
    };
    if let Err(e) = ghost.link(&mix_pad) {
        mix.release_request_pad(&mix_pad);
        undo_ghost();
        return Err(format!("won't link: {e}"));
    }
    let started = queue
        .sync_state_with_parent()
        .map_err(|e| format!("won't start: {e}"))
        .and_then(|_| {
            queue
                .static_pad("sink")
                .ok_or_else(|| "queue has no pads".into())
        })
        .and_then(|sink| tee_pad.link(&sink).map_err(|e| e.to_string()));
    if let Err(e) = started {
        let _ = ghost.unlink(&mix_pad);
        mix.release_request_pad(&mix_pad);
        undo_ghost();
        return Err(e);
    }
    Ok(Link {
        tee_pad,
        queue,
        ghost,
        mix_pad,
        mix: mix.clone(),
    })
}

/// Take a tap out of a running strip: cut it at the tee once no buffer is passing, then tear
/// down the rest. The strip and the mix both play on.
fn unlink_running(bin: &gst::Bin, l: Link) {
    let (tx, rx) = std::sync::mpsc::channel();
    l.tee_pad.add_probe(gst::PadProbeType::IDLE, move |pad, _| {
        if let Some(peer) = pad.peer() {
            let _ = pad.unlink(&peer);
        }
        let _ = tx.send(());
        gst::PadProbeReturn::Remove
    });
    if rx.recv_timeout(Duration::from_secs(1)).is_err()
        && let Some(peer) = l.tee_pad.peer()
    {
        // Never idle in time: cut it here instead. A push into an unlinked tee pad is
        // NOT_LINKED, which the tee shrugs off; one into a stopped queue would be FLUSHING,
        // which pauses the strip.
        let _ = l.tee_pad.unlink(&peer);
    }
    l.queue.set_locked_state(true);
    let _ = l.queue.set_state(gst::State::Null);
    let _ = l.ghost.unlink(&l.mix_pad);
    l.mix.release_request_pad(&l.mix_pad);
    let _ = l.ghost.set_active(false);
    let _ = bin.remove_pad(&l.ghost);
    let _ = bin.remove(&l.queue);
    if let Some(tee) = l.tee_pad.parent_element() {
        tee.release_request_pad(&l.tee_pad);
    }
}

/// Unhook a tap from its mix once the strip's bin has stopped.
fn unlink_stopped(l: Link) {
    let _ = l.ghost.unlink(&l.mix_pad);
    l.mix.release_request_pad(&l.mix_pad);
}

/// Build a strip's bin, add it to the running pipeline and link it into Program and the buses
/// it sends to.
fn attach(mix: &gst::Element, buses: &[BusEntry], e: &Entry) -> Result<LiveStrip, String> {
    let source = &e.strip.source;
    let pipeline = mix
        .parent()
        .and_downcast::<gst::Bin>()
        .ok_or("the mixer isn't in a pipeline")?;
    let bin = gst::parse::bin_from_description(&strip_description(&e.strip, e.silent()), false)
        .map_err(|err| format!("audio strip `{source}`: {err}"))?;
    bin.set_property("name", format!("strip-{source}"));
    let get = |n: &str| {
        bin.by_name(n)
            .ok_or_else(|| format!("audio strip `{source}` has no {n}"))
    };
    let (vol, delay, meter, hear) = (get("vol")?, get("delay")?, get("meter")?, get("hear")?);
    let (pre, post) = (get("pre")?, get("post")?);
    // Signal before volume and mute: a muted mic still counts as heard.
    *e.heard.lock().unwrap() = Instant::now();
    if let Some(src) = hear.static_pad("src") {
        let heard = e.heard.clone();
        src.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buf) = info.buffer()
                && let Ok(map) = buf.map_readable()
                && !all_zero(&map)
            {
                *heard.lock().unwrap() = Instant::now();
            }
            gst::PadProbeReturn::Ok
        });
    }
    if let Some(src) = meter.static_pad("src") {
        meter_pad(&src, &e.peak);
        let level = e.level.clone();
        src.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buf) = info.buffer()
                && let Ok(map) = buf.map_readable()
            {
                *level.lock().unwrap() = (peak_f32(&map), Instant::now());
            }
            gst::PadProbeReturn::Ok
        });
    }
    // After the filters, before volume and mute: a muted mic still shows what it hears, for
    // the talk-while-muted warning (#874). Program still gets the muted strip silent.
    if let Some(sink) = vol.static_pad("sink") {
        let pre_fader = e.pre_fader.clone();
        sink.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buf) = info.buffer()
                && let Ok(map) = buf.map_readable()
            {
                let p = peak_f32(&map);
                let mut held = pre_fader.lock().unwrap();
                *held = held.max(p);
            }
            gst::PadProbeReturn::Ok
        });
    }
    // Ducking moves with the fader: Program and post-fader sends duck, pre-fader ones don't.
    if let Some(src) = vol.static_pad("src") {
        duck_pad(&src, &e.duck);
    }
    pipeline
        .add(&bin)
        .map_err(|err| format!("audio strip `{source}`: {err}"))?;
    let program = match link(&bin, &post, mix, "program") {
        Ok(l) => l,
        Err(err) => {
            let _ = pipeline.remove(&bin);
            return Err(format!("audio strip `{source}`: {err}"));
        }
    };
    // A strip in the headphones only plays silence into Program: the pad keeps its place in
    // the mix, so switching back is instant and nothing relinks.
    let on = e.to_program.clone();
    program
        .tee_pad
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if !on.load(std::sync::atomic::Ordering::Relaxed)
                && let Some(buf) = info.buffer_mut()
                && let Ok(mut map) = buf.make_mut().map_writable()
            {
                map.as_mut_slice().fill(0);
            }
            gst::PadProbeReturn::Ok
        });
    let (chain, dropped) = build_chain(&e.strip.filters);
    if let Err(err) = relink_chain(&bin, &hear, &pre, Vec::new(), &chain) {
        let _ = pipeline.remove(&bin);
        return Err(format!("audio strip `{source}`: {err}"));
    }
    let mut live = LiveStrip {
        bin,
        hear,
        chain,
        dropped,
        vol,
        delay,
        pre,
        post,
        program,
        sends: BTreeMap::new(),
    };
    for (bus, &point) in &e.strip.sends {
        let Some(lb) = buses
            .iter()
            .find(|b| &b.id == bus)
            .and_then(|b| b.live.as_ref())
        else {
            continue;
        };
        match link(&live.bin, live.tee(point), &lb.mix, &send_pad_name(bus)) {
            Ok(l) => {
                live.sends.insert(bus.clone(), l);
            }
            Err(err) => {
                detach(live);
                return Err(format!("audio strip `{source}` → bus `{bus}`: {err}"));
            }
        }
    }
    if let Err(err) = live.bin.sync_state_with_parent() {
        detach(live);
        return Err(format!("audio strip `{source}` won't start: {err}"));
    }
    Ok(live)
}

/// Take a strip out of the running mixes. The rest play on.
fn detach(live: LiveStrip) {
    // Stop its threads first, so nothing pushes into a pad that's going away.
    let _ = live.bin.set_state(gst::State::Null);
    unlink_stopped(live.program);
    for (_, l) in live.sends {
        unlink_stopped(l);
    }
    if let Some(pipeline) = live.bin.parent().and_downcast::<gst::Bin>() {
        let _ = pipeline.remove(&live.bin);
    }
}

/// Start a bus's mix in the running pipeline: its own `audiomixer` with a silent live source
/// for a clock, out to the bus's channel.
fn attach_bus(
    pipeline: &gst::Bin,
    id: &str,
    peak: &Meter,
    gain: &Arc<Mutex<f32>>,
    cue: &Arc<Mutex<Cue>>,
) -> Result<LiveBus, String> {
    let err = |e: &dyn std::fmt::Display| format!("bus `{id}`: {e}");
    let caps: gst::Caps = MIX_CAPS.parse().map_err(|e| err(&e))?;
    let make = |factory: &str| {
        gst::ElementFactory::make(factory)
            .name(format!("bus-{id}-{factory}"))
            .build()
            .map_err(|e| err(&e))
    };
    let silence = make("audiotestsrc")?;
    silence.set_property("is-live", true);
    silence.set_property_from_str("wave", "silence");
    let silence_caps = gst::ElementFactory::make("capsfilter")
        .name(format!("bus-{id}-silence-caps"))
        .property("caps", &caps)
        .build()
        .map_err(|e| err(&e))?;
    let mix = make("audiomixer")?;
    // A bus joins a pipeline that's already running. Started at running time zero, its mixer
    // begins far behind the clock and can count the sends' buffers as late and drop them:
    // the bus stays silent. It starts at its first buffer instead, with a little room for
    // sends that come through a queue to arrive.
    mix.set_property_from_str("start-time-selection", "first");
    mix.set_property("latency", BUS_LATENCY_NS);
    let mix_caps = make("capsfilter")?;
    mix_caps.set_property("caps", &caps);
    let meter = make("identity")?;
    meter.set_property("silent", true);
    let sink = make("interaudiosink")?;
    sink.set_property("sync", false);
    // Never waits to preroll. A sink that does, added to the running pipeline, takes the
    // whole pipeline out of PLAYING until it prerolls; when it does (or when it's removed
    // first), the pipeline sets every element back to PLAYING from its own thread. That
    // races whatever is being torn down: a bus or a send set to NULL comes back to PLAYING
    // and is disposed with its threads still running.
    sink.set_property("async", false);
    sink.set_property("channel", bus_channel(id));
    let elements = vec![
        silence,
        silence_caps,
        mix.clone(),
        mix_caps.clone(),
        meter.clone(),
        sink,
    ];
    pipeline.add_many(&elements).map_err(|e| err(&e))?;
    let live = LiveBus { mix, elements };
    let linked = gst::Element::link_many(&live.elements[..2])
        .and_then(|()| gst::Element::link_many(&live.elements[1..]));
    if let Err(e) = linked {
        detach_bus(live);
        return Err(err(&e));
    }
    // The master level, as a probe rather than an element: the bus's chain stays the same
    // shape as Program's. It ramps across a buffer when the level changes, so no clicks.
    // A cue (#874) is mixed in first, so the bus's level and mute apply to it too.
    if let Some(src) = mix_caps.static_pad("src") {
        let target = gain.clone();
        let cue = cue.clone();
        let current = Mutex::new(1.0f32);
        src.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let to = *target.lock().unwrap();
            let mut from = current.lock().unwrap();
            let mut cue = cue.lock().unwrap();
            if *from == 1.0 && to == 1.0 && !cue.playing() {
                return gst::PadProbeReturn::Ok;
            }
            if let Some(buf) = info.buffer_mut()
                && let Ok(mut map) = buf.make_mut().map_writable()
            {
                cue.mix_into(map.as_mut_slice());
                ramp_gain(map.as_mut_slice(), *from, to);
            }
            *from = to;
            gst::PadProbeReturn::Ok
        });
    }
    if let Some(src) = meter.static_pad("src") {
        meter_pad(&src, peak);
    }
    for el in live.elements.iter().rev() {
        if let Err(e) = el.sync_state_with_parent() {
            detach_bus(live);
            return Err(err(&e));
        }
    }
    Ok(live)
}

/// Stop a bus's mix and take it out of the pipeline. Its strips' sends must be gone first.
fn detach_bus(live: LiveBus) {
    for el in &live.elements {
        // Locked, so no state change of the pipeline's can start it again before it's out.
        el.set_locked_state(true);
        let _ = el.set_state(gst::State::Null);
    }
    if let Some(pipeline) = live.mix.parent().and_downcast::<gst::Bin>() {
        let _ = pipeline.remove_many(&live.elements);
    }
}

/// The pipeline that plays bus `bus_id` to output `device`: a PipeWire node name on Linux, a
/// CoreAudio device's unique ID on macOS. Run on its own, so a device that's unplugged fails
/// this pipeline (and it retries) while the mixer never notices.
pub fn bus_output(bus_id: &str, device: &str) -> PipelineUnit {
    PipelineUnit::new(
        bus_output_description(bus_id, device),
        Duration::from_secs(2),
    )
}

/// [`bus_output`]'s pipeline.
pub fn bus_output_description(bus_id: &str, device: &str) -> String {
    let device = device.replace(['"', '\\'], "");
    let sink = match crate::elements::Os::CURRENT {
        // Never moved to another output when this one goes: the headphones' mix must not
        // end up on the room speakers, where the mic hears it.
        crate::elements::Os::Linux => format!(
            "pipewiresink target-object=\"{device}\" \
             stream-properties=\"props,node.dont-reconnect=true,node.dont-fallback=true\""
        ),
        crate::elements::Os::MacOs => format!("osxaudiosink unique-id=\"{device}\""),
        crate::elements::Os::Windows => format!("wasapi2sink device=\"{device}\""),
    };
    format!(
        "interaudiosrc channel={} ! audioconvert ! audioresample ! identity name=cw-tap silent=true ! {sink}",
        bus_channel(bus_id)
    )
}

pub struct MixerUnit {
    control: Arc<MixerControl>,
    inner: Option<PipelineUnit>,
}

impl MixerUnit {
    pub fn new(control: Arc<MixerControl>) -> Self {
        Self {
            control,
            inner: None,
        }
    }

    /// An element of the running mixer's pipeline, by name: `cw-tap` is Program's output, for
    /// tests that measure it without a listener in between.
    pub fn element(&self, name: &str) -> Option<gst::Element> {
        self.inner.as_ref()?.element(name)
    }

    /// Program's mix itself, without buses, strips or readers: those join once it runs, the
    /// same way they join later. Each reader's channel is a branch of the `program` tee
    /// ([`crate::program_tap`]); the fakesink keeps the mix running the same with none.
    pub fn description(&self) -> String {
        format!(
            "audiomixer name=mix ! {MIX_CAPS} ! identity name=master silent=true ! identity name=cw-tap silent=true \
             ! tee name=program allow-not-linked=true ! fakesink sync=false async=false \
             audiotestsrc is-live=true wave=silence ! {MIX_CAPS} ! mix. "
        )
    }
}

/// Peak of an interleaved F32 buffer, |x| over all channels.
pub fn peak_f32(bytes: &[u8]) -> f32 {
    let (samples, _) = bytes.as_chunks::<4>();
    samples
        .iter()
        .map(|s| f32::from_le_bytes(*s).abs())
        .fold(0.0, f32::max)
}

impl Unit for MixerUnit {
    fn start(&mut self) -> Result<(), String> {
        let mut inner = PipelineUnit::new(self.description(), Duration::from_secs(2));
        inner.start()?;
        let mix = inner.element("mix").ok_or("the mixer has no audiomixer")?;
        let master = inner
            .element("master")
            .and_then(|m| m.static_pad("src"))
            .ok_or("the mixer has no master section")?;
        // A fresh run: nothing of the last one left in the delay line or the meters.
        self.control.program.lock().unwrap().reset();
        program_pad(&master, &self.control.program);
        let pipeline = mix
            .parent()
            .and_downcast::<gst::Bin>()
            .ok_or("the mixer isn't in a pipeline")?;
        let mut guard = self.control.state.lock().unwrap();
        let state = &mut *guard;
        let mut failed = None;
        for b in &mut state.buses {
            match attach_bus(&pipeline, &b.id, &b.peak, &b.gain, &b.cue) {
                Ok(live) => {
                    b.live = Some(live);
                    b.apply();
                }
                Err(err) => {
                    failed = Some(err);
                    break;
                }
            }
        }
        if failed.is_none() {
            for i in 0..state.entries.len() {
                match attach(&mix, &state.buses, &state.entries[i]) {
                    Ok(live) => state.entries[i].live = Some(live),
                    Err(err) => {
                        failed = Some(err);
                        break;
                    }
                }
            }
        }
        if let Some(err) = failed {
            state.entries.iter_mut().for_each(|e| e.live = None);
            state.buses.iter_mut().for_each(|b| b.live = None);
            drop(guard);
            inner.stop();
            return Err(err);
        }
        state.mix = Some(mix);
        drop(guard);
        if let Some(tee) = inner.element("program") {
            crate::program_tap::mixer_started(&tee);
        }
        self.inner = Some(inner);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(tee) = self.element("program") {
            crate::program_tap::mixer_stopping(&tee);
        }
        let mut state = self.control.state.lock().unwrap();
        state.mix = None;
        for e in &mut state.entries {
            e.live = None;
        }
        for b in &mut state.buses {
            b.live = None;
        }
        drop(state);
        if let Some(mut inner) = self.inner.take() {
            inner.stop();
        }
    }

    fn health(&mut self) -> UnitHealth {
        match &mut self.inner {
            Some(inner) => inner.health(),
            None => UnitHealth::Failed("not running".into()),
        }
    }

    /// How late audio reaches the encoders (#615): [`crate::inter_audio::metrics`].
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        let strips = self.control.status().into_iter().map(|s| s.strip.source);
        crate::inter_audio::metrics(strips, self.element("mix").as_ref())
    }
}

impl Drop for MixerUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cue's samples, `chunk` frames at a time, from silence.
    fn cue_samples(cue: &mut Cue, frames: usize, chunk: usize) -> Vec<f32> {
        let mut out = Vec::new();
        let mut left = frames;
        while left > 0 {
            let n = left.min(chunk);
            let mut bytes = vec![0u8; n * 8];
            cue.mix_into(&mut bytes);
            out.extend(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes(*c)),
            );
            left -= n;
        }
        out
    }

    #[test]
    fn the_cue_is_two_tones_that_end_quietly() {
        let mut cue = Cue::default();
        assert!(!cue.playing());
        assert_eq!(
            cue_samples(&mut cue, 480, 480),
            vec![0.0; 960],
            "silent until started"
        );
        cue.start();
        let total = Cue::frames() as usize;
        assert_eq!(total, 17_280, "0.36 s");
        // In odd-sized buffers, so it carries on across them.
        let s = cue_samples(&mut cue, total + 1_000, 941);
        assert!(!cue.playing(), "over after its length");
        let left: Vec<f32> = s.iter().step_by(2).copied().collect();
        assert_eq!(
            left,
            s.iter().skip(1).step_by(2).copied().collect::<Vec<_>>(),
            "both ears"
        );
        let peak = |a: usize, b: usize| left[a..b].iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(
            (0.19..=0.2).contains(&peak(0, 5_760)),
            "first tone: {}",
            peak(0, 5_760)
        );
        assert_eq!(peak(5_760, 9_600), 0.0, "a gap between them");
        assert!((0.19..=0.2).contains(&peak(9_600, total)), "second tone");
        assert_eq!(peak(total, left.len()), 0.0, "then nothing");
        // No clicks: each tone starts and ends near zero, and no step is bigger than a sine
        // at 880 Hz can make.
        assert!(left[0].abs() < 0.001 && left[5_759].abs() < 0.01);
        let max_step = left
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0f32, f32::max);
        assert!(max_step < 0.03, "{max_step}");
    }

    #[test]
    fn the_cue_adds_to_what_the_bus_carries_and_starts_over_when_cued_again() {
        let mut cue = Cue::default();
        cue.start();
        let mut bytes: Vec<u8> = [0.5f32; 2 * 480]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        cue.mix_into(&mut bytes);
        let s: Vec<f32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect();
        assert!(
            s.iter().all(|&v| (0.3..=0.7).contains(&v)),
            "the music stays under it"
        );
        assert!(s.iter().any(|&v| v != 0.5));
        cue.start();
        let again = cue_samples(&mut cue, 480, 480);
        cue = Cue::default();
        cue.start();
        assert_eq!(again, cue_samples(&mut cue, 480, 480), "from the top");
    }

    #[test]
    fn replacing_strips_keeps_the_settings_of_strips_that_stay() {
        let ctl = MixerControl::new(vec![Strip::new("mic"), Strip::new("music")]);
        ctl.set("mic", Some(0.5), Some(true), Some(80)).unwrap();
        ctl.replace_strips(vec![Strip::new("bars-tone"), Strip::new("mic")])
            .unwrap();
        let s: Vec<_> = ctl.status().into_iter().map(|s| s.strip).collect();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].source, "bars-tone");
        assert_eq!((s[1].volume, s[1].mute, s[1].offset_ms), (0.5, true, 80));
        assert!(
            ctl.set("music", Some(1.0), None, None).is_err(),
            "music is gone"
        );
    }

    #[test]
    fn the_mix_has_a_silent_clock_and_strips_join_it() {
        let d = MixerUnit::new(Arc::new(MixerControl::new(vec![Strip::new("mic")]))).description();
        assert!(
            d.starts_with("audiomixer name=mix ! audio/x-raw,format=F32LE"),
            "{d}"
        );
        assert!(
            d.contains("tee name=program allow-not-linked=true ! fakesink sync=false async=false"),
            "readers' channels join the tee; the sink never holds the pipeline for preroll: {d}"
        );
        assert!(
            !d.contains("interaudiosink"),
            "no shared Program channel (#619): {d}"
        );
        assert!(d.contains("audiotestsrc is-live=true wave=silence"), "{d}");
        assert!(
            !d.contains("interaudiosrc"),
            "strips join once it runs: {d}"
        );

        let mut mic = Strip::new("mic");
        mic.offset_ms = 120;
        mic.volume = 0.5;
        let d = strip_description(&mic, false);
        assert!(d.starts_with("interaudiosrc channel=cw-audio-mic"), "{d}");
        assert!(d.contains("volume name=vol volume=0.5 mute=false"), "{d}");
        assert!(d.contains("queue name=delay max-size-time=0 max-size-buffers=0 max-size-bytes=0 min-threshold-time=120000000"), "{d}");
        // Pre-fader taps before the volume, post-fader after the delay.
        let (pre, vol, post) = (
            d.find("tee name=pre").unwrap(),
            d.find("volume name=vol").unwrap(),
            d.find("tee name=post").unwrap(),
        );
        assert!(pre < vol && vol < post, "{d}");
        assert!(d.ends_with("tee name=post allow-not-linked=true"), "{d}");
    }

    #[test]
    fn a_strip_off_program_is_silent_but_keeps_its_own_mute() {
        let ctl = MixerControl::new(vec![
            Strip::new("mic"),
            Strip::new("music").with_volume(0.3),
        ]);
        ctl.set_on_air(&[("music", false), ("ghost", true)]);
        assert_eq!(ctl.on_air("music"), Some(false));
        let state = ctl.state.lock().unwrap();
        assert!(!state.entries[0].silent());
        assert!(state.entries[1].silent());
        assert!(
            !state.entries[1].strip.mute,
            "the operator's mute is untouched"
        );
        drop(state);
        ctl.set_on_air(&[("music", true)]);
        assert!(!ctl.state.lock().unwrap().entries[1].silent());
    }

    #[test]
    fn replacing_strips_keeps_whether_a_strip_is_on_program() {
        let ctl = MixerControl::new(vec![Strip::new("mic")]);
        ctl.set_on_air(&[("mic", false)]);
        ctl.replace_strips(vec![Strip::new("mic"), Strip::new("music")])
            .unwrap();
        assert_eq!(ctl.on_air("mic"), Some(false));
        assert_eq!(ctl.on_air("music"), Some(true));
    }

    #[test]
    fn settings_clamp_and_unknown_strips_error() {
        let ctl = MixerControl::new(vec![Strip::new("mic")]);
        let s = ctl.set("mic", Some(9.0), Some(true), Some(5000)).unwrap();
        assert_eq!((s.volume, s.mute, s.offset_ms), (4.0, true, 2000));
        let s = ctl.set("mic", None, Some(false), None).unwrap();
        assert_eq!((s.volume, s.mute), (4.0, false), "unset fields are kept");
        assert!(ctl.set("ghost", Some(1.0), None, None).is_err());
    }

    #[test]
    fn sends_follow_buses_and_keep_the_operators_choices() {
        let ctl = MixerControl::new(vec![Strip::new("mic"), Strip::new("music")]).with_buses(vec![
            BusSpec::new("phones").with_send("music", SendPoint::Post),
        ]);
        let sends = |src: &str| {
            ctl.status()
                .into_iter()
                .find(|s| s.strip.source == src)
                .unwrap()
                .strip
                .sends
        };
        assert_eq!(sends("music").get("phones"), Some(&SendPoint::Post));
        assert!(sends("mic").is_empty(), "only the strips the bus names");

        // The operator's change stays when the same bus comes back from the config.
        ctl.set_send("mic", "phones", Some(SendPoint::Pre)).unwrap();
        ctl.set_send("music", "phones", None).unwrap();
        ctl.replace_buses(vec![
            BusSpec::new("phones").with_send("music", SendPoint::Post),
            BusSpec::new("guest").with_send("mic", SendPoint::Post),
        ])
        .unwrap();
        assert_eq!(sends("mic").get("phones"), Some(&SendPoint::Pre));
        assert_eq!(sends("mic").get("guest"), Some(&SendPoint::Post));
        assert!(sends("music").is_empty());

        // A bus that goes takes its sends with it; unknown buses and strips are errors.
        ctl.replace_buses(vec![BusSpec::new("guest")]).unwrap();
        assert!(!sends("mic").contains_key("phones"));
        assert!(
            ctl.set_send("mic", "phones", Some(SendPoint::Post))
                .is_err()
        );
        assert!(
            ctl.set_send("ghost", "guest", Some(SendPoint::Post))
                .is_err()
        );
        assert!(
            ctl.set_send("mic", "program", None).is_err(),
            "Program isn't optional"
        );

        // A new strip keeps only sends to buses that exist.
        ctl.replace_strips(vec![
            Strip::new("mic"),
            Strip::new("alerts")
                .with_send("guest", SendPoint::Pre)
                .with_send("nowhere", SendPoint::Post),
        ])
        .unwrap();
        assert_eq!(sends("alerts").len(), 1);
        let ids: Vec<_> = ctl.buses().into_iter().map(|b| b.id).collect();
        assert_eq!(ids, ["guest"]);
        assert_eq!(ctl.buses()[0].peak_db, f64::NEG_INFINITY);
    }

    #[test]
    fn a_bus_plays_to_its_device_and_never_falls_back() {
        let d = bus_output_description("phones", "alsa_output.usb-EarPods\"");
        assert!(
            d.starts_with("interaudiosrc channel=cw-bus-phones ! "),
            "{d}"
        );
        assert!(d.contains("identity name=cw-tap"), "{d}");
        match crate::elements::Os::CURRENT {
            crate::elements::Os::Linux => {
                assert!(
                    d.contains(r#"pipewiresink target-object="alsa_output.usb-EarPods""#),
                    "quotes stripped: {d}"
                );
                assert!(d.contains("node.dont-fallback=true"), "{d}");
            }
            crate::elements::Os::MacOs => assert!(d.contains("osxaudiosink unique-id="), "{d}"),
            crate::elements::Os::Windows => assert!(d.contains("wasapi2sink"), "{d}"),
        }
    }

    #[test]
    fn ducking_drops_at_the_attack_holds_and_comes_back_at_the_release() {
        let mut d = Ducking::new(&["mic"]);
        (d.amount_db, d.attack_ms, d.hold_ms, d.release_ms) = (12.0, 100, 500, 800);
        let mut env = Ducker::default();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // Talking: down 12 dB over 100 ms, in 10 ms steps, never past the amount.
        for i in 0..5 {
            env.step(Some(&d), true, at(i * 10), 0.01);
        }
        assert!((env.gain_db - -6.0).abs() < 1e-9, "{}", env.gain_db);
        for i in 5..20 {
            env.step(Some(&d), true, at(i * 10), 0.01);
        }
        assert_eq!(env.gain_db, -12.0);
        // Quiet from 200 ms: held until 690 ms, then up at 12 dB per 800 ms.
        for i in 20..69 {
            env.step(Some(&d), false, at(i * 10), 0.01);
        }
        assert_eq!(env.gain_db, -12.0, "held");
        for i in 69..109 {
            env.step(Some(&d), false, at(i * 10), 0.01);
        }
        assert!((env.gain_db - -6.0).abs() < 0.2, "{}", env.gain_db);
        for i in 109..160 {
            env.step(Some(&d), false, at(i * 10), 0.01);
        }
        assert_eq!(env.gain_db, 0.0, "back at the fader level");
    }

    #[test]
    fn ducking_turned_off_ramps_back_rather_than_jumping() {
        let d = Ducking::new(&["mic"]);
        let mut env = Ducker::default();
        let now = Instant::now();
        env.step(Some(&d), true, now, 1.0);
        assert_eq!(env.gain_db, -12.0);
        let off = Ducking {
            enabled: false,
            ..d.clone()
        };
        let (from, to) = env.step(Some(&off), true, now, 0.1);
        assert!(
            from < to && to < 1.0,
            "{from} → {to}: on its way up, not there yet"
        );
        env.step(Some(&off), true, now, 1.0);
        assert_eq!(env.gain_db, 0.0);
        let (from, to) = env.step(None, false, now, 0.01);
        assert_eq!((from, to), (1.0, 1.0), "untouched");
    }

    #[test]
    fn a_ramp_moves_every_frame_a_little() {
        let mut buf: Vec<u8> = std::iter::repeat_n(1.0f32, 8)
            .flat_map(|v| v.to_le_bytes())
            .collect();
        ramp_gain(&mut buf, 1.0, 0.5);
        let v: Vec<f32> = buf
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        assert_eq!(v[0], v[1], "both channels of a frame");
        assert!(v.windows(2).all(|w| w[1] <= w[0]));
        assert_eq!(v[7], 0.5);
    }

    #[test]
    fn ducking_follows_its_triggers_and_toggles() {
        let ctl = MixerControl::new(vec![
            Strip::new("mic"),
            Strip::new("music").with_ducking(Ducking::new(&["mic", "guest"])),
        ]);
        assert_eq!(
            ctl.state.lock().unwrap().entries[1]
                .duck
                .lock()
                .unwrap()
                .triggers
                .len(),
            1
        );
        ctl.replace_strips(vec![
            Strip::new("mic"),
            Strip::new("music"),
            Strip::new("guest"),
        ])
        .unwrap();
        let state = ctl.state.lock().unwrap();
        assert_eq!(
            state.entries[1].duck.lock().unwrap().triggers.len(),
            2,
            "the guest joined"
        );
        drop(state);
        assert!(
            !ctl.toggle_ducking("music", None)
                .unwrap()
                .ducking
                .unwrap()
                .enabled
        );
        assert!(
            ctl.toggle_ducking("music", Some(true))
                .unwrap()
                .ducking
                .unwrap()
                .enabled
        );
        assert!(ctl.toggle_ducking("mic", None).is_err(), "nothing set up");
        ctl.set_ducking("music", None).unwrap();
        assert!(
            ctl.state.lock().unwrap().entries[1]
                .duck
                .lock()
                .unwrap()
                .triggers
                .is_empty()
        );
    }

    fn stereo(level: f32, frames: usize) -> Vec<u8> {
        std::iter::repeat_n(level, frames * 2)
            .flat_map(|v| v.to_le_bytes())
            .collect()
    }

    #[test]
    fn the_gate_opens_on_voice_holds_and_fades_out() {
        let settings = AudioFilter::NoiseGate {
            open_db: -30.0,
            close_db: -40.0,
            attack_ms: 5,
            hold_ms: 100,
            release_ms: 50,
        };
        let mut g = Gate::default();
        // Room noise at -50 dBFS: stays shut.
        let mut b = stereo(0.003, 4800);
        g.process(&mut b, &settings);
        assert_eq!(peak_f32(&b), 0.0, "closed from the start");
        assert!(!g.is_open());
        // Talking at -20: open within the attack.
        let mut b = stereo(0.1, 480);
        g.process(&mut b, &settings);
        assert!((peak_f32(&b) - 0.1).abs() < 1e-6, "{}", peak_f32(&b));
        assert!(g.is_open());
        // Between the thresholds: stays open (hysteresis), however long.
        let mut b = stereo(0.02, 9600);
        g.process(&mut b, &settings);
        assert!((peak_f32(&b[b.len() - 8..]) - 0.02).abs() < 1e-6);
        // Quiet: held 100 ms, then gone within the release.
        let mut b = stereo(0.003, 9600);
        g.process(&mut b, &settings);
        let at = |ms: usize| peak_f32(&b[ms * 48 * 8..(ms * 48 + 1) * 8]);
        assert!((at(90) - 0.003).abs() < 1e-6, "held: {}", at(90));
        assert!(at(130) < 0.003 && at(130) > 0.0, "fading: {}", at(130));
        assert_eq!(at(98), 0.003);
        assert_eq!(at(160), 0.0, "shut");
        assert!(!g.is_open(), "reads closed once it's faded out");
    }

    #[test]
    fn a_strip_that_isnt_running_has_no_gate_reading() {
        let gate = AudioFilter::NoiseGate {
            open_db: -30.0,
            close_db: -40.0,
            attack_ms: 5,
            hold_ms: 100,
            release_ms: 50,
        };
        let ctl = MixerControl::new(vec![Strip::new("mic").with_filters(vec![gate])]);
        assert_eq!(ctl.status()[0].gate_open, None);
    }

    #[test]
    fn exact_zero_is_silence_and_anything_else_is_signal() {
        assert!(all_zero(&[0; 3843]));
        assert!(all_zero(&[]));
        let mut b = vec![0u8; 3843];
        b[3842] = 1; // in the tail past the last whole word
        assert!(!all_zero(&b));
        b[3842] = 0;
        b[17] = 0x80; // -0.0 as f32 is a sign bit, not silence's zero bytes: counts as signal
        assert!(!all_zero(&b));
    }

    #[test]
    fn a_strip_that_isnt_running_has_no_silence_figure() {
        let ctl = MixerControl::new(vec![Strip::new("mic")]);
        assert_eq!(ctl.status()[0].silent_for, None);
    }

    #[test]
    fn peaks_report_in_dbfs_and_expire() {
        let ctl = MixerControl::new(vec![Strip::new("mic")]);
        assert_eq!(ctl.status()[0].peak_db, f64::NEG_INFINITY);
        record_peak(&ctl.state.lock().unwrap().entries[0].peak, 0.5);
        let db = ctl.status()[0].peak_db;
        assert!((db - -6.02).abs() < 0.01, "{db}");
        let buf: Vec<u8> = [0.25f32, -0.75, 0.1]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(peak_f32(&buf), 0.75);
    }

    #[test]
    fn a_steady_level_reads_steady_and_silence_reads_silent() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut m = PeakHold::new();
        m.start = t0;
        assert_eq!(m.read(t0), 0.0, "nothing heard yet");
        // A tone whose buffer peaks wobble a little, a buffer every 10 ms, read in between
        // and right across every window's edge.
        for i in 0..200u64 {
            m.record(if i % 2 == 0 { 0.2 } else { 0.1999 }, ms(i * 10));
            for late in [1, 5, 9] {
                let r = m.read(ms(i * 10 + late));
                assert!(r >= 0.1999, "at {} ms: {r}", i * 10 + late);
            }
        }
        // Buffers come in bursts under load: 30 ms apart, still steady.
        for i in 0..40u64 {
            let at = 2000 + i * 30;
            m.record(0.2, ms(at));
            assert!(m.read(ms(at + 29)) >= 0.2, "at {} ms", at + 29);
        }
        // Silence that keeps coming: gone within two windows.
        for i in 0..70u64 {
            m.record(0.0, ms(3200 + i * 10));
        }
        assert_eq!(m.read(ms(3200 + 69 * 10 + 1)), 0.0);
        // A strip that stops sending reads silent a window after its last buffer.
        let mut m = PeakHold::new();
        m.start = t0;
        m.record(0.5, ms(10));
        assert_eq!(m.read(ms(200)), 0.5);
        assert_eq!(m.read(ms(311)), 0.0);
    }
}
