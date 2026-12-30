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
//! muted_talking_cue = true  # a short sound here when you talk into a muted mic (#874)
//! ```
//!
//! The guest send (#484) is a built-in bus for co-streams: a mix-minus for a guest on Discord.
//! It carries only the strips its `sends` name — the mic and the music, say — never the guest's
//! own strip, so they don't hear themselves back on a delay. It has its own level and mute.
//! On Linux the engine plays it into a PipeWire virtual mic, "Castwright guest", made while the
//! bus is set up and removed when it goes; elsewhere it mixes and meters but plays nowhere.
//!
//! ```toml
//! [audio.guest]
//! volume = 1.0
//! sends = { mic = "post", music = "post" }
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
//!   { type = "compressor", threshold_db = -24, ratio = 4 },
//! ]
//! ```
//!
//! Program's master section (#609) sits after the mix and before the encoders: a master gain,
//! an optional slow loudness control toward a target (EBU R128 / BS.1770), and a true-peak
//! limiter. All off by default; the limiter comes on by itself once gain or loudness is on.
//!
//! ```toml
//! [audio.program]
//! gain_db = 12
//! loudness = true      # ride the gain toward target_lufs
//! target_lufs = -14
//! ```

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::model::Id;

/// The built-in bus every strip feeds and the encoders hear. No `[[bus]]` may take its id.
pub const PROGRAM_BUS: &str = "program";

/// The built-in bus for headphones (#480), set up in `[audio.monitor]`. No `[[bus]]` may take
/// its id either.
pub const MONITOR_BUS: &str = "monitor";

/// The key the API's `audio.meters` push keeps the buses, the monitor, the guest send,
/// Program and each strip's ducking and gate under, beside the strips' peaks (keyed by source
/// id). No source may take it as its id.
pub const METERS_MIX_KEY: &str = "@mix";

/// The built-in guest send (#484), set up in `[audio.guest]`. No `[[bus]]` may take its id.
pub const GUEST_BUS: &str = "guest";

/// The PipeWire node a guest's call app (Discord) picks as its mic: the guest send's output.
pub const GUEST_SOURCE_NODE: &str = "castwright-guest";

/// The PipeWire sink the engine plays the guest send into; its loopback is the mic above.
pub const GUEST_SINK_NODE: &str = "castwright-guest-send";

/// What people see for [`GUEST_SOURCE_NODE`] in Discord's input list.
pub const GUEST_SOURCE_NAME: &str = "Castwright guest";

/// The words a `pipewire-audio` source's failure carries when a wireless receiver is plugged
/// in but its transmitter is gone (castwright#611): the engine shows that strip's input as
/// `lost`, not just down.
pub const LOST_TRANSMITTER: &str = "it lost its transmitter";

/// The words a `pipewire-audio` source's failure carries when its device has vanished: the
/// node is gone from PipeWire (castwright#466). With [`RECEIVER_UNPLUGGED`] and
/// [`LOST_TRANSMITTER`], what makes a strip's mic lost (castwright#611): see [`input_gone`].
pub const INPUT_GONE: &str = "its input isn't there";

/// The words for a DJI receiver that's been pulled from USB.
pub const RECEIVER_UNPLUGGED: &str = "the DJI receiver isn't plugged in";

/// Whether a `pipewire-audio` source's failure means its mic is gone (a transmitter lost, a
/// receiver pulled, a device vanished), not some other fault. Never a guess from silence:
/// only what the system says about the device.
pub fn input_gone(reason: &str) -> bool {
    [LOST_TRANSMITTER, RECEIVER_UNPLUGGED, INPUT_GONE]
        .iter()
        .any(|w| reason.contains(w))
}

/// A named mix beside Program.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bus {
    pub id: Id,
    pub name: String,
    /// The output device it plays to. None: it plays nowhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Master level, linear, 0 – 4.
    #[serde(default = "unit", skip_serializing_if = "is_unit")]
    pub volume: f64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mute: bool,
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
            volume: 1.0,
            mute: false,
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
    /// Program's master section: gain, loudness and the limiter.
    #[serde(default, skip_serializing_if = "ProgramAudio::is_default")]
    pub program: ProgramAudio,
    /// The guest send (#484). None: there's no guest bus and no virtual mic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest: Option<Guest>,
    /// Warning when someone talks into a muted strip (#874), by source id: `true`, `false` or
    /// tuned. A strip not named is watched if it's a mic; see [`crate::muted_talking`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub talk_while_muted: BTreeMap<Id, crate::muted_talking::TalkWhileMuted>,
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
    /// A short sound in the headphones when "Mic muted: you're talking" goes up (#874). Off
    /// unless set. Only the headphones hear it, and not while they're muted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub muted_talking_cue: bool,
}

impl Default for Monitor {
    fn default() -> Self {
        Self {
            device: None,
            volume: 1.0,
            mute: false,
            modes: BTreeMap::new(),
            muted_talking_cue: false,
        }
    }
}

impl Monitor {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The guest send: a mix-minus for a co-stream guest (#484). Which strips are in it, how loud,
/// and mute. A strip it doesn't name is left out — the guest's own strip above all.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Guest {
    /// Master level, linear, 0 – 4.
    #[serde(default = "unit")]
    pub volume: f64,
    #[serde(default)]
    pub mute: bool,
    /// Which strips feed it, by source id, and where on the strip they're taken.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sends: BTreeMap<Id, SendPoint>,
}

impl Default for Guest {
    fn default() -> Self {
        Self {
            volume: 1.0,
            mute: false,
            sends: BTreeMap::new(),
        }
    }
}

/// Program's master section (#609), after the mix and before the encoders: gain, then the
/// loudness control, then the true-peak limiter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgramAudio {
    /// Master gain, dB. -30 – +30.
    #[serde(default)]
    pub gain_db: f64,
    /// Ride a slow automatic gain toward `target_lufs`.
    #[serde(default)]
    pub loudness: bool,
    /// The loudness it aims for, LUFS. -30 – -5. YouTube and Twitch normalize to -14.
    #[serde(default = "target_lufs")]
    pub target_lufs: f64,
    /// The most the loudness control adds, dB. 0 – 30.
    #[serde(default = "max_boost_db")]
    pub max_boost_db: f64,
    /// Below this momentary loudness, LUFS, the program counts as silence and the loudness
    /// control holds its gain. -80 – -20. (Its estimate is gated the R128 way besides.)
    #[serde(default = "gate_lufs")]
    pub gate_lufs: f64,
    /// The loudness control's time constant going up, seconds; it comes down four times as
    /// fast. 1 – 120.
    #[serde(default = "speed_s")]
    pub speed_s: f64,
    /// The true-peak limiter. Unset: on while gain or loudness is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limiter: Option<bool>,
    /// The limiter's ceiling, dBTP. -12 – 0.
    #[serde(default = "ceiling_dbtp")]
    pub ceiling_dbtp: f64,
}

impl Default for ProgramAudio {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            loudness: false,
            target_lufs: target_lufs(),
            max_boost_db: max_boost_db(),
            gate_lufs: gate_lufs(),
            speed_s: speed_s(),
            limiter: None,
            ceiling_dbtp: ceiling_dbtp(),
        }
    }
}

impl ProgramAudio {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether the limiter runs: as set, else while gain or loudness is on.
    pub fn limiter_on(&self) -> bool {
        self.limiter.unwrap_or(self.gain_db != 0.0 || self.loudness)
    }

    /// The same, with every number in its range.
    pub fn clamped(mut self) -> Self {
        self.gain_db = finite_or(self.gain_db, 0.0).clamp(-30.0, 30.0);
        self.target_lufs = finite_or(self.target_lufs, target_lufs()).clamp(-30.0, -5.0);
        self.max_boost_db = finite_or(self.max_boost_db, max_boost_db()).clamp(0.0, 30.0);
        self.gate_lufs = finite_or(self.gate_lufs, gate_lufs()).clamp(-80.0, -20.0);
        self.speed_s = finite_or(self.speed_s, speed_s()).clamp(1.0, 120.0);
        self.ceiling_dbtp = finite_or(self.ceiling_dbtp, ceiling_dbtp()).clamp(-12.0, 0.0);
        self
    }
}

fn finite_or(v: f64, or: f64) -> f64 {
    if v.is_finite() { v } else { or }
}
fn target_lufs() -> f64 {
    -14.0
}
fn max_boost_db() -> f64 {
    20.0
}
fn gate_lufs() -> f64 {
    -60.0
}
fn speed_s() -> f64 {
    20.0
}
fn ceiling_dbtp() -> f64 {
    -1.0
}

fn is_unit(v: &f64) -> bool {
    (v - 1.0).abs() < 1e-9
}

fn is_false(v: &bool) -> bool {
    !v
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
            && self.program.is_default()
            && self.guest.is_none()
            && self.talk_while_muted.is_empty()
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
    /// Evens a voice out: above `threshold_db` the level rises only 1/`ratio` as fast,
    /// reaching that over `attack_ms` and letting go over `release_ms`; `makeup_db` adds back.
    Compressor {
        #[serde(default = "comp_threshold_db")]
        threshold_db: f32,
        #[serde(default = "comp_ratio")]
        ratio: f32,
        #[serde(default = "comp_attack_ms")]
        attack_ms: u32,
        #[serde(default = "comp_release_ms")]
        release_ms: u32,
        #[serde(default)]
        makeup_db: f32,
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
fn comp_threshold_db() -> f32 {
    -20.0
}
fn comp_ratio() -> f32 {
    4.0
}
fn comp_attack_ms() -> u32 {
    10
}
fn comp_release_ms() -> u32 {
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

    /// The default compressor.
    pub fn compressor() -> Self {
        Self::Compressor {
            threshold_db: comp_threshold_db(),
            ratio: comp_ratio(),
            attack_ms: comp_attack_ms(),
            release_ms: comp_release_ms(),
            makeup_db: 0.0,
        }
    }

    /// Its `type`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NoiseGate { .. } => "noise-gate",
            Self::NoiseSuppression { .. } => "noise-suppression",
            Self::Compressor { .. } => "compressor",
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
            FilterKind {
                kind: "compressor",
                about: "Even a voice out. Above threshold_db the level rises 1/ratio as fast; makeup_db adds back.",
                params: vec![
                    P::number("threshold_db", comp_threshold_db(), -60.0, 0.0),
                    P::number("ratio", comp_ratio(), 1.0, 20.0),
                    P::number("attack_ms", comp_attack_ms() as f32, 1.0, 500.0),
                    P::number("release_ms", comp_release_ms() as f32, 20.0, 5000.0),
                    P::number("makeup_db", 0.0, 0.0, 30.0),
                ],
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
            Self::Compressor {
                threshold_db,
                ratio,
                attack_ms,
                release_ms,
                makeup_db,
            } => (!(-60.0..=0.0).contains(&threshold_db)
                || !(1.0..=20.0).contains(&ratio)
                || !(1..=500).contains(&attack_ms)
                || !(20..=5000).contains(&release_ms)
                || !(0.0..=30.0).contains(&makeup_db))
            .then(|| {
                "compressor threshold_db is -60–0, ratio 1–20, attack_ms 1–500, \
                 release_ms 20–5000, makeup_db 0–30"
                    .into()
            }),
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
    if let Some(g) = &audio.guest {
        for strip in g.sends.keys() {
            if !sources.contains(&strip) {
                out.push(format!("audio.guest.sends: there's no source `{strip}`"));
            }
        }
        if !(0.0..=4.0).contains(&g.volume) {
            out.push("audio.guest.volume is 0 to 4".into());
        }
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
    if audio.program != audio.program.clone().clamped() {
        out.push(
            "audio.program: gain_db -30–30, target_lufs -30 – -5, max_boost_db 0–30, \
             gate_lufs -80 – -20, speed_s 1–120, ceiling_dbtp -12–0"
                .into(),
        );
    }
    for (strip, t) in &audio.talk_while_muted {
        if !sources.contains(&strip) {
            out.push(format!(
                "audio.talk_while_muted.{strip}: there's no source `{strip}`"
            ));
        }
        if let Some(p) = t.problem() {
            out.push(format!("audio.talk_while_muted.{strip}: {p}"));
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
        if [PROGRAM_BUS, MONITOR_BUS, GUEST_BUS].contains(&b.id.as_str()) {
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
        assert_eq!(
            kinds,
            [
                AudioFilter::gate().kind(),
                "noise-suppression",
                AudioFilter::compressor().kind()
            ]
        );
    }

    #[test]
    fn a_compressor_reads_with_defaults_and_checks_its_ranges() {
        let a: AudioConfig = toml::from_str(
            "[filters]\nmic = [{ type = \"compressor\", threshold_db = -24 }, { type = \"compressor\", ratio = 0.5 }]\n",
        )
        .unwrap();
        let chain = &a.filters[&Id::new("mic")];
        assert!(
            matches!(chain[0], AudioFilter::Compressor { threshold_db, ratio, attack_ms, release_ms, makeup_db }
                if threshold_db == -24.0 && ratio == 4.0 && attack_ms == 10 && release_ms == 150 && makeup_db == 0.0)
        );
        let mic = Id::new("mic");
        let p = audio_problems(&a, &[&mic]);
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("ratio 1–20"), "{p:?}");
        let back: AudioConfig = toml::from_str(&toml::to_string(&a).unwrap()).unwrap();
        assert_eq!(back, a);
    }

    #[test]
    fn program_reads_with_defaults_and_the_limiter_follows_gain_and_loudness() {
        let a: AudioConfig = toml::from_str("[program]\ngain_db = 12\n").unwrap();
        let p = &a.program;
        assert_eq!(
            (p.target_lufs, p.max_boost_db, p.gate_lufs, p.ceiling_dbtp),
            (-14.0, 20.0, -60.0, -1.0)
        );
        assert!(p.limiter_on(), "gain on: the limiter comes with it");
        assert!(!ProgramAudio::default().limiter_on(), "all off by default");
        let loud = ProgramAudio {
            loudness: true,
            ..Default::default()
        };
        assert!(loud.limiter_on());
        let forced_off = ProgramAudio {
            limiter: Some(false),
            ..loud
        };
        assert!(!forced_off.limiter_on());
        assert!(!a.is_empty());
        assert!(audio_problems(&a, &[]).is_empty());
        let back: AudioConfig = toml::from_str(&toml::to_string(&a).unwrap()).unwrap();
        assert_eq!(back, a);
        let wild: AudioConfig = toml::from_str("[program]\ngain_db = 50\n").unwrap();
        assert_eq!(audio_problems(&wild, &[]).len(), 1);
        assert_eq!(wild.program.clamped().gain_db, 30.0);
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

    #[test]
    fn the_guest_send_reads_with_defaults_and_names_its_problems() {
        let a: AudioConfig = toml::from_str(
            "[guest]\nsends = { mic = \"post\", music = \"pre\", ghost = \"post\" }\n",
        )
        .unwrap();
        let g = a.guest.as_ref().unwrap();
        assert_eq!((g.volume, g.mute), (1.0, false));
        assert_eq!(g.sends[&Id::new("music")], SendPoint::Pre);
        assert!(!a.is_empty());
        let (mic, music, discord) = (Id::new("mic"), Id::new("music"), Id::new("discord"));
        let p = audio_problems(&a, &[&mic, &music, &discord]);
        assert_eq!(p, ["audio.guest.sends: there's no source `ghost`"]);
        let back: AudioConfig = toml::from_str(&toml::to_string(&a).unwrap()).unwrap();
        assert_eq!(back, a);

        // An empty table is still a guest send, with nothing in it yet.
        let empty: AudioConfig = toml::from_str("[guest]\n").unwrap();
        assert_eq!(empty.guest, Some(Guest::default()));
        let loud: AudioConfig = toml::from_str("[guest]\nvolume = 5\n").unwrap();
        assert_eq!(audio_problems(&loud, &[]), ["audio.guest.volume is 0 to 4"]);
        assert_eq!(problems(&[Bus::new(GUEST_BUS, "Guest")]).len(), 1);
    }
}
