// SPDX-License-Identifier: AGPL-3.0-or-later
//! Loading, validating and saving a Castwright config.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::model::{
    Canvas, Encoder, Fallback, FallbackTarget, Id, ItemTarget, Output, Scene, Source,
};

/// The longest fallback grace or fade, in seconds.
pub const MAX_FALLBACK_S: f32 = 60.0;

/// The longest a source's frames may be held (`video_delay_ms`): each held frame is a full
/// copy, so this bounds the memory a typo can take.
pub const MAX_VIDEO_DELAY_MS: u32 = 2000;

/// The config schema this build writes and the newest it can read.
pub const SCHEMA_VERSION: u32 = 1;

/// Everything the engine needs to know to run a show.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub schema_version: u32,
    #[serde(default)]
    pub canvas: Canvas,
    /// The scene on program at start. Defaults to the first scene.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_scene: Option<Id>,
    #[serde(default, rename = "source", skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<Source>,
    #[serde(default, rename = "scene", skip_serializing_if = "Vec::is_empty")]
    pub scenes: Vec<Scene>,
    #[serde(default, rename = "encoder", skip_serializing_if = "Vec::is_empty")]
    pub encoders: Vec<Encoder>,
    #[serde(default, rename = "output", skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<Output>,
    /// The data channel: benchhud's feeds and what may go on air.
    #[serde(default, skip_serializing_if = "crate::data::DataConfig::is_empty")]
    pub data: crate::data::DataConfig,
    /// What going live checks first, and whether a fatal problem stops it.
    #[serde(
        default,
        skip_serializing_if = "crate::preflight::PreflightConfig::is_empty"
    )]
    pub preflight: crate::preflight::PreflightConfig,
    /// Saved stream info, one per show: title, tags, Twitch category, YouTube description.
    #[serde(default, rename = "preset", skip_serializing_if = "Vec::is_empty")]
    pub presets: Vec<crate::presets::Preset>,
    /// The active rig profile. Default: the first `[[profile]]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_profile: Option<Id>,
    /// Rig profiles ([`crate::profiles`]): which sources, scenes and destinations run.
    #[serde(default, rename = "profile", skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<crate::profiles::Profile>,
    /// Kinds of show ([`crate::stream_types`]): a start scene and desk layout, picked by a
    /// keyword in the stream title.
    #[serde(default, rename = "stream_type", skip_serializing_if = "Vec::is_empty")]
    pub stream_types: Vec<crate::stream_types::StreamType>,
    /// The alert box ([`crate::alerts`]): per-kind switches, templates and sounds.
    #[serde(default, skip_serializing_if = "crate::alerts::AlertsConfig::is_empty")]
    pub alerts: crate::alerts::AlertsConfig,
    /// Scene switching off the scope arm and window focus ([`crate::auto_switch`]). Absent:
    /// off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_switch: Option<crate::auto_switch::AutoSwitchConfig>,
    /// The show's transition ([`crate::switch_rules`]): how switches look unless a rule or
    /// the target scene says otherwise. Absent: a cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<crate::switch_rules::TransitionSpec>,
    /// Switch rules that fire from any scene ([`crate::switch_rules`]), after the scene's own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switch: Vec<crate::switch_rules::SwitchRule>,
    /// Mix buses beside Program ([`crate::audio`]): headphones, a guest send.
    #[serde(default, rename = "bus", skip_serializing_if = "Vec::is_empty")]
    pub buses: Vec<crate::audio::Bus>,
    /// Per-strip audio settings ([`crate::audio`]): ducking.
    #[serde(default, skip_serializing_if = "crate::audio::AudioConfig::is_empty")]
    pub audio: crate::audio::AudioConfig,
    /// Stream markers ([`crate::markers`], #687): `!clip` from chat and its cooldown.
    #[serde(
        default,
        skip_serializing_if = "crate::markers::MarkersConfig::is_empty"
    )]
    pub markers: crate::markers::MarkersConfig,
    /// Clips around the markers after the stream ([`crate::clips`], #687): how much before
    /// and after, and vertical layouts.
    #[serde(default, skip_serializing_if = "crate::clips::ClipsConfig::is_empty")]
    pub clips: crate::clips::ClipsConfig,
    /// Audio-only outputs to Icecast and SHOUTcast servers ([`crate::radio`], #857).
    #[serde(default, rename = "radio", skip_serializing_if = "Vec::is_empty")]
    pub radios: Vec<crate::radio::Radio>,
    /// The End stream sequence ([`crate::end_stream`], #878): outro, credits, raid, stop.
    /// Absent: End stream just stops the outputs and the recording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_stream: Option<crate::end_stream::EndStreamConfig>,
    /// Twitch ad breaks ([`crate::ads`], #870): a scene to show while one runs.
    #[serde(default, skip_serializing_if = "crate::ads::AdsConfig::is_empty")]
    pub ads: crate::ads::AdsConfig,
    /// The end-of-stream credits page's logos ([`crate::credits::CreditsConfig`]).
    #[serde(
        default,
        skip_serializing_if = "crate::credits::CreditsConfig::is_empty"
    )]
    pub credits: crate::credits::CreditsConfig,
    #[serde(flatten)]
    pub extra: toml::Table,
}

/// Whether item `index` of scene `id` is shown right now, when that differs from (or may
/// differ from) the config: `None` keeps the config's visibility.
pub type ItemShown<'a> = &'a dyn Fn(&Id, usize) -> Option<bool>;

const NO_OVERRIDE: ItemShown<'static> = &|_, _| None;

/// One layer of a flattened scene: a video source and the item that places it.
#[derive(Debug, Clone, Copy)]
pub struct Layer<'a> {
    pub source: &'a Source,
    pub item: &'a crate::model::SceneItem,
    /// Which of the scene's own items (0 = bottom) this layer comes from: the item itself, or
    /// the nested scene that holds it.
    pub top_item: usize,
    /// That top-level item is shown. Always true from [`Config::layers`].
    pub shown: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Only the parser's message and where: never the input, which holds browser-source
    /// URLs (often with tokens).
    #[error("config isn't valid TOML{}: {message}", .line.map(|l| format!(" at line {l}")).unwrap_or_default())]
    Parse {
        message: String,
        line: Option<usize>,
    },
    #[error("couldn't write config: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("couldn't read or write {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("config schema {found} is newer than this build supports ({max})")]
    UnsupportedVersion { found: u32, max: u32 },
    #[error("config has {} problem(s):\n{}", .0.len(), .0.iter().map(|p| format!("  - {p}")).collect::<Vec<_>>().join("\n"))]
    Invalid(Vec<Problem>),
}

/// One thing wrong with a config. Validation reports all of them, not just the first.
#[derive(Debug, Clone, PartialEq)]
pub enum Problem {
    DuplicateId {
        kind: &'static str,
        id: Id,
    },
    EmptyId {
        kind: &'static str,
    },
    /// Something wrong with a `[[stream_type]]`, said in full.
    StreamType(String),
    /// Something wrong with `[alerts]`, said in full.
    Alerts(String),
    /// Something wrong with `[clips]`, said in full.
    Clips(String),
    /// Something wrong with a `[[radio]]`, said in full.
    Radio(String),
    /// Something wrong with `[end_stream]`, said in full.
    EndStream(String),
    /// `[ads]` (#870): a break scene that isn't a scene.
    Ads(String),
    /// Something wrong with `[credits]`, said in full.
    Credits(String),
    /// Something wrong with `[auto_switch]`, said in full.
    AutoSwitch(String),
    /// Something wrong with the mix buses, said in full.
    Audio(String),
    /// Something wrong with a transition or a switch rule, said in full.
    Switch(String),
    /// Something wrong with an encoder's bitrate settings, said in full.
    Bitrate(String),
    ZeroSize {
        what: String,
    },
    ItemTarget {
        scene: Id,
        index: usize,
    },
    UnknownSource {
        scene: Id,
        index: usize,
        source: Id,
    },
    UnknownScene {
        scene: Id,
        index: usize,
        target: Id,
    },
    SceneCycle {
        path: Vec<Id>,
    },
    Alpha {
        scene: Id,
        index: usize,
        alpha: f32,
    },
    Rotation {
        scene: Id,
        index: usize,
        rotation: u16,
    },
    UnknownEncoder {
        output: Id,
        encoder: Id,
    },
    /// `[output.youtube] latency` isn't one of the names.
    YouTubeLatency {
        output: Id,
        latency: String,
    },
    BadColor {
        source: Id,
        color: String,
    },
    /// An `rtsp` source's `uri` or `credentials_ref` won't work. `why` never quotes the uri.
    Rtsp {
        source: Id,
        why: String,
    },
    /// An `app-audio` source's `app` won't match anything.
    AppAudio {
        source: Id,
        why: String,
    },
    UnknownProgramScene {
        scene: Id,
    },
    /// `compositor = "gl"`: the GL compositor is gone.
    RemovedCompositor,
    /// A fallback must name exactly one of `image`, `color` or `source`. `owner` says whose:
    /// "source `cam`" or "scene `main` item 2".
    FallbackTarget {
        owner: String,
    },
    UnknownFallbackSource {
        owner: String,
        source: Id,
    },
    FallbackBadColor {
        owner: String,
        color: String,
    },
    /// A source's `video_delay_ms` past [`MAX_VIDEO_DELAY_MS`].
    VideoDelay {
        source: Id,
        ms: u32,
    },
    /// A negative, endless or absurdly long grace or fade.
    FallbackTiming {
        owner: String,
    },
    /// Fallbacks only stand in for sources; a nested scene is never offline.
    FallbackOnScene {
        scene: Id,
        index: usize,
    },
    /// Sources that fall back to each other in a loop, starting and ending on the same one.
    FallbackCycle {
        path: Vec<Id>,
    },
    /// `profiles = [...]` names a profile with no `[[profile]]`. `owner` says whose:
    /// "source `cam`", "scene `main`", "output `twitch`".
    UnknownProfile {
        owner: String,
        profile: Id,
    },
    /// `active_profile` names a profile with no `[[profile]]`.
    UnknownActiveProfile {
        profile: Id,
    },
    /// A profile's `program_scene` isn't one of its scenes.
    ProfileProgramScene {
        profile: Id,
        scene: Id,
    },
    /// The config is fine as a whole, but this profile's view of it isn't: a scene of the
    /// profile shows a source that only another profile has, say.
    InProfile {
        profile: Id,
        problem: Box<Problem>,
    },
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::DuplicateId { kind, id } => {
                write!(f, "{kind} id `{id}` is used more than once")
            }
            Problem::EmptyId { kind } => write!(f, "a {kind} has an empty id"),
            Problem::StreamType(why) => f.write_str(why),
            Problem::Alerts(why)
            | Problem::Clips(why)
            | Problem::Radio(why)
            | Problem::EndStream(why)
            | Problem::Ads(why)
            | Problem::Credits(why)
            | Problem::AutoSwitch(why)
            | Problem::Audio(why)
            | Problem::Switch(why)
            | Problem::Bitrate(why) => f.write_str(why),
            Problem::ZeroSize { what } => write!(f, "{what} has a zero width, height or fps"),
            Problem::ItemTarget { scene, index } => {
                write!(
                    f,
                    "scene `{scene}` item {index} must name exactly one of `source` or `scene`"
                )
            }
            Problem::UnknownSource {
                scene,
                index,
                source,
            } => {
                write!(
                    f,
                    "scene `{scene}` item {index} uses unknown source `{source}`"
                )
            }
            Problem::UnknownScene {
                scene,
                index,
                target,
            } => {
                write!(
                    f,
                    "scene `{scene}` item {index} nests unknown scene `{target}`"
                )
            }
            Problem::SceneCycle { path } => {
                let p: Vec<_> = path.iter().map(Id::as_str).collect();
                write!(f, "scenes nest in a loop: {}", p.join(" → "))
            }
            Problem::Alpha {
                scene,
                index,
                alpha,
            } => {
                write!(
                    f,
                    "scene `{scene}` item {index} has alpha {alpha}; it must be 0.0–1.0"
                )
            }
            Problem::Rotation {
                scene,
                index,
                rotation,
            } => {
                write!(
                    f,
                    "scene `{scene}` item {index} has rotation {rotation}; it must be 0, 90, 180 or 270"
                )
            }
            Problem::UnknownEncoder { output, encoder } => {
                write!(f, "output `{output}` uses unknown encoder `{encoder}`")
            }
            Problem::YouTubeLatency { output, latency } => write!(
                f,
                "output `{output}` has YouTube latency `{latency}`; use {}",
                crate::model::YouTubeLatency::NAMES
                    .map(|n| format!("`{n}`"))
                    .join(", ")
            ),
            Problem::UnknownProgramScene { scene } => {
                write!(f, "`program_scene` names unknown scene `{scene}`")
            }
            Problem::RemovedCompositor => write!(
                f,
                "`compositor = \"gl\"` is no longer supported: delete the line from [canvas] and the program is drawn with wgpu"
            ),
            Problem::FallbackTarget { owner } => write!(
                f,
                "{owner}'s fallback must name exactly one of `image`, `color` or `source`"
            ),
            Problem::UnknownFallbackSource { owner, source } => {
                write!(f, "{owner} falls back to unknown source `{source}`")
            }
            Problem::FallbackBadColor { owner, color } => write!(
                f,
                "{owner}'s fallback has colour `{color}`; use #rrggbb or #rrggbbaa"
            ),
            Problem::VideoDelay { source, ms } => write!(
                f,
                "source `{source}` has video_delay_ms {ms}; it must be 0–{MAX_VIDEO_DELAY_MS}"
            ),
            Problem::FallbackTiming { owner } => write!(
                f,
                "{owner}'s fallback `grace` and `fade` must be 0–{MAX_FALLBACK_S} seconds"
            ),
            Problem::FallbackOnScene { scene, index } => write!(
                f,
                "scene `{scene}` item {index} nests a scene, which is never offline; give its sources the fallback"
            ),
            Problem::FallbackCycle { path } => {
                let p: Vec<_> = path.iter().map(Id::as_str).collect();
                write!(
                    f,
                    "sources fall back to each other in a loop: {}",
                    p.join(" → ")
                )
            }
            Problem::UnknownProfile { owner, profile } => {
                write!(f, "{owner} names unknown profile `{profile}`")
            }
            Problem::UnknownActiveProfile { profile } => {
                write!(f, "`active_profile` names unknown profile `{profile}`")
            }
            Problem::ProfileProgramScene { profile, scene } => write!(
                f,
                "profile `{profile}` starts on scene `{scene}`, which isn't one of its scenes"
            ),
            Problem::InProfile { profile, problem } => {
                write!(f, "in profile `{profile}`: {problem}")
            }
            Problem::Rtsp { source, why } | Problem::AppAudio { source, why } => {
                write!(f, "source `{source}`: {why}")
            }
            Problem::BadColor { source, color } => {
                write!(
                    f,
                    "source `{source}` has colour `{color}`; use #rrggbb or #rrggbbaa"
                )
            }
        }
    }
}

impl ConfigError {
    fn parse(e: &toml::de::Error, text: &str) -> Self {
        ConfigError::Parse {
            message: e.message().trim().to_string(),
            line: e
                .span()
                .map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1),
        }
    }
}

impl Config {
    /// An empty config at the current schema.
    pub fn new() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            canvas: Canvas::default(),
            program_scene: None,
            sources: vec![],
            scenes: vec![],
            encoders: vec![],
            outputs: vec![],
            data: Default::default(),
            preflight: Default::default(),
            presets: Vec::new(),
            active_profile: None,
            profiles: Vec::new(),
            stream_types: Vec::new(),
            alerts: Default::default(),
            auto_switch: None,
            transition: None,
            switch: Vec::new(),
            buses: Vec::new(),
            audio: Default::default(),
            markers: Default::default(),
            clips: Default::default(),
            radios: Vec::new(),
            end_stream: None,
            ads: Default::default(),
            credits: Default::default(),
            extra: toml::Table::new(),
        }
    }

    /// Parse and validate.
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let mut config: Config = toml::from_str(text).map_err(|e| ConfigError::parse(&e, text))?;
        config.rename_plugins();
        if config.schema_version > SCHEMA_VERSION {
            return Err(ConfigError::UnsupportedVersion {
                found: config.schema_version,
                max: SCHEMA_VERSION,
            });
        }
        let problems = config.validate();
        if problems.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError::Invalid(problems))
        }
    }

    pub fn to_toml(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Browser sources at a renamed plugin's old `plugin://` id, and event rules calling
    /// it, name its new one ([`crate::plugins::RENAMED`]), so the next save writes that.
    fn rename_plugins(&mut self) {
        for s in &mut self.sources {
            if let crate::model::SourceKind::Browser { url, .. } = &mut s.kind
                && let Some(new) = crate::plugin_url::renamed(url)
            {
                *url = new;
            }
        }
        for rule in &mut self.alerts.actions {
            let now = crate::plugins::canonical_plugin_id(&rule.plugin);
            if now != rule.plugin {
                rule.plugin = now.to_string();
            }
        }
    }

    /// Load from a file. Relative media, image and mask paths are resolved against the
    /// config file's folder.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| io_err(path, source))?;
        let mut config = Self::from_toml(&text)?;
        if let Some(dir) = path.parent() {
            config.resolve_paths(dir);
        }
        Ok(config)
    }

    /// Make every relative file path absolute against `base`.
    pub fn resolve_paths(&mut self, base: &Path) {
        use crate::model::{Filter, SourceKind};
        let fix = |p: &mut std::path::PathBuf| {
            if p.is_relative() {
                *p = base.join(&*p);
            }
        };
        for s in &mut self.sources {
            match &mut s.kind {
                SourceKind::Media { path, .. } | SourceKind::Image { path } => fix(path),
                _ => {}
            }
            if let Some(p) = s.fallback.as_mut().and_then(|f| f.image.as_mut()) {
                fix(p);
            }
        }
        for scene in &mut self.scenes {
            for item in &mut scene.items {
                if let Some(p) = item.fallback.as_mut().and_then(|f| f.image.as_mut()) {
                    fix(p);
                }
                for f in &mut item.filters {
                    if let Filter::ImageMask { path } | Filter::Lut { path, .. } = f {
                        fix(path);
                    }
                }
            }
        }
    }

    /// Write atomically, keeping the file it replaces as `<path>.bak`: a crash mid-save never
    /// leaves a half-written config.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        crate::edit::save(self, path)
    }

    pub fn source(&self, id: &Id) -> Option<&Source> {
        self.sources.iter().find(|s| &s.id == id)
    }

    pub fn scene(&self, id: &Id) -> Option<&Scene> {
        self.scenes.iter().find(|s| &s.id == id)
    }

    /// The scene to put on program at start: `program_scene`, else the first scene.
    pub fn starting_scene(&self) -> Option<&Scene> {
        match &self.program_scene {
            Some(id) => self.scene(id),
            None => self.scenes.first(),
        }
    }

    /// A scene's visible video layers, bottom to top, with nested scenes flattened in place.
    /// Audio-only sources and hidden items are left out. Call on a validated config (no loops).
    pub fn layers(&self, scene: &Id) -> Vec<Layer<'_>> {
        let mut out = Vec::new();
        self.collect_layers(scene, &mut out, 0, None);
        out.retain(|l| l.shown);
        out
    }

    /// Like [`Config::layers`], but the scene's own hidden items are kept, marked not
    /// [`Layer::shown`], so they can be shown while it runs. Hidden items inside nested scenes
    /// still leave nothing.
    pub fn all_layers(&self, scene: &Id) -> Vec<Layer<'_>> {
        let mut out = Vec::new();
        self.collect_layers(scene, &mut out, 0, None);
        out
    }

    /// Every browser source, and whether it's visible in one of the `showing` scenes. The
    /// engine lets pages that aren't on program repaint slowly.
    pub fn browser_activity(&self, showing: &[Id]) -> Vec<(&Id, bool)> {
        self.browser_activity_with(showing, &|_, _| None)
    }

    /// [`Config::browser_activity`] with the scenes' own items shown or hidden as `shown` says
    /// (scene id, item index → shown), for items toggled while running. `None` keeps the
    /// config's visibility.
    pub fn browser_activity_with(&self, showing: &[Id], shown: ItemShown<'_>) -> Vec<(&Id, bool)> {
        let on: std::collections::BTreeSet<&Id> = showing
            .iter()
            .flat_map(|s| {
                self.all_layers(s)
                    .into_iter()
                    .filter(move |l| shown(s, l.top_item).unwrap_or(l.shown))
            })
            .map(|l| &l.source.id)
            .collect();
        self.sources
            .iter()
            .filter(|s| matches!(s.kind, crate::model::SourceKind::Browser { .. }))
            .map(|s| (&s.id, on.contains(&s.id)))
            .collect()
    }

    /// The browser pages to reload now (castwright/castwright#474): sources with
    /// `reload_when_active` that are on program in `now` and were off in `before`, both as
    /// [`Config::browser_activity_with`] gives them. A page missing from `before` — the
    /// engine's first look, or a page just added — isn't reloaded: it has only just loaded.
    /// A page that stays on program across a switch (mid-fade both scenes count, or both
    /// scenes show it) isn't reloaded either, as in OBS.
    pub fn browser_reloads<'a>(
        &self,
        before: &[(&Id, bool)],
        now: &[(&'a Id, bool)],
    ) -> Vec<&'a Id> {
        now.iter()
            .filter(|(id, on)| {
                *on && before.iter().any(|(b, was)| b == id && !*was)
                    && self.sources.iter().any(|s| {
                        &s.id == *id
                            && matches!(
                                s.kind,
                                crate::model::SourceKind::Browser {
                                    reload_when_active: true,
                                    ..
                                }
                            )
                    })
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// Every source whose audio is used, and whether it's heard with the `showing` scenes on
    /// program: a source placed in scenes is heard only while one of them shows it (as in
    /// OBS); one placed in none is always heard.
    pub fn audio_activity(&self, showing: &[Id]) -> Vec<(&Id, bool)> {
        self.audio_activity_with(showing, &|_, _| None)
    }

    /// [`Config::audio_activity`] with the scenes' own items shown or hidden as `shown` says,
    /// as in [`Config::browser_activity_with`]. A hidden item isn't heard, as in OBS.
    pub fn audio_activity_with(&self, showing: &[Id], shown: ItemShown<'_>) -> Vec<(&Id, bool)> {
        let mut placed = std::collections::BTreeSet::new();
        for scene in &self.scenes {
            self.collect_sources(&scene.id, None, &mut placed, 0);
        }
        let mut on = std::collections::BTreeSet::new();
        for scene in showing {
            self.collect_sources(scene, Some(shown), &mut on, 0);
        }
        self.sources
            .iter()
            .filter(|s| s.audio == crate::model::AudioPolicy::Use)
            .map(|s| (&s.id, on.contains(&s.id) || !placed.contains(&s.id)))
            .collect()
    }

    /// The sources in a scene, nested scenes included. With `visible`, hidden items and
    /// everything under them are left out; it can override the visibility of the scene's own
    /// items (not those of nested scenes).
    fn collect_sources<'a>(
        &'a self,
        scene: &Id,
        visible: Option<ItemShown<'_>>,
        out: &mut std::collections::BTreeSet<&'a Id>,
        depth: usize,
    ) {
        let Some(scene) = self.scene(scene) else {
            return;
        };
        if depth > 16 {
            return; // validation rejects loops; this is a backstop
        }
        for (i, item) in scene.items.iter().enumerate() {
            if let Some(shown) = visible {
                let own = if depth == 0 {
                    shown(&scene.id, i)
                } else {
                    None
                };
                if !own.unwrap_or(item.visible) {
                    continue;
                }
            }
            match item.target() {
                Some(ItemTarget::Scene(id)) => {
                    let nested: Option<ItemShown<'_>> = visible.map(|_| NO_OVERRIDE);
                    self.collect_sources(id, nested, out, depth + 1)
                }
                Some(ItemTarget::Source(id)) => {
                    if let Some(s) = self.source(id) {
                        out.insert(&s.id);
                    }
                }
                None => {}
            }
        }
    }

    /// `top`: the top-level item (index, shown) everything collected here belongs to; `None`
    /// at the top, where hidden items are kept and marked.
    fn collect_layers<'a>(
        &'a self,
        scene: &Id,
        out: &mut Vec<Layer<'a>>,
        depth: usize,
        top: Option<(usize, bool)>,
    ) {
        let Some(scene) = self.scene(scene) else {
            return;
        };
        if depth > 16 {
            return; // validation rejects loops; this is a backstop
        }
        for (i, item) in scene.items.iter().enumerate() {
            let (top_item, shown) = match top {
                Some(t) if item.visible => t,
                Some(_) => continue,
                None => (i, item.visible),
            };
            match item.target() {
                Some(ItemTarget::Scene(id)) => {
                    self.collect_layers(id, out, depth + 1, Some((top_item, shown)))
                }
                Some(ItemTarget::Source(id)) => {
                    if let Some(source) = self.source(id)
                        && source.kind.has_video()
                    {
                        out.push(Layer {
                            source,
                            item,
                            top_item,
                            shown,
                        });
                    }
                }
                None => {}
            }
        }
    }

    /// Every problem with this config. Empty means valid.
    pub fn validate(&self) -> Vec<Problem> {
        let mut problems = self.validate_shape();
        self.validate_profiles(&mut problems);
        check_ids(
            &mut problems,
            "stream type",
            self.stream_types.iter().map(|t| &t.id),
        );
        problems.extend(
            crate::stream_types::problems(self)
                .into_iter()
                .map(Problem::StreamType),
        );
        problems.extend(self.alerts.problems().into_iter().map(Problem::Alerts));
        problems.extend(
            crate::radio::problems(&self.radios)
                .into_iter()
                .map(Problem::Radio),
        );
        let scene_ids: Vec<&Id> = self.scenes.iter().map(|s| &s.id).collect();
        problems.extend(
            self.clips
                .problems((self.canvas.width, self.canvas.height), &scene_ids)
                .into_iter()
                .map(Problem::Clips),
        );
        if let Some(e) = &self.end_stream {
            problems.extend(e.problems(&scene_ids).into_iter().map(Problem::EndStream));
        }
        problems.extend(self.ads.problems(&scene_ids).into_iter().map(Problem::Ads));
        problems.extend(self.credits.problems().into_iter().map(Problem::Credits));
        let sources: Vec<&Id> = self.sources.iter().map(|s| &s.id).collect();
        problems.extend(
            crate::audio::audio_problems(&self.audio, &sources)
                .into_iter()
                .map(Problem::Audio),
        );
        // The meter push keys strips by source id, and keeps the mix's levels under this one.
        if let Some(s) = self
            .sources
            .iter()
            .find(|s| s.id.as_str() == crate::audio::METERS_MIX_KEY)
        {
            problems.push(Problem::Audio(format!(
                "source id `{}` is kept for the mixer's meters; give the source another id",
                s.id
            )));
        }
        // The guest send's own mic, captured back into the mix, would feed itself.
        for s in &self.sources {
            if let crate::model::SourceKind::PipewireAudio { node } = &s.kind
                && node.starts_with(crate::audio::GUEST_SOURCE_NODE)
            {
                problems.push(Problem::Audio(format!(
                    "source `{}` captures the guest send (`{node}`); that would feed it back into the mix",
                    s.id
                )));
            }
        }
        if let Some(a) = &self.auto_switch {
            problems.extend(a.problems(self).into_iter().map(Problem::AutoSwitch));
        }
        problems.extend(
            crate::switch_rules::problems(self)
                .into_iter()
                .map(Problem::Switch),
        );
        problems
    }

    /// Profiles: known names, and — once the whole config is sound — each profile's own view
    /// checked on its own, so no profile runs a scene that needs another profile's source.
    fn validate_profiles(&self, problems: &mut Vec<Problem>) {
        check_ids(problems, "profile", self.profiles.iter().map(|p| &p.id));
        let known: BTreeSet<&Id> = self.profiles.iter().map(|p| &p.id).collect();
        let mut tagged = |owner: String, tags: &[Id]| {
            for t in tags.iter().filter(|t| !known.contains(t)) {
                problems.push(Problem::UnknownProfile {
                    owner: owner.clone(),
                    profile: t.clone(),
                });
            }
        };
        for s in &self.sources {
            tagged(format!("source `{}`", s.id), &s.profiles);
        }
        for s in &self.scenes {
            tagged(format!("scene `{}`", s.id), &s.profiles);
        }
        for o in &self.outputs {
            tagged(format!("output `{}`", o.id), &o.profiles);
        }
        for b in &self.buses {
            tagged(format!("bus `{}`", b.id), &b.profiles);
        }
        if let Some(a) = &self.active_profile
            && !known.contains(a)
        {
            problems.push(Problem::UnknownActiveProfile { profile: a.clone() });
        }
        for p in &self.profiles {
            if let Some(scene) = &p.program_scene
                && !self
                    .scene(scene)
                    .is_some_and(|s| crate::profiles::belongs(&s.profiles, &p.id))
            {
                problems.push(Problem::ProfileProgramScene {
                    profile: p.id.clone(),
                    scene: scene.clone(),
                });
            }
        }
        if !problems.is_empty() {
            return;
        }
        for p in &self.profiles {
            for problem in self.for_profile(p).validate_shape() {
                problems.push(Problem::InProfile {
                    profile: p.id.clone(),
                    problem: Box::new(problem),
                });
            }
        }
    }

    /// Everything but profiles.
    fn validate_shape(&self) -> Vec<Problem> {
        let mut problems = Vec::new();

        check_ids(&mut problems, "source", self.sources.iter().map(|s| &s.id));
        check_ids(&mut problems, "scene", self.scenes.iter().map(|s| &s.id));
        check_ids(
            &mut problems,
            "encoder",
            self.encoders.iter().map(|e| &e.id),
        );
        check_ids(&mut problems, "output", self.outputs.iter().map(|o| &o.id));
        check_ids(&mut problems, "preset", self.presets.iter().map(|p| &p.id));
        check_ids(&mut problems, "bus", self.buses.iter().map(|b| &b.id));
        problems.extend(
            crate::audio::problems(&self.buses)
                .into_iter()
                .map(Problem::Audio),
        );

        for s in &self.sources {
            if s.video_delay_ms > MAX_VIDEO_DELAY_MS {
                problems.push(Problem::VideoDelay {
                    source: s.id.clone(),
                    ms: s.video_delay_ms,
                });
            }
        }
        if self.canvas.compositor == crate::model::CompositorKind::Gl {
            problems.push(Problem::RemovedCompositor);
        }
        if self.canvas.width == 0 || self.canvas.height == 0 || self.canvas.fps == 0 {
            problems.push(Problem::ZeroSize {
                what: "the canvas".into(),
            });
        }
        for e in &self.encoders {
            if e.width == 0 || e.height == 0 || e.fps == 0 {
                problems.push(Problem::ZeroSize {
                    what: format!("encoder `{}`", e.id),
                });
            }
            if e.bitrate_kbps == 0 {
                problems.push(Problem::Bitrate(format!(
                    "encoder `{}`: `bitrate_kbps` is 0",
                    e.id
                )));
            }
            if e.min_bitrate_kbps == Some(0) {
                problems.push(Problem::Bitrate(format!(
                    "encoder `{}`: `min_bitrate_kbps` is 0; leave it out for 40% of `bitrate_kbps`",
                    e.id
                )));
            }
        }

        let source_ids: BTreeSet<&Id> = self.sources.iter().map(|s| &s.id).collect();
        let scene_ids: BTreeSet<&Id> = self.scenes.iter().map(|s| &s.id).collect();
        for scene in &self.scenes {
            for (index, item) in scene.items.iter().enumerate() {
                match item.target() {
                    None => problems.push(Problem::ItemTarget {
                        scene: scene.id.clone(),
                        index,
                    }),
                    Some(ItemTarget::Source(id)) if !source_ids.contains(id) => {
                        problems.push(Problem::UnknownSource {
                            scene: scene.id.clone(),
                            index,
                            source: id.clone(),
                        })
                    }
                    Some(ItemTarget::Scene(id)) if !scene_ids.contains(id) => {
                        problems.push(Problem::UnknownScene {
                            scene: scene.id.clone(),
                            index,
                            target: id.clone(),
                        })
                    }
                    Some(_) => {}
                }
                if !(0.0..=1.0).contains(&item.alpha) {
                    problems.push(Problem::Alpha {
                        scene: scene.id.clone(),
                        index,
                        alpha: item.alpha,
                    });
                }
                if !matches!(item.rotation, 0 | 90 | 180 | 270) {
                    problems.push(Problem::Rotation {
                        scene: scene.id.clone(),
                        index,
                        rotation: item.rotation,
                    });
                }
            }
        }
        if let Some(p) = &self.program_scene
            && !scene_ids.contains(p)
        {
            problems.push(Problem::UnknownProgramScene { scene: p.clone() });
        }
        if let Some(path) = self.find_scene_cycle() {
            problems.push(Problem::SceneCycle { path });
        }

        for src in &self.sources {
            let colors: Vec<&String> = match &src.kind {
                crate::model::SourceKind::Color { color } => vec![color],
                crate::model::SourceKind::Text {
                    color, background, ..
                } => std::iter::once(color).chain(background).collect(),
                _ => vec![],
            };
            for color in colors {
                if crate::model::parse_color(color).is_none() {
                    problems.push(Problem::BadColor {
                        source: src.id.clone(),
                        color: color.clone(),
                    });
                }
            }
        }

        for src in &self.sources {
            if let crate::model::SourceKind::Rtsp {
                uri,
                credentials_ref,
                ..
            } = &src.kind
                && let Some(why) = crate::model::rtsp_problem(uri, credentials_ref.as_deref())
            {
                problems.push(Problem::Rtsp {
                    source: src.id.clone(),
                    why,
                });
            }
        }

        for src in &self.sources {
            if let crate::model::SourceKind::AppAudio { app } = &src.kind
                && let Some(why) = crate::model::app_audio_problem(app)
            {
                problems.push(Problem::AppAudio {
                    source: src.id.clone(),
                    why,
                });
            }
        }

        self.validate_fallbacks(&source_ids, &mut problems);

        let encoder_ids: BTreeSet<&Id> = self.encoders.iter().map(|e| &e.id).collect();
        for o in &self.outputs {
            if !encoder_ids.contains(&o.encoder) {
                problems.push(Problem::UnknownEncoder {
                    output: o.id.clone(),
                    encoder: o.encoder.clone(),
                });
            }
            if let Some(latency) = o.youtube.as_ref().and_then(|y| y.latency.as_ref())
                && crate::model::YouTubeLatency::parse(latency).is_none()
            {
                problems.push(Problem::YouTubeLatency {
                    output: o.id.clone(),
                    latency: latency.clone(),
                });
            }
        }
        problems
    }

    /// What an item showing `source` falls back to, in order: the item's own fallback (or the
    /// source's), then, while a fallback source is offline too, that source's own fallback,
    /// and so on. Stops before repeating a source, so a loop can't run forever.
    pub fn fallback_chain<'a>(
        &'a self,
        source: &'a Id,
        item: Option<&'a Fallback>,
    ) -> Vec<&'a Fallback> {
        let mut chain = Vec::new();
        let mut seen = vec![source];
        let mut next = item.or_else(|| self.source(source)?.fallback.as_ref());
        while let Some(f) = next {
            chain.push(f);
            next = match f.target() {
                Some(FallbackTarget::Source(id)) if !seen.contains(&id) => {
                    seen.push(id);
                    self.source(id).and_then(|s| s.fallback.as_ref())
                }
                _ => None,
            };
        }
        chain
    }

    fn validate_fallbacks(&self, source_ids: &BTreeSet<&Id>, problems: &mut Vec<Problem>) {
        let check = |owner: String, f: &Fallback, problems: &mut Vec<Problem>| {
            match f.target() {
                None => problems.push(Problem::FallbackTarget {
                    owner: owner.clone(),
                }),
                Some(FallbackTarget::Source(id)) if !source_ids.contains(id) => {
                    problems.push(Problem::UnknownFallbackSource {
                        owner: owner.clone(),
                        source: id.clone(),
                    })
                }
                Some(FallbackTarget::Color(c)) if crate::model::parse_color(c).is_none() => {
                    problems.push(Problem::FallbackBadColor {
                        owner: owner.clone(),
                        color: c.to_string(),
                    })
                }
                Some(_) => {}
            }
            let ok = |v: f32| (0.0..=MAX_FALLBACK_S).contains(&v);
            if !ok(f.grace) || !ok(f.fade) {
                problems.push(Problem::FallbackTiming { owner });
            }
        };
        // Where each source falls back to, if it's another source.
        let edges: BTreeMap<&Id, &Id> = self
            .sources
            .iter()
            .filter_map(|s| match s.fallback.as_ref()?.target()? {
                FallbackTarget::Source(to) => Some((&s.id, to)),
                _ => None,
            })
            .collect();
        // The loop `start → first → …` closes, if it comes back to `start`.
        let loop_from = |start: &Id, first: &Id| -> Option<Vec<Id>> {
            let mut path = vec![start.clone()];
            let mut at = first;
            loop {
                path.push(at.clone());
                if at == start {
                    return Some(path);
                }
                if path[1..path.len() - 1].contains(at) {
                    return None; // a loop that doesn't pass through `start`
                }
                at = edges.get(at)?;
            }
        };
        let mut loops: Vec<Vec<Id>> = Vec::new();
        let mut report = |path: Vec<Id>, problems: &mut Vec<Problem>| {
            let mut key: Vec<Id> = path[1..].to_vec();
            key.sort();
            if !loops.contains(&key) {
                loops.push(key);
                problems.push(Problem::FallbackCycle { path });
            }
        };
        for s in &self.sources {
            if let Some(f) = &s.fallback {
                check(format!("source `{}`", s.id), f, problems);
            }
            if let Some(to) = edges.get(&s.id)
                && let Some(path) = loop_from(&s.id, to)
            {
                report(path, problems);
            }
        }
        for scene in &self.scenes {
            for (index, item) in scene.items.iter().enumerate() {
                let Some(f) = &item.fallback else { continue };
                check(format!("scene `{}` item {index}", scene.id), f, problems);
                match (item.target(), f.target()) {
                    (Some(ItemTarget::Scene(_)), _) => problems.push(Problem::FallbackOnScene {
                        scene: scene.id.clone(),
                        index,
                    }),
                    (Some(ItemTarget::Source(from)), Some(FallbackTarget::Source(to))) => {
                        if let Some(path) = loop_from(from, to) {
                            report(path, problems);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// The first loop of nested scenes, as a path that starts and ends on the same scene.
    fn find_scene_cycle(&self) -> Option<Vec<Id>> {
        let edges: BTreeMap<&Id, Vec<&Id>> = self
            .scenes
            .iter()
            .map(|s| {
                let nested = s
                    .items
                    .iter()
                    .filter_map(|i| match i.target() {
                        Some(ItemTarget::Scene(id)) => Some(id),
                        _ => None,
                    })
                    .collect();
                (&s.id, nested)
            })
            .collect();

        #[derive(Clone, Copy, PartialEq)]
        enum Mark {
            Visiting,
            Done,
        }
        fn visit<'a>(
            node: &'a Id,
            edges: &BTreeMap<&'a Id, Vec<&'a Id>>,
            marks: &mut BTreeMap<&'a Id, Mark>,
            stack: &mut Vec<&'a Id>,
        ) -> Option<Vec<Id>> {
            match marks.get(node) {
                Some(Mark::Done) => return None,
                Some(Mark::Visiting) => {
                    let start = stack.iter().position(|n| *n == node).unwrap_or(0);
                    let mut path: Vec<Id> = stack[start..].iter().map(|n| (*n).clone()).collect();
                    path.push(node.clone());
                    return Some(path);
                }
                None => {}
            }
            marks.insert(node, Mark::Visiting);
            stack.push(node);
            for next in edges.get(node).into_iter().flatten() {
                if let Some(cycle) = visit(next, edges, marks, stack) {
                    return Some(cycle);
                }
            }
            stack.pop();
            marks.insert(node, Mark::Done);
            None
        }

        let mut marks = BTreeMap::new();
        for node in edges.keys() {
            if let Some(cycle) = visit(node, &edges, &mut marks, &mut Vec::new()) {
                return Some(cycle);
            }
        }
        None
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

fn check_ids<'a>(
    problems: &mut Vec<Problem>,
    kind: &'static str,
    ids: impl Iterator<Item = &'a Id>,
) {
    let mut seen = BTreeSet::new();
    for id in ids {
        if id.as_str().trim().is_empty() {
            problems.push(Problem::EmptyId { kind });
        } else if !seen.insert(id) {
            problems.push(Problem::DuplicateId {
                kind,
                id: id.clone(),
            });
        }
    }
}

fn io_err(path: &Path, source: std::io::Error) -> ConfigError {
    ConfigError::Io {
        path: path.display().to_string(),
        source,
    }
}
