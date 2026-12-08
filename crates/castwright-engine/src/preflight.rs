// SPDX-License-Identifier: AGPL-3.0-or-later
//! What preflight (§2.17) asks of the running engine and this machine: source states from the
//! supervisor, stream keys from the keyring or environment, a TCP connect to each destination,
//! free disk space for recordings, and GPU memory from sysfs.

use std::collections::BTreeMap;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use castwright_core::preflight::{Facts, SourceState};

use crate::supervisor::{UnitState, UnitStatus};

/// How long a destination gets to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

pub struct EngineFacts {
    /// The supervisor's snapshot when preflight started.
    pub units: BTreeMap<String, UnitStatus>,
}

impl Facts for EngineFacts {
    fn source(&self, id: &str) -> Option<SourceState> {
        Some(match &self.units.get(id)?.state {
            UnitState::Live { .. } => SourceState::Live,
            UnitState::Starting => SourceState::Starting,
            UnitState::Stalled => SourceState::Down("no new frames".into()),
            UnitState::Offline { reason, .. } | UnitState::Failed { reason } => {
                SourceState::Down(reason.clone())
            }
            UnitState::Stopped => SourceState::Down("stopped".into()),
        })
    }

    fn key(&self, reference: &str) -> Result<(), String> {
        // The key itself is dropped here: preflight only learns whether there is one.
        crate::secrets::resolve(reference).map(|_| ())
    }

    fn reach(&self, host: &str, port: u16) -> Result<(), String> {
        let addrs: Vec<_> = (host, port)
            .to_socket_addrs()
            .map_err(|e| format!("can't look up the address ({e})"))?
            .collect();
        let mut last = "no address".to_string();
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                Ok(_) => return Ok(()),
                Err(e) => last = e.to_string(),
            }
        }
        Err(last)
    }

    fn free_bytes(&self, dir: &Path) -> Result<u64, String> {
        free_bytes(dir)
    }

    fn vram(&self) -> Option<(u64, u64)> {
        vram()
    }
}

/// Free bytes on the filesystem holding `dir`, or the nearest folder above it that exists (a
/// recording makes its folder).
#[cfg(unix)]
pub fn free_bytes(dir: &Path) -> Result<u64, String> {
    let existing = dir
        .ancestors()
        .find(|p| p.is_dir())
        .ok_or("no folder above it exists")?;
    let meta = std::fs::metadata(existing).map_err(|e| e.to_string())?;
    if meta.permissions().readonly() {
        return Err("the folder is read-only".into());
    }
    let st = rustix::fs::statvfs(existing).map_err(|e| e.to_string())?;
    Ok(st.f_bavail.saturating_mul(st.f_frsize))
}

#[cfg(not(unix))]
pub fn free_bytes(_dir: &Path) -> Result<u64, String> {
    Err("can't tell free space on this system".into())
}

/// GPU memory used and total, from the first card whose driver reports it (amdgpu does).
pub fn vram() -> Option<(u64, u64)> {
    let read = |p: &Path| -> Option<u64> { std::fs::read_to_string(p).ok()?.trim().parse().ok() };
    let mut cards: Vec<_> = std::fs::read_dir("/sys/class/drm")
        .ok()?
        .flatten()
        .map(|e| e.path().join("device"))
        .collect();
    cards.sort();
    cards.into_iter().find_map(|d| {
        let total = read(&d.join("mem_info_vram_total"))?;
        let used = read(&d.join("mem_info_vram_used"))?;
        Some((used, total))
    })
}

/// Preflight's word on the Twitch sign-in's event scopes: a warning, never fatal. Stream info
/// keeps working with an older sign-in; only events need the new one.
pub fn twitch_events(
    access: Option<crate::twitch::EventAccess>,
) -> Option<castwright_core::preflight::Problem> {
    use castwright_core::preflight::{Area, Problem, Severity};
    let message = access?.problem()?;
    Some(Problem {
        severity: Severity::Warning,
        area: Area::Platform,
        subject: "twitch".into(),
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_twitch_event_scopes_are_a_warning_and_a_full_sign_in_is_quiet() {
        use crate::twitch::EventAccess;
        use castwright_core::preflight::Severity;
        assert_eq!(twitch_events(None), None, "not signed in: nothing to say");
        assert_eq!(twitch_events(Some(EventAccess::Ready)), None);
        let p = twitch_events(Some(EventAccess::Missing(vec!["bits:read"]))).unwrap();
        assert_eq!(p.severity, Severity::Warning);
        assert_eq!(p.subject, "twitch");
        assert!(
            p.message.contains("bits:read") && p.message.contains("twitch-login"),
            "{}",
            p.message
        );
    }

    #[test]
    fn unit_states_map_to_source_states() {
        let status = |state| UnitStatus {
            state,
            restarts: 0,
            down_for_ms: None,
            metrics: BTreeMap::new(),
            labels: BTreeMap::new(),
        };
        let facts = EngineFacts {
            units: [
                ("a".to_string(), status(UnitState::Live { fps: Some(30.0) })),
                (
                    "b".to_string(),
                    status(UnitState::Offline {
                        reason: "unplugged".into(),
                        retry_in_ms: 1000,
                    }),
                ),
                ("c".to_string(), status(UnitState::Stalled)),
            ]
            .into(),
        };
        assert_eq!(facts.source("a"), Some(SourceState::Live));
        assert_eq!(
            facts.source("b"),
            Some(SourceState::Down("unplugged".into()))
        );
        assert_eq!(
            facts.source("c"),
            Some(SourceState::Down("no new frames".into()))
        );
        assert_eq!(facts.source("z"), None);
    }

    #[test]
    fn reach_connects_and_says_why_not() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let facts = EngineFacts {
            units: BTreeMap::new(),
        };
        assert_eq!(facts.reach("127.0.0.1", port), Ok(()));
        drop(l);
        assert!(facts.reach("127.0.0.1", port).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn free_space_is_measured_where_the_folder_would_be() {
        let here = std::env::temp_dir().join("castwright-preflight-not-made/yet");
        assert!(free_bytes(&here).unwrap() > 0);
    }
}
