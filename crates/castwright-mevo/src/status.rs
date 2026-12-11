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

/// Every Mevo on the LAN, as last announced.
pub struct Watcher {
    cameras: Arc<Mutex<HashMap<String, Status>>>,
    _daemon: Option<ServiceDaemon>,
}

impl Watcher {
    /// Starts browsing. `on_change(new, old)` runs on the browsing thread for each new or
    /// changed announcement.
    pub fn start(on_change: OnChange) -> Result<Self, String> {
        let daemon = ServiceDaemon::new().map_err(|e| format!("mDNS: {e}"))?;
        let rx = daemon.browse(SERVICE).map_err(|e| format!("mDNS: {e}"))?;
        let cameras: Arc<Mutex<HashMap<String, Status>>> = Arc::default();
        let seen = cameras.clone();
        let resolver = daemon.clone();
        std::thread::Builder::new()
            .name("mevo-mdns".into())
            .spawn(move || {
                while let Ok(ev) = rx.recv() {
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
            _daemon: Some(daemon),
        })
    }

    /// A watcher that sees nothing: for tests, and where mDNS can't start.
    pub fn none() -> Self {
        Self {
            cameras: Arc::default(),
            _daemon: None,
        }
    }

    /// Records an announcement by hand (tests).
    pub fn insert(&self, s: Status) {
        self.cameras.lock().unwrap().insert(s.instance.clone(), s);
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
}
