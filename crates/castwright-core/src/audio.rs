// SPDX-License-Identifier: AGPL-3.0-or-later
//! Mix buses (#479): Program plus named buses, each its own mix of the same strips.
//!
//! Program is built in: every strip feeds it, post-fader, and it's the only bus the encoders
//! hear. A `[[bus]]` adds another mix — headphones, a guest send — fed by per-strip sends and
//! played to an output device, or to nothing.
//!
//! ```toml
//! [[bus]]
//! id = "phones"
//! name = "Headphones"
//! device = "alsa_output.usb-Apple_EarPods-00.analog-stereo"
//! sends = { music = "post", alerts = "pre" }
//! ```
//!
//! `device` is the output to play to: a PipeWire node name on Linux, a CoreAudio device's
//! unique ID on macOS. Without one the bus mixes and meters but plays nowhere.
//!
//! Per-strip processing lives in `[audio]`, keyed by source id. Ducking (#483) drops a strip
//! under one or more trigger strips — the music under the mic:
//!
//! ```toml
//! [audio.ducking.music]
//! triggers = ["mic"]
//! amount_db = 12      # how far it drops
//! threshold_db = -40  # the trigger's level that counts as talking
//! attack_ms = 100
//! hold_ms = 500
//! release_ms = 800
//! ```
//!
//! The monitor (#480) is a built-in bus for headphones. Each strip's monitor mode is the same
//! three states as OBS — `off` (on stream only, the default), `monitor-only` and
//! `monitor-and-output` — and maps onto its Program and monitor sends:
//!
//! ```toml
//! [audio.monitor]
//! device = "alsa_output.usb-Apple_EarPods-00.analog-stereo"
//! volume = 0.8
//! modes = { music = "monitor-and-output", alerts = "monitor-and-output" }
//! ```
//!
//! Mic processing (#482) is an ordered filter chain on a strip, off unless set: the noise
//! gate closes the mic between sentences, noise suppression (RNNoise) takes out fans. It sits
//! before the strip's volume, so meters, sends and ducking triggers all hear it processed.
//! `filters_off` keeps filters with their settings, the same as video filters.
//!
//! ```toml
//! [audio.filters]
//! mic = [
//!   { type = "noise-suppression" },
//!   { type = "noise-gate", open_db = -38, close_db = -45 },
//! ]
//! ```

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::model::Id;

/// The built-in bus every strip feeds and the encoders hear. No `[[bus]]` may take its id.
pub const PROGRAM_BUS: &str = "program";

/// The built-in bus for headphones (#480), set up in `[audio.monitor]`. No `[[bus]]` may take
/// its id either.
pub const MONITOR_BUS: &str = "monitor";

/// A named mix beside Program.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bus {
    pub id: Id,
    pub name: String,
    /// The output device it plays to. None: it plays nowhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Which strips feed it, by source id, and where on the strip they're taken.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sends: BTreeMap<Id, SendPoint>,
    /// The rig profiles this belongs to. Empty: every profile (shared).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<Id>,
    #[serde(flatten)]
    pub extra: toml::Table,
}

impl Bus {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: Id::new(id),
            name: name.into(),
            device: None,
            sends: BTreeMap::new(),
            profiles: Vec::new(),
            extra: toml::Table::new(),
        }
    }
}

/// Where a send leaves its strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SendPoint {
    /// Before the strip's volume and mute: the fader doesn't move it.
    Pre,
    /// After volume, mute and sync offset: what Program gets from the strip.
    Post,
}

/// Per-strip audio settings, by source id.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioConfig {
    /// Strips that drop under others, by the ducked strip's source id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ducking: BTreeMap<Id, Ducking>,
    /// Each strip's filter chain, in order, by source id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub filters: BTreeMap<Id, Vec<AudioFilter>>,
    /// Filters switched off, kept with their settings.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub filters_off: BTreeMap<Id, Vec<AudioFilter>>,
    /// The headphones bus.
    #[serde(default, skip_serializing_if = "Monitor::is_default")]
    pub monitor: Monitor,
    #[serde(flatten)]
    pub extra: toml::Table,
}

/// The monitor bus: where it plays, how loud, and which strips are in it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    /// The output device (as for a `[[bus]]`). None: it plays nowhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Master level, linear, 0 – 4.
    #[serde(default = "unit")]
    pub volume: f64,
    #[serde(default)]
    pub mute: bool,
    /// Each strip's monitor mode, by source id. Not named: `off`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub modes: BTreeMap<Id, MonitorMode>,
}

impl Default for Monitor {
    fn default() -> Self {
        Self {
            device: None,
            volume: 1.0,
            mute: false,
            modes: BTreeMap::new(),
        }
    }
}

impl Monitor {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

fn unit() -> f64 {
    1.0
}

/// Whether a strip is heard in the headphones, on stream, or both.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MonitorMode {
    /// On stream only. The mic lives here: hearing yourself late is worse than not at all.
    #[default]
    Off,
    /// In the headphones, not on stream.
    MonitorOnly,
    /// Both, at the same balance.
    MonitorAndOutput,
}

impl AudioConfig {
    pub fn is_empty(&self) -> bool {
        self.ducking.is_empty()
            && self.filters.is_empty()
            && self.filters_off.is_empty()
            && self.monitor.is_default()
            && self.extra.is_empty()
    }
}

/// One filter on a strip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum AudioFilter {
    /// Silence between sentences: opens above `open_db`, closes once below `close_db` for
    /// `hold_ms`, fading out over `release_ms`.
    NoiseGate {
        #[serde(default = "gate_open_db")]
        open_db: f32,
        #[serde(default = "gate_close_db")]
        close_db: f32,
        #[serde(default = "gate_attack_ms")]
        attack_ms: u32,
        #[serde(default = "gate_hold_ms")]
        hold_ms: u32,
        #[serde(default = "gate_release_ms")]
        release_ms: u32,
    },
    /// RNNoise: steady noise (fans, a fume extractor) out of a voice. Below
    /// `voice_threshold` (0 – 1) of voice likelihood it also mutes; 0 never does.
    NoiseSuppression {
        #[serde(default)]
        voice_threshold: f32,
    },
}

fn gate_open_db() -> f32 {
    -40.0
}
fn gate_close_db() -> f32 {
    -48.0
}
fn gate_attack_ms() -> u32 {
    5
}
fn gate_hold_ms() -> u32 {
    250
}
fn gate_release_ms() -> u32 {
    150
}

impl AudioFilter {
    /// The default gate.
    pub fn gate() -> Self {
        Self::NoiseGate {
            open_db: gate_open_db(),
            close_db: gate_close_db(),
            attack_ms: gate_attack_ms(),
            hold_ms: gate_hold_ms(),
            release_ms: gate_release_ms(),
        }
    }

    /// Its `type`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NoiseGate { .. } => "noise-gate",
            Self::NoiseSuppression { .. } => "noise-suppression",
        }
    }

    /// Every audio filter kind, with its settings, defaults and ranges.
    pub fn kinds() -> Vec<crate::model::FilterKind> {
        use crate::model::{FilterKind, FilterParam as P};
        vec![
            FilterKind {
                kind: "noise-gate",
                about: "Mute the strip between sentences. Opens above open_db, closes below close_db after hold_ms.",
                params: vec![
                    P::number("open_db", gate_open_db(), -80.0, 0.0),
                    P::number("close_db", gate_close_db(), -80.0, 0.0),
                    P::number("attack_ms", gate_attack_ms() as f32, 0.0, 500.0),
                    P::number("hold_ms", gate_hold_ms() as f32, 0.0, 5000.0),
                    P::number("release_ms", gate_release_ms() as f32, 0.0, 5000.0),
                ],
            },
            FilterKind {
                kind: "noise-suppression",
                about: "RNNoise: take steady noise out of a voice. voice_threshold above 0 also mutes what isn't voice.",
                params: vec![P::number("voice_threshold", 0.0, 0.0, 1.0)],
            },
        ]
    }

    /// What's wrong with its settings, if anything.
    fn problem(&self) -> Option<String> {
        match *self {
            Self::NoiseGate {
                open_db,
                close_db,
                attack_ms,
                hold_ms,
                release_ms,
            } => {
                if !(-80.0..=0.0).contains(&open_db) || !(-80.0..=0.0).contains(&close_db) {
                    Some("noise-gate open_db and close_db are -80 to 0".into())
                } else if close_db > open_db {
                    Some("noise-gate close_db can't be above open_db".into())
                } else if attack_ms > 500 || hold_ms > 5000 || release_ms > 5000 {
                    Some("noise-gate attack_ms is 0–500, hold_ms and release_ms 0–5000".into())
                } else {
                    None
                }
            }
            Self::NoiseSuppression { voice_threshold } => (!(0.0..=1.0).contains(&voice_threshold))
                .then(|| "noise-suppression voice_threshold is 0 to 1".into()),
        }
    }
}

/// A strip that drops while any of its triggers is above the threshold, and comes back once
/// they've been quiet for `hold_ms`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ducking {
    /// The strips whose sound ducks this one: a mic, a guest.
    pub triggers: Vec<Id>,
    /// Off keeps the settings and leaves the strip at its fader level.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// How far it drops, dB (positive). 0 – 60.
    #[serde(default = "default_amount_db")]
    pub amount_db: f64,
    /// A trigger louder than this, in dBFS as metered, counts as talking. -80 – 0.
    #[serde(default = "default_threshold_db")]
    pub threshold_db: f64,
    /// How long the full drop takes. 1 – 2000 ms.
    #[serde(default = "default_attack_ms")]
    pub attack_ms: u32,
    /// How long the triggers stay quiet before it comes back. 0 – 10 000 ms.
    #[serde(default = "default_hold_ms")]
    pub hold_ms: u32,
    /// How long the full way back takes. 1 – 10 000 ms.
    #[serde(default = "default_release_ms")]
    pub release_ms: u32,
}

impl Ducking {
    pub fn new(triggers: &[&str]) -> Self {
        Self {
            triggers: triggers.iter().map(|t| Id::new(*t)).collect(),
            enabled: true,
            amount_db: default_amount_db(),
            threshold_db: default_threshold_db(),
            attack_ms: default_attack_ms(),
            hold_ms: default_hold_ms(),
            release_ms: default_release_ms(),
        }
    }

    /// The same, with every number in its range.
    pub fn clamped(mut self) -> Self {
        self.amount_db = self.amount_db.clamp(0.0, 60.0);
        self.threshold_db = self.threshold_db.clamp(-80.0, 0.0);
        self.attack_ms = self.attack_ms.clamp(1, 2000);
        self.hold_ms = self.hold_ms.min(10_000);
        self.release_ms = self.release_ms.clamp(1, 10_000);
        self
    }
}

fn yes() -> bool {
    true
}
fn default_amount_db() -> f64 {
    12.0
}
fn default_threshold_db() -> f64 {
    -40.0
}
fn default_attack_ms() -> u32 {
    100
}
fn default_hold_ms() -> u32 {
    500
}
fn default_release_ms() -> u32 {
    800
}

/// What's wrong with `[audio]`, given the config's source ids.
pub fn audio_problems(audio: &AudioConfig, sources: &[&Id]) -> Vec<String> {
    let mut out = Vec::new();
    for strip in audio.monitor.modes.keys() {
        if !sources.contains(&strip) {
            out.push(format!("audio.monitor.modes: there's no source `{strip}`"));
        }
    }
    if !(0.0..=4.0).contains(&audio.monitor.volume) {
        out.push("audio.monitor.volume is 0 to 4".into());
    }
    if audio
        .monitor
        .device
        .as_deref()
        .is_some_and(|d| d.trim().is_empty())
    {
        out.push("audio.monitor has an empty device; leave `device` out to play nowhere".into());
    }
    for (strip, chain) in audio.filters.iter().chain(&audio.filters_off) {
        if !sources.contains(&strip) {
            out.push(format!(
                "audio.filters.{strip}: there's no source `{strip}`"
            ));
        }
        for f in chain {
            if let Some(p) = f.problem() {
                out.push(format!("audio.filters.{strip}: {p}"));
            }
        }
    }
    for (strip, d) in &audio.ducking {
        if !sources.contains(&strip) {
            out.push(format!(
                "audio.ducking.{strip}: there's no source `{strip}`"
            ));
        }
        if d.triggers.is_empty() {
            out.push(format!("audio.ducking.{strip} has no triggers"));
        }
        for t in &d.triggers {
            if t == strip {
                out.push(format!("audio.ducking.{strip} can't trigger itself"));
            } else if !sources.contains(&t) {
                out.push(format!(
                    "audio.ducking.{strip}: there's no trigger source `{t}`"
                ));
            }
        }
        if *d != d.clone().clamped() {
            out.push(format!(
                "audio.ducking.{strip}: amount_db 0–60, threshold_db -80–0, attack_ms 1–2000, \
                 hold_ms 0–10000, release_ms 1–10000"
            ));
        }
    }
    out
}

/// What's wrong with the `[[bus]]` tables, in plain words.
pub fn problems(buses: &[Bus]) -> Vec<String> {
    let mut out = Vec::new();
    for b in buses {
        if b.id.as_str() == PROGRAM_BUS || b.id.as_str() == MONITOR_BUS {
            out.push(format!(
                "bus `{}` is built in; give the `[[bus]]` another id",
                b.id
            ));
        }
        if b.device.as_deref().is_some_and(|d| d.trim().is_empty()) {
            out.push(format!(
                "bus `{}` has an empty device; leave `device` out to play nowhere",
                b.id
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bus_reads_and_writes_back() {
        let toml = r#"
id = "phones"
name = "Headphones"
device = "alsa_output.usb-EarPods"
sends = { music = "post", alerts = "pre" }
"#;
        let b: Bus = toml::from_str(toml).unwrap();
        assert_eq!(b.sends[&Id::new("music")], SendPoint::Post);
        assert_eq!(b.sends[&Id::new("alerts")], SendPoint::Pre);
        assert_eq!(b.device.as_deref(), Some("alsa_output.usb-EarPods"));
        assert!(b.extra.is_empty(), "{:?}", b.extra);
        let back: Bus = toml::from_str(&toml::to_string(&b).unwrap()).unwrap();
        assert_eq!(back, b);
    }

    #[test]
    fn ducking_has_defaults_and_names_its_problems() {
        let a: AudioConfig = toml::from_str(
            "[ducking.music]\ntriggers = [\"mic\"]\n[ducking.alerts]\ntriggers = [\"alerts\", \"ghost\"]\nattack_ms = 0\n",
        )
        .unwrap();
        let d = &a.ducking[&Id::new("music")];
        assert_eq!(*d, Ducking::new(&["mic"]));
        assert!(d.enabled);
        let (mic, music, alerts) = (Id::new("mic"), Id::new("music"), Id::new("alerts"));
        let p = audio_problems(&a, &[&mic, &music, &alerts]);
        assert_eq!(p.len(), 3, "{p:?}");
        assert!(p.iter().any(|p| p.contains("trigger itself")));
        assert!(p.iter().any(|p| p.contains("`ghost`")));
        let back: AudioConfig = toml::from_str(&toml::to_string(&a).unwrap()).unwrap();
        assert_eq!(back, a);
    }

    #[test]
    fn filters_read_with_defaults_and_check_their_ranges() {
        let a: AudioConfig = toml::from_str(
            "[filters]\nmic = [{ type = \"noise-suppression\" }, { type = \"noise-gate\", open_db = -38 }]\n\
             [filters_off]\nmic = [{ type = \"noise-gate\", open_db = -30, close_db = -20 }]\n",
        )
        .unwrap();
        let chain = &a.filters[&Id::new("mic")];
        assert_eq!(
            chain[0],
            AudioFilter::NoiseSuppression {
                voice_threshold: 0.0
            }
        );
        assert!(
            matches!(chain[1], AudioFilter::NoiseGate { open_db, close_db, .. } if open_db == -38.0 && close_db == -48.0)
        );
        let mic = Id::new("mic");
        let p = audio_problems(&a, &[&mic]);
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("close_db can't be above"), "{p:?}");
        let back: AudioConfig = toml::from_str(&toml::to_string(&a).unwrap()).unwrap();
        assert_eq!(back, a);
        let kinds: Vec<_> = AudioFilter::kinds().iter().map(|k| k.kind).collect();
        assert_eq!(kinds, [AudioFilter::gate().kind(), "noise-suppression"]);
    }

    #[test]
    fn the_monitor_reads_with_modes_and_defaults() {
        let a: AudioConfig = toml::from_str(
            "[monitor]\ndevice = \"phones\"\nmodes = { music = \"monitor-and-output\", tone = \"monitor-only\" }\n",
        )
        .unwrap();
        assert_eq!(a.monitor.volume, 1.0);
        assert_eq!(a.monitor.modes[&Id::new("tone")], MonitorMode::MonitorOnly);
        let music = Id::new("music");
        let p = audio_problems(&a, &[&music]);
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(AudioConfig::default().is_empty());
        assert_eq!(problems(&[Bus::new("monitor", "Mine")]).len(), 1);
    }

    #[test]
    fn program_is_taken_and_devices_cant_be_blank() {
        let mut b = Bus::new("program", "Program");
        b.device = Some(" ".into());
        let p = problems(&[b]);
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(problems(&[Bus::new("phones", "Headphones")]).is_empty());
    }
}
