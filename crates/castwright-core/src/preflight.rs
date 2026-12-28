// SPDX-License-Identifier: AGPL-3.0-or-later
//! Preflight (§2.17): before going live, check what going live needs and say what's wrong in
//! plain English. The program scene's sources are up, each stream destination can be reached
//! and has its key, the recording has room, and the GPU has memory to spare.
//!
//! A **fatal** problem means going live would fail or go out broken: an unreachable
//! destination, a missing key, or a picture on program that's offline. Going live refuses
//! while one stands, unless forced or `[preflight] warn_only = true`. A **warning** is worth
//! knowing first but doesn't stop the stream, like a source still starting or a mic that's
//! offline.
//!
//! The checks are pure: the engine supplies the [`Facts`] (unit states, keys, sockets, disk,
//! GPU), so they test without any of it.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::model::{AudioPolicy, Id, OutputKind, Source, SourceKind};

/// A PipeWire node that captures what an output plays (`@DEFAULT_MONITOR@`, `<sink>.monitor`)
/// rather than a microphone.
fn is_monitor(node: &str) -> bool {
    node == "@DEFAULT_MONITOR@" || node.ends_with(".monitor")
}

/// `[preflight]` in the config.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PreflightConfig {
    /// Go live despite fatal problems, only warning about them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warn_only: bool,
    /// Seconds of exact digital silence from a live mic before warning about it (#423): the
    /// device is there but its signal isn't, like a wireless receiver whose transmitter is off.
    /// Unset is [`DEFAULT_MIC_SILENCE_S`]; 0 turns the check off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_silence_s: Option<u32>,
}

/// How long a live mic may send exact zero before preflight warns.
pub const DEFAULT_MIC_SILENCE_S: u32 = 15;

impl PreflightConfig {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// The silence before warning, or `None` when the check is off.
    pub fn mic_silence(&self) -> Option<Duration> {
        match self.mic_silence_s.unwrap_or(DEFAULT_MIC_SILENCE_S) {
            0 => None,
            s => Some(Duration::from_secs(u64::from(s))),
        }
    }
}

/// How a window capture's failure starts when nobody has picked its window: the share dialog
/// went unanswered or was closed.
pub const NO_WINDOW: &str = "no window shared";

/// How long a window capture may take to come up before it's waiting on a person. Bringing
/// back a window picked before takes a second or two.
pub const PICK_AFTER: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Fatal,
    Warning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Area {
    Source,
    Destination,
    Key,
    Disk,
    Gpu,
    /// A platform sign-in: Twitch or YouTube.
    Platform,
    /// The encoders together: more than this machine keeps up with (#364).
    Encode,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Problem {
    pub severity: Severity,
    pub area: Area,
    /// The source or output it's about (empty for the GPU).
    pub subject: String,
    /// What's wrong, in a sentence.
    pub message: String,
}

/// A preflight's answer.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Report {
    /// Fatal problems first.
    pub problems: Vec<Problem>,
    /// Whether going live refuses while a fatal problem stands.
    pub refuse: bool,
}

impl Report {
    pub fn fatal(&self) -> impl Iterator<Item = &Problem> {
        self.problems
            .iter()
            .filter(|p| p.severity == Severity::Fatal)
    }

    /// Whether going live may go ahead.
    pub fn clear(&self) -> bool {
        !self.refuse || self.fatal().next().is_none()
    }

    /// The fatal problems as one sentence, for a refusal.
    pub fn refusal(&self) -> String {
        let msgs: Vec<&str> = self.fatal().map(|p| p.message.as_str()).collect();
        format!("Not going live: {}", msgs.join(" "))
    }
}

/// How a source is doing, as preflight needs it.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceState {
    Live,
    Starting,
    Down(String),
}

/// What the checks need to know about the running engine and the machine.
pub trait Facts {
    /// A source unit's state; `None` if nothing runs it.
    fn source(&self, id: &str) -> Option<SourceState>;
    /// Whether a stream key reference resolves. Never returns the key.
    fn key(&self, reference: &str) -> Result<(), String>;
    /// Whether a TCP connection to `host:port` opens.
    fn reach(&self, host: &str, port: u16) -> Result<(), String>;
    /// Free bytes where `dir` is (or would be made).
    fn free_bytes(&self, dir: &Path) -> Result<u64, String>;
    /// GPU memory used and total, in bytes, if the GPU says.
    fn vram(&self) -> Option<(u64, u64)>;
    /// How long since a source last gave output, its first start included; `None` while it's
    /// live.
    fn no_output_for(&self, _id: &str) -> Option<Duration> {
        None
    }
    /// How long a source's audio has been exact digital zero, if the mixer hears it.
    fn silent_for(&self, _id: &str) -> Option<Duration> {
        None
    }
}

/// Hours of recording to have room for before warning.
pub const RECORD_HOURS: u64 = 3;
/// Below this much free space a recording is fatal: it would stop within minutes.
pub const MIN_FREE: u64 = 1 << 30;
/// Warn when the GPU's memory is fuller than this.
pub const VRAM_WARN: f64 = 0.9;

/// Whether `src` is a window capture waiting for someone to pick its window. The desktop's
/// share dialog can sit behind other windows for days, and its unit goes back and forth
/// between starting and offline meanwhile.
fn waits_for_a_window(src: &Source, facts: &dyn Facts) -> bool {
    matches!(src.kind, SourceKind::WindowCapture { .. })
        && match facts.source(src.id.as_str()) {
            Some(SourceState::Starting) => facts
                .no_output_for(src.id.as_str())
                .is_some_and(|t| t >= PICK_AFTER),
            Some(SourceState::Down(why)) => why.starts_with(NO_WINDOW),
            _ => false,
        }
}

/// Check going live with `scene` on program.
pub fn check(config: &Config, scene: &Id, facts: &dyn Facts) -> Report {
    let mut problems = Vec::new();
    let mut add = |severity, area, subject: &str, message: String| {
        problems.push(Problem {
            severity,
            area,
            subject: subject.to_string(),
            message,
        })
    };

    // The sources the program shows (a dead one is fatal: the stream would go out with a
    // hole in it), and every source only the mixer hears (a warning). A web page over the
    // picture only warns: when it's down it draws nothing and the picture is still whole. A
    // page at the bottom is the picture.
    let mut seen = BTreeSet::new();
    let shown = config
        .layers(scene)
        .into_iter()
        .enumerate()
        .map(|(i, l)| match l.source.kind {
            SourceKind::Browser { .. } if i > 0 => (l.source, Severity::Warning),
            _ => (l.source, Severity::Fatal),
        });
    let heard = config
        .sources
        .iter()
        .filter(|s| !s.kind.has_video() && s.audio == AudioPolicy::Use)
        .map(|s| (s, Severity::Warning));
    for (src, down) in shown.chain(heard) {
        if !seen.insert(src.id.clone()) {
            continue;
        }
        let name = &src.name;
        // A camera's login is looked up like a stream key: whether it's there, never what.
        if let SourceKind::Rtsp {
            credentials_ref: Some(reference),
            ..
        } = &src.kind
            && let Err(e) = facts.key(reference)
        {
            add(
                down,
                Area::Key,
                src.id.as_str(),
                sentence(format!("{name} has no camera login: {e}")),
            );
        }
        if waits_for_a_window(src, facts) {
            add(down, Area::Source, src.id.as_str(), pick_a_window(name));
            continue;
        }
        match facts.source(src.id.as_str()) {
            // A live mic that sends exact zero: the device is up but nothing reaches it. A
            // real mic's noise floor is never exact zero; music files can be, so only inputs.
            // A sink's monitor (desktop audio) is exact zero whenever nothing plays: not a mic.
            Some(SourceState::Live) => {
                let input = match &src.kind {
                    SourceKind::PipewireAudio { node } => !is_monitor(node),
                    SourceKind::AudioInput { .. } => true,
                    _ => false,
                };
                if let (true, Some(limit), Some(quiet)) = (
                    input,
                    config.preflight.mic_silence(),
                    facts.silent_for(src.id.as_str()),
                ) && quiet >= limit
                {
                    add(
                        Severity::Warning,
                        Area::Source,
                        src.id.as_str(),
                        format!(
                            "{name} has sent pure silence for {} s, not even background noise: is its transmitter on?",
                            quiet.as_secs()
                        ),
                    );
                }
            }
            Some(SourceState::Starting) => add(
                Severity::Warning,
                Area::Source,
                src.id.as_str(),
                format!("{name} is still starting."),
            ),
            Some(SourceState::Down(why)) => add(
                down,
                Area::Source,
                src.id.as_str(),
                sentence(format!("{name} is offline: {why}")),
            ),
            None => add(
                down,
                Area::Source,
                src.id.as_str(),
                format!("{name} isn't running."),
            ),
        }
    }

    // A window capture in another scene that nobody has picked a window for: that scene has a
    // hole in it, and the desktop's dialog is still up, redrawing the whole time.
    for src in &config.sources {
        if seen.insert(src.id.clone()) && waits_for_a_window(src, facts) {
            add(
                Severity::Warning,
                Area::Source,
                src.id.as_str(),
                pick_a_window(&src.name),
            );
        }
    }

    let enabled: Vec<_> = config.outputs.iter().filter(|o| o.enabled).collect();
    if !enabled
        .iter()
        .any(|o| matches!(o.kind, OutputKind::Rtmp { .. }))
    {
        add(
            Severity::Warning,
            Area::Destination,
            "",
            "No stream destination is enabled: going live only records.".into(),
        );
    }
    for o in &enabled {
        let name = &o.name;
        match &o.kind {
            OutputKind::Rtmp {
                url,
                stream_key_ref,
                bandwidth_test,
            } => {
                if *bandwidth_test {
                    add(
                        Severity::Warning,
                        Area::Destination,
                        o.id.as_str(),
                        format!(
                            "{name} is in bandwidth-test mode: it streams to ingest but won't go on air."
                        ),
                    );
                }
                if let Err(e) = facts.key(stream_key_ref) {
                    add(
                        Severity::Fatal,
                        Area::Key,
                        o.id.as_str(),
                        sentence(format!("{name} has no stream key: {e}")),
                    );
                }
                match rtmp_host_port(url) {
                    Some((host, port)) => {
                        if let Err(e) = facts.reach(&host, port) {
                            add(
                                Severity::Fatal,
                                Area::Destination,
                                o.id.as_str(),
                                sentence(format!("Can't reach {name} ({host}:{port}): {e}")),
                            );
                        }
                    }
                    None => add(
                        Severity::Fatal,
                        Area::Destination,
                        o.id.as_str(),
                        format!("{name}'s address isn't an rtmp:// or rtmps:// URL."),
                    ),
                }
            }
            OutputKind::Recording { dir } => {
                let kbps = config
                    .encoders
                    .iter()
                    .find(|e| e.id == o.encoder)
                    .map_or(0, |e| u64::from(e.bitrate_kbps));
                let want = kbps * 1000 / 8 * 3600 * RECORD_HOURS;
                match facts.free_bytes(dir) {
                    Err(e) => add(
                        Severity::Fatal,
                        Area::Disk,
                        o.id.as_str(),
                        sentence(format!("{name} can't record to {}: {e}", dir.display())),
                    ),
                    Ok(free) if free < MIN_FREE => add(
                        Severity::Fatal,
                        Area::Disk,
                        o.id.as_str(),
                        format!("{name} has only {} free at {}.", size(free), dir.display()),
                    ),
                    Ok(free) if free < want => add(
                        Severity::Warning,
                        Area::Disk,
                        o.id.as_str(),
                        format!(
                            "{name} has {} free at {}: under {RECORD_HOURS} hours at {kbps} kbps.",
                            size(free),
                            dir.display()
                        ),
                    ),
                    Ok(_) => {}
                }
            }
        }
    }

    // An encode never runs faster than the canvas draws (`at_most_canvas` in the media
    // crate): a 60 fps encode of a 30 fps canvas would only repeat frames. Say so, or a
    // config that asks for 60 streams at 30 with nothing to show for it (#636).
    let canvas_fps = config.canvas.fps.max(1);
    let mut capped = BTreeSet::new();
    for o in &enabled {
        if let Some(e) = config.encoders.iter().find(|e| e.id == o.encoder)
            && e.fps > canvas_fps
            && capped.insert(e.id.as_str())
        {
            add(
                Severity::Warning,
                Area::Encode,
                e.id.as_str(),
                format!(
                    "Encoder {} asks for {} fps but the canvas runs at {canvas_fps}: it will encode at {canvas_fps}. Raise [canvas] fps for a real {}.",
                    e.id.as_str(),
                    e.fps,
                    e.fps
                ),
            );
        }
    }

    if let Some((used, total)) = facts.vram()
        && total > 0
        && used as f64 / total as f64 > VRAM_WARN
    {
        add(
            Severity::Warning,
            Area::Gpu,
            "",
            format!(
                "The GPU's memory is {}% full ({} of {}).",
                used * 100 / total,
                size(used),
                size(total)
            ),
        );
    }

    problems.sort_by_key(|p| p.severity);
    Report {
        problems,
        refuse: !config.preflight.warn_only,
    }
}

fn pick_a_window(name: &str) -> String {
    format!(
        "{name} is waiting for you to pick a window: answer the desktop's share dialog (it may be behind other windows)."
    )
}

/// `s` ending in a full stop, unless it already ends a sentence (a reason may end in `?`).
fn sentence(s: String) -> String {
    if s.ends_with(['.', '?', '!']) {
        s
    } else {
        s + "."
    }
}

/// The host and port an RTMP(S) URL connects to.
pub fn rtmp_host_port(url: &str) -> Option<(String, u16)> {
    let (rest, default) = if let Some(r) = url.strip_prefix("rtmps://") {
        (r, 443)
    } else {
        (url.strip_prefix("rtmp://")?, 1935)
    };
    let authority = rest.split('/').next()?;
    let authority = authority.rsplit('@').next()?;
    if authority.is_empty() {
        return None;
    }
    if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None => default,
        };
        return Some((host.to_string(), port));
    }
    match authority.split_once(':') {
        Some((host, port)) => Some((host.to_string(), port.parse().ok()?)),
        None => Some((authority.to_string(), default)),
    }
}

fn size(bytes: u64) -> String {
    const GB: f64 = (1u64 << 30) as f64;
    const MB: f64 = (1u64 << 20) as f64;
    if bytes as f64 >= GB {
        format!("{:.1} GB", bytes as f64 / GB)
    } else {
        format!("{:.0} MB", bytes as f64 / MB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const CONFIG: &str = r##"
schema_version = 1
program_scene = "main"

[[source]]
id = "cam"
name = "Camera"
kind = "test-pattern"

[[source]]
id = "pixy"
name = "PIXY"
kind = "test-pattern"

[[source]]
id = "mic"
name = "Mic"
kind = "pipewire-audio"
node = "mic"

[[source]]
id = "hum"
name = "Hum"
kind = "pipewire-audio"
node = "hum"
audio = "drop"

[[scene]]
id = "main"
name = "Main"

[[scene.items]]
source = "cam"

[[scene.items]]
source = "pixy"

[[encoder]]
id = "x"
codec = "h264"
width = 1920
height = 1080
fps = 30
bitrate_kbps = 8000

[[output]]
id = "twitch"
name = "Twitch"
encoder = "x"
kind = "rtmp"
url = "rtmp://live.twitch.tv/app"
stream_key_ref = "keyring:castwright/twitch"

[[output]]
id = "yt"
name = "YouTube"
encoder = "x"
kind = "rtmp"
url = "rtmps://a.rtmps.youtube.com:443/live2"
stream_key_ref = "env:YT"

[[output]]
id = "rec"
name = "Recording"
encoder = "x"
kind = "recording"
dir = "/rec"
"##;

    #[derive(Default)]
    struct Fake {
        sources: BTreeMap<&'static str, SourceState>,
        missing_keys: Vec<&'static str>,
        down_hosts: Vec<&'static str>,
        free: Option<u64>,
        vram: Option<(u64, u64)>,
        silent: BTreeMap<&'static str, Duration>,
        no_output: BTreeMap<&'static str, Duration>,
    }

    impl Facts for Fake {
        fn source(&self, id: &str) -> Option<SourceState> {
            self.sources.get(id).cloned()
        }
        fn key(&self, r: &str) -> Result<(), String> {
            if self.missing_keys.contains(&r) {
                Err("not in the keyring".into())
            } else {
                Ok(())
            }
        }
        fn reach(&self, host: &str, _: u16) -> Result<(), String> {
            if self.down_hosts.contains(&host) {
                Err("connection refused".into())
            } else {
                Ok(())
            }
        }
        fn free_bytes(&self, _: &Path) -> Result<u64, String> {
            self.free.ok_or_else(|| "no such directory".into())
        }
        fn vram(&self) -> Option<(u64, u64)> {
            self.vram
        }
        fn silent_for(&self, id: &str) -> Option<Duration> {
            self.silent.get(id).copied()
        }
        fn no_output_for(&self, id: &str) -> Option<Duration> {
            self.no_output.get(id).copied()
        }
    }

    fn config() -> Config {
        crate::config::Config::from_toml(CONFIG).unwrap()
    }

    fn all_well() -> Fake {
        Fake {
            sources: [
                ("cam", SourceState::Live),
                ("pixy", SourceState::Live),
                ("mic", SourceState::Live),
            ]
            .into(),
            free: Some(500 << 30),
            vram: Some((2 << 30, 8 << 30)),
            ..Default::default()
        }
    }

    #[test]
    fn a_live_mic_sending_pure_silence_is_a_warning() {
        let mut f = all_well();
        f.silent = [("mic", Duration::from_secs(20))].into();
        let r = check(&config(), &Id::new("main"), &f);
        assert_eq!(r.problems.len(), 1, "{:?}", r.problems);
        let p = &r.problems[0];
        assert_eq!((p.severity, p.subject.as_str()), (Severity::Warning, "mic"));
        assert_eq!(
            p.message,
            "Mic has sent pure silence for 20 s, not even background noise: is its transmitter on?"
        );
        assert!(r.clear(), "a warning doesn't stop going live");
    }

    #[test]
    fn desktop_audio_going_quiet_is_not_a_dead_mic() {
        let mut f = all_well();
        f.silent = [("mic", Duration::from_secs(600))].into();
        for node in ["@DEFAULT_MONITOR@", "alsa_output.usb-speakers.monitor"] {
            let mut c = config();
            let src = c
                .sources
                .iter_mut()
                .find(|s| s.id.as_str() == "mic")
                .unwrap();
            src.kind = SourceKind::PipewireAudio { node: node.into() };
            assert_eq!(check(&c, &Id::new("main"), &f).problems, vec![], "{node}");
        }
    }

    #[test]
    fn mic_silence_waits_its_time_and_can_be_turned_off() {
        let mut f = all_well();
        f.silent = [("mic", Duration::from_secs(14))].into();
        assert_eq!(check(&config(), &Id::new("main"), &f).problems, vec![]);

        f.silent = [("mic", Duration::from_secs(600))].into();
        let mut off = config();
        off.preflight.mic_silence_s = Some(0);
        assert_eq!(check(&off, &Id::new("main"), &f).problems, vec![]);

        let mut short = config();
        short.preflight.mic_silence_s = Some(5);
        f.silent = [("mic", Duration::from_secs(6))].into();
        assert_eq!(check(&short, &Id::new("main"), &f).problems.len(), 1);
    }

    #[test]
    fn silence_from_a_mic_the_mix_drops_or_a_non_input_is_not_checked() {
        let mut f = all_well();
        // `hum` has audio = "drop" (nobody hears it); `cam` is a picture.
        f.silent = [
            ("hum", Duration::from_secs(600)),
            ("cam", Duration::from_secs(600)),
        ]
        .into();
        assert_eq!(check(&config(), &Id::new("main"), &f).problems, vec![]);
    }

    #[test]
    fn all_well_is_clear() {
        let r = check(&config(), &Id::new("main"), &all_well());
        assert_eq!(r.problems, vec![]);
        assert!(r.clear());
    }

    #[test]
    fn a_bandwidth_test_warns_that_it_wont_go_on_air() {
        let toml = CONFIG.replace(
            "stream_key_ref = \"keyring:castwright/twitch\"",
            "stream_key_ref = \"keyring:castwright/twitch\"\nbandwidth_test = true",
        );
        let config = crate::config::Config::from_toml(&toml).unwrap();
        let r = check(&config, &Id::new("main"), &all_well());
        assert_eq!(r.fatal().count(), 0);
        let msgs: Vec<_> = r.problems.iter().map(|p| p.message.as_str()).collect();
        assert_eq!(
            msgs,
            ["Twitch is in bandwidth-test mode: it streams to ingest but won't go on air."]
        );
    }

    #[test]
    fn an_encoder_faster_than_the_canvas_warns_that_it_is_capped() {
        // The bench's config: a 30 fps canvas, the stream encoder asking for 60.
        let toml = CONFIG
            .replace(
                "program_scene = \"main\"",
                "program_scene = \"main\"\n\n[canvas]\nwidth = 1920\nheight = 1080\nfps = 30",
            )
            .replace(
                "fps = 30\nbitrate_kbps = 8000",
                "fps = 60\nbitrate_kbps = 8000",
            );
        let config = crate::config::Config::from_toml(&toml).unwrap();
        assert_eq!(config.canvas.fps, 30);
        let r = check(&config, &Id::new("main"), &all_well());
        assert_eq!(r.fatal().count(), 0);
        assert_eq!(
            r.problems,
            [Problem {
                severity: Severity::Warning,
                area: Area::Encode,
                subject: "x".into(),
                message: "Encoder x asks for 60 fps but the canvas runs at 30: it will encode at 30. Raise [canvas] fps for a real 60.".into(),
            }]
        );
        // An encoder no enabled output uses isn't going out: nothing to say.
        let off = toml
            .replace("kind = \"rtmp\"", "kind = \"rtmp\"\nenabled = false")
            .replace(
                "kind = \"recording\"",
                "kind = \"recording\"\nenabled = false",
            );
        let config = crate::config::Config::from_toml(&off).unwrap();
        let r = check(&config, &Id::new("main"), &all_well());
        assert!(r.problems.iter().all(|p| p.area != Area::Encode), "{r:?}");
    }

    #[test]
    fn a_missing_key_or_unreachable_destination_is_fatal_and_named() {
        let mut f = all_well();
        f.missing_keys = vec!["keyring:castwright/twitch"];
        f.down_hosts = vec!["a.rtmps.youtube.com"];
        let r = check(&config(), &Id::new("main"), &f);
        let msgs: Vec<_> = r.fatal().map(|p| p.message.as_str()).collect();
        assert_eq!(
            msgs,
            [
                "Twitch has no stream key: not in the keyring.",
                "Can't reach YouTube (a.rtmps.youtube.com:443): connection refused."
            ]
        );
        assert!(!r.clear());
        assert!(
            r.refusal()
                .starts_with("Not going live: Twitch has no stream key")
        );
    }

    #[test]
    fn an_rtsp_camera_on_program_without_its_login_is_fatal() {
        let text = CONFIG
            .replacen(
                "[[scene]]",
                "[[source]]\nid = \"ipcam\"\nname = \"Overhead\"\nkind = \"rtsp\"\n\
             uri = \"rtsp://192.0.2.64:554/Streaming/Channels/101\"\n\
             credentials_ref = \"keyring:castwright/overhead\"\n\n\
             [[scene]]",
                1,
            )
            .replacen(
                "[[scene.items]]\nsource = \"pixy\"",
                "[[scene.items]]\nsource = \"pixy\"\n\n[[scene.items]]\nsource = \"ipcam\"",
                1,
            );
        let config = Config::from_toml(&text).unwrap();
        let mut f = all_well();
        f.sources.insert("ipcam", SourceState::Live);
        assert_eq!(check(&config, &Id::new("main"), &f).problems, vec![]);
        f.missing_keys = vec!["keyring:castwright/overhead"];
        let r = check(&config, &Id::new("main"), &f);
        let got: Vec<_> = r
            .problems
            .iter()
            .map(|p| (p.severity, p.area, p.subject.as_str(), p.message.as_str()))
            .collect();
        assert_eq!(
            got,
            [(
                Severity::Fatal,
                Area::Key,
                "ipcam",
                "Overhead has no camera login: not in the keyring."
            )]
        );
    }

    #[test]
    fn an_offline_picture_on_program_is_fatal_and_an_offline_mic_warns() {
        let mut f = all_well();
        f.sources
            .insert("pixy", SourceState::Down("the device is gone".into()));
        f.sources.remove("mic");
        let r = check(&config(), &Id::new("main"), &f);
        let got: Vec<_> = r
            .problems
            .iter()
            .map(|p| (p.severity, p.message.as_str()))
            .collect();
        // The dropped-audio source isn't checked: nothing hears it.
        assert_eq!(
            got,
            [
                (Severity::Fatal, "PIXY is offline: the device is gone."),
                (Severity::Warning, "Mic isn't running.")
            ]
        );
        assert!(!r.clear());
    }

    #[test]
    fn an_offline_page_over_the_picture_warns_and_one_that_is_the_picture_is_fatal() {
        let page = "[[source]]\nid = \"card\"\nname = \"Job card\"\nkind = \"browser\"\n\
             url = \"http://127.0.0.1:8780/panel/job\"\nwidth = 400\nheight = 200\n\n[[scene]]";
        let card = "[[scene.items]]\nsource = \"card\"";
        let cam = "[[scene.items]]\nsource = \"cam\"";
        let mut f = all_well();
        f.sources
            .insert("card", SourceState::Down("the page didn't load".into()));
        for (items, severity) in [
            (format!("{cam}\n\n{card}"), Severity::Warning),
            (format!("{card}\n\n{cam}"), Severity::Fatal),
        ] {
            let text = CONFIG
                .replacen("[[scene]]", page, 1)
                .replacen(cam, &items, 1);
            let config = Config::from_toml(&text).unwrap();
            let r = check(&config, &Id::new("main"), &f);
            let got: Vec<_> = r
                .problems
                .iter()
                .map(|p| (p.severity, p.message.as_str()))
                .collect();
            assert_eq!(
                got,
                [(severity, "Job card is offline: the page didn't load.")]
            );
            assert_eq!(r.clear(), severity == Severity::Warning);
        }
    }

    #[test]
    fn a_window_capture_nobody_picked_a_window_for_says_so() {
        let window = "[[source]]\nid = \"browser\"\nname = \"Browser Window\"\n\
             kind = \"window-capture\"\n\n[[scene]]";
        let text = CONFIG.replacen("[[scene]]", window, 1);
        let elsewhere = Config::from_toml(&text).unwrap();
        let on_program = Config::from_toml(&text.replacen(
            "[[scene.items]]\nsource = \"pixy\"",
            "[[scene.items]]\nsource = \"pixy\"\n\n[[scene.items]]\nsource = \"browser\"",
            1,
        ))
        .unwrap();
        let waiting = "Browser Window is waiting for you to pick a window: answer the desktop's share dialog (it may be behind other windows).";
        let said = |c: &Config, state: SourceState, secs: u64| {
            let mut f = all_well();
            f.sources.insert("browser", state);
            f.no_output = [("browser", Duration::from_secs(secs))].into();
            check(c, &Id::new("main"), &f)
                .problems
                .into_iter()
                .map(|p| (p.severity, p.area, p.message))
                .collect::<Vec<_>>()
        };
        let down = || SourceState::Down(format!("{NO_WINDOW} yet — if no share dialog…"));
        // Both halves of its retry loop say the same thing.
        for (config, severity) in [
            (&elsewhere, Severity::Warning),
            (&on_program, Severity::Fatal),
        ] {
            for (state, secs) in [(SourceState::Starting, 10), (down(), 300)] {
                assert_eq!(
                    said(config, state, secs),
                    [(severity, Area::Source, waiting.to_string())]
                );
            }
        }
        // A window picked before is coming back, or something else is wrong with one that
        // isn't on program: no word about picking.
        assert_eq!(said(&elsewhere, SourceState::Starting, 2), []);
        let broken = || SourceState::Down("screen-cast portal unavailable: no service".into());
        assert_eq!(said(&elsewhere, broken(), 60), []);
        assert_eq!(
            said(&on_program, broken(), 60)[0].2,
            "Browser Window is offline: screen-cast portal unavailable: no service."
        );
        // Only window captures wait on a person.
        let mut f = all_well();
        f.sources.insert("cam", SourceState::Starting);
        f.no_output = [("cam", Duration::from_secs(60))].into();
        let r = check(&config(), &Id::new("main"), &f);
        assert_eq!(r.problems[0].message, "Camera is still starting.");
    }

    #[test]
    fn a_source_still_starting_only_warns() {
        let mut f = all_well();
        f.sources.insert("cam", SourceState::Starting);
        let r = check(&config(), &Id::new("main"), &f);
        assert_eq!(r.problems.len(), 1);
        assert_eq!(r.problems[0].severity, Severity::Warning);
        assert_eq!(r.problems[0].message, "Camera is still starting.");
        assert!(r.clear());
    }

    #[test]
    fn recording_room_and_gpu_memory() {
        let mut f = all_well();
        f.free = Some(5 << 30); // under 3 h at 8 Mbps (≈10 GB)
        f.vram = Some((15 << 30, 16 << 30));
        let r = check(&config(), &Id::new("main"), &f);
        assert_eq!(r.problems.len(), 2, "{:?}", r.problems);
        assert!(r.problems.iter().all(|p| p.severity == Severity::Warning));
        assert_eq!(r.problems[0].area, Area::Disk);
        assert_eq!(r.problems[1].area, Area::Gpu);
        f.free = Some(100 << 20);
        let r = check(&config(), &Id::new("main"), &f);
        assert_eq!(
            r.fatal().next().unwrap().message,
            "Recording has only 100 MB free at /rec."
        );
    }

    #[test]
    fn warn_only_goes_live_anyway() {
        let mut c = config();
        c.preflight.warn_only = true;
        let mut f = all_well();
        f.down_hosts = vec!["live.twitch.tv"];
        let r = check(&c, &Id::new("main"), &f);
        assert_eq!(r.fatal().count(), 1);
        assert!(r.clear());
    }

    #[test]
    fn a_reason_that_ends_a_sentence_gets_no_extra_stop() {
        let mut f = all_well();
        f.sources
            .insert("cam", SourceState::Down("is the stream started?".into()));
        let r = check(&config(), &Id::new("main"), &f);
        assert_eq!(
            r.problems[0].message,
            "Camera is offline: is the stream started?"
        );
    }

    #[test]
    fn rtmp_urls_give_host_and_port() {
        assert_eq!(
            rtmp_host_port("rtmp://live.twitch.tv/app"),
            Some(("live.twitch.tv".into(), 1935))
        );
        assert_eq!(
            rtmp_host_port("rtmps://a.rtmps.youtube.com:443/live2"),
            Some(("a.rtmps.youtube.com".into(), 443))
        );
        assert_eq!(
            rtmp_host_port("rtmps://x.example"),
            Some(("x.example".into(), 443))
        );
        assert_eq!(
            rtmp_host_port("rtmp://[::1]:1936/a"),
            Some(("::1".into(), 1936))
        );
        assert_eq!(rtmp_host_port("srt://x:1"), None);
        assert_eq!(rtmp_host_port("rtmp:///app"), None);
    }
}
