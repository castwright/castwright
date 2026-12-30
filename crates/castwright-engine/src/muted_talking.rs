// SPDX-License-Identifier: AGPL-3.0-or-later
//! "Mic muted: you're talking" (castwright#874), on the engine's side: which strips are
//! watched, their detectors ([`castwright_core::muted_talking`]), and what to announce.
//!
//! The engine samples every strip's pre-mute level ten times a second and feeds it here with
//! whether the strip is muted and whether the stream or a recording is running. A strip that
//! raises gets:
//!
//! - `muted_talking: {since_unix}` on its `audio.get` entry, sent as `audio.strip`, beside
//!   `lost` (#611);
//! - one `audio.alert`, `{source, name, alert: "muted-talking", level: "critical", message}`,
//!   and when it's over another, `{…, alert: "muted-talking-over", level: "ok", reason:
//!   unmuted | quiet | disarmed}`;
//! - `muted_talking: [{source, name, since_unix}]` in `status`;
//! - the data key [`DATA_KEY`], `{active, sources: [id…]}`, for a deck key. It isn't on the
//!   on-air whitelist ([`castwright_core::data::DEFAULT_ON_AIR`]): viewers never see it.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use castwright_core::muted_talking::{Change, Detector, Settings, settings_for};
use serde_json::{Value, json};

use crate::mic_watch::Notice;

/// The data channel key: `{active: bool, sources: [source id…]}`.
pub const DATA_KEY: &str = "mic.muted_talking";
/// Who the engine writes [`DATA_KEY`] as.
pub const DATA_WRITER: &str = "engine";
/// How often levels are sampled.
pub const EVERY: Duration = Duration::from_millis(100);
/// The banner's words.
pub const MESSAGE: &str = "Mic muted: you're talking";

/// A strip that's watched: its source id, name and settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Watched {
    pub id: String,
    pub name: String,
    pub settings: Settings,
}

/// The config's watched strips: mics unless they opt out, others that opt in. Only sources
/// whose audio reaches the mixer.
pub fn watched(config: &castwright_core::Config) -> Vec<Watched> {
    config
        .sources
        .iter()
        .filter_map(|s| {
            let entry = config.audio.talk_while_muted.get(&s.id);
            settings_for(&s.kind, entry).map(|settings| Watched {
                id: s.id.to_string(),
                name: s.name.clone(),
                settings,
            })
        })
        .collect()
}

/// One strip's level sample: its pre-mute peak (dBFS) and whether it's muted.
#[derive(Debug, Clone, PartialEq)]
pub struct Level {
    pub source: String,
    pub peak_db: f64,
    pub muted: bool,
}

#[derive(Default)]
struct State {
    detectors: BTreeMap<String, Detector>,
    /// Strips raised now: name and since when (Unix seconds).
    raised: BTreeMap<String, (String, u64)>,
}

/// The watched strips' detectors and who's raised, shared by the sampling loop (which feeds
/// it) and the API (which shows it).
#[derive(Default)]
pub struct MutedTalking(Mutex<State>);

impl MutedTalking {
    /// One round of samples at `at` (monotonic), `now_unix` on the wall clock: what to
    /// announce, and the new [`DATA_KEY`] value when it changed. `armed` is whether the stream
    /// or a recording is running. A watched strip missing from `levels` hears silence; a
    /// strip no longer watched clears.
    pub fn step(
        &self,
        watched: &[Watched],
        levels: &[Level],
        armed: bool,
        at: Duration,
        now_unix: u64,
    ) -> (Vec<Notice>, Option<Value>) {
        let mut s = self.0.lock().unwrap();
        let mut out = Vec::new();
        let before: Vec<String> = s.raised.keys().cloned().collect();
        // Strips that went: unwatched or gone from the config.
        let gone: Vec<String> = s
            .detectors
            .keys()
            .filter(|id| !watched.iter().any(|w| &w.id == *id))
            .cloned()
            .collect();
        for id in gone {
            s.detectors.remove(&id);
            if let Some((name, _)) = s.raised.remove(&id) {
                out.extend(over(&id, &name, "disarmed"));
            }
        }
        for w in watched {
            let d = s
                .detectors
                .entry(w.id.clone())
                .or_insert_with(|| Detector::new(w.settings));
            if d.settings() != w.settings {
                // Retuned: start over with the new numbers, and say a raised one's over.
                let was = d.raised();
                *d = Detector::new(w.settings);
                if was && let Some((name, _)) = s.raised.remove(&w.id) {
                    out.extend(over(&w.id, &name, "disarmed"));
                }
            }
            let (db, muted) = levels
                .iter()
                .find(|l| l.source == w.id)
                .map_or((f64::NEG_INFINITY, false), |l| (l.peak_db, l.muted));
            let d = s.detectors.get_mut(&w.id).expect("just put there");
            match d.feed(at, db, muted, armed) {
                Some(Change::Raised) => {
                    s.raised.insert(w.id.clone(), (w.name.clone(), now_unix));
                    out.push(Notice::Strip(w.id.clone()));
                    out.push(Notice::Alert(json!({
                        "source": w.id,
                        "name": w.name,
                        "alert": "muted-talking",
                        "level": "critical",
                        "message": MESSAGE,
                    })));
                }
                Some(Change::Cleared(why)) => {
                    if let Some((name, _)) = s.raised.remove(&w.id) {
                        out.extend(over(&w.id, &name, why.as_str()));
                    }
                }
                None => {}
            }
        }
        let after: Vec<String> = s.raised.keys().cloned().collect();
        let data = (after != before).then(|| data_value(&after));
        (out, data)
    }

    /// A strip's `muted_talking` for `audio.get`: when it started, or `None`.
    pub fn since(&self, source: &str) -> Option<u64> {
        self.0.lock().unwrap().raised.get(source).map(|(_, t)| *t)
    }

    /// `status`'s `muted_talking`: every strip raised now.
    pub fn status_json(&self) -> Value {
        let s = self.0.lock().unwrap();
        Value::Array(
            s.raised
                .iter()
                .map(|(id, (name, since))| json!({"source": id, "name": name, "since_unix": since}))
                .collect(),
        )
    }
}

/// Whether `notices` raise "Mic muted: you're talking" on some strip: the moment for the
/// headphone cue, when `[audio.monitor] muted_talking_cue` is on.
pub fn raised_any(notices: &[Notice]) -> bool {
    notices
        .iter()
        .any(|n| matches!(n, Notice::Alert(a) if a["alert"] == "muted-talking"))
}

/// [`DATA_KEY`]'s value with `sources` raised.
pub fn data_value(sources: &[String]) -> Value {
    json!({ "active": !sources.is_empty(), "sources": sources })
}

fn over(id: &str, name: &str, reason: &str) -> [Notice; 2] {
    [
        Notice::Strip(id.to_string()),
        Notice::Alert(json!({
            "source": id,
            "name": name,
            "alert": "muted-talking-over",
            "level": "ok",
            "message": format!("{name} is unmuted or quiet"),
            "reason": reason,
        })),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use castwright_core::data::{DataStore, Whitelist};

    const STEP: Duration = Duration::from_millis(100);

    fn config(extra: &str) -> castwright_core::Config {
        let toml = format!(
            r#"schema_version = 1

[[source]]
id = "mic"
name = "DJI Mic"
kind = "pipewire-audio"
node = "alsa_input.usb-DJI_Technology_Co.__Ltd._Wireless_Mic_Rx_XSP12345678B-01.analog-stereo"

[[source]]
id = "desk"
name = "Desk mic"
kind = "audio-input"

[[source]]
id = "speakers"
name = "Desktop audio"
kind = "pipewire-audio"
node = "@DEFAULT_MONITOR@"

[[source]]
id = "music"
name = "Music"
kind = "app-audio"
app = "spotify"
{extra}
"#
        );
        castwright_core::Config::from_toml(&toml).unwrap()
    }

    fn ids(w: &[Watched]) -> Vec<&str> {
        w.iter().map(|w| w.id.as_str()).collect()
    }

    #[test]
    fn mics_are_watched_unless_they_opt_out_and_others_only_if_they_opt_in() {
        assert_eq!(ids(&watched(&config(""))), ["mic", "desk"]);
        let c = config(
            "[audio.talk_while_muted]\nmic = false\nmusic = { threshold_db = -30, for_ms = 1000 }\n",
        );
        let w = watched(&c);
        assert_eq!(ids(&w), ["desk", "music"]);
        assert_eq!(w[1].settings.threshold_db, -30.0);
        assert_eq!(w[1].settings.for_, Duration::from_secs(1));
    }

    #[test]
    fn a_misnamed_or_mistuned_entry_is_a_config_problem() {
        let toml = config("").to_toml().unwrap()
            + "[audio.talk_while_muted]\nnobody = true\nmic = { for_ms = 9000 }\n";
        let Err(castwright_core::config::ConfigError::Invalid(problems)) =
            castwright_core::Config::from_toml(&toml)
        else {
            panic!("a bad entry should be a problem");
        };
        assert!(
            problems
                .iter()
                .any(|p| p.to_string().contains("no source `nobody`")),
            "{problems:?}"
        );
        assert!(
            problems.iter().any(|p| p.to_string().contains("for_ms")),
            "{problems:?}"
        );
    }

    fn talking(i: u32) -> f64 {
        [-20.0, -18.0, -24.0, -50.0, -21.0, -19.0, -55.0][i as usize % 7]
    }

    /// `seconds` of rounds from `start`, mic levels from `mic`, muted or not.
    fn rounds(
        m: &MutedTalking,
        w: &[Watched],
        start: Duration,
        seconds: u32,
        mic: impl Fn(u32) -> f64,
        muted: bool,
        armed: bool,
    ) -> (Vec<Notice>, Vec<Value>) {
        let (mut notices, mut data) = (Vec::new(), Vec::new());
        for i in 0..seconds * 10 {
            let levels = [
                Level {
                    source: "mic".into(),
                    peak_db: mic(i),
                    muted,
                },
                Level {
                    source: "desk".into(),
                    peak_db: -70.0,
                    muted: true,
                },
            ];
            let (n, d) = m.step(w, &levels, armed, start + STEP * i, 1_700_000_000);
            notices.extend(n);
            data.extend(d);
        }
        (notices, data)
    }

    fn alerts(n: &[Notice]) -> Vec<String> {
        n.iter()
            .filter_map(|n| match n {
                Notice::Alert(a) => Some(format!(
                    "{}:{}",
                    a["source"].as_str().unwrap_or_default(),
                    a["alert"].as_str().unwrap_or_default()
                )),
                Notice::Strip(_) => None,
            })
            .collect()
    }

    #[test]
    fn a_muted_mic_with_talking_raises_once_then_clears_on_unmute() {
        let m = MutedTalking::default();
        let w = watched(&config(""));
        let (n, data) = rounds(&m, &w, Duration::ZERO, 4, talking, true, true);
        assert_eq!(alerts(&n), ["mic:muted-talking"]);
        assert!(raised_any(&n), "the moment for the headphone cue");
        assert!(n.contains(&Notice::Strip("mic".into())));
        let alert = n.iter().find_map(|n| match n {
            Notice::Alert(a) => Some(a.clone()),
            _ => None,
        });
        assert_eq!(
            alert.unwrap(),
            json!({"source": "mic", "name": "DJI Mic", "alert": "muted-talking",
                   "level": "critical", "message": "Mic muted: you're talking"})
        );
        assert_eq!(data, [json!({"active": true, "sources": ["mic"]})]);
        assert_eq!(m.since("mic"), Some(1_700_000_000));
        assert_eq!(
            m.status_json(),
            json!([{"source": "mic", "name": "DJI Mic", "since_unix": 1_700_000_000u64}])
        );

        let (n, data) = rounds(&m, &w, Duration::from_secs(4), 2, talking, false, true);
        assert_eq!(alerts(&n), ["mic:muted-talking-over"]);
        assert!(!raised_any(&n), "no cue when it's over");
        let over = n.iter().find_map(|n| match n {
            Notice::Alert(a) => Some(a.clone()),
            _ => None,
        });
        assert_eq!(over.unwrap()["reason"], "unmuted");
        assert_eq!(data, [json!({"active": false, "sources": []})]);
        assert_eq!(m.since("mic"), None);
        assert_eq!(m.status_json(), json!([]));
    }

    #[test]
    fn the_headphone_cue_is_off_unless_set() {
        assert!(!config("").audio.monitor.muted_talking_cue);
        let on = config("[audio.monitor]\nmuted_talking_cue = true\n");
        assert!(on.audio.monitor.muted_talking_cue);
        assert!(on.validate().is_empty(), "{:?}", on.validate());
    }

    #[test]
    fn nothing_raises_off_air() {
        let m = MutedTalking::default();
        let w = watched(&config(""));
        let (n, data) = rounds(&m, &w, Duration::ZERO, 10, talking, true, false);
        assert!(n.is_empty() && data.is_empty());
    }

    #[test]
    fn opting_a_strip_out_mid_warning_clears_it() {
        let m = MutedTalking::default();
        rounds(
            &m,
            &watched(&config("")),
            Duration::ZERO,
            4,
            talking,
            true,
            true,
        );
        assert!(m.since("mic").is_some());
        let w = watched(&config("[audio.talk_while_muted]\nmic = false\n"));
        let (n, data) = m.step(&w, &[], true, Duration::from_secs(4), 0);
        assert_eq!(alerts(&n), ["mic:muted-talking-over"]);
        assert_eq!(data, Some(json!({"active": false, "sources": []})));
    }

    #[test]
    fn the_data_key_stays_off_air() {
        let store = DataStore::new(Whitelist::default());
        store
            .set(DATA_KEY, data_value(&["mic".into()]), DATA_WRITER)
            .unwrap();
        assert!(store.get(DATA_KEY).is_some());
        assert!(!Whitelist::default().allows(DATA_KEY));
    }
}
