// SPDX-License-Identifier: AGPL-3.0-or-later
//! Mic batteries and lost inputs on the audio strips (castwright#611).
//!
//! Two things a bench needs to see before a mic dies on air:
//!
//! - **Battery:** a strip whose device reports a battery gets `battery: {percent, charging,
//!   source, level}` in `audio.get`. Under [`WARNING_BELOW`] it's `warning`, under
//!   [`CRITICAL_BELOW`] `critical`, and crossing under [`CRITICAL_BELOW`] sends one
//!   `audio.alert` to swap it. Another needs the level back to [`REARM_AT`] (a fresh battery)
//!   or the mic charging first, so a level wobbling around 15% doesn't alert over and over.
//! - **Input:** a `pipewire-audio` strip gets `input: ok | lost | down`. `lost` is a wireless
//!   receiver that's plugged in with its transmitter gone ([`LOST_TRANSMITTER`]).
//! - **Lost:** while a strip's mic is gone, it gets `lost: {reason, since_unix}`: the
//!   transmitter lost, the receiver pulled, or the device vanished from PipeWire
//!   ([`input_gone`]). Going sends one `audio.alert` (`input-lost`), and coming back another
//!   (`input-back`). Other failures are just `down`, and silence is never a lost mic.
//! - **App strips** (`app-audio`, #481) get `input: ok | idle | down`: `ok` while the app
//!   plays, `idle` while it's closed or paused (the strip runs on, silent), from
//!   [`MicWatch::see_apps`].
//!
//! Batteries come from a [`BatteryProvider`]: UPower and BlueZ over D-Bus on Linux
//! ([`crate::battery_dbus`]), none elsewhere. Others (a DJI one, after #611's USB spike) plug in
//! beside it.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

use castwright_api::{StripBattery, StripLost};
use castwright_core::audio::{LOST_TRANSMITTER, input_gone};
use serde_json::{Value, json};

/// Under this a battery is `warning`.
pub const WARNING_BELOW: u8 = 30;
/// Under this it's `critical`, and crossing it alerts.
pub const CRITICAL_BELOW: u8 = 15;
/// After an alert, the level has to climb back to this (or the mic charge) before crossing
/// [`CRITICAL_BELOW`] alerts again.
pub const REARM_AT: u8 = 20;
/// How often batteries are read.
pub const EVERY: Duration = Duration::from_secs(30);

/// One device's battery, as a provider read it.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub percent: u8,
    /// `None` when the provider can't tell.
    pub charging: Option<bool>,
    /// What read it: `upower`, `bluez`, …
    pub source: &'static str,
}

/// Readings by PipeWire node.
pub type Readings = HashMap<String, Reading>;

/// Something that knows device batteries.
pub trait BatteryProvider: Send + Sync {
    /// The batteries of the devices behind `nodes` (PipeWire node names) that it knows. A node
    /// it can't place is left out.
    fn read<'a>(
        &'a self,
        nodes: &'a [String],
    ) -> Pin<Box<dyn Future<Output = Readings> + Send + 'a>>;
}

/// No batteries: off Linux, until there's a provider there.
pub struct NoBatteries;

impl BatteryProvider for NoBatteries {
    fn read<'a>(
        &'a self,
        _nodes: &'a [String],
    ) -> Pin<Box<dyn Future<Output = Readings> + Send + 'a>> {
        Box::pin(async { Readings::new() })
    }
}

/// The provider for this system.
pub fn system_provider() -> Box<dyn BatteryProvider> {
    #[cfg(target_os = "linux")]
    {
        Box::new(crate::battery_dbus::UpowerBluez)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(NoBatteries)
    }
}

/// The Bluetooth address in a PipeWire node's name, upper case with colons:
/// `bluez_input.70_BF_92_01_02_03.0` → `70:BF:92:01:02:03`. `None` for anything not Bluetooth.
pub fn bluetooth_address(node: &str) -> Option<String> {
    let rest = node.strip_prefix("bluez_")?;
    let (_, after) = rest.split_once('.')?;
    let addr = after.split('.').next()?;
    normal_address(addr)
}

/// `aa_bb_cc_dd_ee_ff` or `aa:bb:…` → `AA:BB:CC:DD:EE:FF`; `None` when it isn't one.
pub fn normal_address(s: &str) -> Option<String> {
    let parts: Vec<&str> = s.split([':', '_']).collect();
    let ok = parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()));
    ok.then(|| parts.join(":").to_ascii_uppercase())
}

/// `ok`, `warning` or `critical`.
pub fn level(percent: u8) -> &'static str {
    if percent < CRITICAL_BELOW {
        "critical"
    } else if percent < WARNING_BELOW {
        "warning"
    } else {
        "ok"
    }
}

/// Whether a strip's input is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Ok,
    /// A wireless receiver with its transmitter gone.
    Lost,
    /// Unplugged, or failing some other way.
    Down,
    /// An app strip whose app isn't playing: running, silent, nothing wrong.
    Idle,
}

impl Input {
    pub fn as_str(self) -> &'static str {
        match self {
            Input::Ok => "ok",
            Input::Lost => "lost",
            Input::Down => "down",
            Input::Idle => "idle",
        }
    }

    /// From a source unit's state: `None` while that says nothing new (starting, a retry
    /// between failures), so a lost mic stays `lost` through its retries.
    pub fn from_unit(state: &crate::supervisor::UnitState) -> Option<Input> {
        use crate::supervisor::UnitState;
        match state {
            UnitState::Live { .. } => Some(Input::Ok),
            UnitState::Offline { reason, .. } | UnitState::Failed { reason } => {
                Some(if reason.contains(LOST_TRANSMITTER) {
                    Input::Lost
                } else {
                    Input::Down
                })
            }
            UnitState::Starting | UnitState::Stalled | UnitState::Stopped => None,
        }
    }
}

/// What a unit's state says about a strip's input: whether it's there, and why its mic is
/// gone when it is ([`input_gone`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub input: Input,
    pub gone: Option<String>,
}

impl Seen {
    /// From a source unit's state, as [`Input::from_unit`]: `None` while it says nothing new.
    pub fn from_unit(state: &crate::supervisor::UnitState) -> Option<Seen> {
        use crate::supervisor::UnitState;
        let input = Input::from_unit(state)?;
        let gone = match state {
            UnitState::Offline { reason, .. } | UnitState::Failed { reason }
                if input_gone(reason) =>
            {
                Some(reason.clone())
            }
            _ => None,
        };
        Some(Seen { input, gone })
    }

    fn of(input: Input) -> Seen {
        Seen { input, gone: None }
    }
}

/// Now, Unix seconds.
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Something for the API to announce.
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    /// This strip's `battery` or `input` changed: send it as `audio.strip`.
    Strip(String),
    /// An `audio.alert`.
    Alert(Value),
}

#[derive(Default)]
struct State {
    batteries: BTreeMap<String, Reading>,
    /// Strips whose swap alert has fired and not re-armed yet. Kept while a battery goes
    /// unread for a moment, so a mic that drops off and comes back at 12% doesn't alert again.
    alerted_low: BTreeMap<String, bool>,
    inputs: BTreeMap<String, Input>,
    /// Strips whose mic is gone: why, and since when (Unix seconds).
    lost: BTreeMap<String, (String, u64)>,
    /// Strips whose `input-lost` alert went out with no `input-back` yet.
    alerted_lost: BTreeMap<String, bool>,
    /// App strips' apps: playing or not, from the last `pw-dump`.
    app_playing: BTreeMap<String, bool>,
}

/// Strips' batteries and inputs, shared by the mixer's API (which shows them) and the engine's
/// loops (which update them).
#[derive(Default)]
pub struct MicWatch(Mutex<State>);

impl MicWatch {
    /// A strip's battery for `audio.get`.
    pub fn battery(&self, source: &str) -> Option<StripBattery> {
        let s = self.0.lock().unwrap();
        s.batteries.get(source).map(|r| StripBattery {
            percent: r.percent,
            charging: r.charging,
            source: r.source,
            level: level(r.percent),
        })
    }

    /// A strip's input for `audio.get`.
    pub fn input(&self, source: &str) -> Option<&'static str> {
        self.0
            .lock()
            .unwrap()
            .inputs
            .get(source)
            .map(|i| i.as_str())
    }

    /// A strip's lost mic for `audio.get`: `None` while it's there.
    pub fn lost(&self, source: &str) -> Option<StripLost> {
        self.0
            .lock()
            .unwrap()
            .lost
            .get(source)
            .map(|(reason, since)| StripLost {
                reason: reason.clone(),
                since_unix: *since,
            })
    }

    /// New battery readings: `(source id, name, reading)` for every strip read, `None` where
    /// nothing reports one now.
    pub fn batteries(&self, read: &[(String, String, Option<Reading>)]) -> Vec<Notice> {
        let mut s = self.0.lock().unwrap();
        let mut out = Vec::new();
        for (source, name, reading) in read {
            let Some(r) = reading else {
                if s.batteries.remove(source).is_some() {
                    out.push(Notice::Strip(source.clone()));
                }
                continue;
            };
            if s.batteries.get(source) != Some(r) {
                out.push(Notice::Strip(source.clone()));
            }
            s.batteries.insert(source.clone(), r.clone());
            let alerted = s.alerted_low.entry(source.clone()).or_default();
            let charging = r.charging == Some(true);
            if *alerted {
                if charging || r.percent >= REARM_AT {
                    *alerted = false;
                }
            } else if !charging && r.percent < CRITICAL_BELOW {
                *alerted = true;
                out.push(Notice::Alert(json!({
                    "source": source,
                    "name": name,
                    "alert": "battery-low",
                    "level": "critical",
                    "message": format!("{name}'s battery is at {}%: swap or charge it", r.percent),
                    "battery": {
                        "percent": r.percent,
                        "charging": r.charging,
                        "source": r.source,
                        "level": level(r.percent),
                    },
                })));
            }
        }
        out
    }

    /// Input states from the supervisor at `now` (Unix seconds): `(source id, name, seen)`
    /// for every input strip, `None` where the unit's state says nothing new.
    pub fn inputs(&self, seen: &[(String, String, Option<Seen>)], now: u64) -> Vec<Notice> {
        let mut s = self.0.lock().unwrap();
        let mut out = Vec::new();
        for (source, name, seen) in seen {
            let Some(seen) = seen else { continue };
            let input = seen.input;
            let mut changed = s.inputs.insert(source.clone(), input) != Some(input);
            match &seen.gone {
                Some(reason) => {
                    let since = s.lost.get(source).map_or(now, |(_, since)| *since);
                    let was = s.lost.insert(source.clone(), (reason.clone(), since));
                    changed |= was.is_none_or(|(r, _)| r != *reason);
                }
                None => changed |= s.lost.remove(source).is_some(),
            }
            if changed {
                out.push(Notice::Strip(source.clone()));
            }
            let alerted = s.alerted_lost.entry(source.clone()).or_default();
            match (input, &seen.gone) {
                (_, Some(reason)) if !*alerted => {
                    *alerted = true;
                    let message = if input == Input::Lost {
                        format!(
                            "{name} is lost: its receiver is plugged in but the transmitter is \
                             gone. Check the TX battery"
                        )
                    } else {
                        format!("{name} is lost: {reason}")
                    };
                    out.push(Notice::Alert(json!({
                        "source": source,
                        "name": name,
                        "alert": "input-lost",
                        "level": "critical",
                        "message": message,
                        "reason": reason,
                    })));
                }
                (Input::Ok, _) if *alerted => {
                    *alerted = false;
                    out.push(Notice::Alert(json!({
                        "source": source,
                        "name": name,
                        "alert": "input-back",
                        "level": "ok",
                        "message": format!("{name} is back"),
                    })));
                }
                _ => {}
            }
        }
        out
    }

    /// Forget strips that aren't in `sources` any more (removed in an edit).
    pub fn keep_only(&self, sources: &[&str]) {
        let mut s = self.0.lock().unwrap();
        let keep = |k: &String| sources.contains(&k.as_str());
        s.batteries.retain(|k, _| keep(k));
        s.alerted_low.retain(|k, _| keep(k));
        s.inputs.retain(|k, _| keep(k));
        s.lost.retain(|k, _| keep(k));
        s.alerted_lost.retain(|k, _| keep(k));
        s.app_playing.retain(|k, _| keep(k));
    }

    /// Whether each app strip's app plays, `(source id, playing)`, from the engine's read of
    /// PipeWire: what to announce. A running strip goes `ok` or `idle` with it; a strip whose
    /// unit is down stays `down` until it runs again.
    pub fn see_apps(&self, playing: &[(String, bool)]) -> Vec<Notice> {
        let mut s = self.0.lock().unwrap();
        let mut out = Vec::new();
        for (source, now) in playing {
            s.app_playing.insert(source.clone(), *now);
            let want = if *now { Input::Ok } else { Input::Idle };
            if matches!(s.inputs.get(source), Some(Input::Ok | Input::Idle))
                && s.inputs.insert(source.clone(), want) != Some(want)
            {
                out.push(Notice::Strip(source.clone()));
            }
        }
        out
    }
}

/// A `pipewire-audio` source: its id, name and node.
#[derive(Debug, Clone, PartialEq)]
pub struct MicSource {
    pub id: String,
    pub name: String,
    pub node: String,
}

/// An `app-audio` source: its id, name and app.
#[derive(Debug, Clone, PartialEq)]
pub struct AppSource {
    pub id: String,
    pub name: String,
    pub app: String,
}

/// The config's `app-audio` sources (#481).
pub fn app_sources(config: &castwright_core::Config) -> Vec<AppSource> {
    config
        .sources
        .iter()
        .filter_map(|s| match &s.kind {
            castwright_core::model::SourceKind::AppAudio { app } => Some(AppSource {
                id: s.id.to_string(),
                name: s.name.clone(),
                app: app.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// The config's `pipewire-audio` sources, the strips this watches.
pub fn mic_sources(config: &castwright_core::Config) -> Vec<MicSource> {
    config
        .sources
        .iter()
        .filter_map(|s| match &s.kind {
            castwright_core::model::SourceKind::PipewireAudio { node } => Some(MicSource {
                id: s.id.to_string(),
                name: s.name.clone(),
                node: node.clone(),
            }),
            _ => None,
        })
        .collect()
}

impl MicWatch {
    /// One supervisor snapshot's news for the mics: what to announce.
    pub fn see_units(
        &self,
        mics: &[MicSource],
        apps: &[AppSource],
        units: &BTreeMap<String, crate::supervisor::UnitStatus>,
    ) -> Vec<Notice> {
        let unit = |id: &String| units.get(id).and_then(|u| Seen::from_unit(&u.state));
        let mut seen: Vec<_> = mics
            .iter()
            .map(|m| (m.id.clone(), m.name.clone(), unit(&m.id)))
            .collect();
        {
            // A running app strip is as its app is: playing, or idle until it's known.
            let s = self.0.lock().unwrap();
            seen.extend(apps.iter().map(|a| {
                // Not a mic: it never goes `lost`.
                let input = unit(&a.id).map(|seen| match seen.input {
                    Input::Ok if s.app_playing.get(&a.id) == Some(&true) => Seen::of(Input::Ok),
                    Input::Ok => Seen::of(Input::Idle),
                    other => Seen::of(other),
                });
                (a.id.clone(), a.name.clone(), input)
            }));
        }
        let ids: Vec<&str> = mics
            .iter()
            .map(|m| m.id.as_str())
            .chain(apps.iter().map(|a| a.id.as_str()))
            .collect();
        self.keep_only(&ids);
        self.inputs(&seen, now_unix())
    }

    /// Read `mics`' batteries from `provider`: what to announce.
    pub async fn read_batteries(
        &self,
        provider: &dyn BatteryProvider,
        mics: &[MicSource],
    ) -> Vec<Notice> {
        let nodes: Vec<String> = mics.iter().map(|m| m.node.clone()).collect();
        let got = provider.read(&nodes).await;
        let read: Vec<_> = mics
            .iter()
            .map(|m| (m.id.clone(), m.name.clone(), got.get(&m.node).cloned()))
            .collect();
        self.batteries(&read)
    }
}

/// Send `notices` out through the API, and log the alerts.
pub fn announce(api: &castwright_api::Api, notices: Vec<Notice>) {
    for n in notices {
        match n {
            Notice::Strip(source) => api.audio_strip_changed(&source),
            Notice::Alert(a) => {
                let (source, message) = (a["source"].as_str(), a["message"].as_str());
                if a["level"] == "ok" {
                    tracing::info!(source, "{}", message.unwrap_or_default());
                } else {
                    tracing::warn!(source, "{}", message.unwrap_or_default());
                }
                api.audio_alert(a);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::UnitState;

    fn r(percent: u8, charging: Option<bool>) -> Reading {
        Reading {
            percent,
            charging,
            source: "bluez",
        }
    }

    fn read(w: &MicWatch, reading: Option<Reading>) -> Vec<Notice> {
        w.batteries(&[("mic".into(), "Mic".into(), reading)])
    }

    fn alerts(n: &[Notice]) -> Vec<String> {
        n.iter()
            .filter_map(|n| match n {
                Notice::Alert(v) => Some(v["alert"].as_str().unwrap().to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn bluetooth_nodes_name_their_device() {
        let a = Some("70:BF:92:01:02:0A".to_string());
        assert_eq!(bluetooth_address("bluez_input.70_BF_92_01_02_0A.0"), a);
        assert_eq!(bluetooth_address("bluez_input.70:bf:92:01:02:0a"), a);
        assert_eq!(
            bluetooth_address("bluez_source.70_BF_92_01_02_0A.handsfree_head_unit"),
            a
        );
        assert_eq!(
            bluetooth_address("bluez_output.70_BF_92_01_02_0A.1.monitor"),
            a
        );
        assert_eq!(
            bluetooth_address("alsa_input.usb-DJI_Wireless_Mic_Rx"),
            None
        );
        assert_eq!(bluetooth_address("bluez_input.not-an-address"), None);
        assert_eq!(bluetooth_address("bluez_input.70_BF_92_01_02.0"), None);
    }

    #[test]
    fn levels() {
        assert_eq!(level(100), "ok");
        assert_eq!(level(30), "ok");
        assert_eq!(level(29), "warning");
        assert_eq!(level(15), "warning");
        assert_eq!(level(14), "critical");
        assert_eq!(level(0), "critical");
    }

    #[test]
    fn a_battery_shows_on_its_strip_and_changes_announce_it() {
        let w = MicWatch::default();
        assert_eq!(w.battery("mic"), None);
        assert_eq!(
            read(&w, Some(r(80, None))),
            vec![Notice::Strip("mic".into())]
        );
        assert_eq!(
            w.battery("mic"),
            Some(StripBattery {
                percent: 80,
                charging: None,
                source: "bluez",
                level: "ok"
            })
        );
        assert_eq!(
            read(&w, Some(r(80, None))),
            vec![],
            "same reading, nothing to say"
        );
        assert_eq!(
            read(&w, Some(r(25, None))),
            vec![Notice::Strip("mic".into())]
        );
        assert_eq!(w.battery("mic").unwrap().level, "warning");
        assert_eq!(read(&w, None), vec![Notice::Strip("mic".into())]);
        assert_eq!(w.battery("mic"), None, "gone when nothing reports it");
    }

    #[test]
    fn crossing_under_15_alerts_once_until_it_recovers() {
        let w = MicWatch::default();
        let mut got = Vec::new();
        for p in [40, 30, 20, 16, 15, 14, 13, 15, 14, 12, 10, 18, 14, 5] {
            got.extend(alerts(&read(&w, Some(r(p, None)))));
        }
        assert_eq!(
            got,
            vec!["battery-low"],
            "wobbling round 15% isn't a new crossing"
        );

        // A fresh battery re-arms it; the next crossing alerts again.
        assert!(alerts(&read(&w, Some(r(100, None)))).is_empty());
        assert_eq!(alerts(&read(&w, Some(r(14, None)))), vec!["battery-low"]);
    }

    #[test]
    fn charging_rearms_and_never_alerts() {
        let w = MicWatch::default();
        assert_eq!(
            alerts(&read(&w, Some(r(10, Some(false))))),
            vec!["battery-low"]
        );
        assert!(alerts(&read(&w, Some(r(11, Some(true))))).is_empty());
        assert!(
            alerts(&read(&w, Some(r(12, Some(true))))).is_empty(),
            "charging at 12% is fine"
        );
        assert_eq!(
            alerts(&read(&w, Some(r(12, Some(false))))),
            vec!["battery-low"],
            "unplugged again while low"
        );
    }

    #[test]
    fn a_mic_dropping_off_and_back_while_low_doesnt_alert_again() {
        let w = MicWatch::default();
        assert_eq!(alerts(&read(&w, Some(r(12, None)))), vec!["battery-low"]);
        assert!(alerts(&read(&w, None)).is_empty());
        assert!(alerts(&read(&w, Some(r(11, None)))).is_empty());
    }

    #[test]
    fn the_alert_says_what_to_do() {
        let w = MicWatch::default();
        let n = read(&w, Some(r(9, None)));
        let Some(Notice::Alert(a)) = n.iter().find(|n| matches!(n, Notice::Alert(_))) else {
            panic!("no alert: {n:?}")
        };
        assert_eq!(
            a,
            &json!({
                "source": "mic", "name": "Mic", "alert": "battery-low", "level": "critical",
                "message": "Mic's battery is at 9%: swap or charge it",
                "battery": {"percent": 9, "charging": null, "source": "bluez", "level": "critical"},
            })
        );
    }

    fn offline(reason: &str) -> UnitState {
        UnitState::Offline {
            reason: reason.into(),
            retry_in_ms: 1000,
        }
    }

    #[test]
    fn unit_states_say_whether_the_input_is_there() {
        assert_eq!(
            Input::from_unit(&UnitState::Live { fps: None }),
            Some(Input::Ok)
        );
        let usb = castwright_media::audio_devices::UsbDevice {
            vendor: "2ca3".into(),
            product: "Wireless Mic Rx".into(),
        };
        let dji = "alsa_input.usb-DJI_Technology_Co.__Ltd._Wireless_Mic_Rx_X-01.analog-stereo";
        let why = castwright_media::audio_devices::explain_missing(dji, &[], &[usb]).unwrap();
        assert_eq!(Input::from_unit(&offline(&why)), Some(Input::Lost));
        assert_eq!(
            Input::from_unit(&UnitState::Failed { reason: why }),
            Some(Input::Lost)
        );
        assert_eq!(
            Input::from_unit(&offline("the DJI receiver isn't plugged in")),
            Some(Input::Down)
        );
        assert_eq!(Input::from_unit(&UnitState::Starting), None);
    }

    fn see_at(w: &MicWatch, state: UnitState, now: u64) -> Vec<Notice> {
        w.inputs(
            &[("mic".into(), "Mic".into(), Seen::from_unit(&state))],
            now,
        )
    }

    fn see(w: &MicWatch, state: UnitState) -> Vec<Notice> {
        see_at(w, state, 1000)
    }

    #[test]
    fn a_lost_mic_alerts_once_and_again_when_its_back() {
        let lost = || offline(&format!("the receiver: {LOST_TRANSMITTER}"));
        let w = MicWatch::default();
        assert_eq!(w.input("mic"), None, "unknown until the unit says");
        assert_eq!(see(&w, UnitState::Starting), vec![]);
        assert_eq!(
            see(&w, UnitState::Live { fps: None }),
            vec![Notice::Strip("mic".into())]
        );
        assert_eq!(w.input("mic"), Some("ok"));

        let n = see(&w, lost());
        assert_eq!(alerts(&n), vec!["input-lost"]);
        assert!(n.contains(&Notice::Strip("mic".into())));
        assert_eq!(w.input("mic"), Some("lost"));

        // Its retries: starting, failing the same way again, for as long as it takes.
        let mut got = Vec::new();
        for _ in 0..5 {
            got.extend(see(&w, UnitState::Starting));
            got.extend(see(&w, lost()));
        }
        assert_eq!(got, vec![], "no repeats, no flicker");
        assert_eq!(w.input("mic"), Some("lost"));

        // The receiver's pulled meanwhile: down, still lost, but no new alert.
        let n = see(&w, offline("the DJI receiver isn't plugged in"));
        assert!(alerts(&n).is_empty(), "{n:?}");
        assert_eq!(n, vec![Notice::Strip("mic".into())]);
        assert_eq!(w.input("mic"), Some("down"));
        assert_eq!(
            w.lost("mic").unwrap().reason,
            "the DJI receiver isn't plugged in"
        );

        assert_eq!(
            alerts(&see(&w, UnitState::Live { fps: None })),
            vec!["input-back"]
        );
        assert_eq!(w.input("mic"), Some("ok"));
        assert_eq!(w.lost("mic"), None, "it clears on its own");
        assert!(alerts(&see(&w, UnitState::Live { fps: None })).is_empty());

        // Lost again later: a new alert.
        assert_eq!(alerts(&see(&w, lost())), vec!["input-lost"]);
    }

    #[test]
    fn a_lost_mic_says_why_and_since_when_through_its_retries() {
        let w = MicWatch::default();
        assert_eq!(see_at(&w, UnitState::Live { fps: None }, 10).len(), 1);
        assert_eq!(w.lost("mic"), None);
        let why =
            format!("the DJI receiver is plugged in but has no audio input: {LOST_TRANSMITTER}");
        see_at(&w, offline(&why), 100);
        for t in 101..110 {
            assert_eq!(see_at(&w, UnitState::Starting, t), vec![]);
            assert_eq!(see_at(&w, offline(&why), t), vec![]);
        }
        assert_eq!(
            w.lost("mic"),
            Some(StripLost {
                reason: why,
                since_unix: 100
            }),
            "since when it went, not its latest retry"
        );
        // Pulled meanwhile: a new reason, the same since.
        see_at(&w, offline("the DJI receiver isn't plugged in"), 200);
        assert_eq!(w.lost("mic").unwrap().since_unix, 100);
        see_at(&w, UnitState::Live { fps: None }, 300);
        assert_eq!(w.lost("mic"), None);
        // Gone again: a fresh since.
        see_at(&w, offline("the DJI receiver isn't plugged in"), 400);
        assert_eq!(w.lost("mic").unwrap().since_unix, 400);
    }

    #[test]
    fn a_vanished_device_is_a_lost_mic_too() {
        let w = MicWatch::default();
        see(&w, UnitState::Live { fps: None });
        let why = castwright_media::audio_devices::explain_missing(
            "alsa_input.usb-Shure_MV7-00.mono-fallback",
            &[],
            &[],
        )
        .unwrap();
        let n = see(&w, offline(&why));
        let Some(Notice::Alert(a)) = n.iter().find(|n| matches!(n, Notice::Alert(_))) else {
            panic!("no alert: {n:?}")
        };
        assert_eq!(a["alert"], "input-lost");
        assert_eq!(a["reason"], why.as_str());
        assert_eq!(a["message"], format!("Mic is lost: {why}"));
        assert_eq!(w.input("mic"), Some("down"), "unplugged is still `down`");
        assert_eq!(w.lost("mic").unwrap().reason, why);
        assert_eq!(
            alerts(&see(&w, UnitState::Live { fps: None })),
            vec!["input-back"]
        );
        assert_eq!(w.lost("mic"), None);
    }

    #[test]
    fn a_mic_thats_merely_down_isnt_lost() {
        let w = MicWatch::default();
        let n = see(
            &w,
            offline("won't play: Element failed to change its state"),
        );
        assert!(alerts(&n).is_empty());
        assert_eq!(w.input("mic"), Some("down"));
        assert_eq!(w.lost("mic"), None);
        assert!(alerts(&see(&w, UnitState::Live { fps: None })).is_empty());
    }

    #[test]
    fn removed_strips_are_forgotten() {
        let w = MicWatch::default();
        read(&w, Some(r(50, None)));
        see(&w, UnitState::Live { fps: None });
        see(&w, offline("its input isn't there"));
        w.keep_only(&["other"]);
        assert_eq!((w.battery("mic"), w.input("mic")), (None, None));
        assert_eq!(w.lost("mic"), None);
    }

    struct Fixed(Readings);
    impl BatteryProvider for Fixed {
        fn read<'a>(
            &'a self,
            nodes: &'a [String],
        ) -> Pin<Box<dyn Future<Output = Readings> + Send + 'a>> {
            Box::pin(async move {
                self.0
                    .iter()
                    .filter(|(n, _)| nodes.contains(n))
                    .map(|(n, r)| (n.clone(), r.clone()))
                    .collect()
            })
        }
    }

    #[tokio::test]
    async fn a_provider_feeds_the_strips() {
        let node = "bluez_input.70_BF_92_01_02_0A.0".to_string();
        let p: Box<dyn BatteryProvider> =
            Box::new(Fixed(Readings::from([(node.clone(), r(13, None))])));
        let got = p.read(std::slice::from_ref(&node)).await;
        let w = MicWatch::default();
        let n = w.batteries(&[
            ("mic".into(), "Mic".into(), got.get(&node).cloned()),
            (
                "tuner".into(),
                "Tuner".into(),
                got.get("alsa_input.x").cloned(),
            ),
        ]);
        assert_eq!(alerts(&n), vec!["battery-low"]);
        assert_eq!(w.battery("mic").unwrap().level, "critical");
        assert_eq!(w.battery("tuner"), None);
        assert!(NoBatteries.read(&[node]).await.is_empty());
    }

    fn units(state: UnitState) -> BTreeMap<String, crate::supervisor::UnitStatus> {
        BTreeMap::from([(
            "music".to_string(),
            crate::supervisor::UnitStatus {
                state,
                restarts: 0,
                down_for_ms: None,
                no_output_for: None,
                metrics: BTreeMap::new(),
                labels: BTreeMap::new(),
            },
        )])
    }

    #[test]
    fn an_app_strip_is_ok_while_its_app_plays_and_idle_while_it_doesnt() {
        let w = MicWatch::default();
        let apps = [AppSource {
            id: "music".into(),
            name: "Music".into(),
            app: "spotify".into(),
        }];
        let live = || units(UnitState::Live { fps: None });
        let strip = vec![Notice::Strip("music".into())];
        // Running, nothing known about the app yet: idle, never `down`.
        assert_eq!(w.see_units(&[], &apps, &live()), strip);
        assert_eq!(w.input("music"), Some("idle"));
        // The app starts playing, pauses, plays again: each change goes out once.
        assert_eq!(w.see_apps(&[("music".into(), true)]), strip);
        assert_eq!(w.input("music"), Some("ok"));
        assert_eq!(w.see_apps(&[("music".into(), true)]), vec![]);
        assert_eq!(w.see_units(&[], &apps, &live()), vec![], "steady");
        assert_eq!(w.see_apps(&[("music".into(), false)]), strip);
        assert_eq!(w.input("music"), Some("idle"));
        assert_eq!(w.see_units(&[], &apps, &live()), vec![], "steady");
        assert_eq!(w.see_apps(&[("music".into(), true)]), strip);
        assert_eq!(w.input("music"), Some("ok"));
        // Its unit failing is `down`, whatever the app does, and no alert: it's not a mic.
        let down = w.see_units(
            &[],
            &apps,
            &units(UnitState::Failed {
                reason: "no pipewiresrc".into(),
            }),
        );
        assert_eq!(down, strip);
        assert_eq!(w.input("music"), Some("down"));
        assert_eq!(w.see_apps(&[("music".into(), false)]), vec![]);
        assert_eq!(w.input("music"), Some("down"));
        // Back up while the app is paused: idle.
        assert_eq!(w.see_units(&[], &apps, &live()), strip);
        assert_eq!(w.input("music"), Some("idle"));
        // Removed from the config: forgotten.
        w.see_units(&[], &[], &live());
        assert_eq!(w.input("music"), None);
    }

    #[test]
    fn app_sources_come_from_the_config() {
        let c = castwright_core::Config::from_toml(
            "schema_version = 1\n[[source]]\nid = \"music\"\nname = \"Music\"\nkind = \"app-audio\"\napp = \"spotify\"\n\
             [[source]]\nid = \"mic\"\nname = \"Mic\"\nkind = \"pipewire-audio\"\nnode = \"alsa_input.x\"\n",
        )
        .unwrap();
        assert_eq!(
            app_sources(&c),
            [AppSource {
                id: "music".into(),
                name: "Music".into(),
                app: "spotify".into()
            }]
        );
        assert_eq!(
            mic_sources(&c).len(),
            1,
            "an app strip has no battery to read"
        );
    }
}
