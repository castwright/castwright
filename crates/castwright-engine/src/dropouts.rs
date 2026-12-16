// SPDX-License-Identifier: AGPL-3.0-or-later
//! What a network camera (SRT or RTSP) does while its source is down
//! (castwright/castwright#436).
//!
//! The supervisor logs every unit going down and coming back. For a network camera that's
//! only half the story: was it off the network (Wi-Fi dropped, the camera asleep or off), or
//! on the network but sending nothing (locked up)? So while an SRT source is down, this pings
//! the camera when it drops and every [`EVERY`] after, for up to [`FOR`], and logs what it
//! hears. Coming back stops it.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use castwright_core::config::Config;
use castwright_core::model::SourceKind;

use crate::supervisor::Transition;

/// How often a down camera is pinged.
pub const EVERY: Duration = Duration::from_secs(30);
/// How long a camera is pinged for, at most, while it stays down.
pub const FOR: Duration = Duration::from_secs(600);

/// The host in an SRT, UDP or RTSP source's URI: `srt://192.168.7.33:4201?…` →
/// `192.168.7.33`.
pub fn camera_host(uri: &str) -> Option<String> {
    let rest = ["srt://", "udp://", "rtsp://", "rtsps://"]
        .iter()
        .find_map(|p| uri.strip_prefix(p))?;
    let authority = rest.split(['/', '?']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    (!host.is_empty() && host != "0.0.0.0").then(|| host.to_string())
}

/// What one ping round found.
#[derive(Debug, Clone, PartialEq)]
pub enum Heard {
    /// It answered; the average round trip.
    Answers(Duration),
    /// No reply at all.
    Silent,
    /// Ping itself couldn't run.
    Unknown(String),
}

/// Read `ping -q`'s summary: "2 packets transmitted, 0 received" and
/// "rtt min/avg/max/mdev = 4.465/5.364/6.263/0.899 ms".
pub fn read_ping(out: &str) -> Heard {
    let received = out.lines().find_map(|l| {
        let (_, after) = l.split_once("transmitted, ")?;
        after.split_whitespace().next()?.parse::<u32>().ok()
    });
    match received {
        Some(0) => Heard::Silent,
        Some(_) => {
            let avg = out
                .lines()
                .find_map(|l| l.split_once(" = ").filter(|(k, _)| k.contains("min/avg")))
                .and_then(|(_, v)| v.split('/').nth(1)?.parse::<f64>().ok());
            Heard::Answers(Duration::from_secs_f64(avg.unwrap_or(0.0) / 1000.0))
        }
        None => Heard::Unknown(out.lines().last().unwrap_or("no output").trim().to_string()),
    }
}

fn ping(host: &str) -> Heard {
    match std::process::Command::new("ping")
        .args(["-q", "-n", "-c", "3", "-W", "1", host])
        .output()
    {
        Ok(o) => read_ping(&String::from_utf8_lossy(&o.stdout)),
        Err(e) => Heard::Unknown(format!("couldn't run ping: {e}")),
    }
}

/// Follows SRT sources through their drop-outs.
#[derive(Default)]
pub struct Watcher {
    /// Source id → "still down", for the pinging thread.
    down: HashMap<String, Arc<AtomicBool>>,
}

impl Watcher {
    /// Act on the supervisor's transitions: start pinging a camera that went down, stop when
    /// it's back.
    pub fn handle(&mut self, transitions: &[Transition], config: &Config) {
        for t in transitions {
            match t {
                Transition::Down { id, .. } => {
                    let Some(host) = config.sources.iter().find_map(|s| match &s.kind {
                        SourceKind::Srt { uri, .. } | SourceKind::Rtsp { uri, .. }
                            if s.id.as_str() == id =>
                        {
                            camera_host(uri)
                        }
                        _ => None,
                    }) else {
                        continue;
                    };
                    // A Mevo announces its status on mDNS: say what it last said, so a
                    // camera that shuts itself down leaves some evidence (castwright#457).
                    if let Some((status, heard)) = crate::camera_controls::mevo_last_heard(&host) {
                        tracing::warn!(
                            source = id.as_str(),
                            camera = %status.instance,
                            status = %status.summary(),
                            "{}",
                            last_status(id, &status, heard, Instant::now())
                        );
                    }
                    let flag = Arc::new(AtomicBool::new(true));
                    if let Some(old) = self.down.insert(id.clone(), flag.clone()) {
                        old.store(false, Ordering::Relaxed);
                    }
                    let id = id.clone();
                    let _ = std::thread::Builder::new()
                        .name(format!("ping-{id}"))
                        .spawn(move || watch(&id, &host, &flag));
                }
                Transition::Back { id, .. } => {
                    if let Some(flag) = self.down.remove(id) {
                        flag.store(false, Ordering::Relaxed);
                    }
                }
            }
        }
    }
}

/// "mevo-srt: the Mevo's last status: {…}, last announced 4m 2s before the drop; …".
fn last_status(
    id: &str,
    status: &castwright_mevo::status::Status,
    heard: Option<castwright_mevo::status::Heard>,
    drop: Instant,
) -> String {
    let when = heard.map_or_else(
        || "not heard since the engine started".to_string(),
        |h| h.describe(drop),
    );
    format!("{id}: the Mevo's last status: {}, {when}", status.summary())
}

fn watch(id: &str, host: &str, still_down: &AtomicBool) {
    let started = Instant::now();
    let mut last: Option<Heard> = None;
    while still_down.load(Ordering::Relaxed) && started.elapsed() <= FOR {
        let heard = ping(host);
        let into = super::supervisor::human(started.elapsed());
        // Log the first result, and then only changes, so a long outage stays readable.
        let changed = !matches!(
            (&last, &heard),
            (Some(Heard::Answers(_)), Heard::Answers(_)) | (Some(Heard::Silent), Heard::Silent)
        );
        if changed {
            match &heard {
                Heard::Answers(rtt) => tracing::warn!(
                    source = id,
                    host,
                    rtt_ms = rtt.as_millis() as u64,
                    "{id}: the camera at {host} answers ping ({} ms) but sends no video ({into} into the drop-out)",
                    rtt.as_millis()
                ),
                Heard::Silent => tracing::warn!(
                    source = id,
                    host,
                    "{id}: the camera at {host} doesn't answer ping: it's off the network ({into} into the drop-out)"
                ),
                Heard::Unknown(why) => {
                    tracing::info!(source = id, host, "{id}: couldn't ping the camera: {why}")
                }
            }
        }
        last = Some(heard);
        let until = Instant::now() + EVERY;
        while Instant::now() < until && still_down.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mevo_drop_says_what_the_camera_last_announced() {
        use castwright_mevo::status::{Heard, Status};
        let txt = [
            ("camera_charge", "100"),
            ("power_status", "6"),
            ("camera_state", "3"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        let s = Status::from_txt("mevo-255GY", vec![], txt);
        let drop = Instant::now() + Duration::from_secs(600);
        let line = last_status("mevo-srt", &s, None, drop);
        assert!(
            line.starts_with("mevo-srt: the Mevo's last status: {"),
            "{line}"
        );
        assert!(
            line.contains("\"battery\":100") && line.contains("\"state\":3"),
            "{line}"
        );
        assert!(
            line.ends_with("not heard since the engine started"),
            "{line}"
        );
        let h = Heard {
            at: drop - Duration::from_secs(90),
            left: None,
        };
        assert!(
            last_status("mevo-srt", &s, Some(h), drop)
                .ends_with("last announced 1m 30s before the drop; still on mDNS (no goodbye)")
        );
    }

    #[test]
    fn the_camera_host_comes_out_of_the_uri() {
        let h = |u: &str| camera_host(u);
        assert_eq!(
            h("srt://192.168.7.33:4201").as_deref(),
            Some("192.168.7.33")
        );
        assert_eq!(
            h("srt://mevo.local:4201?mode=caller&latency=150").as_deref(),
            Some("mevo.local")
        );
        assert_eq!(h("udp://127.0.0.1:4202").as_deref(), Some("127.0.0.1"));
        assert_eq!(h("srt://[fe80::1]:4201").as_deref(), Some("fe80::1"));
        assert_eq!(h("srt://user@10.0.0.5:9000/x").as_deref(), Some("10.0.0.5"));
        assert_eq!(
            h("srt://:4201?mode=listener"),
            None,
            "a listener has no camera to ping"
        );
        assert_eq!(h("rtmp://a/b"), None);
        assert_eq!(
            h("rtsp://192.0.2.64:554/Streaming/Channels/101").as_deref(),
            Some("192.0.2.64")
        );
        assert_eq!(h("rtsps://cam.lan/x").as_deref(), Some("cam.lan"));
    }

    #[test]
    fn ping_summaries_read_as_answered_silent_or_unknown() {
        let ok = "--- 192.168.7.33 ping statistics ---\n3 packets transmitted, 3 received, 0% packet loss, time 2003ms\nrtt min/avg/max/mdev = 4.465/5.364/6.263/0.899 ms\n";
        assert_eq!(read_ping(ok), Heard::Answers(Duration::from_micros(5364)));
        let none = "--- 192.168.7.33 ping statistics ---\n3 packets transmitted, 0 received, 100% packet loss, time 2040ms\n";
        assert_eq!(read_ping(none), Heard::Silent);
        let some = "3 packets transmitted, 1 received, 66.6667% packet loss, time 2011ms\nrtt min/avg/max/mdev = 9.1/9.1/9.1/0.0 ms\n";
        assert!(matches!(read_ping(some), Heard::Answers(_)));
        assert!(matches!(read_ping("ping: unknown host"), Heard::Unknown(_)));
    }

    #[test]
    fn only_network_cameras_are_watched_and_back_stops_it() {
        let config = Config::from_toml(
            r#"
schema_version = 1
[canvas]
width = 1280
height = 720
fps = 30
[[source]]
id = "mevo"
name = "Mevo"
kind = "srt"
uri = "srt://192.0.2.1:4201"
[[source]]
id = "pixy"
name = "PIXY"
kind = "test-pattern"
[[source]]
id = "ipcam"
name = "Overhead"
kind = "rtsp"
uri = "rtsp://192.0.2.64/x"
"#,
        )
        .unwrap();
        let mut w = Watcher::default();
        w.handle(
            &[Transition::Down {
                id: "pixy".into(),
                reason: "gone".into(),
            }],
            &config,
        );
        assert!(w.down.is_empty(), "not a network camera");
        w.handle(
            &[Transition::Down {
                id: "mevo".into(),
                reason: "no new frames".into(),
            }],
            &config,
        );
        let flag = w.down.get("mevo").cloned().expect("watching the Mevo");
        assert!(flag.load(Ordering::Relaxed));
        w.handle(
            &[Transition::Back {
                id: "mevo".into(),
                after: Duration::from_secs(5),
                restarts: 1,
            }],
            &config,
        );
        assert!(!flag.load(Ordering::Relaxed), "back stops the pinging");
        assert!(w.down.is_empty());
        w.handle(
            &[Transition::Down {
                id: "ipcam".into(),
                reason: "no new frames".into(),
            }],
            &config,
        );
        assert!(
            w.down.contains_key("ipcam"),
            "an RTSP camera is watched too"
        );
        w.handle(
            &[Transition::Back {
                id: "ipcam".into(),
                after: Duration::from_secs(5),
                restarts: 1,
            }],
            &config,
        );
    }
}
