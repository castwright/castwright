// SPDX-License-Identifier: AGPL-3.0-or-later
//! A Mevo's status from its mDNS announcement (`_ls-cameraman._tcp`), which anyone on the LAN
//! can read without connecting: battery, Wi-Fi signal, whether it's streaming, and whether a
//! controller (the Mevo app, or Castwright) holds it. So status never takes the controller
//! slot, and Castwright can refuse to connect while the app holds the camera instead of
//! knocking it off.
//!
//! The camera re-announces when something changes (`_updated_` counts up).

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::device_controls::{Control, ControlKind};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde_json::{Value, json};

/// What the Mevo announces itself as.
pub const SERVICE: &str = "_ls-cameraman._tcp.local.";

/// One camera's announcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// `mevo-255GY`.
    pub instance: String,
    pub addresses: Vec<IpAddr>,
    /// The TXT record as announced.
    pub txt: BTreeMap<String, String>,
}

impl Status {
    pub fn from_txt(instance: &str, addresses: Vec<IpAddr>, txt: BTreeMap<String, String>) -> Self {
        Self {
            instance: instance.into(),
            addresses,
            txt,
        }
    }

    fn int(&self, k: &str) -> Option<i64> {
        self.txt.get(k)?.parse().ok()
    }

    fn flag(&self, k: &str) -> Option<bool> {
        match self.txt.get(k)?.as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        }
    }

    pub fn battery(&self) -> Option<i64> {
        self.int("camera_charge")
    }
    pub fn wifi(&self) -> Option<i64> {
        self.int("wifi_signal_level")
    }
    pub fn streaming(&self) -> Option<bool> {
        self.flag("streaming")
    }
    /// A controller holds the camera.
    pub fn busy(&self) -> Option<bool> {
        self.flag("busy")
    }
    pub fn name(&self) -> Option<&str> {
        self.txt.get("camera_name").map(String::as_str)
    }

    /// What's worth logging when it changes, and showing: no serial, SSID or MACs.
    pub fn summary(&self) -> Value {
        json!({
            "battery": self.battery(),
            "wifi": self.wifi(),
            "streaming": self.streaming(),
            "busy": self.busy(),
            "srt_mode": self.flag("srt_mode"),
            "power_status": self.int("power_status"),
            "firmware": self.txt.get("fw_version"),
            "state": self.int("camera_state"),
            "recording": self.flag("recording"),
        })
    }

    /// The status as read-only controls, for a camera whose settings can't be read now.
    pub fn controls(&self) -> Vec<Control> {
        let ro =
            |id: &str, name: &str, kind: ControlKind, value: Option<i64>, unit: Option<&str>| {
                Control {
                    id: id.into(),
                    name: name.into(),
                    group: "Status".into(),
                    kind,
                    default: None,
                    value,
                    inactive: false,
                    read_only: true,
                    decimals: None,
                    unit: unit.map(String::from),
                }
            };
        let int = |min, max| ControlKind::Int { min, max, step: 1 };
        let mut out = Vec::new();
        if let Some(b) = self.battery() {
            out.push(ro("battery", "Battery", int(0, 100), Some(b), Some("%")));
        }
        if let Some(w) = self.wifi() {
            out.push(ro("wifi_signal", "Wi-Fi signal", int(0, 5), Some(w), None));
        }
        if let Some(s) = self.streaming() {
            out.push(ro(
                "streaming",
                "Streaming",
                ControlKind::Bool,
                Some(i64::from(s)),
                None,
            ));
        }
        if let Some(b) = self.busy() {
            out.push(ro(
                "busy",
                "Controller connected",
                ControlKind::Bool,
                Some(i64::from(b)),
                None,
            ));
        }
        out
    }
}

type OnChange = Box<dyn Fn(&Status, Option<&Status>) + Send + Sync>;

/// Adds `hostname`'s addresses to `instance`'s status as they're found (in the background).
fn lookup(
    daemon: &ServiceDaemon,
    hostname: &str,
    instance: &str,
    seen: &Arc<Mutex<HashMap<String, Status>>>,
) {
    let Ok(rx) = daemon.resolve_hostname(hostname, Some(5000)) else {
        return;
    };
    let (instance, seen) = (instance.to_string(), seen.clone());
    let _ = std::thread::Builder::new()
        .name("mevo-mdns-host".into())
        .spawn(move || {
            while let Ok(ev) = rx.recv() {
                match ev {
                    mdns_sd::HostnameResolutionEvent::AddressesFound(_, found) => {
                        if let Some(s) = seen.lock().unwrap().get_mut(&instance) {
                            s.addresses.extend(found);
                            s.addresses.sort();
                            s.addresses.dedup();
                        }
                    }
                    mdns_sd::HostnameResolutionEvent::SearchTimeout(_)
                    | mdns_sd::HostnameResolutionEvent::SearchStopped(_) => break,
                    _ => {}
                }
            }
        });
}

/// When a camera was last heard on mDNS, and when it left: a goodbye on a clean shutdown, or
/// its records running out (mdns-sd reports both as a removal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heard {
    pub at: Instant,
    pub left: Option<Instant>,
}

impl Heard {
    /// "last announced 4m 2s ago; left mDNS 3s before the drop" for a drop-out at `drop`.
    pub fn describe(&self, drop: Instant) -> String {
        let ago = |t: Instant| human(drop.saturating_duration_since(t));
        let mut out = format!("last announced {} before the drop", ago(self.at));
        match self.left {
            Some(t) if t <= drop => out += &format!("; left mDNS {} before the drop", ago(t)),
            Some(t) => out += &format!("; left mDNS {} after the drop", human(t - drop)),
            None => out += "; still on mDNS (no goodbye)",
        }
        out
    }
}

/// A change in whether a camera is on mDNS, worth one log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// First heard.
    Joined,
    /// Heard again after leaving, gone this long.
    Returned(Duration),
    /// Said goodbye, or its records ran out.
    Left,
}

/// When each camera was heard and left, collapsing mdns-sd's repeats into transitions.
///
/// mdns-sd sends a `ServiceRemoved` for every goodbye or expired PTR record it sees (on each
/// interface, from each packet and from its cache sweeps), not once per departure: one Mevo
/// produced ~1,500 a minute (#605). Only the first removal after a camera was heard counts;
/// the rest, and removals for a camera never heard, change nothing.
#[derive(Debug, Default)]
struct Presences(HashMap<String, Heard>);

impl Presences {
    /// `instance` resolved at `now`.
    fn resolved(&mut self, instance: &str, now: Instant) -> Option<Presence> {
        let before = self.0.insert(
            instance.into(),
            Heard {
                at: now,
                left: None,
            },
        );
        match before {
            None => Some(Presence::Joined),
            Some(Heard { left: Some(t), .. }) => {
                Some(Presence::Returned(now.saturating_duration_since(t)))
            }
            Some(_) => None,
        }
    }

    /// mdns-sd reported `instance` removed at `now`.
    fn removed(&mut self, instance: &str, now: Instant) -> Option<Presence> {
        let h = self.0.get_mut(instance)?;
        if h.left.is_some() {
            return None;
        }
        h.left = Some(now);
        Some(Presence::Left)
    }
}

fn human(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, s / 60 % 60),
    }
}

/// One line per real transition; repeats were filtered out by [`Presences`].
fn log_presence(instance: &str, change: Option<Presence>) {
    match change {
        Some(Presence::Joined) => tracing::info!(camera = instance, "mevo on mDNS"),
        Some(Presence::Returned(gone)) => {
            tracing::info!(camera = instance, gone = %human(gone), "mevo back on mDNS")
        }
        Some(Presence::Left) => tracing::info!(camera = instance, "mevo left mDNS"),
        None => {}
    }
}

/// Every Mevo on the LAN, as last announced.
pub struct Watcher {
    cameras: Arc<Mutex<HashMap<String, Status>>>,
    heard: Arc<Mutex<Presences>>,
    _daemon: Option<ServiceDaemon>,
}

impl Watcher {
    /// Starts browsing. `on_change(new, old)` runs on the browsing thread for each new or
    /// changed announcement.
    pub fn start(on_change: OnChange) -> Result<Self, String> {
        let daemon = ServiceDaemon::new().map_err(|e| format!("mDNS: {e}"))?;
        let rx = daemon.browse(SERVICE).map_err(|e| format!("mDNS: {e}"))?;
        let cameras: Arc<Mutex<HashMap<String, Status>>> = Arc::default();
        let heard: Arc<Mutex<Presences>> = Arc::default();
        let seen = cameras.clone();
        let heard_in = heard.clone();
        let resolver = daemon.clone();
        std::thread::Builder::new()
            .name("mevo-mdns".into())
            .spawn(move || {
                while let Ok(ev) = rx.recv() {
                    if let ServiceEvent::ServiceRemoved(_, fullname) = &ev {
                        let instance = fullname.trim_end_matches(SERVICE).trim_end_matches('.');
                        let change = heard_in.lock().unwrap().removed(instance, Instant::now());
                        log_presence(instance, change);
                    }
                    if let ServiceEvent::ServiceResolved(info) = ev {
                        let instance = info
                            .get_fullname()
                            .trim_end_matches(SERVICE)
                            .trim_end_matches('.')
                            .to_string();
                        let txt = info
                            .get_properties()
                            .iter()
                            .map(|p| (p.key().to_string(), p.val_str().to_string()))
                            .collect();
                        let mut addresses: Vec<IpAddr> =
                            info.get_addresses().iter().copied().collect();
                        // Keep what earlier answers and the hostname lookup found: one
                        // answer can carry only some of the camera's addresses.
                        if let Some(before) = seen.lock().unwrap().get(&instance) {
                            addresses.extend(before.addresses.iter().copied());
                        }
                        addresses.sort();
                        addresses.dedup();
                        let has_v4 = addresses.iter().any(IpAddr::is_ipv4);
                        let change = heard_in.lock().unwrap().resolved(&instance, Instant::now());
                        log_presence(&instance, change);
                        let status = Status::from_txt(&instance, addresses, txt);
                        let old = seen
                            .lock()
                            .unwrap()
                            .insert(instance.clone(), status.clone());
                        if old.as_ref() != Some(&status) {
                            on_change(&status, old.as_ref());
                        }
                        // The Mevo answered with only its IPv6 address (2026-12-11), and a
                        // stream's `uri` has the IPv4 one: ask for the host's addresses.
                        if !has_v4 {
                            lookup(&resolver, info.get_hostname(), &instance, &seen);
                        }
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            cameras,
            heard,
            _daemon: Some(daemon),
        })
    }

    /// A watcher that sees nothing: for tests, and where mDNS can't start.
    pub fn none() -> Self {
        Self {
            cameras: Arc::default(),
            heard: Arc::default(),
            _daemon: None,
        }
    }

    /// Records an announcement by hand (tests).
    pub fn insert(&self, s: Status) {
        self.cameras.lock().unwrap().insert(s.instance.clone(), s);
    }

    /// Records when a camera was heard, by hand (tests).
    pub fn insert_heard(&self, instance: &str, h: Heard) {
        self.heard.lock().unwrap().0.insert(instance.into(), h);
    }

    /// The camera at `host`'s last announcement and when it was heard, for a drop-out report.
    pub fn last_heard(&self, host: &str) -> Option<(Status, Option<Heard>)> {
        let s = self.at(host)?;
        let h = self.heard.lock().unwrap().0.get(&s.instance).copied();
        Some((s, h))
    }

    /// The camera at `host` (an IP, as in the source's `uri`).
    pub fn at(&self, host: &str) -> Option<Status> {
        let ip: IpAddr = host.parse().ok()?;
        self.cameras
            .lock()
            .unwrap()
            .values()
            .find(|s| s.addresses.contains(&ip))
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real camera's TXT record, minus its serial, MACs and SSID.
    pub(crate) fn mevo() -> Status {
        let txt = "_updated_=53 busy=false camera_charge=100 camera_name=Tech-Noid-1 camera_state=3 \
                   connection_type=2 fw_version=5.3.17 model=A30103A power_status=6 protocol=47 \
                   recording=false srt_mode=true streaming=true wifi_signal_level=3";
        Status::from_txt(
            "mevo-255GY",
            vec!["192.168.7.33".parse().unwrap()],
            txt.split(' ')
                .filter_map(|kv| kv.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn reads_the_announcement() {
        let s = mevo();
        assert_eq!(
            (s.battery(), s.wifi(), s.streaming(), s.busy()),
            (Some(100), Some(3), Some(true), Some(false))
        );
        assert_eq!(s.name(), Some("Tech-Noid-1"));
        let ids: Vec<_> = s.controls().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, ["battery", "wifi_signal", "streaming", "busy"]);
        assert!(s.controls().iter().all(|c| c.read_only));
    }

    #[test]
    fn finds_a_camera_by_its_streams_host() {
        let w = Watcher::none();
        w.insert(mevo());
        assert_eq!(w.at("192.168.7.33").unwrap().instance, "mevo-255GY");
        assert!(w.at("192.168.7.34").is_none());
        assert!(w.at("mevo.local").is_none(), "names aren't resolved here");
    }

    #[test]
    fn a_drop_reports_when_the_camera_was_last_heard_and_left() {
        let drop = Instant::now() + Duration::from_secs(3600);
        let at = drop - Duration::from_secs(242);
        let h = Heard { at, left: None };
        assert_eq!(
            h.describe(drop),
            "last announced 4m 2s before the drop; still on mDNS (no goodbye)"
        );
        let h = Heard {
            at,
            left: Some(drop - Duration::from_secs(3)),
        };
        assert_eq!(
            h.describe(drop),
            "last announced 4m 2s before the drop; left mDNS 3s before the drop"
        );
        let h = Heard {
            at,
            left: Some(drop + Duration::from_secs(4000)),
        };
        assert!(h.describe(drop).ends_with("left mDNS 1h 6m after the drop"));

        let w = Watcher::none();
        w.insert(mevo());
        assert_eq!(w.last_heard("192.168.7.33").unwrap().1, None);
        w.insert_heard("mevo-255GY", h);
        assert_eq!(w.last_heard("192.168.7.33").unwrap().1, Some(h));
        assert!(w.last_heard("192.168.7.34").is_none());
    }

    #[test]
    fn repeated_removals_are_one_departure() {
        let t0 = Instant::now();
        let mut p = Presences::default();
        assert_eq!(p.resolved("mevo-255GY", t0), Some(Presence::Joined));
        let left = t0 + Duration::from_secs(5);
        assert_eq!(p.removed("mevo-255GY", left), Some(Presence::Left));
        // Every goodbye or expiry record after that, per interface and per packet (#605).
        for i in 1..=1500 {
            let later = left + Duration::from_millis(i * 40);
            assert_eq!(p.removed("mevo-255GY", later), None);
        }
        // The first one's time stands, for the drop-out report.
        assert_eq!(p.0["mevo-255GY"].left, Some(left));
    }

    #[test]
    fn removal_of_a_camera_never_heard_changes_nothing() {
        let mut p = Presences::default();
        assert_eq!(p.removed("mevo-255GY", Instant::now()), None);
        assert!(p.0.is_empty());
    }

    #[test]
    fn leave_return_leave_is_three_transitions() {
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let mut p = Presences::default();
        let events = [
            (true, 0),
            (true, 1), // re-announcements while present
            (true, 2),
            (false, 10),
            (false, 10),
            (false, 11),
            (true, 40),
            (true, 41),
            (false, 50),
            (false, 50),
        ];
        let got: Vec<_> = events
            .iter()
            .filter_map(|&(resolved, s)| {
                if resolved {
                    p.resolved("mevo-255GY", at(s))
                } else {
                    p.removed("mevo-255GY", at(s))
                }
            })
            .collect();
        assert_eq!(
            got,
            [
                Presence::Joined,
                Presence::Left,
                Presence::Returned(Duration::from_secs(30)),
                Presence::Left,
            ]
        );
        assert_eq!(
            p.0["mevo-255GY"],
            Heard {
                at: at(41),
                left: Some(at(50))
            }
        );
    }
}
