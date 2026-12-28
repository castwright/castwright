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
    /// Source id → how long the mixer has heard only exact zero from it (#423).
    pub silence: BTreeMap<String, Duration>,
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

    fn no_output_for(&self, id: &str) -> Option<Duration> {
        self.units.get(id)?.no_output_for
    }

    fn silent_for(&self, id: &str) -> Option<Duration> {
        self.silence.get(id).copied()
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

/// Preflight's word on Twitch stream markers (#687): a warning when the sign-in can't make
/// them. Castwright's own markers still work; only Twitch's are missing.
pub fn twitch_markers(
    access: Option<Result<(), String>>,
) -> Option<castwright_core::preflight::Problem> {
    use castwright_core::preflight::{Area, Problem, Severity};
    let message = access?.err()?;
    Some(Problem {
        severity: Severity::Warning,
        area: Area::Platform,
        subject: "twitch".into(),
        message,
    })
}

/// Preflight's word on how much encoding the outputs ask of this machine (#364): a warning
/// when the encoders that enabled outputs use add up to more pixels a second than `budget`
/// (`castwright_media::elements::Host::encode_budget`). Never fatal: it may still hold for a
/// short show. `None` budget, nothing to say.
pub fn encode_load(
    config: &castwright_core::Config,
    budget: Option<u64>,
    hardware: bool,
) -> Option<castwright_core::preflight::Problem> {
    use castwright_core::preflight::{Area, Problem, Severity};
    let budget = budget?;
    let mut used: Vec<&castwright_core::model::Encoder> = Vec::new();
    for o in config.outputs.iter().filter(|o| o.enabled) {
        // Outputs sharing an encoder share its encode: a stream and its remuxed recording.
        if let Some(e) = config.encoders.iter().find(|e| e.id == o.encoder)
            && !used.iter().any(|u| u.id == e.id)
        {
            used.push(e);
        }
    }
    let rate = |e: &castwright_core::model::Encoder| {
        u64::from(e.width) * u64::from(e.height) * u64::from(e.fps)
    };
    let load: u64 = used.iter().map(|e| rate(e)).sum();
    if load <= budget {
        return None;
    }
    let list = used
        .iter()
        .map(|e| format!("{} {}x{}@{}", e.id.as_str(), e.width, e.height, e.fps))
        .collect::<Vec<_>>()
        .join(", ");
    let kind = if hardware {
        "VideoToolbox"
    } else {
        "software encoding"
    };
    let mpx = |n: u64| n.div_ceil(1_000_000);
    Some(Problem {
        severity: Severity::Warning,
        area: Area::Encode,
        subject: used
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>()
            .join(","),
        message: format!(
            "This Intel Mac keeps up with about {} Mpx/s of {kind}; these encoders need {} ({list}). \
             Expect dropped frames as it heats up. Lower the resolution or frame rate, or record \
             the stream instead of a second encode.",
            mpx(budget),
            mpx(load),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_config(
        encoders: &[(&str, u32, u32, u32)],
        outputs: &[(&str, bool)],
    ) -> castwright_core::Config {
        let mut toml = String::from("schema_version = 1\n");
        for (id, w, h, fps) in encoders {
            toml += &format!(
                "[[encoder]]\nid = \"{id}\"\ncodec = \"h264\"\nwidth = {w}\nheight = {h}\nfps = {fps}\nbitrate_kbps = 4000\n"
            );
        }
        for (i, (enc, enabled)) in outputs.iter().enumerate() {
            toml += &format!(
                "[[output]]\nid = \"o{i}\"\nname = \"O{i}\"\nencoder = \"{enc}\"\nenabled = {enabled}\nkind = \"recording\"\ndir = \"rec\"\n"
            );
        }
        toml::from_str(&toml).unwrap()
    }

    #[test]
    fn encode_load_warns_only_past_the_budget() {
        use castwright_core::preflight::{Area, Severity};
        let hw = Some(1920 * 1080 * 60);
        // 1080p30 stream + 1080p30 recording: exactly a 1080p60 budget.
        let two = encode_config(
            &[("stream", 1920, 1080, 30), ("record", 1920, 1080, 30)],
            &[("stream", true), ("record", true)],
        );
        assert_eq!(encode_load(&two, hw, true), None);
        assert_eq!(encode_load(&two, None, true), None, "no budget, no word");

        let three = encode_config(
            &[
                ("stream", 1920, 1080, 60),
                ("record", 1920, 1080, 30),
                ("spare", 3840, 2160, 60),
            ],
            &[
                ("stream", true),
                ("stream", true),
                ("record", true),
                ("spare", false),
            ],
        );
        let p = encode_load(&three, hw, true).expect("1080p60 + 1080p30 is over");
        assert_eq!(p.severity, Severity::Warning);
        assert_eq!(p.area, Area::Encode);
        assert_eq!(
            p.subject, "stream,record",
            "the disabled output's encoder isn't counted"
        );
        assert!(
            p.message.contains("125 Mpx/s") && p.message.contains("187"),
            "{}",
            p.message
        );
        assert!(p.message.contains("VideoToolbox"), "{}", p.message);

        // 720p30 is what software gets.
        let sw = Some(1280 * 720 * 30);
        let one = encode_config(&[("stream", 1280, 720, 30)], &[("stream", true)]);
        assert_eq!(encode_load(&one, sw, false), None);
        let p = encode_load(&two, sw, false).unwrap();
        assert!(p.message.contains("software"), "{}", p.message);
    }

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
    fn a_sign_in_without_the_marker_scope_is_a_warning() {
        use castwright_core::preflight::Severity;
        assert_eq!(twitch_markers(None), None, "not signed in: nothing to say");
        assert_eq!(twitch_markers(Some(Ok(()))), None);
        let p = twitch_markers(Some(Err("needs `channel:manage:broadcast`".into()))).unwrap();
        assert_eq!(p.severity, Severity::Warning);
        assert_eq!(p.subject, "twitch");
        assert!(p.message.contains("channel:manage:broadcast"));
    }

    #[test]
    fn unit_states_map_to_source_states() {
        let status = |state| UnitStatus {
            state,
            restarts: 0,
            down_for_ms: None,
            no_output_for: None,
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
            silence: BTreeMap::new(),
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
            silence: BTreeMap::new(),
        };
        assert_eq!(facts.reach("127.0.0.1", port), Ok(()));
        drop(l);
        // A test running alongside can be handed the freed port and be listening on it by
        // the time we connect: try a few freed ports, one of them stays closed.
        let refused = std::iter::once(port)
            .chain((0..4).map(|_| {
                let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                l.local_addr().unwrap().port()
            }))
            .any(|p| facts.reach("127.0.0.1", p).is_err());
        assert!(refused, "a closed port is reported as unreachable");
    }

    #[cfg(unix)]
    #[test]
    fn free_space_is_measured_where_the_folder_would_be() {
        let here = std::env::temp_dir().join("castwright-preflight-not-made/yet");
        assert!(free_bytes(&here).unwrap() > 0);
    }
}
