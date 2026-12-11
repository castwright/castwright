// SPDX-License-Identifier: AGPL-3.0-or-later
//! A Mevo camera (castwright/castwright#444): its control channel ([`session`]), its settings
//! as camera controls ([`controls`]), and its status from mDNS ([`status`]).
//!
//! The protocol is in `#89`; `mevo-ctl` drives it from a shell.
pub mod controls;
pub mod session;
pub mod status;

use std::collections::BTreeMap;
use std::sync::Arc;

use castwright_core::device_controls::{Applied, Control};

/// What Castwright tells someone when the Mevo app holds the camera.
pub const BUSY: &str =
    "the Mevo app is connected to the camera: close it there to change settings from Castwright";

/// Mevos reached through their stream's host, with their mDNS status beside.
pub struct Mevo {
    pub status: Arc<status::Watcher>,
    pub client: session::Client,
}

impl Mevo {
    pub fn new(status: Arc<status::Watcher>) -> Self {
        Self {
            status,
            client: session::Client::castwright(),
        }
    }

    fn busy(&self, host: &str) -> bool {
        self.status
            .at(host_only(host))
            .and_then(|s| s.busy())
            .unwrap_or(false)
    }

    /// The camera's controls. While the Mevo app holds it, only the status it announces.
    pub fn list(&self, host: &str) -> Result<Vec<Control>, String> {
        let announced = self.status.at(host_only(host));
        if self.busy(host) {
            return Ok(announced.map(|s| s.controls()).unwrap_or_default());
        }
        let mut s = session::Session::open(host, &self.client)?;
        let mut out = controls::list(&mut s)?;
        // The announcement adds what the settings don't say: streaming, held.
        if let Some(a) = announced {
            for c in a.controls() {
                if !out.iter().any(|o| o.id == c.id) && c.id != "busy" {
                    out.push(c);
                }
            }
        }
        Ok(out)
    }

    /// Sets `values` (see [`controls::apply`]). Refused while the Mevo app holds the camera.
    pub fn set(
        &self,
        host: &str,
        values: &BTreeMap<String, i64>,
        strict: bool,
    ) -> Result<Applied, String> {
        if self.busy(host) {
            return Err(BUSY.into());
        }
        let mut s = session::Session::open(host, &self.client)?;
        controls::apply(&mut s, values, strict)
    }
}

/// `192.168.7.33:38000` → `192.168.7.33`.
fn host_only(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') && p.parse::<u16>().is_ok() => h,
        _ => host,
    }
}

/// The host in a stream's `uri`: `srt://192.168.7.33:4201?latency=150` → `192.168.7.33`.
pub fn host_of_uri(uri: &str) -> Option<&str> {
    let rest = uri.split_once("://")?.1;
    let authority = rest.split(['/', '?']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match host.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => h,
        _ => host,
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_comes_from_the_stream() {
        assert_eq!(host_of_uri("srt://192.168.7.33:4201"), Some("192.168.7.33"));
        assert_eq!(
            host_of_uri("srt://192.168.7.33:4201?latency=150&mode=caller"),
            Some("192.168.7.33")
        );
        assert_eq!(
            host_of_uri("srt://mevo-255GY.local:4201"),
            Some("mevo-255GY.local")
        );
        assert_eq!(host_of_uri("srt://[fe80::1]:4201"), Some("fe80::1"));
        assert_eq!(host_of_uri("nonsense"), None);
        assert_eq!(host_only("192.168.7.33:38000"), "192.168.7.33");
    }

    #[test]
    fn a_held_camera_shows_its_status_and_refuses_changes() {
        let w = status::Watcher::none();
        let mut txt = BTreeMap::new();
        txt.insert("busy".to_string(), "true".to_string());
        txt.insert("camera_charge".to_string(), "81".to_string());
        w.insert(status::Status::from_txt(
            "mevo-x",
            vec!["127.0.0.9".parse().unwrap()],
            txt,
        ));
        let m = Mevo::new(Arc::new(w));
        // Nothing listens at 127.0.0.9: a connect would fail, so these never connected.
        let c = m.list("127.0.0.9").unwrap();
        assert!(c.iter().any(|c| c.id == "battery" && c.value == Some(81)));
        assert_eq!(
            m.set("127.0.0.9", &BTreeMap::from([("zoom".into(), 150)]), true)
                .unwrap_err(),
            BUSY
        );
    }
}
