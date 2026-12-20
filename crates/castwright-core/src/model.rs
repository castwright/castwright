// SPDX-License-Identifier: AGPL-3.0-or-later
//! The scene model: what the engine composes and where it sends it.
//!
//! Every struct keeps unknown keys in `extra`, so a config written by a newer Castwright (or
//! hand-edited with notes) survives a load/save round trip through an older one.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Identifier for a source, scene, encoder or output. Unique within its config.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Id(pub String);

impl Id {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The program canvas everything is composed onto.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Which compositor draws the program. Only `wgpu` is left; `gl` is read so the config can
    /// say it was removed.
    #[serde(default, skip_serializing_if = "CompositorKind::is_default")]
    pub compositor: CompositorKind,
}

/// The program compositor's implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompositorKind {
    /// The old GStreamer `glvideomixer` compositor, removed. Only read, so a config that still
    /// asks for it fails validation with a message that says to delete the line.
    Gl,
    /// Every layer in one wgpu render pass (`castwright-compositor`).
    #[default]
    Wgpu,
}

impl CompositorKind {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for Canvas {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            compositor: CompositorKind::default(),
        }
    }
}

/// Something that produces video and/or audio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "RawSource")]
pub struct Source {
    pub id: Id,
    pub name: String,
    #[serde(flatten)]
    pub kind: SourceKind,
    /// Whether this source's audio reaches the mixer. `drop` never decodes it.
    #[serde(default, skip_serializing_if = "AudioPolicy::is_default")]
    pub audio: AudioPolicy,
    /// The mixer strip's starting gain, linear (1.0 = unchanged). The control page can change
    /// it while running.
    #[serde(default = "unit_volume", skip_serializing_if = "is_unit_volume")]
    pub volume: f64,
    /// The mixer strip starts muted. Set from the mixer while running (#606).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mute: bool,
    /// The mixer strip's sync offset, ms: how late its audio plays to line up with video.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub offset_ms: u32,
    /// How long each of its frames is held before the compositor shows it, ms
    /// (castwright#675): lines a camera up with audio that arrives later than its picture.
    /// The video side of `offset_ms`. At most [`MAX_VIDEO_DELAY_MS`](crate::config::MAX_VIDEO_DELAY_MS).
    /// Applies to sources run in a source host (cameras, SRT/RTSP, media, captures); browser,
    /// text and image sources ignore it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub video_delay_ms: u32,
    /// What every item showing this source shows while it's offline, unless the item has its
    /// own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Fallback>,
    /// The rig profiles this belongs to. Empty: every profile (shared).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<Id>,
    #[serde(flatten)]
    pub extra: toml::Table,
}

fn unit_volume() -> f64 {
    1.0
}
fn is_unit_volume(v: &f64) -> bool {
    (v - 1.0).abs() < 1e-9
}
fn is_zero(v: &u32) -> bool {
    *v == 0
}

/// Same shape as [`Source`]. serde hands *every* leftover key to both flattened fields, so
/// `extra` also receives the kind's own keys; [`From`] strips them back out.
#[derive(Deserialize)]
struct RawSource {
    id: Id,
    name: String,
    #[serde(flatten)]
    kind: SourceKind,
    #[serde(default)]
    audio: AudioPolicy,
    #[serde(default = "unit_volume")]
    volume: f64,
    #[serde(default)]
    mute: bool,
    #[serde(default)]
    offset_ms: u32,
    #[serde(default)]
    video_delay_ms: u32,
    #[serde(default)]
    fallback: Option<Fallback>,
    #[serde(default)]
    profiles: Vec<Id>,
    #[serde(flatten)]
    extra: toml::Table,
}

impl From<RawSource> for Source {
    fn from(r: RawSource) -> Self {
        let mut extra = r.extra;
        strip_keys_of(
            &mut extra,
            &r.kind,
            &[
                "id",
                "name",
                "audio",
                "volume",
                "mute",
                "offset_ms",
                "video_delay_ms",
                "fallback",
                "profiles",
            ],
        );
        // A default `paint` isn't written back, so it isn't among the kind's keys: still
        // the kind's, not an unknown one.
        if matches!(r.kind, SourceKind::Browser { .. }) {
            extra.remove("paint");
            extra.remove("reload_when_active");
        }
        Self {
            id: r.id,
            name: r.name,
            kind: r.kind,
            audio: r.audio,
            volume: r.volume,
            mute: r.mute,
            offset_ms: r.offset_ms,
            video_delay_ms: r.video_delay_ms,
            fallback: r.fallback,
            profiles: r.profiles,
            extra,
        }
    }
}

/// Remove from `extra` every key that `owned` serializes to, plus `also`.
fn strip_keys_of<T: Serialize>(extra: &mut toml::Table, owned: &T, also: &[&str]) {
    if let Ok(toml::Value::Table(t)) = toml::Value::try_from(owned) {
        for k in t.keys() {
            extra.remove(k);
        }
    }
    for k in also {
        extra.remove(*k);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SourceKind {
    /// A V4L2 device: a webcam, a capture card or a v4l2loopback feed.
    V4l2 {
        device: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<V4l2Format>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fps: Option<u32>,
        /// Camera controls to apply each time it starts, by the device's name for them
        /// (`white_balance_temperature = 4800`); see [`crate::device_controls`]. Changing
        /// only these applies them to the running camera instead of restarting it.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        controls: BTreeMap<String, i64>,
    },
    /// An SRT caller, e.g. a network camera, or (with a `udp://` uri) MPEG-TS from a local relay.
    /// Offline after `stall_timeout_s` without frames.
    Srt {
        uri: String,
        /// What the sender encodes. Mevo cameras send HEVC.
        #[serde(default = "default_srt_codec")]
        codec: Codec,
        #[serde(default = "default_srt_latency_ms")]
        latency_ms: u32,
        #[serde(default = "default_stall_timeout_s")]
        stall_timeout_s: u32,
        /// The camera behind the stream, when Castwright can drive it: `"mevo"` reaches its
        /// controls at the `uri`'s host (castwright/castwright#444).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        camera: Option<CameraKind>,
        /// Camera controls to apply each time it starts, as for `v4l2`.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        controls: BTreeMap<String, i64>,
    },
    /// An RTSP camera (castwright/castwright#540): most wired IP cameras — security-style
    /// domes and bullets — offer only RTSP, with H.264 or H.265 over RTP. Video only, as for
    /// `srt`. Offline after `stall_timeout_s` without frames.
    Rtsp {
        /// `rtsp://host:554/path`, with no login in it: that goes in `credentials_ref`.
        uri: String,
        /// Where the camera's login lives, `user:password` under a `keyring:…` or `env:…`
        /// reference, like a stream key. None for a camera without one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credentials_ref: Option<String>,
        /// RTP over the RTSP connection (`tcp`, the default) or over UDP.
        #[serde(default)]
        transport: RtspTransport,
        /// The jitter buffer, in milliseconds.
        #[serde(default = "default_rtsp_latency_ms")]
        latency_ms: u32,
        /// What the camera sends: `auto` reads it from the camera's stream description.
        #[serde(default)]
        codec: RtspCodec,
        #[serde(default = "default_stall_timeout_s")]
        stall_timeout_s: u32,
    },
    /// A media file (video and/or audio).
    Media {
        path: PathBuf,
        #[serde(default, rename = "loop")]
        looping: bool,
    },
    /// A still image.
    Image { path: PathBuf },
    /// A solid colour, `#rrggbb` or `#rrggbbaa`.
    Color { color: String },
    /// A web page rendered off screen with a transparent background.
    Browser {
        url: String,
        width: u32,
        height: u32,
        #[serde(default = "default_browser_fps")]
        fps: u32,
        /// Where the page paints: `"cpu"` (the default) or `"gpu"` (castwright/castwright#431).
        /// GPU paint pays off for a page that animates all the time — a 1080p starting-soon
        /// loop — and costs more than it saves for a mostly idle overlay, so it's per source.
        #[serde(default, skip_serializing_if = "BrowserPaint::is_cpu")]
        paint: BrowserPaint,
        /// Reload the page each time a scene showing it goes on program
        /// (castwright/castwright#474), so a page that starts something when it loads — a
        /// starting-soon countdown — starts it again. OBS's "Refresh browser when scene
        /// becomes active". Off by default: most overlays keep their state across switches.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reload_when_active: bool,
    },
    /// PipeWire audio. `node` is an input's node name (a mic), an output's monitor
    /// (`<sink name>.monitor`: what that output plays), or `@DEFAULT_MONITOR@` for what the
    /// default output plays, following it when it changes.
    PipewireAudio { node: String },
    /// One application's playback (castwright#481): Discord, a music player, the browser.
    /// `app` matches a PipeWire playback stream's `application.name` or
    /// `application.process.binary`, case-insensitively (`audio.devices` lists them). Every
    /// stream the app plays is captured and mixed, alongside its normal playback, and the
    /// strip follows the app across restarts. While the app isn't playing the strip is silent.
    /// Linux only for now.
    AppAudio { app: String },
    /// A camera through the OS's camera API: AVFoundation on macOS (Phase 3, #356), Media
    /// Foundation on Windows later. Linux cameras are `v4l2`. `device_index` picks the camera
    /// (0, the default, is the first); size and rate are what the camera is asked for.
    Camera {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_index: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fps: Option<u32>,
    },
    /// A whole display (macOS: AVFoundation screen capture, #357). Needs the Screen Recording
    /// permission. `display` picks the screen (0, the default, is the main one).
    Screen {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<u32>,
        #[serde(default = "default_pattern_fps")]
        fps: u32,
        #[serde(default = "default_true")]
        cursor: bool,
    },
    /// An audio input through the OS's audio API: CoreAudio on macOS (#358), WASAPI on Windows
    /// later. `device` is the device's persistent unique ID; none is the default input.
    AudioInput {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
    },
    /// A window picked through the desktop portal. The restore token lives in engine state,
    /// not here: it changes on every start.
    WindowCapture {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title_hint: Option<String>,
    },
    /// A generated test picture — for slates, bring-up and failure-injection tests.
    TestPattern {
        #[serde(default = "default_pattern")]
        pattern: String,
        #[serde(default = "default_pattern_size")]
        width: u32,
        #[serde(default = "default_pattern_height")]
        height: u32,
        #[serde(default = "default_pattern_fps")]
        fps: u32,
    },
    /// Text with live values from the data channel: `{{psu.power}} W`. Only keys the on-air
    /// whitelist allows are filled in; any other shows blank. Drawn again whenever a value it
    /// shows changes.
    Text {
        text: String,
        width: u32,
        height: u32,
        /// Font size in pixels.
        #[serde(default = "default_text_size")]
        size: f32,
        /// `#rrggbb` or `#rrggbbaa`.
        #[serde(default = "default_text_color")]
        color: String,
        /// A font family installed on this machine; the system's sans-serif otherwise.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        font: Option<String>,
        /// Fills the box behind the text; transparent otherwise.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background: Option<String>,
        #[serde(default)]
        align: TextAlign,
    },
    /// A picture whose address is a data-channel value, like now playing's artwork. Fitted
    /// into the box; blank while the value is empty or the key isn't allowed on air.
    DataImage {
        key: String,
        width: u32,
        height: u32,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

fn default_text_size() -> f32 {
    48.0
}
fn default_text_color() -> String {
    "#ffffff".into()
}

fn default_true() -> bool {
    true
}

fn default_pattern() -> String {
    "smpte".into()
}
fn default_pattern_size() -> u32 {
    1280
}
fn default_pattern_height() -> u32 {
    720
}
fn default_pattern_fps() -> u32 {
    30
}

/// Parse `#rrggbb` or `#rrggbbaa` into `0xAARRGGBB` (GStreamer's colour layout).
pub fn parse_color(s: &str) -> Option<u32> {
    let hex = s.strip_prefix('#')?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    match hex.len() {
        6 => Some(0xFF00_0000 | v),
        8 => Some(v.rotate_right(8)), // RRGGBBAA → AARRGGBB
        _ => None,
    }
}

impl Source {
    /// Whether `self` and `other` differ only in camera controls: the engine applies those to
    /// the running camera rather than restarting it (castwright/castwright#439).
    pub fn controls_only_change(&self, other: &Source) -> bool {
        self != other && self.without_controls() == other.without_controls()
    }

    fn without_controls(&self) -> Source {
        let mut s = self.clone();
        if let Some(controls) = s.kind.controls_mut() {
            controls.clear();
        }
        s
    }
}

impl SourceKind {
    /// The camera controls this source keeps, if it's a kind that has them.
    pub fn controls(&self) -> Option<&BTreeMap<String, i64>> {
        match self {
            SourceKind::V4l2 { controls, .. } => Some(controls),
            SourceKind::Srt {
                camera: Some(_),
                controls,
                ..
            } => Some(controls),
            _ => None,
        }
    }

    /// [`Self::controls`], to change.
    pub fn controls_mut(&mut self) -> Option<&mut BTreeMap<String, i64>> {
        match self {
            SourceKind::V4l2 { controls, .. } => Some(controls),
            SourceKind::Srt {
                camera: Some(_),
                controls,
                ..
            } => Some(controls),
            _ => None,
        }
    }

    /// Whether the source produces a picture (as opposed to audio only).
    pub fn has_video(&self) -> bool {
        const AUDIO: &[&str] = &["wav", "mp3", "flac", "ogg", "oga", "opus", "m4a", "aac"];
        match self {
            SourceKind::PipewireAudio { .. }
            | SourceKind::AppAudio { .. }
            | SourceKind::AudioInput { .. } => false,
            SourceKind::Media { path, .. } => !path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| AUDIO.contains(&e.to_ascii_lowercase().as_str())),
            _ => true,
        }
    }
}

/// A network camera Castwright can drive (castwright/castwright#444).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CameraKind {
    /// A Mevo: its control channel is TLS on port 38000 at the stream's host.
    Mevo,
}

/// How an RTSP camera's RTP reaches Castwright.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RtspTransport {
    /// Interleaved in the RTSP connection: nothing lost on a LAN, no UDP ports to open.
    #[default]
    Tcp,
    Udp,
}

/// What an RTSP camera sends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RtspCodec {
    /// Whatever the camera's stream description says: H.264 or H.265.
    #[default]
    Auto,
    H264,
    Hevc,
}

/// Why an `app-audio` source's `app` won't match anything, if it won't.
pub fn app_audio_problem(app: &str) -> Option<String> {
    let t = app.trim();
    if t.is_empty() {
        return Some(
            "its app is empty: name the app or its binary (`spotify`, `discord`), as \
             `audio.devices` lists it"
                .into(),
        );
    }
    if t != app {
        return Some(format!("its app `{app}` has spaces around it: use `{t}`"));
    }
    if app.chars().any(char::is_control) {
        return Some("its app has control characters in it".into());
    }
    None
}

/// Why an `rtsp` source's settings won't work, if they won't. Never quotes the `uri`: one
/// with a login in it would put the password in a log.
pub fn rtsp_problem(uri: &str, credentials_ref: Option<&str>) -> Option<String> {
    let rest = uri
        .strip_prefix("rtsp://")
        .or_else(|| uri.strip_prefix("rtsps://"));
    let Some(rest) = rest else {
        return Some("its uri isn't an rtsp:// or rtsps:// address".into());
    };
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if authority.contains('@') {
        return Some(
            "its uri has a login in it: take the user and password out of the uri and store \
             them with `castwright-engine set-stream-key <name>` as user:password, then set \
             credentials_ref = \"keyring:castwright/<name>\""
                .into(),
        );
    }
    if authority.is_empty() {
        return Some("its uri has no host".into());
    }
    if let Some(r) = credentials_ref
        && !(r.strip_prefix("keyring:").is_some_and(|k| k.contains('/'))
            || r.strip_prefix("env:").is_some_and(|v| !v.is_empty()))
    {
        return Some(format!(
            "its credentials_ref `{r}` isn't a keyring:<service>/<account> or env:<VAR> reference"
        ));
    }
    None
}

/// The user and password in a camera login as stored: `user:password`. The error never
/// quotes what's stored.
pub fn split_login(login: &str) -> Result<(String, String), String> {
    match login.trim_end_matches(['\r', '\n']).split_once(':') {
        Some((user, password)) if !user.is_empty() => Ok((user.into(), password.into())),
        _ => Err("the stored login isn't user:password".into()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum V4l2Format {
    Raw,
    Mjpeg,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioPolicy {
    #[default]
    Use,
    Drop,
}

impl AudioPolicy {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

fn default_srt_codec() -> Codec {
    Codec::Hevc
}
fn default_srt_latency_ms() -> u32 {
    300
}
/// A low jitter buffer: a wired camera on a LAN needs little.
pub const DEFAULT_RTSP_LATENCY_MS: u32 = 150;

fn default_rtsp_latency_ms() -> u32 {
    DEFAULT_RTSP_LATENCY_MS
}
/// Seconds without a frame before a source counts as offline. Detection adds up to one
/// supervisor tick, and the target is offline within 3 s of a source dying, so this stays
/// under it.
pub const DEFAULT_STALL_TIMEOUT_S: u32 = 2;

fn default_stall_timeout_s() -> u32 {
    DEFAULT_STALL_TIMEOUT_S
}
fn default_browser_fps() -> u32 {
    30
}

/// Where a browser source paints.
///
/// - `cpu`: Chromium's software renderer, frames through shared memory. Cheapest for pages
///   that sit still most of the time (alerts, chat, labels), and what every source gets unless
///   it says otherwise.
/// - `gpu`: Chromium renders on the GPU in a second helper process, and each frame reaches the
///   compositor as a DMA-BUF it copies on the GPU. Worth it for a page that animates
///   continuously. Linux only, and it needs the desktop's X display (`DISPLAY`); without one,
///   or with `CASTWRIGHT_BROWSER_GPU=0`, or if the GPU path fails, the source paints on the
///   CPU instead.
///
/// An engine older than this field keeps `paint` as an unknown key (sources keep keys they
/// don't know, so a save doesn't lose it) and paints on the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserPaint {
    #[default]
    Cpu,
    Gpu,
}

impl BrowserPaint {
    pub fn is_cpu(&self) -> bool {
        *self == Self::Cpu
    }
    pub fn is_gpu(&self) -> bool {
        *self == Self::Gpu
    }
}

/// A named arrangement of sources (and other scenes) on the canvas.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub id: Id,
    pub name: String,
    /// Bottom to top: later items draw over earlier ones.
    #[serde(default)]
    pub items: Vec<SceneItem>,
    /// The rig profiles this belongs to. Empty: every profile (shared).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<Id>,
    /// How switching *into* this scene looks, over the show's ([`crate::switch_rules`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<crate::switch_rules::TransitionSpec>,
    /// Rules that switch program away from this scene by themselves, tried in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switch: Vec<crate::switch_rules::SwitchRule>,
    #[serde(flatten)]
    pub extra: toml::Table,
}

/// One layer in a scene: a source or a nested scene, placed on the canvas.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneItem {
    /// The layer's own label in the editor. Without one it goes by its source's (or nested
    /// scene's) name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Exactly one of `source` or `scene` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<Id>,
    /// Where it lands on the canvas. `None` draws it at its own size from the top-left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<Transform>,
    #[serde(default, skip_serializing_if = "Crop::is_zero")]
    pub crop: Crop,
    /// Clockwise rotation in degrees: 0, 90, 180 or 270. Applied after the crop.
    #[serde(default, skip_serializing_if = "is_zero_u16")]
    pub rotation: u16,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub alpha: f32,
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub visible: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Filter>,
    /// Filters switched off: kept with their settings, not drawn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters_off: Vec<Filter>,
    /// What to show while the item's source is offline. Wins over the source's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Fallback>,
    /// Locked in the editor: it can't be moved or resized there. The program ignores it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
    #[serde(flatten)]
    pub extra: toml::Table,
}

/// What a scene item shows while its source is offline (§2.19): a slate image, a solid colour
/// or another source. It fades in once the source has been offline for `grace` seconds, so a
/// short blip doesn't flash it, and fades out when the source comes back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fallback {
    /// Exactly one of `image`, `color` or `source` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<PathBuf>,
    /// `#rrggbb` or `#rrggbbaa`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Id>,
    /// Seconds offline before it starts to fade in.
    #[serde(default = "default_grace", skip_serializing_if = "is_default_grace")]
    pub grace: f32,
    /// Seconds the fade in (and back out) takes.
    #[serde(default = "default_fade", skip_serializing_if = "is_default_fade")]
    pub fade: f32,
}

/// Default [`Fallback::grace`]: longer than a USB camera's usual hiccup.
pub const DEFAULT_FALLBACK_GRACE_S: f32 = 2.0;
/// Default [`Fallback::fade`].
pub const DEFAULT_FALLBACK_FADE_S: f32 = 0.5;

fn default_grace() -> f32 {
    DEFAULT_FALLBACK_GRACE_S
}
fn is_default_grace(v: &f32) -> bool {
    *v == DEFAULT_FALLBACK_GRACE_S
}
fn default_fade() -> f32 {
    DEFAULT_FALLBACK_FADE_S
}
fn is_default_fade(v: &f32) -> bool {
    *v == DEFAULT_FALLBACK_FADE_S
}

/// What a [`Fallback`] shows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FallbackTarget<'a> {
    Image(&'a std::path::Path),
    Color(&'a str),
    Source(&'a Id),
}

impl Fallback {
    /// A slate image, shown after the default grace period.
    pub fn image(path: impl Into<PathBuf>) -> Self {
        Self {
            image: Some(path.into()),
            color: None,
            source: None,
            grace: DEFAULT_FALLBACK_GRACE_S,
            fade: DEFAULT_FALLBACK_FADE_S,
        }
    }

    /// What it shows, or `None` if it names none or several (a validation error).
    pub fn target(&self) -> Option<FallbackTarget<'_>> {
        match (&self.image, &self.color, &self.source) {
            (Some(p), None, None) => Some(FallbackTarget::Image(p)),
            (None, Some(c), None) => Some(FallbackTarget::Color(c)),
            (None, None, Some(s)) => Some(FallbackTarget::Source(s)),
            _ => None,
        }
    }
}

/// What a scene item points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemTarget<'a> {
    Source(&'a Id),
    Scene(&'a Id),
}

impl SceneItem {
    /// The item's target, or `None` if it names neither or both (a validation error).
    pub fn target(&self) -> Option<ItemTarget<'_>> {
        match (&self.source, &self.scene) {
            (Some(s), None) => Some(ItemTarget::Source(s)),
            (None, Some(s)) => Some(ItemTarget::Scene(s)),
            _ => None,
        }
    }
}

fn one() -> f32 {
    1.0
}
fn is_one(v: &f32) -> bool {
    *v == 1.0
}
fn is_zero_u16(v: &u16) -> bool {
    *v == 0
}
fn yes() -> bool {
    true
}
fn is_true(v: &bool) -> bool {
    *v
}
fn is_false(v: &bool) -> bool {
    !*v
}

/// Position and size on the canvas, in canvas pixels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transform {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// How the source fills the box.
    #[serde(default, skip_serializing_if = "Fit::is_stretch")]
    pub fit: Fit,
    /// Where a `contain`ed source sits inside the box.
    #[serde(default, skip_serializing_if = "Anchor::is_center")]
    pub anchor: Anchor,
}

/// How a source fills its transform's box.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fit {
    /// Stretched to the box exactly.
    #[default]
    Stretch,
    /// Scaled to fit inside the box, keeping its aspect ratio (OBS "scale to inner bounds").
    Contain,
}

impl Fit {
    fn is_stretch(&self) -> bool {
        *self == Fit::Stretch
    }
}

/// A point of a box: where a fitted source is pinned.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Anchor {
    TopLeft,
    Top,
    TopRight,
    Left,
    #[default]
    Center,
    Right,
    BottomLeft,
    Bottom,
    BottomRight,
}

impl Anchor {
    fn is_center(&self) -> bool {
        *self == Anchor::Center
    }

    /// Horizontal and vertical position, 0 (left/top) to 1 (right/bottom).
    pub fn fractions(self) -> (f32, f32) {
        use Anchor::*;
        let x = match self {
            TopLeft | Left | BottomLeft => 0.0,
            Top | Center | Bottom => 0.5,
            TopRight | Right | BottomRight => 1.0,
        };
        let y = match self {
            TopLeft | Top | TopRight => 0.0,
            Left | Center | Right => 0.5,
            BottomLeft | Bottom | BottomRight => 1.0,
        };
        (x, y)
    }
}

/// Pixels trimmed from each edge of the source before it's placed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crop {
    #[serde(default)]
    pub left: u32,
    #[serde(default)]
    pub top: u32,
    #[serde(default)]
    pub right: u32,
    #[serde(default)]
    pub bottom: u32,
}

impl Crop {
    fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Filter {
    /// Multiply alpha by an image's alpha (or luminance), e.g. a rounded picture-in-picture.
    ImageMask { path: PathBuf },
    /// Basic colour adjustment. Neutral values leave the picture unchanged.
    Color {
        /// Multiply every pixel by this colour (`#rrggbb`) — OBS's "colour multiply".
        /// `#999999` darkens to 60 %.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        multiply: Option<String>,
        #[serde(default)]
        brightness: f32,
        #[serde(default = "one")]
        contrast: f32,
        #[serde(default = "one")]
        saturation: f32,
        #[serde(default)]
        hue: f32,
        #[serde(default = "one")]
        opacity: f32,
    },
    /// Make one colour see-through: a green screen. Measured on chroma, so shadows on the
    /// screen key out too. OBS's chroma key v2, without its box blur.
    ChromaKey {
        /// The screen's colour, `#rrggbb`.
        #[serde(default = "key_green")]
        color: String,
        /// How far from the key colour (in chroma) still keys out fully, 0–1.
        #[serde(default = "key_similarity")]
        similarity: f32,
        /// How far beyond that the edge fades back in, 0–1.
        #[serde(default = "key_smoothness")]
        smoothness: f32,
        /// How far beyond `similarity` the key colour's spill is desaturated, 0–1.
        #[serde(default = "key_spill")]
        spill: f32,
    },
    /// Unsharp mask against the four neighbouring source pixels. 0 leaves it alone.
    Sharpen {
        #[serde(default = "sharpen_amount")]
        amount: f32,
    },
    /// Remap colours through a 3D lookup table: a `.cube` file, or a PNG in OBS's layout
    /// (64 slices of 64×64 in an 8×8 grid, 512×512).
    Lut {
        path: PathBuf,
        /// Blend with the original: 1 is the full LUT.
        #[serde(default = "one")]
        amount: f32,
    },
}

fn key_green() -> String {
    "#00ff00".into()
}
fn key_similarity() -> f32 {
    0.4
}
fn key_smoothness() -> f32 {
    0.08
}
fn key_spill() -> f32 {
    0.1
}
fn sharpen_amount() -> f32 {
    0.08
}

/// A filter kind and the settings it takes, so a client can list and edit them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FilterKind {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub about: &'static str,
    pub params: Vec<FilterParam>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FilterParam {
    pub name: &'static str,
    /// `number`, `color` (`#rrggbb`) or `path`.
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f32>,
}

impl FilterParam {
    pub fn number(name: &'static str, default: f32, min: f32, max: f32) -> Self {
        Self {
            name,
            kind: "number",
            default: Some(serde_json::json!(default)),
            min: Some(min),
            max: Some(max),
        }
    }
    fn color(name: &'static str, default: Option<&str>) -> Self {
        Self {
            name,
            kind: "color",
            default: default.map(|d| serde_json::json!(d)),
            min: None,
            max: None,
        }
    }
    fn path(name: &'static str) -> Self {
        Self {
            name,
            kind: "path",
            default: None,
            min: None,
            max: None,
        }
    }
}

impl Filter {
    /// Every filter kind, with its settings, defaults and ranges.
    pub fn kinds() -> Vec<FilterKind> {
        use FilterParam as P;
        vec![
            FilterKind {
                kind: "image-mask",
                about: "Cut the layer's shape from an image's alpha, stretched over the layer.",
                params: vec![P::path("path")],
            },
            FilterKind {
                kind: "color",
                about: "Multiply, brightness, contrast and saturation; opacity multiplies the layer's alpha.",
                params: vec![
                    P::color("multiply", None),
                    P::number("brightness", 0.0, -1.0, 1.0),
                    P::number("contrast", 1.0, 0.0, 4.0),
                    P::number("saturation", 1.0, 0.0, 4.0),
                    P::number("hue", 0.0, -180.0, 180.0),
                    P::number("opacity", 1.0, 0.0, 1.0),
                ],
            },
            FilterKind {
                kind: "chroma-key",
                about: "Make one colour see-through (a green screen). wgpu compositor only.",
                params: vec![
                    P::color("color", Some("#00ff00")),
                    P::number("similarity", key_similarity(), 0.0, 1.0),
                    P::number("smoothness", key_smoothness(), 0.0, 1.0),
                    P::number("spill", key_spill(), 0.0, 1.0),
                ],
            },
            FilterKind {
                kind: "sharpen",
                about: "Unsharp mask. wgpu compositor only.",
                params: vec![P::number("amount", sharpen_amount(), 0.0, 1.0)],
            },
            FilterKind {
                kind: "lut",
                about: "Remap colours through a .cube or OBS-layout PNG LUT. wgpu compositor only.",
                params: vec![P::path("path"), P::number("amount", 1.0, 0.0, 1.0)],
            },
        ]
    }
}

/// One encode of the program. Outputs share an encoder: encode once, fan out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Encoder {
    pub id: Id,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Streams only: step the bitrate down while a destination's send backlog builds (a slow
    /// uplink), and back up once it clears (castwright/castwright#608).
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub adaptive_bitrate: bool,
    /// The floor for `adaptive_bitrate`. Default: 40% of `bitrate_kbps`; never under 10% of
    /// it or 300 kbps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_bitrate_kbps: Option<u32>,
    #[serde(flatten)]
    pub extra: toml::Table,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
}

/// Where an encode goes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "RawOutput")]
pub struct Output {
    pub id: Id,
    pub name: String,
    pub encoder: Id,
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub kind: OutputKind,
    /// Castwright manages this destination's YouTube broadcast (castwright/castwright#98).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub youtube: Option<YouTubeBroadcast>,
    /// The rig profiles this belongs to. Empty: every profile (shared).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<Id>,
    #[serde(flatten)]
    pub extra: toml::Table,
}

/// `[output.youtube]` on an RTMP destination: before going live, Castwright makes sure a
/// YouTube broadcast is bound to the destination's stream key — the next scheduled one, or a
/// new one from these settings — and puts it on air. YouTube shows nothing for a key with no
/// broadcast waiting. See `docs/youtube-output.md`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct YouTubeBroadcast {
    /// Title for a broadcast Castwright creates. Default: the latest broadcast's title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description for a broadcast Castwright creates. Default: the latest broadcast's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `public`, `unlisted` or `private`. Default: the latest broadcast's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privacy: Option<String>,
    /// How far behind live viewers watch a broadcast Castwright creates: `normal`, `low` or
    /// `ultra-low` (castwright/castwright#536). Default `ultra-low`. A scheduled or reused
    /// broadcast keeps the latency it was made with. Read it through [`Self::latency`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency: Option<String>,
}

impl YouTubeBroadcast {
    /// The latency for a broadcast Castwright creates: the default when unset (or not one of
    /// the names, which validation reports).
    pub fn latency(&self) -> YouTubeLatency {
        self.latency
            .as_deref()
            .and_then(YouTubeLatency::parse)
            .unwrap_or_default()
    }
}

/// YouTube's `latencyPreference` for a broadcast. Ultra-low plays ~2–5 s behind live but
/// tops out at 1080p and has no captions; low is ~5–10 s with no 4K; normal is 15–30 s and
/// supports everything.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum YouTubeLatency {
    Normal,
    Low,
    #[default]
    UltraLow,
}

impl YouTubeLatency {
    /// The names `[output.youtube] latency` takes.
    pub const NAMES: [&'static str; 3] = ["normal", "low", "ultra-low"];

    /// From the config's name.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "normal" => Some(Self::Normal),
            "low" => Some(Self::Low),
            "ultra-low" => Some(Self::UltraLow),
            _ => None,
        }
    }

    /// YouTube's name for it, as `contentDetails.latencyPreference` takes it.
    pub fn api_value(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Low => "low",
            Self::UltraLow => "ultraLow",
        }
    }
}

#[derive(Deserialize)]
struct RawOutput {
    id: Id,
    name: String,
    encoder: Id,
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(flatten)]
    kind: OutputKind,
    #[serde(default)]
    youtube: Option<YouTubeBroadcast>,
    #[serde(default)]
    profiles: Vec<Id>,
    #[serde(flatten)]
    extra: toml::Table,
}

impl From<RawOutput> for Output {
    fn from(r: RawOutput) -> Self {
        let mut extra = r.extra;
        strip_keys_of(
            &mut extra,
            &r.kind,
            &["id", "name", "encoder", "enabled", "youtube", "profiles"],
        );
        // An unset `bandwidth_test` isn't written back, so it isn't among the kind's keys.
        if matches!(r.kind, OutputKind::Rtmp { .. }) {
            extra.remove("bandwidth_test");
        }
        Self {
            id: r.id,
            name: r.name,
            encoder: r.encoder,
            enabled: r.enabled,
            kind: r.kind,
            youtube: r.youtube,
            profiles: r.profiles,
            extra,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum OutputKind {
    /// RTMP(S) to a platform. The stream key is a reference into the system keyring, never
    /// the key itself.
    Rtmp {
        url: String,
        stream_key_ref: String,
        /// Twitch's bandwidth test (castwright/castwright#499): connect with
        /// `?bandwidthtest=true` after the key, so Twitch takes the whole push through ingest
        /// but never puts the channel on air — no follower notifications, no go-live post.
        /// For soaks and ingest checks. Twitch only; another platform would refuse the key.
        #[serde(default, skip_serializing_if = "is_false")]
        bandwidth_test: bool,
    },
    /// A local recording.
    Recording { dir: PathBuf },
}

impl OutputKind {
    /// Whether this is an RTMP destination in Twitch's bandwidth-test mode.
    pub fn bandwidth_test(&self) -> bool {
        matches!(
            self,
            Self::Rtmp {
                bandwidth_test: true,
                ..
            }
        )
    }
}

/// Where an RTMP destination pushes: `{url}/{key}`, with Twitch's `?bandwidthtest=true` after
/// the key in bandwidth-test mode. The result holds the stream key: never log or show it.
pub fn rtmp_location(url: &str, key: &str, bandwidth_test: bool) -> String {
    let mut location = format!("{}/{}", url.trim_end_matches('/'), key);
    if bandwidth_test {
        location.push(if key.contains('?') { '&' } else { '?' });
        location.push_str("bandwidthtest=true");
    }
    location
}

#[cfg(test)]
mod tests {
    use super::*;

    fn browser(extra: &str) -> Result<Source, toml::de::Error> {
        toml::from_str(&format!(
            "id = \"intro\"\nname = \"Intro\"\nkind = \"browser\"\nurl = \"file:///intro.html\"\nwidth = 1920\nheight = 1080\n{extra}"
        ))
    }

    fn rtmp_output(extra: &str) -> Output {
        toml::from_str(&format!(
            "id = \"twitch\"\nname = \"Twitch\"\nencoder = \"x\"\nkind = \"rtmp\"\nurl = \"rtmp://live.twitch.tv/app/\"\nstream_key_ref = \"keyring:castwright/twitch\"\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn an_rtmp_location_is_the_url_and_key_with_the_bandwidth_test_after_the_key() {
        let url = "rtmp://live.twitch.tv/app/";
        assert_eq!(
            rtmp_location(url, "live_fake_KEY", false),
            "rtmp://live.twitch.tv/app/live_fake_KEY"
        );
        assert_eq!(
            rtmp_location(url, "live_fake_KEY", true),
            "rtmp://live.twitch.tv/app/live_fake_KEY?bandwidthtest=true"
        );
        // A key that already carries a query gets the test added to it.
        assert_eq!(
            rtmp_location(url, "live_fake_KEY?x=1", true),
            "rtmp://live.twitch.tv/app/live_fake_KEY?x=1&bandwidthtest=true"
        );
    }

    #[test]
    fn the_bandwidth_test_is_off_unless_an_rtmp_output_asks_and_isnt_written_back_off() {
        let o = rtmp_output("");
        assert!(!o.kind.bandwidth_test());
        assert!(o.extra.is_empty());
        assert!(!toml::to_string(&o).unwrap().contains("bandwidth_test"));
        let o = rtmp_output("bandwidth_test = false");
        assert!(!o.kind.bandwidth_test());
        assert!(o.extra.is_empty(), "the kind's key, not an unknown one");
        let o = rtmp_output("bandwidth_test = true");
        assert!(o.kind.bandwidth_test());
        assert!(o.extra.is_empty());
        let back: Output = toml::from_str(&toml::to_string(&o).unwrap()).unwrap();
        assert_eq!(back, o);
    }

    fn paint(s: &Source) -> BrowserPaint {
        match s.kind {
            SourceKind::Browser { paint, .. } => paint,
            _ => panic!("not a browser source"),
        }
    }

    #[test]
    fn a_browser_source_paints_on_the_cpu_unless_it_asks() {
        let s = browser("").unwrap();
        assert_eq!(paint(&s), BrowserPaint::Cpu);
        assert!(s.extra.is_empty());
        // The default isn't written back: configs that never mention it stay as they were.
        assert!(!toml::to_string(&s).unwrap().contains("paint"));
        let s = browser("paint = \"cpu\"").unwrap();
        assert_eq!(paint(&s), BrowserPaint::Cpu);
        assert!(
            s.extra.is_empty(),
            "paint is the kind's key, not an unknown one"
        );
    }

    #[test]
    fn a_browser_source_can_ask_for_gpu_paint_and_keeps_it() {
        let s = browser("paint = \"gpu\"").unwrap();
        assert_eq!(paint(&s), BrowserPaint::Gpu);
        assert!(s.extra.is_empty());
        let back: Source = toml::from_str(&toml::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    fn reloads(s: &Source) -> bool {
        match s.kind {
            SourceKind::Browser {
                reload_when_active, ..
            } => reload_when_active,
            _ => panic!("not a browser source"),
        }
    }

    #[test]
    fn a_browser_source_reloads_on_program_only_when_it_asks() {
        let s = browser("").unwrap();
        assert!(!reloads(&s));
        // Off isn't written back: configs that never mention it stay as they were.
        assert!(!toml::to_string(&s).unwrap().contains("reload_when_active"));
        let s = browser("reload_when_active = true").unwrap();
        assert!(reloads(&s));
        assert!(
            s.extra.is_empty(),
            "it's the kind's key, not an unknown one"
        );
        let back: Source = toml::from_str(&toml::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        let s = browser("reload_when_active = false").unwrap();
        assert!(!reloads(&s));
        assert!(s.extra.is_empty());
    }

    #[test]
    fn an_unknown_paint_is_an_error_that_names_the_choices() {
        let e = browser("paint = \"vulkan\"").unwrap_err().to_string();
        assert!(
            e.contains("vulkan") && e.contains("cpu") && e.contains("gpu"),
            "{e}"
        );
    }

    #[test]
    fn a_source_kind_without_paint_keeps_a_paint_key_as_unknown() {
        // What an older engine does with `paint`, in effect: unknown keys stay in `extra`
        // and are written back. Here on a kind that has no such field.
        let s: Source = toml::from_str(
            "id = \"c\"\nname = \"C\"\nkind = \"color\"\ncolor = \"#000000\"\npaint = \"gpu\"\n",
        )
        .unwrap();
        assert_eq!(s.extra.get("paint").and_then(|v| v.as_str()), Some("gpu"));
        assert!(toml::to_string(&s).unwrap().contains("paint = \"gpu\""));
    }

    #[test]
    fn text_and_data_image_sources_read_with_defaults() {
        let s: Source = serde_json::from_value(serde_json::json!({
            "id": "watts", "name": "Watts", "kind": "text", "text": "{{psu.watts}} W", "width": 400, "height": 80,
        }))
        .unwrap();
        assert_eq!(
            s.kind,
            SourceKind::Text {
                text: "{{psu.watts}} W".into(),
                width: 400,
                height: 80,
                size: 48.0,
                color: "#ffffff".into(),
                font: None,
                background: None,
                align: TextAlign::Left,
            }
        );
        assert!(s.kind.has_video());
        let art: Source = serde_json::from_value(serde_json::json!({
            "id": "art", "name": "Art", "kind": "data-image", "key": "nowplaying.art", "width": 300, "height": 300,
        }))
        .unwrap();
        assert!(matches!(art.kind, SourceKind::DataImage { .. }));
    }

    #[test]
    fn colours_parse_to_gstreamer_argb() {
        assert_eq!(parse_color("#ff8000"), Some(0xFFFF_8000));
        assert_eq!(parse_color("#ff800080"), Some(0x80FF_8000));
        assert_eq!(parse_color("#00000000"), Some(0));
        for bad in ["ff8000", "#ff80", "#gg0000", "#ff800080ff", ""] {
            assert_eq!(parse_color(bad), None, "{bad}");
        }
    }
}
