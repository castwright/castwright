// SPDX-License-Identifier: AGPL-3.0-or-later
//! The audio mixer: one stereo mix of every audio source, with per-strip volume, mute and sync
//! offset, and peak meters for the control page.
//!
//! Each strip reads its source's inter-pipeline channel (`interaudiosrc`), which plays silence
//! while the source is down — so a dead mic is a silent strip, never a stalled mix. A silent
//! live source keeps the mix clock running with no strips at all. The mix goes out on
//! [`PROGRAM_AUDIO_CHANNEL`](crate::PROGRAM_AUDIO_CHANNEL) for the encoders. No processing by
//! default: the hardware mix is the source of truth.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::prelude::*;

use crate::pipeline::PipelineUnit;
use crate::{MIX_CAPS, PROGRAM_AUDIO_CHANNEL, audio_channel};

/// One strip's settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Strip {
    pub source: String,
    /// Linear gain, 0.0 – 4.0 (1.0 = unchanged).
    pub volume: f64,
    pub mute: bool,
    /// Delay this strip by this much to line it up with the picture. 0 – 2000 ms.
    pub offset_ms: u32,
}

impl Strip {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            volume: 1.0,
            mute: false,
            offset_ms: 0,
        }
    }

    /// Starting at `volume` (clamped like [`MixerControl::set`]).
    pub fn with_volume(mut self, volume: f64) -> Self {
        self.volume = volume.clamp(0.0, MAX_VOLUME);
        self
    }
}

/// A strip's settings plus its current peak, for the API.
#[derive(Debug, Clone, PartialEq)]
pub struct StripStatus {
    pub strip: Strip,
    /// Peak level over the last ~300 ms, dBFS (-inf when silent or down).
    pub peak_db: f64,
    /// How long its source has sent nothing but exact digital zero, before volume and mute;
    /// `None` while the strip isn't running. A real mic's noise floor is never exact zero, so
    /// this growing on a live mic means its signal is gone (#423).
    pub silent_for: Option<Duration>,
}

const MAX_VOLUME: f64 = 4.0;
const MAX_OFFSET_MS: u32 = 2000;
const PEAK_WINDOW: Duration = Duration::from_millis(300);

/// A strip while the mixer runs: its own bin, linked to a request pad on the `audiomixer`, so
/// strips join and leave a running mix without touching the others.
struct LiveStrip {
    bin: gst::Bin,
    pad: gst::Pad,
    vol: gst::Element,
    delay: gst::Element,
}

struct Entry {
    strip: Strip,
    /// Whether its source is on program. A strip off program is silent whatever its own mute
    /// says; the API's `mute` stays the operator's.
    on_air: bool,
    /// Peak over the current window, written by the strip's meter probe.
    peak: Arc<Mutex<(f32, Instant)>>,
    /// When the strip last heard a sample that wasn't exact zero (or attached, if never).
    heard: Arc<Mutex<Instant>>,
    live: Option<LiveStrip>,
}

impl Entry {
    fn new(strip: Strip) -> Self {
        Self {
            strip,
            on_air: true,
            peak: Arc::new(Mutex::new((0.0, Instant::now()))),
            heard: Arc::new(Mutex::new(Instant::now())),
            live: None,
        }
    }

    fn silent(&self) -> bool {
        self.strip.mute || !self.on_air
    }

    /// Push the settings into the running strip, if it runs.
    fn apply(&self) {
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

#[derive(Default)]
struct State {
    entries: Vec<Entry>,
    /// The running pipeline's `audiomixer`, while it runs.
    mix: Option<gst::Element>,
}

/// Shared between the mixer and the API. Settings survive mixer restarts.
pub struct MixerControl {
    state: Mutex<State>,
}

impl MixerControl {
    pub fn new(strips: Vec<Strip>) -> Self {
        Self {
            state: Mutex::new(State {
                entries: strips.into_iter().map(Entry::new).collect(),
                mix: None,
            }),
        }
    }

    /// A new set of strips. A strip for a source that already had one keeps the operator's
    /// volume, mute and offset. While the mixer runs, new strips join the mix and gone ones
    /// leave it; the strips that stay play on untouched, so an edit on air doesn't drop the
    /// stream's sound.
    pub fn replace_strips(&self, strips: Vec<Strip>) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        let mut old = std::mem::take(&mut state.entries);
        let mut entries = Vec::with_capacity(strips.len());
        for s in strips {
            match old.iter().position(|o| o.strip.source == s.source) {
                Some(i) => entries.push(old.remove(i)),
                None => entries.push(Entry::new(s)),
            }
        }
        let mut errors = Vec::new();
        if let Some(mix) = state.mix.clone() {
            for gone in old {
                if let Some(live) = gone.live {
                    detach(&mix, live);
                }
            }
            for e in entries.iter_mut().filter(|e| e.live.is_none()) {
                match attach(&mix, e) {
                    Ok(live) => e.live = Some(live),
                    Err(err) => errors.push(err),
                }
            }
        }
        state.entries = entries;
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
            .map(|e| {
                let (p, at) = *e.peak.lock().unwrap();
                let p = if at.elapsed() > PEAK_WINDOW { 0.0 } else { p };
                StripStatus {
                    silent_for: e.live.as_ref().map(|_| e.heard.lock().unwrap().elapsed()),
                    strip: e.strip.clone(),
                    peak_db: if p > 0.0 {
                        20.0 * f64::from(p).log10()
                    } else {
                        f64::NEG_INFINITY
                    },
                }
            })
            .collect()
    }
}

/// Whether every byte is zero: exact digital silence. Stops at the first sound, so real audio
/// costs a few bytes; silence costs one pass over a buffer of a few KB.
fn all_zero(bytes: &[u8]) -> bool {
    let (words, rest) = bytes.as_chunks::<8>();
    words.iter().all(|w| u64::from_ne_bytes(*w) == 0) && rest.iter().all(|&b| b == 0)
}

fn record_peak(peak: &Mutex<(f32, Instant)>, value: f32) {
    let mut p = peak.lock().unwrap();
    if p.1.elapsed() > PEAK_WINDOW || value > p.0 {
        *p = (value, Instant::now());
    }
}

/// One strip's chain, from its source's channel to the mixer's input.
fn strip_description(strip: &Strip, silent: bool) -> String {
    format!(
        "interaudiosrc channel={} ! audioconvert ! audioresample ! {MIX_CAPS} \
         ! identity name=hear silent=true ! volume name=vol volume={} mute={silent} ! identity name=meter silent=true \
         ! queue name=delay max-size-time=0 max-size-buffers=0 max-size-bytes=0 min-threshold-time={}",
        audio_channel(&strip.source),
        strip.volume,
        u64::from(strip.offset_ms) * 1_000_000
    )
}

/// Build a strip's bin, add it to the running pipeline and link it into the mix.
fn attach(mix: &gst::Element, e: &Entry) -> Result<LiveStrip, String> {
    let source = &e.strip.source;
    let pipeline = mix
        .parent()
        .and_downcast::<gst::Bin>()
        .ok_or("the mixer isn't in a pipeline")?;
    let bin = gst::parse::bin_from_description(&strip_description(&e.strip, e.silent()), true)
        .map_err(|err| format!("audio strip `{source}`: {err}"))?;
    bin.set_property("name", format!("strip-{source}"));
    let get = |n: &str| {
        bin.by_name(n)
            .ok_or_else(|| format!("audio strip `{source}` has no {n}"))
    };
    let (vol, delay, meter, hear) = (get("vol")?, get("delay")?, get("meter")?, get("hear")?);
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
        let peak = e.peak.clone();
        src.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buf) = info.buffer()
                && let Ok(map) = buf.map_readable()
            {
                record_peak(&peak, peak_f32(&map));
            }
            gst::PadProbeReturn::Ok
        });
    }
    let out = bin
        .static_pad("src")
        .ok_or_else(|| format!("audio strip `{source}` has no output"))?;
    pipeline
        .add(&bin)
        .map_err(|err| format!("audio strip `{source}`: {err}"))?;
    let Some(pad) = mix.request_pad_simple("sink_%u") else {
        let _ = pipeline.remove(&bin);
        return Err("the mixer has no free input".into());
    };
    let live = LiveStrip {
        bin,
        pad,
        vol,
        delay,
    };
    if let Err(err) = out.link(&live.pad) {
        detach(mix, live);
        return Err(format!("audio strip `{source}` won't link: {err}"));
    }
    if let Err(err) = live.bin.sync_state_with_parent() {
        detach(mix, live);
        return Err(format!("audio strip `{source}` won't start: {err}"));
    }
    Ok(live)
}

/// Take a strip out of the running mix. The rest play on.
fn detach(mix: &gst::Element, live: LiveStrip) {
    // Stop its threads first, so nothing pushes into a pad that's going away.
    let _ = live.bin.set_state(gst::State::Null);
    if let Some(out) = live.bin.static_pad("src") {
        let _ = out.unlink(&live.pad);
    }
    mix.release_request_pad(&live.pad);
    if let Some(pipeline) = live.bin.parent().and_downcast::<gst::Bin>() {
        let _ = pipeline.remove(&live.bin);
    }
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

    /// The mix itself, without strips: those join once it runs, the same way they join later.
    pub fn description(&self) -> String {
        format!(
            "audiomixer name=mix ! {MIX_CAPS} ! identity name=cw-tap silent=true ! interaudiosink sync=false channel={PROGRAM_AUDIO_CHANNEL} \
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
        let mut state = self.control.state.lock().unwrap();
        for i in 0..state.entries.len() {
            match attach(&mix, &state.entries[i]) {
                Ok(live) => state.entries[i].live = Some(live),
                Err(err) => {
                    state.entries.iter_mut().for_each(|e| e.live = None);
                    drop(state);
                    inner.stop();
                    return Err(err);
                }
            }
        }
        state.mix = Some(mix);
        drop(state);
        self.inner = Some(inner);
        Ok(())
    }

    fn stop(&mut self) {
        let mut state = self.control.state.lock().unwrap();
        state.mix = None;
        for e in &mut state.entries {
            e.live = None;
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
}

impl Drop for MixerUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            d.contains("interaudiosink sync=false channel=cw-program-audio"),
            "unsynced: {d}"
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
}
