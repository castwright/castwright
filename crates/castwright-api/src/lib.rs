// SPDX-License-Identifier: AGPL-3.0-or-later
//! Castwright's control API. Every operation is reachable two ways: plain HTTP (`/program`,
//! `/live`, …) for scripts, and the WebSocket API at `/ws` for UIs, which also pushes every
//! change and a status heartbeat. See [`ws`] for the protocol. The obs-websocket subset
//! (castwright/castwright#45) lands here too.

pub mod accounts;
mod actions;
pub mod ads;
mod alerts;
mod auth;
pub mod auto_switch;
mod bench;
mod chat;
pub mod clips;
mod credits;
pub mod device_controls;
mod dj;
pub mod end_stream;
mod event_actions;
mod goals;
pub mod import_obs;
pub mod markers;
pub mod obs;
mod obs_edit;
pub mod overlay_token;
pub mod overlays;
pub mod plugin_links;
pub mod plugins;
pub mod points;
pub mod polls;
pub mod predictions;
mod preview;
mod providers;
pub mod radio;
mod recap;
pub mod scene_still;
pub mod scopes;
pub mod shm;
pub mod stats;
mod stream_events;
mod stream_type;
mod tokens;
mod treat_queue;
pub mod treats;
pub mod uploads;
pub mod ws;

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use castwright_core::Health;
use castwright_core::data::DataStore;
use castwright_core::program_shm::ProgramShm;
use serde::Deserialize;

/// Produces the current `/status` document: units, their states, stats.
pub type StatusFn = Arc<dyn Fn() -> serde_json::Value + Send + Sync>;

/// The program: which scene is on, and switching it. The engine implements this over the
/// compositor; tests use a fake.
pub trait Program: Send + Sync {
    fn scenes(&self) -> Vec<String>;
    fn current(&self) -> String;
    fn switch(&self, scene: &str, transition: Transition) -> Result<(), SwitchError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransitionKind {
    Cut,
    Fade,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Cut,
    Fade { duration_ms: u32 },
}

impl From<castwright_core::switch_rules::TransitionSpec> for Transition {
    fn from(t: castwright_core::switch_rules::TransitionSpec) -> Self {
        use castwright_core::switch_rules::{MAX_TRANSITION_MS, TransitionSpec};
        match t {
            TransitionSpec::Cut => Self::Cut,
            TransitionSpec::Fade { ms } => Self::Fade {
                duration_ms: ms.min(MAX_TRANSITION_MS),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchError {
    UnknownScene(String),
}

/// Going live: starts every enabled output (encoders, platforms, recording) and stops them.
pub trait Live: Send + Sync {
    fn live_since(&self) -> Option<std::time::SystemTime>;
    /// `end_broadcast: false` stops streaming but leaves platform broadcasts open (a QA stop):
    /// a YouTube broadcast Castwright manages stays scheduled for the next go-live.
    fn set_live(&self, live: bool, end_broadcast: bool) -> Result<(), String>;
    /// When the running recording started, if one is.
    fn recording_since(&self) -> Option<std::time::SystemTime> {
        None
    }
    /// Start or stop recording, on air or off. Going live also records, unless a recording is
    /// running already; going off air stops a recording that going live started. Returns the
    /// newest recording file.
    fn set_recording(&self, on: bool) -> Result<Option<String>, String> {
        let _ = on;
        Err("recording isn't available".into())
    }
    /// Whether the running recording is paused (#71).
    fn recording_paused(&self) -> bool {
        false
    }
    /// How long the running recording has been paused in all, a pause still running included.
    /// [`PauseClock`] keeps this count.
    fn recording_paused_for(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
    /// The wall clock the recording's time is read against ([`recording_time`]). The engine
    /// keeps the default; tests freeze it.
    fn now(&self) -> std::time::SystemTime {
        std::time::SystemTime::now()
    }
    /// Pause or resume the running recording: the paused stretch is left out of its files.
    /// `Ok(false)` when it was that way already; an error when nothing is recording.
    fn pause_recording(&self, paused: bool) -> Result<bool, String> {
        let _ = paused;
        Err("recording isn't available".into())
    }
    /// More about the go-live, merged into `/live` (e.g. `{"youtube": {…}}`).
    fn details(&self) -> serde_json::Value {
        serde_json::Value::Null
    }
    /// Check what going live needs (§2.17), as a go-live does. Blocks: it opens sockets, asks
    /// the keyring and asks YouTube, which spends quota.
    fn preflight(&self) -> castwright_core::preflight::Report {
        castwright_core::preflight::Report::default()
    }
    /// The same checks for a client that's only looking (`live.preflight`). Clients ask again
    /// and again while off air, so this must not call YouTube.
    fn preflight_idle(&self) -> castwright_core::preflight::Report {
        self.preflight()
    }
    /// Try again now to put the YouTube broadcasts on air (`live.youtube-retry`, #512): for
    /// when YouTube has the video but the broadcast is still on its waiting screen. Says what
    /// it did per destination. Blocks briefly.
    fn retry_youtube(&self) -> Result<serde_json::Value, String> {
        Err("there's no YouTube broadcast to retry".into())
    }
}

/// How long a recording has been paused in all (#71): earlier pauses, plus the one running
/// now. Time is passed in, so it's tested without sleeps.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PauseClock {
    /// Since when it's been paused, if it is.
    since: Option<std::time::Instant>,
    /// How long earlier pauses lasted, in all.
    before: std::time::Duration,
}

impl PauseClock {
    pub fn paused(&self) -> bool {
        self.since.is_some()
    }

    /// Pause at `now`. `false` when it was paused already.
    pub fn pause(&mut self, now: std::time::Instant) -> bool {
        if self.since.is_some() {
            return false;
        }
        self.since = Some(now);
        true
    }

    /// Resume at `now`. `false` when it wasn't paused.
    pub fn resume(&mut self, now: std::time::Instant) -> bool {
        let Some(t) = self.since.take() else {
            return false;
        };
        self.before += now.saturating_duration_since(t);
        true
    }

    /// The time paused in all at `now`, the pause still running included.
    pub fn total(&self, now: std::time::Instant) -> std::time::Duration {
        self.before
            + self
                .since
                .map_or_else(Default::default, |t| now.saturating_duration_since(t))
    }
}

/// The running recording's time: what's in the file and what was left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordingTime {
    /// Time recorded, pauses left out. obs-websocket's `GetRecordStatus` reports this too.
    pub recorded: std::time::Duration,
    /// Time paused in all, a pause still running included.
    pub paused: std::time::Duration,
}

/// The running recording's time at [`Live::now`], or `None` when nothing is recording. The one
/// place it's worked out: `/live`, the `record` event and `GetRecordStatus` all read it, so they
/// can't disagree.
pub fn recording_time(l: &dyn Live) -> Option<RecordingTime> {
    let since = l.recording_since()?;
    let elapsed = l.now().duration_since(since).unwrap_or_default();
    let paused = l.recording_paused_for();
    Some(RecordingTime {
        recorded: elapsed.saturating_sub(paused),
        paused,
    })
}

/// The stream's title, category and tags on each platform (§2.21). The engine implements it
/// over the platforms' own APIs, so both calls block.
pub trait StreamInfo: Send + Sync {
    /// What each platform says now, by platform: `{"twitch": {"title": …, "category": …,
    /// "tags": […], "language": …}}`. A platform that can't be read is `{"error": "…"}`. With
    /// presets in the config, `"presets": [{"id", "name", "off_air": [keys left blank]}]`.
    fn get(&self) -> serde_json::Value;
    /// Change what `change` names, by platform (`{"twitch": {"title": "…"}}`); fields left out
    /// stay. `"preset": "<id>"` fills in what the change leaves out from that preset. Returns
    /// what the platforms say afterwards. An error says which platform and why.
    fn set(&self, change: serde_json::Value) -> Result<serde_json::Value, String>;
    /// [`Self::get`] while off air: YouTube's part is what's kept for the next
    /// go-live. Must not call YouTube, which spends the day's quota.
    fn get_off_air(&self) -> serde_json::Value {
        self.get()
    }
    /// [`Self::set`] while off air: a YouTube change is kept for the next go-live.
    /// Must not call YouTube.
    fn set_off_air(&self, change: serde_json::Value) -> Result<serde_json::Value, String> {
        self.set(change)
    }
    /// Writes `chapters` (chapter lines already checked against YouTube's rules) into the
    /// marked chapters block of YouTube video `video_id`'s description, replacing the block
    /// that's there or adding one at the end, and leaving the rest of the description as it
    /// is (#688, [`castwright_core::recap::set_block`]). Returns whether the description
    /// changed. Only `recaps.post` calls it. Blocks.
    fn write_vod_chapters(&self, video_id: &str, chapters: &str) -> Result<bool, String> {
        let _ = (video_id, chapters);
        Err("writing chapters to YouTube isn't available".into())
    }
}

/// Stills from sources (obs-websocket's `GetSourceScreenshot`). The engine implements this over
/// the frames the compositor reads, so a screenshot costs the source nothing.
pub trait Screenshots: Send + Sync {
    /// The latest frame of `source` (a source id, or [`PROGRAM`] for the program output),
    /// encoded as `shot` asks. Blocks while it encodes.
    fn screenshot(&self, source: &str, shot: Shot) -> Result<Vec<u8>, ScreenshotError>;
    /// The size of `source`'s latest frame (before crop and rotation), if it has one yet.
    fn size(&self, _source: &str) -> Option<(u32, u32)> {
        None
    }
    /// A still of `scene`, on program or not, `shot.width` wide (castwright/castwright#284; see
    /// [`scene_still`]). Drawn apart from the program, from the frames running sources already
    /// have: it never starts a source. Blocks while it draws. [`ScreenshotError::NoSuchSource`]:
    /// no such scene.
    fn scene_still(&self, _scene: &str, _shot: Shot) -> Result<SceneStill, ScreenshotError> {
        Err(ScreenshotError::Failed(
            "scene stills aren't available".into(),
        ))
    }
}

/// A scene's still: the encoded image, its size, and what each source in it showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneStill {
    pub image: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// (source id, `live` | `placeholder` | `blank`), in the order the scene's layers use them.
    pub sources: Vec<(String, &'static str)>,
}

/// What [`Screenshots::screenshot`] calls the program output.
pub const PROGRAM: &str = "program";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShotFormat {
    Png,
    Jpeg,
}

/// An image to make. A missing width or height follows the frame's aspect ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shot {
    pub format: ShotFormat,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// 0–100, for JPEG; `None` for the default.
    pub quality: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenshotError {
    /// No source by that id has video.
    NoSuchSource,
    /// It has, but there's no frame to give (not started yet, or encoding failed).
    Failed(String),
}

/// A scene's items and whether each is shown (obs-websocket's scene items, for Stream Deck
/// and the like). The engine implements this over the compositor.
pub trait SceneItems: Send + Sync {
    /// A scene's own items, bottom first. `None`: no such scene.
    fn items(&self, scene: &str) -> Option<Vec<SceneItemInfo>>;
    /// Show or hide item `id` of `scene`.
    fn set_enabled(&self, scene: &str, id: u32, enabled: bool) -> Result<(), String>;
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SceneItemInfo {
    /// Stable within its scene: 1 for the bottom item, counting up.
    pub id: u32,
    /// The source's id, or the nested scene's.
    pub source: String,
    pub name: String,
    /// It's a nested scene, not a source.
    pub is_scene: bool,
    pub enabled: bool,
}

/// Live scene editing: ops on the config, shared undo and redo. The engine implements this
/// over its document; every change is announced as a `scene.edited` event.
pub trait Editor: Send + Sync {
    fn state(&self) -> EditState;
    /// The config as it stands, as written in its file.
    fn config(&self) -> castwright_core::Config;
    fn apply(&self, op: castwright_core::edit::Op)
    -> Result<castwright_core::edit::Change, String>;
    fn undo(&self) -> Result<castwright_core::edit::Change, String>;
    fn redo(&self) -> Result<castwright_core::edit::Change, String>;
    /// Names for what's running now, when edits and profile switches change it. `None`
    /// keeps [`Controls::catalog`].
    fn catalog(&self) -> Option<Catalog> {
        None
    }
}

/// Per-profile dock layouts: opaque JSON the desk saves and reads back.
pub trait Layouts: Send + Sync {
    fn get(&self, profile: &str) -> Result<Option<serde_json::Value>, String>;
    /// `null` deletes it.
    fn put(&self, profile: &str, layout: serde_json::Value) -> Result<(), String>;
}

/// `POST /profiles/switch` and `profiles.switch`.
#[derive(Debug, Deserialize)]
pub(crate) struct ProfileSwitch {
    pub profile: String,
}

/// `profiles.layout.get` and `profiles.layout.set`.
#[derive(Debug, Deserialize)]
pub(crate) struct LayoutParams {
    pub profile: String,
    #[serde(default)]
    pub layout: serde_json::Value,
}

/// The name layouts are kept under when the config has no profiles.
pub const DEFAULT_PROFILE: &str = "default";

/// Where the edit history stands: `seq` counts every change, undos and redos included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct EditState {
    pub seq: u64,
    pub can_undo: bool,
    pub can_redo: bool,
}

/// The audio mixer: strips and their settings. The engine implements this over the mixer.
pub trait Audio: Send + Sync {
    fn strips(&self) -> Vec<StripInfo>;
    /// Change a strip; `None` leaves a setting as it is. `Err` when there's no such strip.
    fn set(&self, source: &str, change: StripChange) -> Result<StripInfo, String>;
    /// What a `pipewire-audio` or `app-audio` source can capture, for the desks' pickers.
    fn devices(&self) -> Vec<AudioDevice> {
        Vec::new()
    }
    /// The mix buses beside Program (#479).
    fn buses(&self) -> Vec<BusInfo> {
        Vec::new()
    }
    /// Change a `[[bus]]`'s master level or mute (booth#143). `Err` when there's no such bus;
    /// the monitor and the guest send have their own calls.
    fn set_bus(&self, bus: &str, change: BusChange) -> Result<BusInfo, String> {
        let _ = change;
        Err(format!("no bus `{bus}`"))
    }
    /// The monitor bus (#480): where it plays and how loud.
    fn monitor(&self) -> Option<MonitorInfo> {
        None
    }
    /// Change the monitor's device, master level or mute.
    fn set_monitor(&self, change: MonitorChange) -> Result<MonitorInfo, String> {
        let _ = change;
        Err("no monitor bus".into())
    }
    /// Put a strip in the headphones, on stream, or both.
    fn set_monitor_mode(
        &self,
        source: &str,
        mode: castwright_core::audio::MonitorMode,
    ) -> Result<StripInfo, String> {
        let _ = mode;
        Err(format!("no audio strip `{source}`"))
    }
    /// Turn a strip's ducking on or off; `None` flips it (#483).
    fn duck(&self, source: &str, enabled: Option<bool>) -> Result<StripInfo, String> {
        let _ = enabled;
        Err(format!("audio strip `{source}` has no ducking set up"))
    }
    /// Program's master section (#609): its settings, loudness and gain.
    fn program(&self) -> Option<ProgramInfo> {
        None
    }
    /// Change Program's master gain, loudness control or limiter.
    fn set_program(&self, change: ProgramChange) -> Result<ProgramInfo, String> {
        let _ = change;
        Err("no program master section".into())
    }
    /// The guest send (#484): its virtual mic, level and mute. `None` without `[audio.guest]`.
    fn guest(&self) -> Option<GuestInfo> {
        None
    }
    /// Change the guest send's master level or mute.
    fn set_guest(&self, change: GuestChange) -> Result<GuestInfo, String> {
        let _ = change;
        Err("no guest send; add `[audio.guest]` to the show file".into())
    }
}

/// The guest send: a mix-minus for a co-stream guest (#484). Which strips are in it is each
/// strip's `sends.guest`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GuestInfo {
    /// The PipeWire mic it plays into (`castwright-guest`); `null` where there's none (off
    /// Linux).
    pub device: Option<String>,
    pub volume: f64,
    pub mute: bool,
    /// Peak of its mix, dBFS; `null` when silent.
    pub peak_db: Option<f64>,
}

/// `audio.guest.set` / `POST /guest`: `None` leaves a setting as it is.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestChange {
    pub volume: Option<f64>,
    pub mute: Option<bool>,
}

/// Program's master section (#609): master gain → loudness control → true-peak limiter,
/// before the encoders, and what leaves it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ProgramInfo {
    /// The settings, as `[audio.program]` has them (`limiter: null` is automatic).
    #[serde(flatten)]
    pub settings: castwright_core::audio::ProgramAudio,
    /// Whether the limiter is running.
    pub limiter_on: bool,
    /// Loudness of what goes out, LUFS: the last 400 ms and the last 3 s. `null` in silence.
    pub momentary_lufs: Option<f64>,
    pub short_term_lufs: Option<f64>,
    /// The loudest true peak out over the last 3 s, dBTP; `null` in silence.
    pub true_peak_db: Option<f64>,
    /// What the loudness control adds right now, dB, and that plus the master gain.
    pub auto_gain_db: f64,
    pub gain_applied_db: f64,
    /// How far the limiter has it down right now, dB (0 or below).
    pub limiter_db: f64,
}

/// `audio.program.set` / `POST /program/audio`: `None` leaves a setting as it is;
/// `limiter: null` puts the limiter back on automatic.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProgramChange {
    pub gain_db: Option<f64>,
    pub loudness: Option<bool>,
    pub target_lufs: Option<f64>,
    pub max_boost_db: Option<f64>,
    pub gate_lufs: Option<f64>,
    pub speed_s: Option<f64>,
    #[serde(default, deserialize_with = "some_even_if_null")]
    pub limiter: Option<Option<bool>>,
    pub ceiling_dbtp: Option<f64>,
}

impl ProgramChange {
    /// `to` with this change applied.
    pub fn apply(
        self,
        mut to: castwright_core::audio::ProgramAudio,
    ) -> castwright_core::audio::ProgramAudio {
        let Self {
            gain_db,
            loudness,
            target_lufs,
            max_boost_db,
            gate_lufs,
            speed_s,
            limiter,
            ceiling_dbtp,
        } = self;
        to.gain_db = gain_db.unwrap_or(to.gain_db);
        to.loudness = loudness.unwrap_or(to.loudness);
        to.target_lufs = target_lufs.unwrap_or(to.target_lufs);
        to.max_boost_db = max_boost_db.unwrap_or(to.max_boost_db);
        to.gate_lufs = gate_lufs.unwrap_or(to.gate_lufs);
        to.speed_s = speed_s.unwrap_or(to.speed_s);
        to.limiter = limiter.unwrap_or(to.limiter);
        to.ceiling_dbtp = ceiling_dbtp.unwrap_or(to.ceiling_dbtp);
        to.clamped()
    }
}

/// A mix bus beside Program: headphones, a guest send.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct BusInfo {
    pub id: String,
    pub name: String,
    /// The output device it plays to; `null` when it plays nowhere.
    pub device: Option<String>,
    /// Master level, linear, and mute.
    pub volume: f64,
    pub mute: bool,
    /// Peak of its mix over the last 300-600 ms in dBFS; `null` when silent.
    pub peak_db: Option<f64>,
}

/// `audio.bus.set` / `POST /buses/{bus}`: `None` leaves a setting as it is.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusChange {
    pub volume: Option<f64>,
    pub mute: Option<bool>,
}

/// The monitor bus: the headphones (#480).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct MonitorInfo {
    /// The output device it plays to; `null` when it plays nowhere.
    pub device: Option<String>,
    pub volume: f64,
    pub mute: bool,
    /// Peak of what it plays, dBFS; `null` when silent.
    pub peak_db: Option<f64>,
}

/// `audio.monitor.set` / `POST /monitor`: `None` leaves a setting as it is; `device: null`
/// stops it playing anywhere.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MonitorChange {
    #[serde(default, deserialize_with = "some_even_if_null")]
    pub device: Option<Option<String>>,
    pub volume: Option<f64>,
    pub mute: Option<bool>,
}

/// `audio.monitor.mode` / `POST /audio/{source}/monitor`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorModeChange {
    pub mode: castwright_core::audio::MonitorMode,
}

/// Something a `pipewire-audio` source can capture, or an app an `app-audio` source can.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct AudioDevice {
    /// `system` (whatever the default output plays), `input`, `output` (what one output
    /// plays) or `app` (one app's playback, #481).
    pub kind: &'static str,
    /// The value for a `pipewire-audio` source's `node`. Left out for apps.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub node: String,
    pub name: String,
    /// The system's default input or output right now.
    pub default: bool,
    /// For System audio: the output it's following now, by name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub following: Option<String>,
    /// For an app: the value for an `app-audio` source's `app`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// For an app: its playback streams right now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub streams: Option<usize>,
    /// For an app: whether any of its streams is playing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playing: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct StripInfo {
    pub source: String,
    pub volume: f64,
    pub mute: bool,
    pub offset_ms: u32,
    /// Peak over the last 300-600 ms in dBFS; `null` when silent.
    pub peak_db: Option<f64>,
    /// The buses beside Program it feeds, by bus id: `pre` or `post` fader. Program always
    /// gets it.
    pub sends: std::collections::BTreeMap<String, castwright_core::audio::SendPoint>,
    /// Dropping under other strips (#483); `null` when it doesn't.
    pub ducking: Option<castwright_core::audio::Ducking>,
    /// How far ducking has it down right now, dB (0 when it isn't).
    pub ducked_db: f64,
    /// Its filter chain (#482), in order, before the volume.
    pub filters: Vec<castwright_core::audio::AudioFilter>,
    /// Filters switched off, kept with their settings.
    pub filters_off: Vec<castwright_core::audio::AudioFilter>,
    /// Filters in the chain that couldn't run, and why; the strip plays on without them.
    pub filters_dropped: Vec<String>,
    /// In the headphones, on stream, or both (#480).
    pub monitor: castwright_core::audio::MonitorMode,
    /// How much of its source's audio waits in the channel into the mixer, ms: the delay that
    /// adds, at its least over the last second (#615). `null` until it's measured.
    pub buffered_ms: Option<f64>,
    /// Everything trimmed from that channel to keep its delay down, ms (#615). `null` until
    /// the channel's seen.
    pub trimmed_ms: Option<f64>,
    /// Its device's battery (#611), left out when nothing reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub battery: Option<StripBattery>,
    /// Whether its input is there (#611): `ok`, `lost` (a wireless receiver whose transmitter
    /// is gone) or `down` (unplugged, or failing some other way). An `app-audio` strip (#481)
    /// is `ok` while its app plays and `idle` (running, silent) while it doesn't. Left out
    /// for strips whose source isn't an input, and until the engine knows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<&'static str>,
    /// While its mic is gone (#611): why, and since when. A wireless receiver with its
    /// transmitter gone (`input: lost`), a receiver pulled, or a device that's vanished
    /// (`input: down`). Left out while the mic is there, and for failures that aren't the
    /// device going away. Never from silence: someone not talking isn't a lost mic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lost: Option<StripLost>,
    /// While it's muted and someone's talking into it, live or recording (#874): since when.
    /// The booth shows "Mic muted: you're talking". Left out otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted_talking: Option<StripMutedTalking>,
    /// Whether its noise gate is letting sound through right now (booth#143). Left out when
    /// the strip has no noise gate running; with more than one, the first in the chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_open: Option<bool>,
    /// Its source's `kind`, as the show file has it: `pipewire-audio` (a mic, or what an
    /// output plays), `app-audio`, `audio-input`, `browser`, `media`, … (booth#143). Left out
    /// when the strip's source isn't in the config.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// A strip's battery, from whatever reports it: UPower or BlueZ for a Bluetooth mic (#611).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct StripBattery {
    pub percent: u8,
    /// `null` when the provider can't tell (BlueZ reports only a level).
    pub charging: Option<bool>,
    /// What read it: `upower` or `bluez`.
    pub source: &'static str,
    /// `ok`, `warning` (under 30%) or `critical` (under 15%).
    pub level: &'static str,
}

/// Why a strip's mic is gone, and since when (#611).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct StripLost {
    /// What the engine knows, in words for the booth: "the DJI receiver is plugged in but has
    /// no audio input: …".
    pub reason: String,
    /// When it went, Unix seconds. Kept through the source's retries and a change of reason.
    pub since_unix: u64,
}

/// Someone talking into a muted strip (#874).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct StripMutedTalking {
    /// When it started, Unix seconds.
    pub since_unix: u64,
}

/// A field it doesn't know is an error, not ignored: `{"change": {"volume": 0.05}}` used to
/// answer as if it worked and change nothing (#635).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StripChange {
    pub volume: Option<f64>,
    pub mute: Option<bool>,
    pub offset_ms: Option<u32>,
    /// Sends to change, by bus id: `pre` or `post` turns one on (or moves it), `null` turns
    /// it off. Buses not named keep theirs.
    #[serde(default)]
    pub sends:
        Option<std::collections::BTreeMap<String, Option<castwright_core::audio::SendPoint>>>,
    /// Its ducking, whole (unset numbers take their defaults); `null` clears it.
    #[serde(default, deserialize_with = "some_even_if_null")]
    pub ducking: Option<Option<castwright_core::audio::Ducking>>,
    /// The whole filter chain, in order; `[]` turns processing off.
    pub filters: Option<Vec<castwright_core::audio::AudioFilter>>,
    /// The filters kept off.
    pub filters_off: Option<Vec<castwright_core::audio::AudioFilter>>,
}

/// A field that's absent stays `None`; one that's there, `null` included, is `Some`.
fn some_even_if_null<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// `audio.duck` / `POST /audio/{source}/ducking`: on, off, or (absent) flip.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DuckChange {
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SwitchRequest {
    scene: String,
    /// Absent: the target scene's transition, else the show's `[transition]`, else a cut
    /// ([`castwright_core::switch_rules::transition_to`]).
    #[serde(default)]
    transition: Option<TransitionKind>,
    #[serde(default = "default_fade_ms")]
    duration_ms: u32,
}

fn default_fade_ms() -> u32 {
    300
}

/// Something that changed, pushed to every WebSocket client.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Event {
    pub event: &'static str,
    pub data: serde_json::Value,
}

/// A failed operation: the HTTP status it maps to and a message for people.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub code: StatusCode,
    pub message: String,
    /// More for a WebSocket caller to act on, as the error frame's `data` (a refused
    /// `plugin.hello` lists the plugin API majors the engine speaks).
    pub data: Option<serde_json::Value>,
}

impl ApiError {
    fn new(code: StatusCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
    fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }
}

impl axum::response::IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        (
            self.code,
            Json(serde_json::json!({ "error": self.message })),
        )
            .into_response()
    }
}

type Reply = Result<serde_json::Value, ApiError>;

/// One step of the edit history.
pub(crate) enum Edit {
    Apply(Box<castwright_core::edit::Op>),
    Undo,
    Redo,
}

/// Shared by the HTTP routes and every WebSocket session: the engine's controls, the event
/// channel, and the token clients must present.
#[derive(Clone)]
pub(crate) struct AppState {
    status: StatusFn,
    program: Option<Arc<dyn Program>>,
    audio: Option<Arc<dyn Audio>>,
    live: Option<Arc<dyn Live>>,
    screenshots: Option<Arc<dyn Screenshots>>,
    scene_items: Option<Arc<dyn SceneItems>>,
    editor: Option<Arc<dyn Editor>>,
    layouts: Option<Arc<dyn Layouts>>,
    stream_info: Option<Arc<dyn StreamInfo>>,
    /// Platform sign-ins ([`accounts`]).
    accounts: Option<Arc<dyn accounts::Accounts>>,
    /// The active `[[stream_type]]`'s id ([`stream_type`]). Starts empty.
    stream_type: Arc<std::sync::Mutex<Option<String>>>,
    data: Option<Arc<DataStore>>,
    program_shm: Option<Arc<ProgramShm>>,
    events: tokio::sync::broadcast::Sender<Event>,
    token: Option<Arc<str>>,
    /// The read-only token for overlays ([`auth`]); a rotate swaps it ([`overlay_token`]).
    overlay_token: overlay_token::OverlayToken,
    /// Extra tokens with their own scopes ([`tokens`]).
    tokens: Arc<tokens::TokenStore>,
    stream_events: Option<stream_events::SharedStore>,
    /// Post-stream recaps, beside the stream events ([`recap`]).
    recaps: Option<recap::SharedRecaps>,
    /// The open stream's chatter counts (#688): who and how many, never what.
    chatters: recap::SharedChatters,
    /// When old chatter counts were last looked for, in ms since the Unix epoch.
    chatters_pruned: Arc<std::sync::atomic::AtomicU64>,
    /// Goals over the stream events ([`goals`]).
    goals: Option<goals::SharedGoals>,
    /// Twitch's own goals, as it last reported them (#279).
    platform_goals: goals::SharedPlatformGoals,
    totals_throttle: Arc<std::sync::Mutex<stream_events::Throttle>>,
    /// The last credits cue, for a page that connects just after it ([`credits`]).
    credits_cue: credits::LastCue,
    /// `[credits]`: the logos the credits page shows ([`credits`]).
    credits_config: Arc<castwright_core::credits::CreditsConfig>,
    /// The alert queue every alert box plays from ([`alerts`]).
    alerts: Arc<alerts::Alerts>,
    catalog: Arc<Catalog>,
    themes_dir: Option<Arc<std::path::Path>>,
    obs_probe: Option<import_obs::ObsProbe>,
    obs_dirs: Arc<Vec<std::path::PathBuf>>,
    /// The active theme's id: what overlays wear (`GET /themes/active.css`). Kept in the
    /// themes folder's `.active` file when there is a folder.
    active_theme: Arc<std::sync::Mutex<String>>,
    /// The Stats counters at their last reset ([`stats`]), and when the API started.
    stats_base: Arc<std::sync::Mutex<stats::Baseline>>,
    started: std::time::Instant,
    /// One scene still at a time ([`scene_still`]).
    stills: Arc<tokio::sync::Semaphore>,
    /// The plugins the engine found ([`plugins`]).
    plugins: Option<SharedPlugins>,
    /// The plugins that said `plugin.hello` and are connected ([`plugin_links`]).
    links: plugin_links::PluginLinks,
    /// The chat stream ([`chat`]): in memory only.
    chat: Arc<std::sync::Mutex<castwright_core::chat::Chat>>,
    /// The provider slots ([`providers`]), and the file `providers.set` keeps them in.
    slots: providers::Slots,
    providers_file: Option<Arc<std::path::Path>>,
    /// Where `plugins.enable`/`disable`/`grant` keep their changes ([`plugins`]).
    plugins_file: Option<Arc<std::path::Path>>,
    /// The engine's plugin supervisor, once it's running: `plugins.restart`, `plugins.log`.
    plugin_control: Arc<std::sync::OnceLock<Arc<dyn plugins::PluginControl>>>,
    /// Publishes dropped per plugin, mirrored in `plugin.<id>.dropped`.
    dropped: Arc<std::sync::Mutex<std::collections::BTreeMap<String, u64>>>,
    /// Renamed plugins whose old `plugin.<old id>.*` keys were copied to their new id, once
    /// per run ([`AppState::copy_renamed_data`]).
    renamed_data: Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
    /// The engine's scene switcher ([`auto_switch`]), when the config turns it on.
    auto_switch: Arc<std::sync::OnceLock<Arc<dyn auto_switch::AutoSwitch>>>,
    /// Camera controls on sources ([`device_controls`]).
    device_controls: Arc<std::sync::OnceLock<Arc<dyn device_controls::DeviceControls>>>,
    /// Audio-only radio outputs ([`radio`], #857), once the engine hands them over.
    radio: Arc<std::sync::OnceLock<Arc<dyn radio::Radio>>>,
    /// The poll and the last few ([`polls`]): in memory only.
    polls: polls::SharedPolls,
    /// Opens and closes polls on the platforms, once the engine hands it over.
    poll_platforms: polls::SharedPollPlatforms,
    /// Stream markers ([`markers`], #687), on disk per stream; only with stream events.
    markers: Option<markers::SharedMarkers>,
    /// `[markers]` as the engine started, for an engine without an editable config.
    markers_config: castwright_core::markers::MarkersConfig,
    /// Asks Twitch for its own marker, once the engine hands it over.
    marker_platforms: markers::SharedMarkerPlatforms,
    /// Twitch ad breaks ([`ads`], #870): the state, what reads Twitch, the clock.
    ads: ads::SharedAds,
    /// Cuts clips around the markers ([`clips`], #687), once the engine hands it over.
    clip_cutter: clips::SharedClipCutter,
    /// `[clips]` as the engine started, for an engine without an editable config.
    clips_config: castwright_core::clips::ClipsConfig,
    /// The cut running now, and what stops it when the stream goes live.
    clips_run: clips::ClipsRun,
    /// Uploads the recording after a stream ([`uploads`], #858), once the engine hands it over.
    uploader: uploads::SharedUploader,
    /// The upload queue and its worker.
    uploads: uploads::UploadsRun,
    /// The treat menu for castwright-relay's `/treats` page ([`treats`], #442).
    treats: Option<treats::TreatMenu>,
    /// Treats waiting to be ordered ([`treat_queue`], booth#93).
    treat_queue: Option<treat_queue::SharedQueue>,
    /// Viewer points ([`points`], #684).
    points: Option<points::SharedPoints>,
    /// Chat replies points sent, for tests to read.
    #[cfg(test)]
    points_said: Arc<std::sync::Mutex<Vec<castwright_core::points::Reply>>>,
    /// Bench streams ([`bench`], #686): the meter commands and the stream's titles.
    bench: bench::SharedBench,
    /// Chat replies the meter commands sent, for tests to read.
    #[cfg(test)]
    bench_said: Arc<std::sync::Mutex<Vec<castwright_core::bench::Reply>>>,
    /// DJ streams ([`dj`], #685): now playing off the CDJs, `!id` and the tracklist.
    dj: dj::SharedDj,
    /// Chat replies `!id` sent, for tests to read.
    #[cfg(test)]
    dj_said: Arc<std::sync::Mutex<Vec<castwright_core::bench::Reply>>>,
    /// "Will it live?" ([`predictions`], #686).
    predictions: Option<predictions::SharedPredictions>,
    /// What predictions said in chat, for tests to read.
    #[cfg(test)]
    predictions_said: Arc<std::sync::Mutex<Vec<castwright_core::predictions::Say>>>,
    /// The End stream sequence ([`end_stream`], #878).
    end_stream: end_stream::SharedEndStream,
    /// `[end_stream]` as the engine started, for an engine without an editable config.
    end_stream_config: Option<castwright_core::end_stream::EndStreamConfig>,
}

/// The engine's plugin registry, shared with whatever moves plugins through their states.
pub type SharedPlugins = Arc<std::sync::Mutex<castwright_core::plugins::Registry>>;

/// A theme to check or install: the id it would be saved under and either the file's text
/// or a `.cwtheme` package (#177, a zip that carries fonts and images), base64.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ThemeText {
    pub id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub package: Option<String>,
    /// Install over a user theme with the same id.
    #[serde(default)]
    pub replace: bool,
}

/// The most a theme check or install request may be: a base64 package and then some.
const MAX_THEME_REQUEST: usize = castwright_core::theme_pack::MAX_PACK * 4 / 3 + 64 * 1024;

impl ThemeText {
    /// The package's bytes, when the request carries one.
    fn package(&self) -> Result<Option<Vec<u8>>, ApiError> {
        use base64::Engine;
        let Some(b64) = self.package.as_deref() else {
            return Ok(None);
        };
        if !self.text.is_empty() {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "send the theme's `text` or a `package`, not both",
            ));
        }
        base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map(Some)
            .map_err(|e| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    format!("`package` isn't base64: {e}"),
                )
            })
    }
}

/// `themes.get`'s `tokens`: each token's table, key and CSS variable, in order.
fn theme_tokens_json() -> serde_json::Value {
    castwright_core::theme::tokens()
        .into_iter()
        .map(|(table, key, var)| serde_json::json!({ "table": table, "key": key, "var": var }))
        .collect()
}

fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// `POST /data` and `data.set`: set one live value.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DataSet {
    pub key: String,
    pub value: serde_json::Value,
}

fn entry_json(e: &castwright_core::data::Entry) -> serde_json::Value {
    serde_json::json!({ "value": e.value, "at_ms": e.at_ms, "by": e.by, "on_air": e.on_air })
}

/// A `data.changed` event's data, and `GET /data/{key}`'s reply.
fn data_json(key: &str, e: &castwright_core::data::Entry) -> serde_json::Value {
    let mut v = entry_json(e);
    v["key"] = key.into();
    v
}

/// Names and roles for the things the API reports by id, so a UI can label and group them.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Catalog {
    pub scenes: Vec<Named>,
    pub units: Vec<CatalogUnit>,
    /// Sources running plugins offer, for the add-source menu (#239). Filled in by the API
    /// from the hello'd plugins; absent when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugin_sources: Vec<plugin_links::PluginSource>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Named {
    pub id: String,
    pub name: String,
}

/// A supervised unit as `/status` reports it: its id there, a name, and what it is —
/// `source`, `output`, `recording`, `encoder` or `core` (program, mixer).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CatalogUnit {
    pub id: String,
    pub name: String,
    pub role: &'static str,
}

/// What the engine offers the API beyond health and status.
#[derive(Default, Clone)]
pub struct Controls {
    pub program: Option<Arc<dyn Program>>,
    pub audio: Option<Arc<dyn Audio>>,
    pub live: Option<Arc<dyn Live>>,
    pub screenshots: Option<Arc<dyn Screenshots>>,
    pub scene_items: Option<Arc<dyn SceneItems>>,
    pub editor: Option<Arc<dyn Editor>>,
    /// Dock layouts per rig profile, for the desk.
    pub layouts: Option<Arc<dyn Layouts>>,
    /// The stream's title, category and tags on the platforms.
    pub stream_info: Option<Arc<dyn StreamInfo>>,
    /// Platform sign-ins from the desk ([`accounts`]).
    pub accounts: Option<Arc<dyn accounts::Accounts>>,
    /// The data channel: live values from benchhud and API clients.
    pub data: Option<Arc<DataStore>>,
    /// The program in shared memory, for desks on this machine ([`shm`]).
    pub program_shm: Option<Arc<ProgramShm>>,
    /// When set, every control route and the WebSocket need this token
    /// (`Authorization: Bearer …` or `?token=…`). `/health` and the control page stay open.
    pub token: Option<String>,
    /// A second, read-only token for overlay pages: stream events and on-air data only.
    /// Only means anything with `token` set.
    pub overlay_token: Option<String>,
    /// Makes, keeps and returns a new overlay token, for `POST /overlay-token/rotate`
    /// ([`overlay_token`]). Without it, rotating is refused.
    pub rotate_overlay_token: Option<overlay_token::RotateOverlayToken>,
    /// Stream events (follows, subs, gifts, …), their totals and leaderboards.
    pub stream_events: Option<Arc<std::sync::Mutex<castwright_core::stream_events::Store>>>,
    /// `[alerts]`: which kinds the alert box plays, and how ([`alerts`]).
    pub alerts: castwright_core::alerts::AlertsConfig,
    /// Goals over the stream events (#224); only with `stream_events`.
    pub goals: Option<Arc<std::sync::Mutex<castwright_core::goals::Goals>>>,
    /// Stream markers (#687); only with `stream_events`, whose sessions they belong to.
    pub markers: Option<Arc<std::sync::Mutex<castwright_core::markers::Store>>>,
    /// `[markers]`: `!clip` and its cooldown. The editable config's wins when there is one.
    pub markers_config: castwright_core::markers::MarkersConfig,
    /// `[clips]`: clips around the markers. The editable config's wins when there is one.
    pub clips_config: castwright_core::clips::ClipsConfig,
    /// `[ads]`: the break scene. The editable config's wins when there is one.
    pub ads_config: castwright_core::ads::AdsConfig,
    /// `[credits]`: the credits page's logos ([`credits`]).
    pub credits_config: castwright_core::credits::CreditsConfig,
    pub catalog: Catalog,
    /// Where user themes live (`*.cwtheme.toml`). Read on every request, so a theme dropped
    /// in shows up without a restart. The built-ins are always there.
    pub themes_dir: Option<std::path::PathBuf>,
    /// Reads picture sizes an OBS import needs ([`import_obs`]). Default: from image files.
    pub obs_probe: Option<import_obs::ObsProbe>,
    /// Where to look for OBS scene collections. Default: [`import_obs::default_obs_dirs`].
    pub obs_dirs: Option<Vec<std::path::PathBuf>>,
    /// The plugins the engine found, for `plugins.list` ([`plugins`]). None: an empty list.
    pub plugins: Option<SharedPlugins>,
    /// Viewer points ([`points`], #684): balances, the ledger and the chat commands.
    pub points: Option<points::SharedPoints>,
    /// `[bench]` (#686): the meter commands and their title gate.
    pub bench: castwright_core::bench::BenchConfig,
    /// `[dj]` (#685): the CDJ listener's gate, `!id` and the tracklist.
    pub dj: castwright_core::dj::DjConfig,
    /// Where DJ sets' tracklists are kept, one file per stream; only with stream events.
    pub dj_tracklists: Option<Arc<castwright_core::dj::Store>>,
    /// "Will it live?" predictions ([`predictions`], #686); only with `points`.
    pub predictions: Option<predictions::SharedPredictions>,
    /// `[end_stream]` (#878): the End stream sequence. The editable config's wins when there
    /// is one; absent, End stream just stops the outputs and the recording.
    pub end_stream: Option<castwright_core::end_stream::EndStreamConfig>,
}

/// The operations, one place for HTTP and WebSocket alike. Changes are announced as events.
impl AppState {
    fn emit(&self, event: &'static str, data: serde_json::Value) {
        // No receivers is fine: nobody's connected.
        let _ = self.events.send(Event { event, data });
    }

    fn status(&self) -> serde_json::Value {
        (self.status)()
    }

    /// How a switch to `scene` looks when the request doesn't say: the scene's, the show's,
    /// else a cut. Without an editable config, a cut.
    fn default_transition(&self, scene: &str) -> Transition {
        self.editor.as_ref().map_or(Transition::Cut, |e| {
            Transition::from(castwright_core::switch_rules::transition_to(
                &e.config(),
                scene,
                None,
            ))
        })
    }

    fn get_program(&self) -> Reply {
        let p = self
            .program
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no program running"))?;
        Ok(serde_json::json!({ "scene": p.current(), "scenes": p.scenes() }))
    }

    fn switch(&self, req: SwitchRequest) -> Reply {
        self.switch_as(req, false)
    }

    /// A switch; `auto` when the engine made it by itself (the auto switcher, a switch rule),
    /// which the recap's timeline keeps apart ([`recap`]).
    fn switch_as(&self, req: SwitchRequest, auto: bool) -> Reply {
        let p = self
            .program
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no program running"))?;
        let transition = match req.transition {
            Some(TransitionKind::Cut) => Transition::Cut,
            Some(TransitionKind::Fade) => Transition::Fade {
                duration_ms: req.duration_ms.min(10_000),
            },
            None => self.default_transition(&req.scene),
        };
        p.switch(&req.scene, transition).map_err(|e| match e {
            SwitchError::UnknownScene(name) => ApiError::not_found(format!("no scene `{name}`")),
        })?;
        let scene = p.current();
        self.recap_scene(&scene, auto);
        let data = serde_json::json!({ "scene": scene });
        self.emit("program.scene", data.clone());
        Ok(data)
    }

    fn editor(&self) -> Result<Arc<dyn Editor>, ApiError> {
        self.editor
            .clone()
            .ok_or_else(|| ApiError::not_found("this engine has no editable config"))
    }

    fn get_edit(&self) -> Reply {
        Ok(serde_json::json!(self.editor()?.state()))
    }

    /// What the scene editor draws: the canvas, every scene and source as written in the
    /// config (all profiles, since edits address the file), and each running source's frame
    /// size. Outputs and encoders are left out.
    fn get_edit_config(&self) -> Reply {
        let e = self.editor()?;
        let c = e.config();
        let state = e.state();
        let sizes: serde_json::Map<String, serde_json::Value> = match &self.screenshots {
            Some(shots) => c
                .sources
                .iter()
                .filter_map(|s| {
                    let (w, h) = shots.size(s.id.as_str())?;
                    Some((s.id.to_string(), serde_json::json!([w, h])))
                })
                .collect(),
            None => Default::default(),
        };
        Ok(serde_json::json!({
            "seq": state.seq,
            "can_undo": state.can_undo,
            "can_redo": state.can_redo,
            "canvas": c.canvas,
            "program_scene": c.program_scene,
            "active_profile": c.active_profile,
            "profiles": c.profiles,
            "sources": c.sources,
            "scenes": c.scenes,
            "sizes": sizes,
        }))
    }

    /// Edits start and stop sources, which blocks: run them off the async workers. A refused
    /// edit is a 409 with the reason.
    async fn edit(&self, what: Edit) -> Reply {
        let e = self.editor()?;
        let before = self.get_profiles().map(|p| p["active"].clone()).ok();
        let done = tokio::task::spawn_blocking(move || {
            let change = match what {
                Edit::Apply(op) => e.apply(*op),
                Edit::Undo => e.undo(),
                Edit::Redo => e.redo(),
            }?;
            Ok::<_, String>(serde_json::json!({ "change": change, "state": e.state() }))
        })
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| ApiError::new(StatusCode::CONFLICT, e))?;
        // Any change, an undo of a rule edit included, may have moved the event rules.
        if let Ok(e) = self.editor() {
            *self.alerts.rules.write().unwrap() = e.config().alerts.actions;
        }
        self.emit("scene.edited", done.clone());
        // Any change of profile, undo and redo included, is announced as a switch.
        if let Ok(after) = self.get_profiles()
            && Some(&after["active"]) != before.as_ref()
        {
            self.emit("profile.switched", after);
            // The new profile starts on its own scene.
            if let Ok(p) = self.get_program() {
                self.emit("program.scene", serde_json::json!({ "scene": p["scene"] }));
            }
        }
        Ok(done)
    }

    /// `edit.apply` / `POST /edit`: what a `scenes:edit` token may send. The event rules fire
    /// plugin actions, so they change only through `stream-events.actions.set` (`admin`).
    async fn edit_scenes(&self, op: castwright_core::edit::Op) -> Reply {
        if op.admin_only() {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "the event rules change through stream-events.actions.set, which needs admin",
            ));
        }
        self.edit(Edit::Apply(Box::new(op))).await
    }

    /// The rig profiles in the config and which is active.
    fn get_profiles(&self) -> Reply {
        let c = self.editor()?.config();
        let active = c.active().map(|p| p.id.as_str().to_string());
        Ok(serde_json::json!({
            "active": active,
            "profiles": c.profiles.iter().map(|p| serde_json::json!({
                "id": p.id.as_str(),
                "name": p.name,
                "active": Some(p.id.as_str()) == active.as_deref(),
            })).collect::<Vec<_>>(),
        }))
    }

    /// Switch rig profile: the `switch-profile` edit. The engine refuses it on air (409).
    async fn switch_profile(&self, req: ProfileSwitch) -> Reply {
        let id = castwright_core::model::Id::new(req.profile);
        let mut done = self
            .edit(Edit::Apply(Box::new(
                castwright_core::edit::Op::SwitchProfile { profile: Some(id) },
            )))
            .await?;
        done["profiles"] = self.get_profiles()?;
        Ok(done)
    }

    /// A profile the layout routes may name: one of the config's, or [`DEFAULT_PROFILE`] when
    /// it has none, or a stream type's `layout`.
    fn layout_profile(&self, profile: &str) -> Result<Arc<dyn Layouts>, ApiError> {
        let layouts = self
            .layouts
            .clone()
            .ok_or_else(|| ApiError::not_found("this engine keeps no layouts"))?;
        let c = self.editor()?.config();
        let known = if c.profiles.is_empty() {
            profile == DEFAULT_PROFILE
        } else {
            c.profile(&castwright_core::model::Id::new(profile))
                .is_some()
        } || self.is_type_layout(profile);
        if !known {
            return Err(ApiError::not_found(format!("no profile `{profile}`")));
        }
        Ok(layouts)
    }

    fn get_layout(&self, profile: &str) -> Reply {
        let layout = self
            .layout_profile(profile)?
            .get(profile)
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        Ok(serde_json::json!({ "profile": profile, "layout": layout }))
    }

    fn set_layout(&self, profile: &str, layout: serde_json::Value) -> Reply {
        self.layout_profile(profile)?
            .put(profile, layout.clone())
            .map_err(|e| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, e))?;
        let data = serde_json::json!({ "profile": profile, "layout": layout });
        self.emit("profile.layout", serde_json::json!({ "profile": profile }));
        Ok(data)
    }

    fn get_live(&self) -> Reply {
        let l = self
            .live
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no outputs configured"))?;
        Ok(live_json(l.as_ref()))
    }

    /// Check what going live needs, without calling YouTube: a client looking isn't a go-live.
    /// Blocks, so it runs off the async workers.
    async fn preflight(&self) -> Reply {
        let l = self
            .live
            .clone()
            .ok_or_else(|| ApiError::not_found("no outputs configured"))?;
        let report = tokio::task::spawn_blocking(move || l.preflight_idle())
            .await
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(preflight_json(&report))
    }

    /// Try again to put the YouTube broadcasts on air. A refusal (not live, no YouTube
    /// destination) is a 409. Announces `live` with what's changed.
    async fn retry_youtube(&self) -> Reply {
        let l = self
            .live
            .clone()
            .ok_or_else(|| ApiError::not_found("no outputs configured"))?;
        let (r, now) = tokio::task::spawn_blocking(move || {
            let r = l.retry_youtube();
            (r, live_json(l.as_ref()))
        })
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let r = r.map_err(|e| ApiError::new(StatusCode::CONFLICT, e))?;
        self.emit("live", now);
        Ok(r)
    }

    /// Whether a stream info call must be kept from YouTube: any while off air, since each
    /// spends the day's quota (#940). Only the user can `ask` for it then; a plugin's (or a
    /// scoped token's) `ask` changes nothing.
    fn keep_from_youtube(&self, role: &auth::Role, ask: bool) -> bool {
        !(ask && role.is_admin()) && self.live.as_ref().is_some_and(|l| l.live_since().is_none())
    }

    /// What the platforms say the stream is called. Asks them, so it blocks. Off air, YouTube's
    /// part is what's kept for the next go-live, unless the user asks for YouTube's own.
    async fn get_stream_info(&self, ask_youtube: bool, role: &auth::Role) -> Reply {
        let kept = self.keep_from_youtube(role, ask_youtube);
        let i = self
            .stream_info
            .clone()
            .ok_or_else(|| ApiError::not_found("no platform sign-ins"))?;
        let info =
            tokio::task::spawn_blocking(move || if kept { i.get_off_air() } else { i.get() })
                .await
                .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        self.note_titles(&info);
        Ok(info)
    }

    /// Change the stream's title, category or tags; a refusal (a bad tag, an unknown category,
    /// a platform saying no) is a 400 with the reason. Announced as `stream-info`. Off air, a
    /// YouTube change is kept for the next go-live, unless the user's change has
    /// `"ask_youtube": true`.
    async fn set_stream_info(&self, mut change: serde_json::Value, role: &auth::Role) -> Reply {
        let ask = match change.as_object_mut().and_then(|c| c.remove("ask_youtube")) {
            None => false,
            Some(serde_json::Value::Bool(ask)) => ask,
            Some(_) => {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "`ask_youtube` is true or false",
                ));
            }
        };
        let kept = self.keep_from_youtube(role, ask);
        let i = self
            .stream_info
            .clone()
            .ok_or_else(|| ApiError::not_found("no platform sign-ins"))?;
        let after = tokio::task::spawn_blocking(move || {
            if kept {
                i.set_off_air(change)
            } else {
                i.set(change)
            }
        })
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e))?;
        self.emit("stream-info", after.clone());
        self.note_titles(&after);
        // A title with a stream type's keyword picks that type (off air only).
        let mut after = after;
        if let Some(t) = self.follow_title(&after) {
            after["stream_type"] = t;
        }
        Ok(after)
    }

    /// Going live resolves stream keys and builds pipelines, so it blocks: run it off the
    /// async workers, and refuse cleanly (409) when it fails. Unless `force`d, going live runs
    /// preflight first and refuses while a fatal problem stands.
    async fn set_live(&self, live: bool, end_broadcast: bool, force: bool) -> Reply {
        let l = self
            .live
            .clone()
            .ok_or_else(|| ApiError::not_found("no outputs configured"))?;
        if live && !force && l.live_since().is_none() {
            let check = l.clone();
            let report = tokio::task::spawn_blocking(move || check.preflight())
                .await
                .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            self.emit("preflight", preflight_json(&report));
            if !report.clear() {
                return Err(ApiError::new(StatusCode::CONFLICT, report.refusal()));
            }
        }
        let was_recording = l.recording_since().is_some();
        // The YouTube videos, read before the stop can clear them, for the recap.
        let videos = if live {
            Vec::new()
        } else {
            recap::youtube_videos(&l.details())
        };
        let done = tokio::task::spawn_blocking(move || {
            l.set_live(live, end_broadcast)
                .map(|()| live_json(l.as_ref()))
        })
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let data = done.map_err(|e| ApiError::new(StatusCode::CONFLICT, e))?;
        self.recap_videos(&videos);
        self.stream_live_changed(live, end_broadcast);
        if !live {
            // Off air: uploads held by going live carry on (#858).
            self.kick_uploads();
        }
        if live {
            self.recap_videos(&recap::youtube_videos(&data));
        }
        self.emit("live", data.clone());
        // Going live records too, and going off air stops that recording: say so.
        if data["recording"].as_bool() != Some(was_recording) {
            self.emit("record", data.clone());
        }
        Ok(data)
    }

    /// Start or stop recording. Blocks like going live, so it runs off the async workers.
    async fn set_recording(&self, on: bool) -> Reply {
        let l = self
            .live
            .clone()
            .ok_or_else(|| ApiError::not_found("no outputs configured"))?;
        let done = tokio::task::spawn_blocking(move || {
            l.set_recording(on).map(|path| {
                let mut v = live_json(l.as_ref());
                v["path"] = serde_json::json!(path);
                v
            })
        })
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let data = done.map_err(|e| ApiError::new(StatusCode::CONFLICT, e))?;
        self.emit("record", data.clone());
        // A stopped recording may be what held an upload.
        if !on {
            self.kick_uploads();
        }
        Ok(data)
    }

    /// Pause or resume the running recording (#71). Pausing a paused recording, or resuming a
    /// running one, changes nothing and says nothing; with no recording running it's a 409.
    /// A change is announced as a `record` event whose `state` is `paused` or `resumed`.
    async fn pause_recording(&self, paused: bool) -> Reply {
        let l = self
            .live
            .clone()
            .ok_or_else(|| ApiError::not_found("no outputs configured"))?;
        let done = tokio::task::spawn_blocking(move || {
            l.pause_recording(paused)
                .map(|changed| (changed, live_json(l.as_ref())))
        })
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let (changed, mut data) = done.map_err(|e| ApiError::new(StatusCode::CONFLICT, e))?;
        if changed {
            let mut event = data.clone();
            event["state"] = serde_json::json!(if paused { "paused" } else { "resumed" });
            self.emit("record", event);
        }
        data["changed"] = serde_json::json!(changed);
        Ok(data)
    }

    /// A scene's items. `Err` when there are no scene items or no such scene.
    fn scene_items(&self, scene: &str) -> Result<Vec<SceneItemInfo>, ApiError> {
        let items = self
            .scene_items
            .as_ref()
            .ok_or_else(|| ApiError::not_found("this engine has no scenes"))?;
        items
            .items(scene)
            .ok_or_else(|| ApiError::not_found(format!("no scene `{scene}`")))
    }

    /// Show or hide a scene item, and announce it.
    fn set_scene_item(&self, scene: &str, id: u32, enabled: bool) -> Result<(), ApiError> {
        let items = self
            .scene_items
            .as_ref()
            .ok_or_else(|| ApiError::not_found("this engine has no scenes"))?;
        items
            .set_enabled(scene, id, enabled)
            .map_err(ApiError::not_found)?;
        self.emit(
            "scene.item",
            serde_json::json!({ "scene": scene, "item": id, "enabled": enabled }),
        );
        Ok(())
    }

    fn get_audio(&self) -> Reply {
        let a = self
            .audio
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no mixer running"))?;
        Ok(serde_json::json!({
            "strips": a.strips(),
            "buses": a.buses(),
            "monitor": a.monitor(),
            "guest": a.guest(),
            "program": a.program(),
        }))
    }

    fn set_program_audio(&self, change: ProgramChange) -> Reply {
        let a = self
            .audio
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no mixer running"))?;
        let p = a.set_program(change).map_err(ApiError::not_found)?;
        let data = serde_json::to_value(p).unwrap_or_default();
        self.emit("audio.program", data.clone());
        Ok(data)
    }

    fn get_audio_devices(&self) -> Reply {
        let devices = self.audio.as_ref().map(|a| a.devices()).unwrap_or_default();
        Ok(serde_json::json!({ "devices": devices }))
    }

    fn set_monitor(&self, change: MonitorChange) -> Reply {
        let a = self
            .audio
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no mixer running"))?;
        let m = a.set_monitor(change).map_err(ApiError::not_found)?;
        let data = serde_json::to_value(m).unwrap_or_default();
        self.emit("audio.monitor", data.clone());
        Ok(data)
    }

    fn set_bus(&self, bus: &str, change: BusChange) -> Reply {
        let a = self
            .audio
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no mixer running"))?;
        let b = a.set_bus(bus, change).map_err(ApiError::not_found)?;
        let data = serde_json::to_value(b).unwrap_or_default();
        self.emit("audio.bus", data.clone());
        Ok(data)
    }

    fn set_guest(&self, change: GuestChange) -> Reply {
        let a = self
            .audio
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no mixer running"))?;
        let g = a.set_guest(change).map_err(ApiError::not_found)?;
        let data = serde_json::to_value(g).unwrap_or_default();
        self.emit("audio.guest", data.clone());
        Ok(data)
    }

    fn set_monitor_mode(&self, source: &str, change: MonitorModeChange) -> Reply {
        let a = self
            .audio
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no mixer running"))?;
        let strip = a
            .set_monitor_mode(source, change.mode)
            .map_err(ApiError::not_found)?;
        let data = serde_json::to_value(strip).unwrap_or_default();
        self.emit("audio.strip", data.clone());
        Ok(data)
    }

    fn duck_strip(&self, source: &str, change: DuckChange) -> Reply {
        let a = self
            .audio
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no mixer running"))?;
        let strip = a
            .duck(source, change.enabled)
            .map_err(ApiError::not_found)?;
        let data = serde_json::to_value(strip).unwrap_or_default();
        self.emit("audio.strip", data.clone());
        Ok(data)
    }

    fn set_strip(&self, source: &str, change: StripChange) -> Reply {
        let a = self
            .audio
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no mixer running"))?;
        let strip = a.set(source, change).map_err(ApiError::not_found)?;
        let data = serde_json::to_value(strip).unwrap_or_default();
        self.emit("audio.strip", data.clone());
        Ok(data)
    }

    /// Names for what's running now: the editor's, when edits can change them, else the
    /// start-up catalog. Anything that looks a scene, source or output up by name reads this,
    /// so what `/edit` adds, renames or removes counts at once (#872).
    pub(crate) fn live_catalog(&self) -> Catalog {
        self.editor
            .as_ref()
            .and_then(|e| e.catalog())
            .unwrap_or_else(|| (*self.catalog).clone())
    }

    /// [`Self::live_catalog`] plus the sources running plugins offer.
    pub(crate) fn get_catalog(&self) -> Catalog {
        let mut c = self.live_catalog();
        c.plugin_sources = plugin_links::running_sources(self.plugins.as_ref(), &self.links);
        c
    }

    /// Everything a client needs to draw itself, sent when it connects.
    pub(crate) fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "version": castwright_core::VERSION,
            "catalog": self.get_catalog(),
            "profiles": self.get_profiles().ok(),
            "stream_type": self.get_stream_type().ok(),
            "program": self.get_program().ok(),
            "live": self.get_live().ok(),
            "audio": self.get_audio().ok(),
            "status": self.status(),
            "stream_events": self.stream_snapshot(&auth::Role::admin()),
            "goals": self.goals_get().ok(),
            "polls": self.polls_get().ok(),
            "predictions": self.predictions_get().ok(),
            "end_stream": self.end_stream_get().ok(),
        })
    }

    /// What a token less than `admin` gets on connecting: the parts its scopes cover. The
    /// overlay token's (`events:read`) is `version`, `stream_events`, `goals`, `polls` and
    /// `predictions` (`null` when predictions aren't set up).
    pub(crate) fn snapshot_for(&self, role: &auth::Role) -> serde_json::Value {
        let mut v = serde_json::json!({ "version": castwright_core::VERSION });
        if role.allow(scopes::EVENTS_READ) {
            v["stream_events"] = self.stream_snapshot(role).into();
            v["goals"] = self.goals_get().ok().into();
            v["polls"] = self.polls_get().ok().into();
            v["predictions"] = self.predictions_get().ok().into();
        }
        if role.allow(scopes::STATE_READ) {
            v["catalog"] = serde_json::to_value(self.get_catalog()).unwrap_or_default();
            v["profiles"] = self.get_profiles().ok().into();
            v["stream_type"] = self.get_stream_type().ok().into();
            v["program"] = self.get_program().ok().into();
            v["live"] = self.get_live().ok().into();
            v["audio"] = self.get_audio().ok().into();
            v["status"] = self.status();
        }
        v
    }

    fn data_store(&self) -> Result<&Arc<DataStore>, ApiError> {
        self.data
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no data channel"))
    }

    /// Values for keys matching `keys` (every key when empty), as `role` may see them: any
    /// token but the API token sees on-air keys and its own ([`auth::Role::may_read_key`]).
    fn get_data_as(&self, keys: &[String], role: &auth::Role) -> Reply {
        let d = self.data_store()?;
        let values = if keys.is_empty() {
            d.all()
        } else {
            d.matching(keys)
        };
        let values: serde_json::Map<String, serde_json::Value> = values
            .iter()
            .filter(|(k, e)| role.may_read_key(k, e.on_air))
            .map(|(k, e)| (k.clone(), entry_json(e)))
            .collect();
        Ok(serde_json::json!({ "values": values }))
    }

    fn get_data_key(&self, key: &str) -> Reply {
        self.get_data_key_as(key, &auth::Role::admin())
    }

    fn get_data_key_as(&self, key: &str, role: &auth::Role) -> Reply {
        let e = self
            .data_store()?
            .get(key)
            .filter(|e| role.may_read_key(key, e.on_air))
            .ok_or_else(|| ApiError::not_found(format!("no value for `{key}`")))?;
        Ok(data_json(key, &e))
    }

    /// `data.set` / `POST /data`. A token with `data:write:own` writes only under
    /// `plugin.<its id>.`, and the value is marked as by `plugin:<id>`.
    fn set_data_as(&self, req: DataSet, role: &auth::Role) -> Reply {
        // A count key (#238) is its slot provider's to write, under `data:write:own`.
        let slot = castwright_core::plugins::Providers::count_slot(&req.key);
        let provider = slot.zip(role.owner()).is_some_and(|(slot, id)| {
            role.allow(scopes::DATA_WRITE_OWN) && self.provides(id, slot)
        });
        if slot.is_some()
            && !provider
            && !role.is_admin()
            && let Some(id) = role.owner()
        {
            self.count_drop(id);
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                format!("`{}` takes writes only from its provider", req.key),
            ));
        }
        if !provider && !role.may_write_key(&req.key) {
            let prefix = role.own_prefix().unwrap_or_else(|| "plugin.<id>.".into());
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                format!("this token can only write data keys under `{prefix}`"),
            ));
        }
        let by = role
            .owner()
            .map_or_else(|| "api".to_string(), |id| format!("plugin:{id}"));
        let d = self.data_store()?;
        d.set(&req.key, req.value, &by)
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
        self.get_data_key(&req.key)
    }

    fn theme_entries(&self) -> Vec<castwright_core::theme::Entry> {
        castwright_core::theme::load(self.themes_dir.as_deref())
    }

    /// `GET /themes`: every theme, with why it isn't usable when it isn't.
    fn themes(&self) -> serde_json::Value {
        let themes: Vec<_> = self.theme_entries().iter().map(|e| e.listing()).collect();
        serde_json::json!({ "themes": themes, "active": self.active_id() })
    }

    fn active_id(&self) -> String {
        self.active_theme
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// `GET /themes/active` and `themes.active`: the active theme's id.
    fn theme_active(&self) -> Reply {
        Ok(serde_json::json!({ "id": self.active_id() }))
    }

    /// `POST /themes/active` and `themes.use`: make a valid theme the active one, the look
    /// overlays wear. Every client, overlays included, hears `themes.active`.
    fn theme_use(&self, id: &str) -> Reply {
        let entry = self.theme_entry(id)?;
        if let Err(why) = &entry.theme {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("theme `{id}` isn't valid: {}", why.join("; ")),
            ));
        }
        if let Some(dir) = self.themes_dir.as_deref() {
            castwright_core::theme::write_active(dir, id).map_err(|e| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("couldn't save the active theme: {e}"),
                )
            })?;
        }
        *self.active_theme.lock().unwrap_or_else(|e| e.into_inner()) = id.to_string();
        self.emit("themes.active", serde_json::json!({ "id": id }));
        self.theme_active()
    }

    /// A theme by id: the first with it, so a user file that takes a built-in's name (listed
    /// as invalid) never replaces the built-in.
    fn theme_entry(&self, id: &str) -> Result<castwright_core::theme::Entry, ApiError> {
        self.theme_entries()
            .into_iter()
            .find(|e| e.id == id)
            .ok_or_else(|| ApiError::not_found(format!("no theme `{id}`")))
    }

    /// `themes.get`: one theme in full, for the desk's picker and editor: its listing, the
    /// file as written, every `--cw-*` value (its base's for those it leaves out) and its CSS.
    fn theme_get(&self, id: &str) -> Reply {
        let entry = self.theme_entry(id)?;
        let mut v = serde_json::to_value(entry.listing()).unwrap_or_default();
        v["source"] = entry.source.clone().into();
        v["tokens"] = theme_tokens_json();
        if let Ok(t) = &entry.theme {
            v["vars"] = serde_json::to_value(t.all_vars()).unwrap_or_default();
            v["own"] = serde_json::to_value(&t.vars).unwrap_or_default();
            v["css"] = t.css.clone().into();
            v["stylesheet"] = t.to_css().into();
            v["faces"] = serde_json::to_value(&t.faces).unwrap_or_default();
        }
        v["assets"] = serde_json::to_value(&entry.assets).unwrap_or_default();
        Ok(v)
    }

    /// `POST /themes/check` and `themes.check`: would this theme be accepted? A refusal isn't
    /// an error here: the answer says why, in plain words, and a good theme comes back as the
    /// stylesheet it makes, so the desk can preview it before it's saved.
    /// A package's fonts and images aren't served until it's installed, so its preview
    /// stylesheet points at where they will be.
    fn theme_check(&self, req: &ThemeText) -> Reply {
        let checked = match req.package()? {
            Some(bytes) => castwright_core::theme_pack::check(&req.id, &bytes).map(|(t, _)| t),
            None => {
                // A text theme is checked against the files already installed with its id,
                // as installing it would.
                let assets = self
                    .themes_dir
                    .as_deref()
                    .map(|d| castwright_core::theme_pack::assets_in(d, &req.id))
                    .unwrap_or_default();
                castwright_core::theme::check_import_with(&req.id, &req.text, &assets)
            }
        };
        Ok(match checked {
            Ok(t) => serde_json::json!({
                "ok": true,
                "problems": [],
                "name": t.meta.name,
                "exists": self.theme_entries().iter().any(|e| e.id == req.id),
                "stylesheet": t.to_css(),
                "assets": t.assets,
            }),
            Err(problems) => serde_json::json!({ "ok": false, "problems": problems }),
        })
    }

    /// `POST /themes/install` and `themes.install`: check a theme and save it as a user theme.
    fn theme_install(&self, req: &ThemeText) -> Reply {
        use castwright_core::theme::{InstallError, install};
        let dir = self
            .themes_dir
            .as_deref()
            .ok_or_else(|| ApiError::not_found("this engine has no user themes folder"))?;
        let installed = match req.package()? {
            Some(bytes) => castwright_core::theme_pack::install(dir, &req.id, &bytes, req.replace),
            None => install(dir, &req.id, &req.text, req.replace),
        };
        let t = installed.map_err(|e| {
            let code = match e {
                InstallError::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
                InstallError::Exists(_) | InstallError::Full => StatusCode::CONFLICT,
                InstallError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            ApiError::new(code, upper_first(&e.to_string()))
        })?;
        self.emit("themes.changed", serde_json::json!({ "id": t.id }));
        if t.id == self.active_id() {
            // Overlays don't hear `themes.changed`; this tells them to fetch the new look.
            self.emit("themes.active", serde_json::json!({ "id": t.id }));
        }
        self.theme_get(&t.id)
    }

    /// `GET /themes/<id>.css`: a valid theme as a stylesheet of `--cw-*` variables, or
    /// `GET /themes/<id>.cwtheme.toml`: the file as written, to share. `GET /themes/active.css`
    /// is the active theme, or its base built-in if that theme has broken since.
    fn theme_file(&self, file: &str) -> Result<axum::response::Response, ApiError> {
        use axum::response::IntoResponse;
        if let Some(id) = file.strip_suffix(castwright_core::theme_pack::EXTENSION) {
            let entry = self.theme_entry(id)?;
            let bytes = castwright_core::theme_pack::export(self.themes_dir.as_deref(), &entry)
                .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
            return Ok((
                [
                    (
                        axum::http::header::CONTENT_TYPE,
                        "application/zip".to_string(),
                    ),
                    (axum::http::header::CACHE_CONTROL, "no-cache".to_string()),
                    (
                        axum::http::header::X_CONTENT_TYPE_OPTIONS,
                        "nosniff".to_string(),
                    ),
                    (
                        axum::http::header::CONTENT_DISPOSITION,
                        format!(
                            "attachment; filename=\"{id}{}\"",
                            castwright_core::theme_pack::EXTENSION
                        ),
                    ),
                ],
                bytes,
            )
                .into_response());
        }
        if let Some(id) = file.strip_suffix(castwright_core::theme::EXTENSION) {
            let entry = self.theme_entry(id)?;
            let text = entry
                .source
                .ok_or_else(|| ApiError::not_found(format!("theme `{id}` can't be read")))?;
            return Ok((
                [
                    (
                        axum::http::header::CONTENT_TYPE,
                        "text/plain; charset=utf-8".to_string(),
                    ),
                    (axum::http::header::CACHE_CONTROL, "no-cache".to_string()),
                    (
                        axum::http::header::X_CONTENT_TYPE_OPTIONS,
                        "nosniff".to_string(),
                    ),
                    (
                        axum::http::header::CONTENT_DISPOSITION,
                        format!(
                            "attachment; filename=\"{id}{}\"",
                            castwright_core::theme::EXTENSION
                        ),
                    ),
                ],
                text,
            )
                .into_response());
        }
        let id = file.strip_suffix(".css").ok_or_else(|| {
            ApiError::not_found(
                "themes are served as `/themes/<id>.css`, `/themes/<id>.cwtheme.toml` or \
                 `/themes/<id>.cwtheme`",
            )
        })?;
        let entries = self.theme_entries();
        let css = |css: String| {
            (
                [
                    (axum::http::header::CONTENT_TYPE, "text/css; charset=utf-8"),
                    (axum::http::header::CACHE_CONTROL, "no-cache"),
                    (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                ],
                css,
            )
                .into_response()
        };
        if id == "active" {
            return Ok(css(castwright_core::theme::active_css(
                &entries,
                &self.active_id(),
            )));
        }
        // The first with this id: built-ins come first, so a user file that takes a
        // built-in's name (listed as invalid) never replaces it.
        let entry = entries
            .iter()
            .find(|e| e.id == id)
            .ok_or_else(|| ApiError::not_found(format!("no theme `{id}`")))?;
        let theme = entry.theme.as_ref().map_err(|why| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("theme `{id}` isn't valid: {}", why.join("; ")),
            )
        })?;
        Ok(css(theme.to_css()))
    }

    /// `GET /themes/<id>/fonts/<file>` and `/themes/<id>/images/<file>`: a file a `.cwtheme`
    /// package installed (#177), with its own type and `nosniff`. Open like the overlay
    /// assets ([`auth`]): a stylesheet's `url()` can't carry the token.
    fn theme_asset(
        &self,
        id: &str,
        folder: &str,
        name: &str,
    ) -> Result<axum::response::Response, ApiError> {
        use axum::response::IntoResponse;
        let missing = || ApiError::not_found(format!("theme `{id}` has no `{folder}/{name}`"));
        let dir = self.themes_dir.as_deref().ok_or_else(missing)?;
        let (path, ty) =
            castwright_core::theme_pack::asset_file(dir, id, folder, name).ok_or_else(missing)?;
        let bytes = std::fs::read(path).map_err(|_| missing())?;
        Ok((
            [
                (axum::http::header::CONTENT_TYPE, ty),
                (axum::http::header::CACHE_CONTROL, "no-cache"),
                (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            bytes,
        )
            .into_response())
    }

    /// The meter push: each strip's peak by source id, and the rest of the mix's levels
    /// under [`castwright_core::audio::METERS_MIX_KEY`] (booth#143).
    fn meters(&self) -> Option<serde_json::Value> {
        let a = self.audio.as_ref()?;
        let strips = a.strips();
        let mut out: serde_json::Map<String, serde_json::Value> = strips
            .iter()
            .map(|s| (s.source.clone(), s.peak_db.into()))
            .collect();
        out.insert(
            castwright_core::audio::METERS_MIX_KEY.into(),
            mix_levels(a.as_ref(), &strips),
        );
        Some(out.into())
    }
}

/// Everything in the meter push beside the strips' peaks: the buses', the monitor's, the guest
/// send's and Program's levels, how far each strip is ducked, and whether each gate is open.
/// `monitor` and `guest` are left out where there's no such bus, `program` where there's no
/// master section; a `null` level is silence.
fn mix_levels(a: &dyn Audio, strips: &[StripInfo]) -> serde_json::Value {
    use serde_json::{Map, Value, json};
    let mut mix = Map::new();
    if let Some(p) = a.program() {
        mix.insert(
            "program".into(),
            json!({
                "momentary_lufs": p.momentary_lufs,
                "short_term_lufs": p.short_term_lufs,
                "true_peak_db": p.true_peak_db,
                "auto_gain_db": p.auto_gain_db,
                "limiter_db": p.limiter_db,
            }),
        );
    }
    let buses: Map<String, Value> = a
        .buses()
        .into_iter()
        .map(|b| (b.id, b.peak_db.into()))
        .collect();
    mix.insert("buses".into(), buses.into());
    if let Some(m) = a.monitor() {
        mix.insert("monitor".into(), m.peak_db.into());
    }
    if let Some(g) = a.guest() {
        mix.insert("guest".into(), g.peak_db.into());
    }
    let ducked: Map<String, Value> = strips
        .iter()
        .map(|s| (s.source.clone(), s.ducked_db.into()))
        .collect();
    mix.insert("ducked_db".into(), ducked.into());
    let gates: Map<String, Value> = strips
        .iter()
        .filter_map(|s| Some((s.source.clone(), s.gate_open?.into())))
        .collect();
    mix.insert("gate_open".into(), gates.into());
    mix.into()
}

/// The engine's HTTP router with nothing to report beyond health.
pub fn router() -> Router {
    router_with(
        Arc::new(|| serde_json::json!({ "units": {} })),
        Controls::default(),
    )
}

/// The engine's HTTP router, with `/status` answered by `status`.
pub fn router_with_status(status: StatusFn) -> Router {
    router_with(status, Controls::default())
}

/// The full router: health, status, the WebSocket API at `/ws`, and — when the engine has
/// them — scene switching, the audio mixer and going live.
pub fn router_with(status: StatusFn, controls: Controls) -> Router {
    Api::new(status, controls).router()
}

/// The API over one set of controls. Its routers share an event channel, so a scene switched
/// over one protocol is announced on every other.
#[derive(Clone)]
pub struct Api {
    state: AppState,
}

impl Api {
    pub fn new(status: StatusFn, controls: Controls) -> Self {
        let events = tokio::sync::broadcast::channel(256).0;
        let slots = providers::Slots {
            plugins: controls.plugins.clone(),
            fallback: Arc::default(),
        };
        if let Some(data) = &controls.data {
            // Count keys take writes only from their slot's provider (#238).
            let gate = slots.clone();
            data.set_gate(Arc::new(move |key, by| gate.gate(key, by)));
            let tx: tokio::sync::broadcast::Sender<Event> = events.clone();
            data.subscribe(move |key, entry| {
                let _ = tx.send(Event {
                    event: "data.changed",
                    data: data_json(key, entry),
                });
            });
            // The job card, announced when it changes (#686).
            bench::watch_job(data, events.clone());
        }
        let api = Self {
            state: AppState {
                status,
                program: controls.program,
                audio: controls.audio,
                live: controls.live,
                screenshots: controls.screenshots,
                scene_items: controls.scene_items,
                editor: controls.editor,
                layouts: controls.layouts,
                stream_info: controls.stream_info,
                accounts: controls.accounts,
                stream_type: Arc::default(),
                data: controls.data,
                program_shm: controls.program_shm,
                events,
                token: controls.token.map(Arc::from),
                overlay_token: overlay_token::OverlayToken::new(
                    controls.overlay_token,
                    controls.rotate_overlay_token,
                ),
                tokens: Arc::new(tokens::TokenStore::open(None)),
                recaps: controls
                    .stream_events
                    .as_ref()
                    .and_then(|s| recap::open(&s.lock().unwrap())),
                chatters: Arc::default(),
                chatters_pruned: Arc::default(),
                stream_events: controls.stream_events,
                goals: controls.goals,
                platform_goals: Arc::default(),
                totals_throttle: Arc::default(),
                credits_cue: credits::LastCue::default(),
                credits_config: Arc::new(controls.credits_config),
                alerts: Arc::new(alerts::Alerts::new(controls.alerts)),
                catalog: Arc::new(controls.catalog),
                active_theme: Arc::new(std::sync::Mutex::new(
                    controls
                        .themes_dir
                        .as_deref()
                        .and_then(castwright_core::theme::read_active)
                        .unwrap_or_else(|| "dark".into()),
                )),
                themes_dir: controls.themes_dir.map(Arc::from),
                obs_probe: controls.obs_probe,
                obs_dirs: Arc::new(
                    controls
                        .obs_dirs
                        .unwrap_or_else(import_obs::default_obs_dirs),
                ),
                stats_base: Arc::default(),
                started: std::time::Instant::now(),
                stills: Arc::new(tokio::sync::Semaphore::new(1)),
                slots,
                providers_file: None,
                plugins_file: None,
                plugin_control: Arc::default(),
                plugins: controls.plugins,
                links: plugin_links::PluginLinks::default(),
                chat: Arc::default(),
                dropped: Arc::default(),
                renamed_data: Arc::default(),
                auto_switch: Arc::default(),
                device_controls: Arc::default(),
                radio: Arc::default(),
                polls: Arc::default(),
                poll_platforms: Arc::default(),
                markers: controls.markers,
                markers_config: controls.markers_config,
                marker_platforms: Arc::default(),
                ads: Arc::new(ads::AdsRun::new(controls.ads_config)),
                clip_cutter: Arc::default(),
                clips_config: controls.clips_config,
                clips_run: Arc::default(),
                uploader: Arc::default(),
                uploads: Arc::default(),
                treats: None,
                treat_queue: None,
                points: controls.points,
                #[cfg(test)]
                points_said: Arc::default(),
                bench: Arc::new(bench::Bench {
                    config: controls.bench,
                    ..Default::default()
                }),
                #[cfg(test)]
                bench_said: Arc::default(),
                dj: Arc::new(dj::Dj {
                    config: controls.dj,
                    store: controls.dj_tracklists,
                    ..Default::default()
                }),
                #[cfg(test)]
                dj_said: Arc::default(),
                predictions: controls.predictions,
                #[cfg(test)]
                predictions_said: Arc::default(),
                end_stream: Arc::default(),
                end_stream_config: controls.end_stream,
            },
        };
        // The job settles its prediction (#686).
        api.state.follow_job();
        api.state.copy_renamed_data();
        api
    }

    /// Keeps extra tokens ([`tokens`]) in `path` (ids, scopes and hashes, mode 0600), reading
    /// the ones already there. Without it they live in memory and are gone at the next start.
    /// Keeps the treats waiting to be ordered ([`treat_queue`]).
    pub fn with_treat_queue(mut self, q: castwright_core::treat_queue::TreatQueue) -> Self {
        self.state.treat_queue = Some(Arc::new(std::sync::Mutex::new(q)));
        self
    }

    /// Keeps the treat menu ([`treats`]) the booth edits and castwright-relay serves.
    pub fn with_treat_menu(mut self, menu: treats::TreatMenu) -> Self {
        self.state.treats = Some(menu);
        self
    }

    pub fn with_tokens_file(mut self, path: std::path::PathBuf) -> Self {
        self.state.tokens = Arc::new(tokens::TokenStore::open(Some(path)));
        self
    }

    /// The plugins connected over `/ws` (#235): who said `plugin.hello`, and the way to
    /// send them `plugin.shutdown` or hang up.
    pub fn plugin_links(&self) -> plugin_links::PluginLinks {
        self.state.links.clone()
    }

    /// Running plugins' `base_url`s, for browser sources at `plugin://` URLs (#239).
    pub fn plugin_urls(&self) -> plugin_links::PluginUrls {
        plugin_links::PluginUrls {
            plugins: self.state.plugins.clone(),
            links: self.state.links.clone(),
        }
    }

    /// Makes a managed plugin's token for this start (#235): id `id`, holding `scopes`
    /// (the grant; `admin` and unknown names are dropped). Kept in memory only, never on
    /// disk or in `tokens.list`, and it replaces the previous start's. Returns the secret.
    pub fn plugin_token(&self, id: &str, scopes: &[String]) -> Result<String, String> {
        self.state.tokens.mint(id, scopes).map_err(|e| e.message)
    }

    /// Revokes a managed plugin's token: it stops working, and its sockets close.
    pub fn revoke_plugin_token(&self, id: &str) {
        self.state.tokens.unmint(id);
    }

    /// Announces a plugin's new state to `admin` connections as `plugin.state`.
    pub fn plugin_state(&self, change: &castwright_core::plugins::Change) {
        self.state.emit("plugin.state", change.to_json());
    }

    /// Keeps `providers.set`'s slots ([`providers`]) in `path`, and reads the ones already
    /// there over `[providers]` now. Returns the problems reading it, for the log. Without
    /// it, a change lasts until the engine stops.
    pub fn with_providers_file(mut self, path: std::path::PathBuf) -> (Self, Vec<String>) {
        let problems = self.state.load_providers(&path);
        self.state.providers_file = Some(Arc::from(path));
        (self, problems)
    }

    /// Keeps `plugins.enable`/`disable`/`grant`'s changes ([`plugins`]) in `path`, and reads
    /// the ones already there over the config's `[plugins.*]` now. Returns the problems
    /// reading it, for the log. Without it, a change lasts until the engine stops.
    pub fn with_plugins_file(mut self, path: std::path::PathBuf) -> (Self, Vec<String>) {
        let problems = self.state.load_plugins(&path);
        self.state.plugins_file = Some(Arc::from(path));
        (self, problems)
    }

    /// Hands the API the plugin supervisor, for `plugins.restart` and `plugins.log`. Only the
    /// first call counts.
    pub fn set_plugin_control(&self, control: Arc<dyn plugins::PluginControl>) {
        let _ = self.state.plugin_control.set(control);
    }

    /// Hands the API the engine's scene switcher, for `/auto-switch` ([`auto_switch`]). Only
    /// the first call counts.
    pub fn set_auto_switch(&self, switcher: Arc<dyn auto_switch::AutoSwitch>) {
        let _ = self.state.auto_switch.set(switcher);
    }

    /// Hands the API the engine's camera controls, for `/sources/{id}/controls`
    /// ([`device_controls`]). Only the first call counts.
    pub fn set_device_controls(&self, d: Arc<dyn device_controls::DeviceControls>) {
        let _ = self.state.device_controls.set(d);
    }

    /// Hands the API the engine's radio outputs, for `/radio` ([`radio`]); their changes go out
    /// as `radio` events. Only the first call counts.
    pub fn set_radio(&self, r: Arc<dyn radio::Radio>) {
        if self.state.radio.set(r.clone()).is_ok() {
            let state = self.state.clone();
            r.watch(Arc::new(move |status| {
                // A radio that follows the CDJs may have started or stopped (#857).
                state.dj.wake.notify_one();
                state.emit("radio", status);
            }));
        }
    }

    /// Hands the API the engine's poll platforms, for `/polls` ([`polls`]). Only the first
    /// call counts; without one, starting a poll is a 404.
    pub fn set_poll_platforms(&self, p: Arc<dyn polls::PollPlatforms>) {
        let _ = self.state.poll_platforms.set(p);
    }

    /// Hands the API what asks the platforms for their own stream markers ([`markers`]).
    /// Only the first call counts; without one, markers are only Castwright's.
    pub fn set_marker_platforms(&self, p: Arc<dyn markers::MarkerPlatforms>) {
        let _ = self.state.marker_platforms.set(p);
    }

    /// Hands the API what reads Twitch's ad schedule and snoozes it ([`ads`], #870). Only
    /// the first call counts; without one, ad breaks still show but nothing is read or snoozed.
    pub fn set_ad_platforms(&self, p: Arc<dyn ads::AdPlatforms>) {
        self.state.ads.set_platforms(p);
    }

    /// A Twitch ad break began (EventSub's `channel.ad_break.begin`): announced as `ads`,
    /// and the break scene goes up when the config names one.
    pub fn ad_break(&self, b: castwright_core::ads::AdBreak) {
        self.state.ad_break(b);
    }

    /// The ad state's clock, about once a second ([`ads`]): going live reads the schedule, a
    /// break ends on time, the slow timer reads it again.
    pub fn ads_tick(&self) {
        let _ = self.state.ads_tick();
    }

    /// Hands the API what cuts clips from the recordings ([`clips`]). Only the first call
    /// counts; without one, there are no clips.
    pub fn set_clip_cutter(&self, c: Arc<dyn clips::ClipCutter>) {
        if self.state.clip_cutter.set(c).is_ok() {
            // A trim an earlier run left queued or mid-render picks up now, unless live.
            self.state.kick_clips();
        }
    }

    /// Hands the API what uploads recordings after a stream ([`uploads`]). Only the first call
    /// counts; without one, nothing uploads. Opens the queue and starts on what's waiting.
    pub fn set_uploader(&self, u: Arc<dyn uploads::Uploader>) {
        if self.state.uploader.set(u.clone()).is_ok() {
            self.state.uploads_open(u.as_ref());
        }
    }

    /// The upload queue's timer: forgets old jobs and starts what may run now (a retry whose
    /// wait is over, a job a recording held).
    pub fn uploads_tick(&self) {
        self.state.uploads_tick();
    }

    /// A platform's counts for the current poll (#443): Twitch's EventSub progress and end,
    /// YouTube's tally from the live chat. A `poll` event goes out when they moved.
    pub fn poll_update(&self, u: &castwright_core::polls::PollUpdate) {
        self.state.poll_update(u);
    }

    /// The engine's YouTube chat feed (#529), to `chat:feed:youtube` connections: chat
    /// messages and removals as the live chat reader gets them, and the reader's state. Names
    /// other than the four `chat.youtube.*` events are dropped.
    pub fn youtube_chat_feed(&self, event: &str, data: serde_json::Value) {
        match event {
            "chat.youtube.message" => self.state.emit("chat.youtube.message", data),
            "chat.youtube.delete" => self.state.emit("chat.youtube.delete", data),
            "chat.youtube.delete-user" => self.state.emit("chat.youtube.delete-user", data),
            "chat.youtube.feed" => self.state.emit("chat.youtube.feed", data),
            _ => {}
        }
    }

    /// A mic alert from the engine (#611), as `audio.alert`: a battery to swap, an input lost
    /// or back, someone talking into a muted mic and that being over (#874).
    pub fn audio_alert(&self, data: serde_json::Value) {
        self.state.emit("audio.alert", data);
    }

    /// A strip's battery or input changed (#611): `audio.strip` with the whole strip, as when
    /// a fader moves. Nothing when there's no such strip.
    pub fn audio_strip_changed(&self, source: &str) {
        let strip = self
            .state
            .audio
            .as_ref()
            .and_then(|a| a.strips().into_iter().find(|s| s.source == source));
        if let Some(s) = strip {
            self.state
                .emit("audio.strip", serde_json::to_value(s).unwrap_or_default());
        }
    }

    /// The scene on program, if there's a program.
    pub fn program_scene(&self) -> Option<String> {
        self.state.program.as_ref().map(|p| p.current())
    }

    /// Switches program to `scene` the way `SetCurrentProgramScene` and `POST /program/scene`
    /// do, with the scene's or the show's transition, announcing `program.scene`.
    pub fn switch_program(&self, scene: &str) -> Result<(), ApiError> {
        self.state
            .switch(SwitchRequest {
                scene: scene.to_string(),
                transition: None,
                duration_ms: 0,
            })
            .map(|_| ())
    }

    /// Switches program to `scene` with `transition`, announcing `program.scene`: what switch
    /// rules use ([`castwright_core::switch_rules`]).
    pub fn switch_program_with(
        &self,
        scene: &str,
        transition: castwright_core::switch_rules::TransitionSpec,
    ) -> Result<(), ApiError> {
        use castwright_core::switch_rules::TransitionSpec;
        let (kind, duration_ms) = match transition {
            TransitionSpec::Cut => (TransitionKind::Cut, 0),
            TransitionSpec::Fade { ms } => (TransitionKind::Fade, ms),
        };
        self.state
            .switch_as(
                SwitchRequest {
                    scene: scene.to_string(),
                    transition: Some(kind),
                    duration_ms,
                },
                true,
            )
            .map(|_| ())
    }

    /// The config as it stands, when this engine has an editable one.
    pub fn config(&self) -> Option<castwright_core::Config> {
        self.state.editor.as_ref().map(|e| e.config())
    }

    /// A unit's state in `/status` (`live`, `down`, …), if it's there.
    pub fn unit_state(&self, id: &str) -> Option<String> {
        (self.state.status)()["units"][id]["state"]
            .as_str()
            .map(str::to_string)
    }

    /// The native API: HTTP routes, `/ws` and the control page.
    pub fn router(&self) -> Router {
        native_router(self.state.clone())
    }

    /// The obs-websocket v5 subset, for tools built for OBS. `password` turns on its
    /// challenge–response auth; without one, serve it on loopback only.
    pub fn obs_router(&self, password: Option<String>) -> Router {
        obs::router(self.state.clone(), password)
    }

    /// Records a stream event from one of the engine's own platform clients (EventSub,
    /// YouTube live chat, …) and announces it, keeping its platform. Returns the event as
    /// stored (`{"event": …}`) or `{"duplicate": true}`.
    ///
    /// A Twitch or YouTube event is dropped, answered `{"dropped": "not-provider"}`, while
    /// that platform's events slot isn't `engine` ([`providers`], #238).
    pub fn record_stream_event(
        &self,
        e: castwright_core::stream_events::StreamEvent,
    ) -> Result<serde_json::Value, ApiError> {
        if let Some(slot) = stream_events::events_slot(e.platform)
            && !self.state.engine_provides(slot)
        {
            return Ok(serde_json::json!({ "dropped": "not-provider" }));
        }
        self.state.record(e)
    }

    /// Records a stream event like [`Api::record_stream_event`], but never queues an alert:
    /// it lands on the hit list, in the totals and in the credits, not on the alert box. For a
    /// Patreon pledge that came in off air and is recorded on go-live (#434).
    pub fn record_stream_event_quietly(
        &self,
        e: castwright_core::stream_events::StreamEvent,
    ) -> Result<serde_json::Value, ApiError> {
        if let Some(slot) = stream_events::events_slot(e.platform)
            && !self.state.engine_provides(slot)
        {
            return Ok(serde_json::json!({ "dropped": "not-provider" }));
        }
        self.state.record_with(e, false)
    }

    /// The latest Patreon roster for the credits (#689): every active patron by tier, kept in
    /// memory. A change goes out in `stream.totals`, which carries the credits. Without stream
    /// events it's dropped.
    pub fn set_patrons(&self, roster: Option<castwright_core::credits::Roster>) {
        let Some(store) = &self.state.stream_events else {
            return;
        };
        let changed = store.lock().unwrap().set_patrons(roster);
        if changed {
            self.state.send_totals();
        }
    }

    /// A platform's own goals changed (#279: Twitch's `channel.goal.*` and its seed from
    /// `GET /helix/goals`). They're kept in memory and shown read-only in `goals.get`, and a
    /// `goals` event goes out.
    pub fn platform_goals(&self, u: castwright_core::goals::PlatformGoalUpdate) {
        self.state.platform_goals_update(u);
    }

    /// Pays a minute of viewer points when one is due ([`points`], #684). The engine calls it
    /// every few seconds; it pays only while live, and only once a minute.
    pub fn points_tick(&self) {
        self.state.points_tick();
    }

    /// Whether the CDJ listener ([`dj`], #685) should run now: `[dj] enabled`, and either on
    /// air with a DJ title that isn't a bench one, or a radio that follows the CDJs running
    /// (#857).
    pub async fn dj_should_run(&self) -> bool {
        self.state.dj_should_run().await
    }

    /// Returns once something [`Self::dj_should_run`] depends on may have changed (a radio
    /// started or stopped), so the listener needn't wait for its next check.
    pub async fn dj_wake(&self) {
        self.state.dj_wake().await;
    }

    /// What the CDJ listener sees, about once a second: the deck now playing (`None` for
    /// nothing) and whether it's running. Sets the `dj.*` keys and logs the tracklist.
    pub fn dj_update(&self, np: Option<castwright_core::dj::NowPlaying>, running: bool) {
        self.state.dj_update(np, running);
    }

    /// Keeps the open stream's chatter counts on disk (#688): follows the open stream (and,
    /// on the first call after a start mid-stream, hands viewer points who chatted lately)
    /// and writes the counts when they changed. The engine calls it every few seconds.
    pub fn chatters_tick(&self) {
        self.state.chatters_tick();
    }

    /// Applies a moderator's removal from one of the engine's own platform clients: that
    /// user's events leave the hit list and overlays (`stream.removed`). Returns
    /// `{"hidden": [id…], "messages": [id…]}`.
    ///
    /// Like events, a removal for Twitch or YouTube is dropped while that platform's events
    /// slot isn't `engine`: the provider that published the events removes them.
    pub fn remove_stream_events(
        &self,
        r: &castwright_core::stream_events::Removal,
    ) -> Result<serde_json::Value, ApiError> {
        if let Some(slot) = stream_events::events_slot(r.platform)
            && !self.state.engine_provides(slot)
        {
            return Ok(serde_json::json!({ "hidden": [], "messages": [] }));
        }
        self.state.remove(r)
    }
}

fn native_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(control_page))
        .route("/health", get(|| async { Json(Health::ok()) }))
        .route("/filters", get(|| async { Json(filter_kinds()) }))
        .route(
            "/status",
            get(|State(s): State<AppState>| async move { Json(s.status()) }),
        )
        .route(
            "/stats",
            get(|State(s): State<AppState>| async move { Json(s.stats()) }),
        )
        .route(
            "/stats/reset",
            post(|State(s): State<AppState>| async move { Json(s.stats_reset()) }),
        )
        .route(
            "/program",
            get(|State(s): State<AppState>| async move { s.get_program().map(Json) }),
        )
        .route(
            "/program/scene",
            post(
                |State(s): State<AppState>, Json(req): Json<SwitchRequest>| async move {
                    s.switch(req).map(Json)
                },
            ),
        )
        .route(
            "/audio",
            get(|State(s): State<AppState>| async move { s.get_audio().map(Json) }),
        )
        .route(
            "/audio/{source}",
            post(
                |State(s): State<AppState>,
                 axum::extract::Path(source): axum::extract::Path<String>,
                 Json(change): Json<StripChange>| async move {
                    s.set_strip(&source, change).map(Json)
                },
            ),
        )
        .route(
            "/program/audio",
            post(
                |State(s): State<AppState>, Json(change): Json<ProgramChange>| async move {
                    s.set_program_audio(change).map(Json)
                },
            ),
        )
        .route(
            "/monitor",
            post(
                |State(s): State<AppState>, Json(change): Json<MonitorChange>| async move {
                    s.set_monitor(change).map(Json)
                },
            ),
        )
        .route(
            "/buses/{bus}",
            post(
                |State(s): State<AppState>,
                 axum::extract::Path(bus): axum::extract::Path<String>,
                 Json(change): Json<BusChange>| async move {
                    s.set_bus(&bus, change).map(Json)
                },
            ),
        )
        .route(
            "/guest",
            post(
                |State(s): State<AppState>, Json(change): Json<GuestChange>| async move {
                    s.set_guest(change).map(Json)
                },
            ),
        )
        .route(
            "/audio/{source}/monitor",
            post(
                |State(s): State<AppState>,
                 axum::extract::Path(source): axum::extract::Path<String>,
                 Json(change): Json<MonitorModeChange>| async move {
                    s.set_monitor_mode(&source, change).map(Json)
                },
            ),
        )
        .route(
            "/audio/filters",
            get(|| async { Json(audio_filter_kinds()) }),
        )
        .route(
            "/audio/devices",
            get(|State(s): State<AppState>| async move { s.get_audio_devices().map(Json) }),
        )
        .route(
            "/audio/{source}/ducking",
            post(
                |State(s): State<AppState>,
                 axum::extract::Path(source): axum::extract::Path<String>,
                 Json(change): Json<DuckChange>| async move {
                    s.duck_strip(&source, change).map(Json)
                },
            ),
        )
        .route(
            "/live",
            get(|State(s): State<AppState>| async move { s.get_live().map(Json) }).post(
                |State(s): State<AppState>, Json(req): Json<LiveRequest>| async move {
                    s.set_live(req.live, req.end_broadcast, req.force)
                        .await
                        .map(Json)
                },
            ),
        )
        .route(
            "/live/preflight",
            get(|State(s): State<AppState>| async move { s.preflight().await.map(Json) }),
        )
        .route(
            "/live/youtube/retry",
            post(|State(s): State<AppState>| async move { s.retry_youtube().await.map(Json) }),
        )
        .route(
            "/stream-info",
            get(
                |State(s): State<AppState>,
                 axum::extract::Query(q): axum::extract::Query<StreamInfoAsk>,
                 ext: axum::http::Extensions| async move {
                    s.get_stream_info(q.ask_youtube, &auth::Role::of(&ext))
                        .await
                        .map(Json)
                },
            )
            .post(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 Json(change): Json<serde_json::Value>| async move {
                    s.set_stream_info(change, &auth::Role::of(&ext))
                        .await
                        .map(Json)
                },
            ),
        )
        .route(
            "/record",
            axum::routing::post(
                |State(s): State<AppState>, Json(req): Json<RecordRequest>| async move {
                    s.set_recording(req.recording).await.map(Json)
                },
            ),
        )
        .route(
            "/record/pause",
            post(
                |State(s): State<AppState>| async move { s.pause_recording(true).await.map(Json) },
            ),
        )
        .route(
            "/record/resume",
            post(
                |State(s): State<AppState>| async move { s.pause_recording(false).await.map(Json) },
            ),
        )
        .route(
            "/edit",
            get(|State(s): State<AppState>| async move { s.get_edit().map(Json) }).post(
                |State(s): State<AppState>, Json(op): Json<castwright_core::edit::Op>| async move {
                    s.edit_scenes(op).await.map(Json)
                },
            ),
        )
        .route(
            "/edit/config",
            get(|State(s): State<AppState>| async move { s.get_edit_config().map(Json) }),
        )
        .route(
            "/edit/undo",
            post(|State(s): State<AppState>| async move { s.edit(Edit::Undo).await.map(Json) }),
        )
        .route(
            "/edit/redo",
            post(|State(s): State<AppState>| async move { s.edit(Edit::Redo).await.map(Json) }),
        )
        .route(
            "/data",
            get(
                |State(s): State<AppState>, ext: axum::http::Extensions| async move {
                    s.get_data_as(&[], &auth::Role::of(&ext)).map(Json)
                },
            )
            .post(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 Json(req): Json<DataSet>| async move {
                    s.set_data_as(req, &auth::Role::of(&ext)).map(Json)
                },
            ),
        )
        .route(
            "/data/{key}",
            get(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 axum::extract::Path(key): axum::extract::Path<String>| async move {
                    s.get_data_key_as(&key, &auth::Role::of(&ext)).map(Json)
                },
            ),
        )
        .route(
            "/stream-events",
            get(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 axum::extract::Query(q): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| async move {
                    let p = stream_events::GetParams::from_query(&q)?;
                    s.stream_events(p, &auth::Role::of(&ext)).map(Json)
                },
            )
            .post(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 Json(body): Json<serde_json::Value>| async move {
                    s.stream_post(body, &auth::Role::of(&ext)).map(Json)
                },
            ),
        )
        .route(
            "/stream-events/totals",
            get(|State(s): State<AppState>| async move { s.stream_totals().map(Json) }),
        )
        .route(
            "/stream-events/alerts",
            get(
                |State(s): State<AppState>, ext: axum::http::Extensions| async move {
                    Json(s.alerts_state(&auth::Role::of(&ext)))
                },
            )
            .post(
                |State(s): State<AppState>, Json(p): Json<alerts::ControlParams>| async move {
                    s.alerts_control(p).map(Json)
                },
            ),
        )
        .route(
            "/stream-events/replay",
            post(
                |State(s): State<AppState>, Json(p): Json<alerts::ReplayParams>| async move {
                    s.alerts_replay(p).map(Json)
                },
            ),
        )
        .route(
            "/profiles",
            get(|State(s): State<AppState>| async move { s.get_profiles().map(Json) }),
        )
        .route(
            "/profiles/switch",
            post(
                |State(s): State<AppState>, Json(req): Json<ProfileSwitch>| async move {
                    s.switch_profile(req).await.map(Json)
                },
            ),
        )
        .route(
            "/profiles/{profile}/layout",
            get(
                |State(s): State<AppState>,
                 axum::extract::Path(profile): axum::extract::Path<String>| async move {
                    s.get_layout(&profile).map(Json)
                },
            )
            .put(
                |State(s): State<AppState>,
                 axum::extract::Path(profile): axum::extract::Path<String>,
                 Json(layout): Json<serde_json::Value>| async move {
                    s.set_layout(&profile, layout).map(Json)
                },
            ),
        )
        .route(
            "/stream-type",
            get(|State(s): State<AppState>| async move { s.get_stream_type().map(Json) }).post(
                |State(s): State<AppState>, Json(req): Json<serde_json::Value>| async move {
                    s.set_stream_type(req).map(Json)
                },
            ),
        )
        .route(
            "/themes",
            get(|State(s): State<AppState>| async move { Json(s.themes()) }),
        )
        .route(
            "/themes/check",
            post(
                |State(s): State<AppState>, Json(req): Json<ThemeText>| async move {
                    s.theme_check(&req).map(Json)
                },
            )
            .layer(axum::extract::DefaultBodyLimit::max(MAX_THEME_REQUEST)),
        )
        .route(
            "/themes/install",
            post(
                |State(s): State<AppState>, Json(req): Json<ThemeText>| async move {
                    s.theme_install(&req).map(Json)
                },
            )
            .layer(axum::extract::DefaultBodyLimit::max(MAX_THEME_REQUEST)),
        )
        .route(
            "/themes/{id}/{folder}/{file}",
            get(
                |State(s): State<AppState>,
                 axum::extract::Path((id, folder, file)): axum::extract::Path<(
                    String,
                    String,
                    String,
                )>| async move { s.theme_asset(&id, &folder, &file) },
            ),
        )
        .route(
            "/themes/active",
            get(|State(s): State<AppState>| async move { s.theme_active().map(Json) }).post(
                |State(s): State<AppState>, Json(req): Json<ws::IdParams>| async move {
                    s.theme_use(&req.id).map(Json)
                },
            ),
        )
        // Its own route, so it can have its own scope: overlays (`events:read`) wear it.
        .route(
            "/themes/active.css",
            get(|State(s): State<AppState>| async move { s.theme_file("active.css") }),
        )
        .route(
            "/themes/{file}",
            get(
                |State(s): State<AppState>,
                 axum::extract::Path(file): axum::extract::Path<String>| async move {
                    s.theme_file(&file)
                },
            ),
        )
        .route("/preview", get(preview::preview))
        .route(
            "/program/shm",
            post(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 Json(req): Json<shm::ShmRequest>| async move {
                    s.shm_lease(shm::local(&ext), req).map(Json)
                },
            )
            .delete(
                |State(s): State<AppState>, ext: axum::http::Extensions| async move {
                    s.shm_release(shm::local(&ext)).map(Json)
                },
            ),
        )
        .route("/ws", get(ws::upgrade))
        .merge(accounts::routes())
        .merge(overlays::routes())
        .merge(overlay_token::routes())
        .merge(goals::routes())
        .merge(polls::routes())
        .merge(markers::routes())
        .merge(ads::routes())
        .merge(clips::routes())
        .merge(uploads::routes())
        .merge(points::routes())
        .merge(bench::routes())
        .merge(dj::routes())
        .merge(predictions::routes())
        .merge(credits::routes())
        .merge(end_stream::routes())
        .merge(recap::routes())
        .merge(treats::routes())
        .merge(treat_queue::routes())
        .merge(import_obs::routes())
        .merge(scene_still::routes())
        .merge(tokens::routes())
        .merge(plugins::routes())
        .merge(actions::routes())
        .merge(event_actions::routes())
        .merge(chat::routes())
        .merge(providers::routes())
        .merge(auto_switch::routes())
        .merge(device_controls::routes())
        .merge(radio::routes())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_token,
        ))
        .with_state(state)
}

/// Every filter kind and its settings, so a client can offer and edit them.
pub(crate) fn audio_filter_kinds() -> serde_json::Value {
    serde_json::json!({ "filters": castwright_core::audio::AudioFilter::kinds() })
}

pub(crate) fn filter_kinds() -> serde_json::Value {
    serde_json::json!({ "filters": castwright_core::model::Filter::kinds() })
}

/// The control page: one self-contained file, built in, so it works with no internet.
async fn control_page() -> impl axum::response::IntoResponse {
    (
        [
            (axum::http::header::CACHE_CONTROL, "no-cache"),
            (
                axum::http::header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
                 connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; \
                 frame-ancestors 'none'",
            ),
            (axum::http::header::REFERRER_POLICY, "no-referrer"),
        ],
        axum::response::Html(include_str!("../ui/index.html")),
    )
}

fn preflight_json(r: &castwright_core::preflight::Report) -> serde_json::Value {
    let mut v = serde_json::to_value(r).unwrap_or_default();
    v["ok"] = serde_json::json!(r.problems.is_empty());
    v["clear"] = serde_json::json!(r.clear());
    v
}

fn live_json(l: &dyn Live) -> serde_json::Value {
    let since = l
        .live_since()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let recording = l
        .recording_since()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let mut v = serde_json::json!({
        "live": since.is_some(),
        "since_unix": since,
        "recording": recording.is_some(),
        "recording_since_unix": recording,
        "recording_paused": recording.is_some() && l.recording_paused(),
    });
    // Left out when nothing is recording.
    if let (Some(t), Some(v)) = (recording_time(l), v.as_object_mut()) {
        v.insert(
            "recording_ms".into(),
            (t.recorded.as_millis() as u64).into(),
        );
        v.insert(
            "recording_paused_ms".into(),
            (t.paused.as_millis() as u64).into(),
        );
    }
    if let (Some(v), serde_json::Value::Object(more)) = (v.as_object_mut(), l.details()) {
        v.extend(more);
    }
    v
}

#[derive(Deserialize)]
struct RecordRequest {
    recording: bool,
}

#[derive(Deserialize)]
struct LiveRequest {
    live: bool,
    /// Going off air ends platform broadcasts unless this is `false`.
    #[serde(default = "yes")]
    end_broadcast: bool,
    /// Go live despite fatal preflight problems.
    #[serde(default)]
    force: bool,
}

fn yes() -> bool {
    true
}

/// `stream-info.get`'s params.
#[derive(Deserialize)]
struct StreamInfoAsk {
    /// Ask YouTube even while off air. Only the user's own token can.
    #[serde(default)]
    ask_youtube: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::sync::Mutex;
    use tower::ServiceExt;

    #[derive(Default)]
    struct FakeProgram {
        current: Mutex<String>,
        last: Mutex<Option<Transition>>,
    }

    impl Program for FakeProgram {
        fn scenes(&self) -> Vec<String> {
            vec!["scope".into(), "overhead".into()]
        }
        fn current(&self) -> String {
            self.current.lock().unwrap().clone()
        }
        fn switch(&self, scene: &str, t: Transition) -> Result<(), SwitchError> {
            if !self.scenes().iter().any(|s| s == scene) {
                return Err(SwitchError::UnknownScene(scene.into()));
            }
            *self.current.lock().unwrap() = scene.into();
            *self.last.lock().unwrap() = Some(t);
            Ok(())
        }
    }

    async fn call(app: Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
        )
    }

    fn post(path: &str, json: serde_json::Value) -> Request<Body> {
        Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(json.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn health_returns_ok_and_version() {
        let (code, json) = call(
            router(),
            Request::get("/health").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["status"], "ok");
        assert_eq!(json["version"], castwright_core::VERSION);
    }

    #[tokio::test]
    async fn filters_list_each_kind_and_its_settings() {
        let (code, json) = call(
            router(),
            Request::get("/filters").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        let kinds = json["filters"].as_array().unwrap();
        let key = kinds.iter().find(|k| k["type"] == "chroma-key").unwrap();
        let similarity = key["params"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "similarity")
            .unwrap();
        assert_eq!(similarity["kind"], "number");
        assert_eq!(
            (similarity["min"].as_f64(), similarity["max"].as_f64()),
            (Some(0.0), Some(1.0))
        );
        assert!((similarity["default"].as_f64().unwrap() - 0.4).abs() < 1e-6);
    }

    #[tokio::test]
    async fn status_serves_what_the_engine_reports() {
        let app = router_with_status(Arc::new(
            || serde_json::json!({"units": {"bars": {"state": "live"}}}),
        ));
        let (code, json) = call(app, Request::get("/status").body(Body::empty()).unwrap()).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["units"]["bars"]["state"], "live");
    }

    #[tokio::test]
    async fn program_reports_and_switches_scenes() {
        let prog = Arc::new(FakeProgram {
            current: Mutex::new("scope".into()),
            ..Default::default()
        });
        let app = || {
            router_with(
                Arc::new(|| serde_json::json!({})),
                Controls {
                    program: Some(prog.clone()),
                    ..Default::default()
                },
            )
        };

        let (code, json) = call(app(), Request::get("/program").body(Body::empty()).unwrap()).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            json,
            serde_json::json!({"scene": "scope", "scenes": ["scope", "overhead"]})
        );

        let (code, json) = call(
            app(),
            post(
                "/program/scene",
                serde_json::json!({"scene": "overhead", "transition": "fade", "duration_ms": 500}),
            ),
        )
        .await;
        assert_eq!(
            (code, json),
            (StatusCode::OK, serde_json::json!({"scene": "overhead"}))
        );
        assert_eq!(
            *prog.last.lock().unwrap(),
            Some(Transition::Fade { duration_ms: 500 })
        );

        let (code, _) = call(
            app(),
            post("/program/scene", serde_json::json!({"scene": "scope"})),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            *prog.last.lock().unwrap(),
            Some(Transition::Cut),
            "cut by default"
        );
    }

    struct ReadOnlyEditor(castwright_core::Config);
    impl Editor for ReadOnlyEditor {
        fn state(&self) -> EditState {
            EditState {
                seq: 0,
                can_undo: false,
                can_redo: false,
            }
        }
        fn config(&self) -> castwright_core::Config {
            self.0.clone()
        }
        fn apply(
            &self,
            _: castwright_core::edit::Op,
        ) -> Result<castwright_core::edit::Change, String> {
            Err("read-only".into())
        }
        fn undo(&self) -> Result<castwright_core::edit::Change, String> {
            Err("read-only".into())
        }
        fn redo(&self) -> Result<castwright_core::edit::Change, String> {
            Err("read-only".into())
        }
    }

    #[tokio::test]
    async fn a_switch_without_a_transition_takes_the_scenes_then_the_shows() {
        let config = castwright_core::Config::from_toml(
            r#"schema_version = 1
[transition]
type = "fade"
ms = 250
[[scene]]
id = "scope"
name = "Scope"
transition = { type = "cut" }
[[scene]]
id = "overhead"
name = "Overhead"
"#,
        )
        .unwrap();
        let prog = Arc::new(FakeProgram {
            current: Mutex::new("scope".into()),
            ..Default::default()
        });
        let app = || {
            router_with(
                Arc::new(|| serde_json::json!({})),
                Controls {
                    program: Some(prog.clone()),
                    editor: Some(Arc::new(ReadOnlyEditor(config.clone()))),
                    ..Default::default()
                },
            )
        };
        let last = || *prog.last.lock().unwrap();
        call(
            app(),
            post("/program/scene", serde_json::json!({"scene": "overhead"})),
        )
        .await;
        assert_eq!(
            last(),
            Some(Transition::Fade { duration_ms: 250 }),
            "the show's"
        );
        call(
            app(),
            post("/program/scene", serde_json::json!({"scene": "scope"})),
        )
        .await;
        assert_eq!(last(), Some(Transition::Cut), "the scene's own");
        call(
            app(),
            post(
                "/program/scene",
                serde_json::json!({"scene": "overhead", "transition": "cut"}),
            ),
        )
        .await;
        assert_eq!(last(), Some(Transition::Cut), "a transition asked for wins");
        let (code, json) = call(
            app(),
            Request::get("/auto-switch/kinds")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["kinds"][0]["when"], "arm-in");
    }

    #[tokio::test]
    async fn unknown_scenes_and_no_program_are_404() {
        let prog = Arc::new(FakeProgram {
            current: Mutex::new("scope".into()),
            ..Default::default()
        });
        let app = router_with(
            Arc::new(|| serde_json::json!({})),
            Controls {
                program: Some(prog),
                ..Default::default()
            },
        );
        let (code, json) = call(
            app,
            post("/program/scene", serde_json::json!({"scene": "nope"})),
        )
        .await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(json["error"], "no scene `nope`");
        let (code, _) = call(
            router(),
            Request::get("/program").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::NOT_FOUND);
    }

    #[derive(Default)]
    struct FakeAudio(Mutex<Vec<StripInfo>>);

    impl Audio for FakeAudio {
        fn strips(&self) -> Vec<StripInfo> {
            self.0.lock().unwrap().clone()
        }
        fn set(&self, source: &str, c: StripChange) -> Result<StripInfo, String> {
            let mut strips = self.0.lock().unwrap();
            let s = strips
                .iter_mut()
                .find(|s| s.source == source)
                .ok_or(format!("no audio strip `{source}`"))?;
            if let Some(v) = c.volume {
                s.volume = v;
            }
            if let Some(m) = c.mute {
                s.mute = m;
            }
            if let Some(o) = c.offset_ms {
                s.offset_ms = o;
            }
            for (bus, point) in c.sends.unwrap_or_default() {
                match point {
                    Some(p) => s.sends.insert(bus, p),
                    None => s.sends.remove(&bus),
                };
            }
            if let Some(d) = c.ducking {
                s.ducking = d;
            }
            if let Some(f) = c.filters {
                s.filters = f;
            }
            Ok(s.clone())
        }
        fn set_monitor_mode(
            &self,
            source: &str,
            mode: castwright_core::audio::MonitorMode,
        ) -> Result<StripInfo, String> {
            let mut strips = self.0.lock().unwrap();
            let s = strips
                .iter_mut()
                .find(|s| s.source == source)
                .ok_or(format!("no audio strip `{source}`"))?;
            s.monitor = mode;
            Ok(s.clone())
        }
        fn duck(&self, source: &str, enabled: Option<bool>) -> Result<StripInfo, String> {
            let mut strips = self.0.lock().unwrap();
            let s = strips
                .iter_mut()
                .find(|s| s.source == source)
                .ok_or(format!("no audio strip `{source}`"))?;
            let d = s.ducking.as_mut().ok_or("no ducking set up")?;
            d.enabled = enabled.unwrap_or(!d.enabled);
            Ok(s.clone())
        }
    }

    /// Program's master section and nothing else.
    #[derive(Default)]
    struct FakeMaster(Mutex<castwright_core::audio::ProgramAudio>);

    impl Audio for FakeMaster {
        fn strips(&self) -> Vec<StripInfo> {
            Vec::new()
        }
        fn set(&self, source: &str, _: StripChange) -> Result<StripInfo, String> {
            Err(format!("no audio strip `{source}`"))
        }
        fn program(&self) -> Option<ProgramInfo> {
            let settings = self.0.lock().unwrap().clone();
            Some(ProgramInfo {
                limiter_on: settings.limiter_on(),
                momentary_lufs: Some(-14.2),
                short_term_lufs: None,
                true_peak_db: None,
                auto_gain_db: 0.0,
                gain_applied_db: settings.gain_db,
                limiter_db: 0.0,
                settings,
            })
        }
        fn set_program(&self, change: ProgramChange) -> Result<ProgramInfo, String> {
            let next = change.apply(self.0.lock().unwrap().clone());
            *self.0.lock().unwrap() = next;
            Ok(self.program().unwrap())
        }
    }

    #[tokio::test]
    async fn program_loudness_reads_and_changes() {
        let app = {
            let audio = Arc::new(FakeMaster::default());
            move || {
                router_with(
                    Arc::new(|| serde_json::json!({})),
                    Controls {
                        audio: Some(audio.clone()),
                        ..Default::default()
                    },
                )
            }
        };
        let (code, json) = call(app(), Request::get("/audio").body(Body::empty()).unwrap()).await;
        assert_eq!(code, StatusCode::OK);
        let p = &json["program"];
        assert_eq!(
            (
                p["gain_db"].clone(),
                p["loudness"].clone(),
                p["target_lufs"].clone(),
                p["limiter_on"].clone(),
                p["momentary_lufs"].clone(),
                p["short_term_lufs"].clone(),
            ),
            (
                0.0.into(),
                false.into(),
                (-14.0).into(),
                false.into(),
                (-14.2).into(),
                serde_json::Value::Null
            ),
            "{p}"
        );
        // Gain on brings the limiter; out-of-range numbers clamp.
        let (code, json) = call(
            app(),
            post(
                "/program/audio",
                serde_json::json!({"gain_db": 12, "loudness": true, "target_lufs": -40}),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{json}");
        assert_eq!(
            (
                json["gain_db"].clone(),
                json["target_lufs"].clone(),
                json["limiter_on"].clone()
            ),
            (12.0.into(), (-30.0).into(), true.into())
        );
        // The limiter forced off, then back to automatic with null.
        let (_, json) = call(
            app(),
            post("/program/audio", serde_json::json!({"limiter": false})),
        )
        .await;
        assert_eq!(
            (json["limiter_on"].clone(), json["gain_db"].clone()),
            (false.into(), 12.0.into())
        );
        let (_, json) = call(
            app(),
            post("/program/audio", serde_json::json!({"limiter": null})),
        )
        .await;
        assert_eq!(json["limiter_on"], true);
        assert!(json.get("limiter").is_none(), "automatic: {json}");
    }

    #[tokio::test]
    async fn strips_show_battery_and_input_only_when_known() {
        let strip = |battery, input: Option<&'static str>| StripInfo {
            source: "mic".into(),
            volume: 1.0,
            mute: false,
            offset_ms: 0,
            peak_db: None,
            sends: Default::default(),
            ducking: None,
            ducked_db: 0.0,
            filters: Vec::new(),
            filters_off: Vec::new(),
            filters_dropped: Vec::new(),
            monitor: Default::default(),
            buffered_ms: None,
            trimmed_ms: None,
            battery,
            input,
            lost: input.map(|_| StripLost {
                reason: "the DJI receiver is plugged in but has no audio input".into(),
                since_unix: 1_766_000_000,
            }),
            muted_talking: input.map(|_| StripMutedTalking {
                since_unix: 1_766_000_100,
            }),
            gate_open: None,
            kind: None,
        };
        let plain = serde_json::to_value(strip(None, None)).unwrap();
        assert!(
            plain.get("battery").is_none()
                && plain.get("input").is_none()
                && plain.get("lost").is_none()
                && plain.get("muted_talking").is_none()
        );

        let audio = Arc::new(FakeAudio(Mutex::new(vec![strip(
            Some(StripBattery {
                percent: 14,
                charging: None,
                source: "bluez",
                level: "critical",
            }),
            Some("lost"),
        )])));
        let api = Api::new(
            Arc::new(|| serde_json::json!({})),
            Controls {
                audio: Some(audio),
                ..Default::default()
            },
        );
        let (_, json) = call(
            api.router(),
            Request::get("/audio").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(
            json["strips"][0]["battery"],
            serde_json::json!({"percent": 14, "charging": null, "source": "bluez", "level": "critical"})
        );
        assert_eq!(json["strips"][0]["input"], "lost");
        assert_eq!(
            json["strips"][0]["lost"],
            serde_json::json!({
                "reason": "the DJI receiver is plugged in but has no audio input",
                "since_unix": 1_766_000_000u64,
            })
        );
        // Talking into it muted (#874).
        assert_eq!(
            json["strips"][0]["muted_talking"],
            serde_json::json!({"since_unix": 1_766_000_100u64})
        );

        // The engine's announcements: the strip again, and the alert.
        let mut rx = api.state.events.subscribe();
        api.audio_strip_changed("mic");
        api.audio_strip_changed("nope");
        api.audio_alert(serde_json::json!({"source": "mic", "alert": "input-lost"}));
        let e = rx.recv().await.unwrap();
        assert_eq!(
            (e.event, e.data["input"].clone()),
            ("audio.strip", "lost".into())
        );
        assert_eq!(e.data["lost"]["since_unix"], 1_766_000_000u64);
        let e = rx.recv().await.unwrap();
        assert_eq!(
            (e.event, e.data["alert"].clone()),
            ("audio.alert", "input-lost".into())
        );
        assert!(rx.try_recv().is_err(), "no strip, no event");
        assert_eq!(scopes::event("audio.alert"), Some(scopes::STATE_READ));
        api.audio_alert(serde_json::json!({"source": "mic", "alert": "muted-talking"}));
        let e = rx.recv().await.unwrap();
        assert_eq!(
            (e.event, e.data["alert"].clone()),
            ("audio.alert", "muted-talking".into())
        );
    }

    /// A whole mix for the meter push: a ducked strip with a gate, one without, a bus, the
    /// monitor, the guest send and Program.
    struct FakeMix;
    impl Audio for FakeMix {
        fn strips(&self) -> Vec<StripInfo> {
            let strip = |source: &str, peak_db, ducked_db, gate_open| StripInfo {
                source: source.into(),
                volume: 1.0,
                mute: false,
                offset_ms: 0,
                peak_db,
                sends: Default::default(),
                ducking: None,
                ducked_db,
                filters: Vec::new(),
                filters_off: Vec::new(),
                filters_dropped: Vec::new(),
                monitor: Default::default(),
                buffered_ms: None,
                trimmed_ms: None,
                battery: None,
                input: None,
                lost: None,
                muted_talking: None,
                gate_open,
                kind: None,
            };
            vec![
                strip("mic", Some(-12.0), 0.0, Some(false)),
                strip("music", None, -9.5, None),
            ]
        }
        fn set(&self, source: &str, _: StripChange) -> Result<StripInfo, String> {
            Err(format!("no audio strip `{source}`"))
        }
        fn buses(&self) -> Vec<BusInfo> {
            vec![BusInfo {
                id: "phones".into(),
                name: "Headphones".into(),
                device: None,
                volume: 1.0,
                mute: false,
                peak_db: Some(-30.0),
            }]
        }
        fn monitor(&self) -> Option<MonitorInfo> {
            Some(MonitorInfo {
                device: None,
                volume: 1.0,
                mute: false,
                peak_db: None,
            })
        }
        fn guest(&self) -> Option<GuestInfo> {
            Some(GuestInfo {
                device: None,
                volume: 1.0,
                mute: false,
                peak_db: Some(-15.5),
            })
        }
        fn program(&self) -> Option<ProgramInfo> {
            FakeMaster::default().program()
        }
    }

    #[test]
    fn the_meter_push_carries_the_whole_mix_beside_the_strips() {
        let api = Api::new(
            Arc::new(|| serde_json::json!({})),
            Controls {
                audio: Some(Arc::new(FakeMix)),
                ..Default::default()
            },
        );
        let m = api.state.meters().unwrap();
        // The strips' peaks are where they always were.
        assert_eq!(
            (m["mic"].clone(), m["music"].clone()),
            ((-12.0).into(), serde_json::Value::Null)
        );
        assert_eq!(
            m["@mix"],
            serde_json::json!({
                "program": {"momentary_lufs": -14.2, "short_term_lufs": null,
                            "true_peak_db": null, "auto_gain_db": 0.0, "limiter_db": 0.0},
                "buses": {"phones": -30.0},
                "monitor": null,
                "guest": -15.5,
                "ducked_db": {"mic": 0.0, "music": -9.5},
                "gate_open": {"mic": false},
            })
        );
        assert_eq!(castwright_core::audio::METERS_MIX_KEY, "@mix");
    }

    #[tokio::test]
    async fn a_bus_without_set_bus_is_not_found() {
        let app = router_with(
            Arc::new(|| serde_json::json!({})),
            Controls {
                audio: Some(Arc::new(FakeMix)),
                ..Default::default()
            },
        );
        let (code, json) = call(
            app,
            post("/buses/phones", serde_json::json!({"mute": true})),
        )
        .await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(json["error"], "no bus `phones`");
        assert_eq!(scopes::method("audio.bus.set"), Some("audio:write"));
        assert_eq!(scopes::route("POST", "/buses/{bus}"), Some("audio:write"));
        assert_eq!(scopes::event("audio.bus"), Some(scopes::STATE_READ));
    }

    #[tokio::test]
    async fn without_a_guest_send_its_settings_say_how_to_add_one() {
        let app = || {
            router_with(
                Arc::new(|| serde_json::json!({})),
                Controls {
                    audio: Some(Arc::new(FakeAudio::default())),
                    ..Default::default()
                },
            )
        };
        let (code, json) = call(app(), Request::get("/audio").body(Body::empty()).unwrap()).await;
        assert_eq!(
            (code, json["guest"].clone()),
            (StatusCode::OK, serde_json::Value::Null)
        );
        let (code, json) = call(app(), post("/guest", serde_json::json!({"mute": true}))).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert!(
            json["error"].as_str().unwrap().contains("[audio.guest]"),
            "{json}"
        );
        let (code, _) = call(app(), post("/guest", serde_json::json!({"loud": true}))).await;
        assert!(
            code.is_client_error() && code != StatusCode::NOT_FOUND,
            "{code}"
        );
    }

    #[tokio::test]
    async fn audio_lists_and_changes_strips() {
        let audio = Arc::new(FakeAudio(Mutex::new(vec![StripInfo {
            source: "mic".into(),
            volume: 1.0,
            mute: false,
            offset_ms: 0,
            peak_db: Some(-12.5),
            sends: Default::default(),
            ducking: None,
            ducked_db: 0.0,
            filters: Vec::new(),
            filters_off: Vec::new(),
            filters_dropped: Vec::new(),
            monitor: Default::default(),
            buffered_ms: None,
            trimmed_ms: None,
            battery: None,
            input: None,
            lost: None,
            muted_talking: None,
            gate_open: None,
            kind: None,
        }])));
        let app = || {
            router_with(
                Arc::new(|| serde_json::json!({})),
                Controls {
                    audio: Some(audio.clone()),
                    ..Default::default()
                },
            )
        };
        let (code, json) = call(app(), Request::get("/audio").body(Body::empty()).unwrap()).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["strips"][0]["peak_db"], -12.5);
        let (code, json) = call(
            app(),
            post(
                "/audio/mic",
                serde_json::json!({"mute": true, "offset_ms": 80}),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            (
                json["mute"].clone(),
                json["offset_ms"].clone(),
                json["volume"].clone()
            ),
            (true.into(), 80.into(), 1.0.into())
        );
        let (code, json) = call(
            app(),
            post(
                "/audio/mic",
                serde_json::json!({"sends": {"phones": "pre", "guest": "post"}}),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            json["sends"],
            serde_json::json!({"guest": "post", "phones": "pre"})
        );
        let (_, json) = call(
            app(),
            post("/audio/mic", serde_json::json!({"sends": {"phones": null}})),
        )
        .await;
        assert_eq!(json["sends"], serde_json::json!({"guest": "post"}));
        assert_eq!(json["ducking"], serde_json::Value::Null);

        // Ducking: set whole with defaults filled in, flipped by its own route, cleared by null.
        let (code, json) = call(
            app(),
            post(
                "/audio/mic",
                serde_json::json!({"ducking": {"triggers": ["guest"], "amount_db": 18}}),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["ducking"]["amount_db"], 18.0);
        assert_eq!(json["ducking"]["attack_ms"], 100);
        assert_eq!(json["ducking"]["enabled"], true);
        let (_, json) = call(app(), post("/audio/mic/ducking", serde_json::json!({}))).await;
        assert_eq!(json["ducking"]["enabled"], false, "flipped");
        let (_, json) = call(
            app(),
            post("/audio/mic/ducking", serde_json::json!({"enabled": true})),
        )
        .await;
        assert_eq!(json["ducking"]["enabled"], true);
        let (_, json) = call(
            app(),
            post("/audio/mic", serde_json::json!({"volume": 1.0})),
        )
        .await;
        assert_eq!(json["ducking"]["enabled"], true, "absent leaves it");
        let (_, json) = call(
            app(),
            post("/audio/mic", serde_json::json!({"ducking": null})),
        )
        .await;
        assert_eq!(json["ducking"], serde_json::Value::Null, "null clears it");

        let (code, json) = call(
            app(),
            Request::get("/audio/filters").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["filters"][0]["type"], "noise-gate");
        // The pickers' list over HTTP too (#481); the fake mixer has none.
        let (code, json) = call(
            app(),
            Request::get("/audio/devices").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json, serde_json::json!({"devices": []}));
        let (_, json) = call(
            app(),
            post(
                "/audio/mic",
                serde_json::json!({"filters": [{"type": "noise-gate", "open_db": -35}]}),
            ),
        )
        .await;
        assert_eq!(json["filters"][0]["open_db"], -35.0);
        assert_eq!(json["filters"][0]["hold_ms"], 250, "defaults filled in");
        assert_eq!(json["monitor"], "off");
        let (code, json) = call(
            app(),
            post(
                "/audio/mic/monitor",
                serde_json::json!({"mode": "monitor-only"}),
            ),
        )
        .await;
        assert_eq!(
            (code, json["monitor"].clone()),
            (StatusCode::OK, "monitor-only".into())
        );
        let (code, _) = call(
            app(),
            post("/audio/mic/monitor", serde_json::json!({"mode": "loud"})),
        )
        .await;
        assert_eq!(
            code,
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown modes are refused"
        );
        let (code, json) = call(
            app(),
            post("/audio/ghost", serde_json::json!({"mute": true})),
        )
        .await;
        assert_eq!(
            (code, json["error"].clone()),
            (StatusCode::NOT_FOUND, "no audio strip `ghost`".into())
        );
    }

    #[test]
    fn the_pause_clock_counts_paused_time_a_running_pause_included() {
        let t0 = std::time::Instant::now();
        let at = |s: f64| t0 + std::time::Duration::from_secs_f64(s);
        let ms = |c: &PauseClock, s: f64| c.total(at(s)).as_millis();
        let mut c = PauseClock::default();
        assert_eq!((c.paused(), ms(&c, 3.0)), (false, 0));
        // After the pause: nothing yet.
        assert!(c.pause(at(10.0)));
        assert_eq!((c.paused(), ms(&c, 10.0)), (true, 0));
        assert!(!c.pause(at(11.0)), "pausing twice changes nothing");
        // During it: it grows.
        assert_eq!(ms(&c, 14.5), 4_500);
        // After the resume: it holds.
        assert!(c.resume(at(16.0)));
        assert!(!c.resume(at(17.0)), "resuming twice changes nothing");
        assert_eq!((c.paused(), ms(&c, 30.0)), (false, 6_000));
        // A second pause adds to the first.
        c.pause(at(40.0));
        assert_eq!(ms(&c, 41.0), 7_000);
        c.resume(at(42.0));
        assert_eq!(ms(&c, 99.0), 8_000);
    }

    struct FakeLive(Mutex<Option<std::time::SystemTime>>, bool);
    impl Live for FakeLive {
        fn live_since(&self) -> Option<std::time::SystemTime> {
            *self.0.lock().unwrap()
        }
        fn set_live(&self, live: bool, _end: bool) -> Result<(), String> {
            if live && !self.1 {
                return Err("output `twitch`: stream key variable TWITCH_KEY isn't set".into());
            }
            *self.0.lock().unwrap() = live.then(std::time::SystemTime::now);
            Ok(())
        }
    }

    #[tokio::test]
    async fn going_live_and_off_air() {
        let live = Arc::new(FakeLive(Mutex::new(None), true));
        let app = || {
            router_with(
                Arc::new(|| serde_json::json!({})),
                Controls {
                    live: Some(live.clone()),
                    ..Default::default()
                },
            )
        };
        let (_, json) = call(app(), Request::get("/live").body(Body::empty()).unwrap()).await;
        assert_eq!(json["live"], false);
        let (code, json) = call(app(), post("/live", serde_json::json!({"live": true}))).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["live"], true);
        assert!(json["since_unix"].as_u64().is_some());
        let (_, json) = call(app(), post("/live", serde_json::json!({"live": false}))).await;
        assert_eq!(json["live"], false);
    }

    /// A go-live whose preflight finds a missing key.
    struct NoKey(FakeLive);
    impl Live for NoKey {
        fn live_since(&self) -> Option<std::time::SystemTime> {
            self.0.live_since()
        }
        fn set_live(&self, live: bool, end: bool) -> Result<(), String> {
            self.0.set_live(live, end)
        }
        fn preflight(&self) -> castwright_core::preflight::Report {
            use castwright_core::preflight::{Area, Problem, Report, Severity};
            Report {
                problems: vec![
                    Problem {
                        severity: Severity::Fatal,
                        area: Area::Key,
                        subject: "twitch".into(),
                        message: "Twitch has no stream key: not in the keyring.".into(),
                    },
                    Problem {
                        severity: Severity::Warning,
                        area: Area::Source,
                        subject: "pixy".into(),
                        message: "PIXY is offline: gone.".into(),
                    },
                ],
                refuse: true,
            }
        }
    }

    struct FakeInfo(Mutex<serde_json::Value>);
    impl StreamInfo for FakeInfo {
        fn get(&self) -> serde_json::Value {
            self.0.lock().unwrap().clone()
        }
        fn set(&self, change: serde_json::Value) -> Result<serde_json::Value, String> {
            let title = change["twitch"]["title"]
                .as_str()
                .ok_or("twitch: the title can't be empty")?;
            self.0.lock().unwrap()["twitch"]["title"] = title.into();
            Ok(self.get())
        }
    }

    /// YouTube counts every read against the day's quota, so off air nobody's look or change
    /// asks it (#940), unless the user says to. A plugin can't say so. On air, all ask.
    #[tokio::test]
    async fn stream_info_off_air_asks_youtube_only_when_the_user_says_so() {
        struct Which;
        impl StreamInfo for Which {
            fn get(&self) -> serde_json::Value {
                serde_json::json!({"asked": true})
            }
            fn set(&self, c: serde_json::Value) -> Result<serde_json::Value, String> {
                assert_eq!(c, serde_json::json!({"youtube": {}}), "only platforms");
                Ok(self.get())
            }
            fn get_off_air(&self) -> serde_json::Value {
                serde_json::json!({"asked": false})
            }
            fn set_off_air(&self, c: serde_json::Value) -> Result<serde_json::Value, String> {
                assert_eq!(c, serde_json::json!({"youtube": {}}), "only platforms");
                Ok(self.get_off_air())
            }
        }
        let live = Arc::new(FakeLive(Mutex::new(None), true));
        let ask = |plugin: bool, change: bool, say_so: bool| {
            let app = router_with(
                Arc::new(|| serde_json::json!({})),
                Controls {
                    live: Some(live.clone()),
                    stream_info: Some(Arc::new(Which)),
                    ..Default::default()
                },
            );
            let mut req = match (change, say_so) {
                (true, true) => post(
                    "/stream-info",
                    serde_json::json!({"youtube": {}, "ask_youtube": true}),
                ),
                (true, false) => post("/stream-info", serde_json::json!({"youtube": {}})),
                (false, _) => Request::get(if say_so {
                    "/stream-info?ask_youtube=true"
                } else {
                    "/stream-info"
                })
                .body(Body::empty())
                .unwrap(),
            };
            if plugin {
                // Any role but the API token's: what a plugin's token gets.
                req.extensions_mut().insert(auth::Role::overlay(false));
            }
            async move { call(app, req).await.1["asked"].as_bool().unwrap() }
        };
        for change in [false, true] {
            assert!(!ask(true, change, false).await, "a plugin off air");
            assert!(!ask(true, change, true).await, "a plugin can't say so");
            assert!(!ask(false, change, false).await, "the user off air");
            assert!(ask(false, change, true).await, "the user, saying so");
        }
        live.set_live(true, false).unwrap();
        for change in [false, true] {
            assert!(ask(true, change, false).await, "a plugin on air");
            assert!(ask(false, change, false).await, "the user on air");
        }
    }

    #[tokio::test]
    async fn stream_info_reads_and_changes_the_title() {
        let info = Arc::new(FakeInfo(Mutex::new(
            serde_json::json!({"twitch": {"title": "old", "category": "Science & Technology"}}),
        )));
        let app = || {
            router_with(
                Arc::new(|| serde_json::json!({})),
                Controls {
                    stream_info: Some(info.clone()),
                    ..Default::default()
                },
            )
        };
        let (code, json) = call(
            app(),
            Request::get("/stream-info").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["twitch"]["title"], "old");
        let (code, json) = call(
            app(),
            post(
                "/stream-info",
                serde_json::json!({"twitch": {"title": "new"}}),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["twitch"]["title"], "new");
        assert_eq!(json["twitch"]["category"], "Science & Technology");
        let (code, json) = call(
            app(),
            post("/stream-info", serde_json::json!({"twitch": {}})),
        )
        .await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(json["error"].as_str().unwrap().contains("title"), "{json}");
        // Without sign-ins there's nothing to ask.
        let (code, _) = call(
            router(),
            Request::get("/stream-info").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::NOT_FOUND);
    }

    /// A go-live's checks spend YouTube quota; clients asking for a look mustn't run them.
    #[tokio::test]
    async fn looking_at_preflight_never_runs_the_go_live_checks() {
        struct Costly;
        impl Live for Costly {
            fn live_since(&self) -> Option<std::time::SystemTime> {
                None
            }
            fn set_live(&self, _: bool, _: bool) -> Result<(), String> {
                Ok(())
            }
            fn preflight(&self) -> castwright_core::preflight::Report {
                panic!("asked YouTube off air")
            }
            fn preflight_idle(&self) -> castwright_core::preflight::Report {
                castwright_core::preflight::Report::default()
            }
        }
        let app = router_with(
            Arc::new(|| serde_json::json!({})),
            Controls {
                live: Some(Arc::new(Costly)),
                ..Default::default()
            },
        );
        let look = Request::get("/live/preflight").body(Body::empty()).unwrap();
        let (code, json) = call(app, look).await;
        assert_eq!((code, json["clear"].clone()), (StatusCode::OK, true.into()));
    }

    #[tokio::test]
    async fn going_live_refuses_on_a_fatal_preflight_problem_unless_forced() {
        let live = Arc::new(NoKey(FakeLive(Mutex::new(None), true)));
        let app = || {
            router_with(
                Arc::new(|| serde_json::json!({})),
                Controls {
                    live: Some(live.clone()),
                    ..Default::default()
                },
            )
        };
        let (code, json) = call(
            app(),
            Request::get("/live/preflight").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            (json["ok"].clone(), json["clear"].clone()),
            (false.into(), false.into())
        );
        assert_eq!(json["problems"][0]["severity"], "fatal");
        assert_eq!(json["problems"][1]["area"], "source");
        let (code, json) = call(app(), post("/live", serde_json::json!({"live": true}))).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(
            json["error"],
            "Not going live: Twitch has no stream key: not in the keyring."
        );
        assert!(live.live_since().is_none());
        let (code, json) = call(
            app(),
            post("/live", serde_json::json!({"live": true, "force": true})),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["live"], true);
    }

    #[tokio::test]
    async fn record_says_when_recording_isnt_available() {
        let live = Arc::new(FakeLive(Mutex::new(None), true));
        let app = router_with(
            Arc::new(|| serde_json::json!({})),
            Controls {
                live: Some(live),
                ..Default::default()
            },
        );
        let (code, json) = call(app, post("/record", serde_json::json!({"recording": true}))).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(json["error"], "recording isn't available");
    }

    #[tokio::test]
    async fn live_reports_recording() {
        let live = Arc::new(FakeLive(Mutex::new(None), true));
        let app = router_with(
            Arc::new(|| serde_json::json!({})),
            Controls {
                live: Some(live),
                ..Default::default()
            },
        );
        let (_, json) = call(app, Request::get("/live").body(Body::empty()).unwrap()).await;
        assert_eq!(json["recording"], false);
        assert_eq!(json["recording_since_unix"], serde_json::Value::Null);
    }

    /// Remembers whether the last off-air ended broadcasts, and reports a broadcast.
    struct BroadcastLive(Mutex<(bool, Option<bool>)>);
    impl Live for BroadcastLive {
        fn live_since(&self) -> Option<std::time::SystemTime> {
            self.0.lock().unwrap().0.then(std::time::SystemTime::now)
        }
        fn set_live(&self, live: bool, end: bool) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.0 = live;
            if !live {
                s.1 = Some(end);
            }
            Ok(())
        }
        fn details(&self) -> serde_json::Value {
            serde_json::json!({"youtube": [{"output": "youtube", "state": "waiting"}]})
        }
        fn retry_youtube(&self) -> Result<serde_json::Value, String> {
            if !self.0.lock().unwrap().0 {
                return Err("not live".into());
            }
            Ok(
                serde_json::json!({"youtube": [{"output": "youtube", "result": "asked YouTube again"}]}),
            )
        }
    }

    #[tokio::test]
    async fn youtube_retry_needs_a_live_broadcast() {
        let live = Arc::new(BroadcastLive(Mutex::new((false, None))));
        let app = || {
            router_with(
                Arc::new(|| serde_json::json!({})),
                Controls {
                    live: Some(live.clone()),
                    ..Default::default()
                },
            )
        };
        let (code, json) = call(app(), post("/live/youtube/retry", serde_json::json!({}))).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(json["error"], "not live");
        call(app(), post("/live", serde_json::json!({"live": true}))).await;
        let (code, json) = call(app(), post("/live/youtube/retry", serde_json::json!({}))).await;
        assert_eq!(code, StatusCode::OK, "{json}");
        assert_eq!(json["youtube"][0]["result"], "asked YouTube again");
        // Without a YouTube destination at all: the default refuses.
        let plain = router_with(
            Arc::new(|| serde_json::json!({})),
            Controls {
                live: Some(Arc::new(FakeLive(Mutex::new(None), true))),
                ..Default::default()
            },
        );
        let (code, _) = call(plain, post("/live/youtube/retry", serde_json::json!({}))).await;
        assert_eq!(code, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn off_air_ends_broadcasts_unless_told_to_keep_them() {
        let live = Arc::new(BroadcastLive(Mutex::new((false, None))));
        let app = || {
            router_with(
                Arc::new(|| serde_json::json!({})),
                Controls {
                    live: Some(live.clone()),
                    ..Default::default()
                },
            )
        };
        let (_, json) = call(app(), post("/live", serde_json::json!({"live": true}))).await;
        assert_eq!(
            json["youtube"][0]["state"], "waiting",
            "details ride along: {json}"
        );
        call(app(), post("/live", serde_json::json!({"live": false}))).await;
        assert_eq!(
            live.0.lock().unwrap().1,
            Some(true),
            "a plain stop ends them"
        );
        call(app(), post("/live", serde_json::json!({"live": true}))).await;
        call(
            app(),
            post(
                "/live",
                serde_json::json!({"live": false, "end_broadcast": false}),
            ),
        )
        .await;
        assert_eq!(
            live.0.lock().unwrap().1,
            Some(false),
            "a QA stop keeps them"
        );
    }

    #[tokio::test]
    async fn a_failed_go_live_is_a_conflict_with_the_reason() {
        let live = Arc::new(FakeLive(Mutex::new(None), false));
        let app = router_with(
            Arc::new(|| serde_json::json!({})),
            Controls {
                live: Some(live),
                ..Default::default()
            },
        );
        let (code, json) = call(app, post("/live", serde_json::json!({"live": true}))).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert!(json["error"].as_str().unwrap().contains("TWITCH_KEY"));
    }

    async fn text(app: Router, path: &str) -> (StatusCode, String, String) {
        let res = app
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let ctype = res
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, ctype, String::from_utf8(body.to_vec()).unwrap())
    }

    fn themes_router(dir: &std::path::Path, token: Option<&str>) -> Router {
        router_with(
            Arc::new(|| serde_json::json!({})),
            Controls {
                themes_dir: Some(dir.to_path_buf()),
                token: token.map(Into::into),
                ..Default::default()
            },
        )
    }

    fn theme_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cw-api-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("midnight.cwtheme.toml"),
            "name = \"Midnight\"\nauthor = \"Someone\"\nversion = \"1\"\nlicense = \"MIT\"\nbase = \"dark\"\n[colors]\nbg = \"#000000\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("sneaky.cwtheme.toml"),
            "name = \"Sneaky\"\nauthor = \"x\"\nversion = \"1\"\nlicense = \"MIT\"\nbase = \"dark\"\ncss = \"body { background: url(https://tracker.example/p.png) }\"\n",
        )
        .unwrap();
        dir
    }

    #[tokio::test]
    async fn themes_lists_builtins_and_user_themes_with_why_not() {
        let dir = theme_dir("list");
        let (code, json) = call(
            themes_router(&dir, None),
            Request::get("/themes").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        let themes = json["themes"].as_array().unwrap();
        let ids: Vec<&str> = themes.iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["dark", "light", "midnight", "sneaky"]);
        assert_eq!(themes[0]["builtin"], true);
        assert_eq!(themes[2]["name"], "Midnight");
        assert_eq!(themes[2]["author"], "Someone");
        assert_eq!(themes[2]["base"], "dark");
        assert_eq!(themes[2]["valid"], true);
        assert_eq!(themes[3]["name"], "Sneaky");
        assert_eq!(themes[3]["valid"], false);
        assert!(themes[3]["problems"][0].as_str().unwrap().contains("url("));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_theme_is_served_as_css_variables() {
        let dir = theme_dir("css");
        let (code, ctype, css) = text(themes_router(&dir, None), "/themes/midnight.css").await;
        assert_eq!(code, StatusCode::OK);
        assert!(ctype.starts_with("text/css"));
        assert!(css.contains("--cw-bg: #000000;"));
        assert!(
            css.contains("--cw-accent: #8fb0ff;"),
            "the rest from dark: {css}"
        );

        let (code, _, body) = text(themes_router(&dir, None), "/themes/sneaky.css").await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("url("));
        let (code, _, _) = text(themes_router(&dir, None), "/themes/nope.css").await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        let (code, _, _) = text(themes_router(&dir, None), "/themes/dark").await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn themes_need_the_token() {
        let dir = theme_dir("auth");
        let (code, _, _) = text(themes_router(&dir, Some("t0k")), "/themes").await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        let (code, _, _) = text(
            themes_router(&dir, Some("t0k")),
            "/themes/dark.css?token=t0k",
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The built-in themes are the control page's own looks: `light` its `:root`, `dark` that
    /// with its dark-mode block on top. Change one, change the other.
    #[test]
    fn builtin_themes_match_the_control_page() {
        let page = include_str!("../ui/index.html");
        let vars = |block: &str| -> std::collections::BTreeMap<String, String> {
            block[block.find('{').unwrap() + 1..]
                .split(';')
                .filter_map(|d| {
                    let (k, v) = d.trim().split_once(':')?;
                    let k = k.trim();
                    k.starts_with("--cw-")
                        .then(|| (k.to_string(), v.trim().to_string()))
                })
                .collect()
        };
        let root_at = page.find(":root {").unwrap();
        let root = &page[root_at..root_at + page[root_at..].find('}').unwrap()];
        let dark_at = page.find("@media (prefers-color-scheme: dark)").unwrap();
        let dark_root = &page[dark_at..];
        let dark_root_at = dark_root.find(":root {").unwrap();
        let dark_block =
            &dark_root[dark_root_at..dark_root_at + dark_root[dark_root_at..].find('}').unwrap()];

        let light = vars(root);
        let mut dark = light.clone();
        dark.extend(vars(dark_block));
        for t in castwright_core::theme::builtins() {
            let want = if t.id == "dark" { &dark } else { &light };
            for (k, v) in &t.vars {
                // Fonts are written quoted in the theme's output; compare without quotes.
                let page_v = want
                    .get(k)
                    .unwrap_or_else(|| panic!("the page sets no {k}"));
                assert_eq!(
                    page_v.replace('"', ""),
                    v.replace('"', ""),
                    "{} theme's {k}",
                    t.id
                );
            }
        }
    }

    #[tokio::test]
    async fn unknown_route_is_404() {
        let (code, _) = call(router(), Request::get("/nope").body(Body::empty()).unwrap()).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
    }
}
