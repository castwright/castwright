// SPDX-License-Identifier: AGPL-3.0-or-later
//! An SRT caller source that says why it's offline. `srtsrc` reports nothing when it can't
//! connect: it waits, and the source just stalls. So when it stalls this unit looks closer:
//!
//! - **Connected, no media:** the SRT handshake is up (`srtsrc`'s stats carry a negotiated
//!   latency) but no video has arrived for a while.
//! - **Host up, nothing listening:** not connected, but the host answers a ping. For a network
//!   camera this usually means its SRT stream isn't started.
//! - **Host unreachable:** not connected, and nothing answers.
//!
//! The ping runs once per start, on a thread of its own, so `health` never waits on it.

use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::prelude::*;

use crate::frames::Mailbox;
use crate::pipeline::PipelineUnit;

/// The `srtsrc` element's name in a source pipeline.
pub const SRT_ELEMENT: &str = "cw-srt";

/// How long a connected source may go without video before it's called offline.
const CONNECTED_GRACE: Duration = Duration::from_secs(5);

/// The host and port of an SRT uri (`srt://host:port?…`). `None` for a listener (no host).
pub fn host_port(uri: &str) -> Option<(String, u16)> {
    let rest = uri.strip_prefix("srt://")?;
    let authority = rest.split(['?', '/']).next()?;
    let (host, port) = authority.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), port.parse().ok()?))
}

/// What a stalled SRT caller is told, from what's known about it.
pub fn diagnose(
    connected: bool,
    reachable: Option<bool>,
    stalled_for: Duration,
    host: &str,
    port: u16,
) -> UnitHealth {
    match (connected, reachable) {
        (true, _) if stalled_for >= CONNECTED_GRACE => UnitHealth::Failed(format!(
            "connected, but no video from {host} for {} s",
            stalled_for.as_secs()
        )),
        (true, _) => UnitHealth::Stalled,
        (false, Some(true)) => UnitHealth::Failed(format!(
            "{host} answers, but nothing is streaming on SRT port {port}: is the camera's \
             SRT stream started?"
        )),
        (false, Some(false)) => UnitHealth::Failed(format!(
            "{host} is unreachable: nothing answers on the network"
        )),
        // Still pinging, or ping isn't available: no more to say than "stalled".
        (false, None) => UnitHealth::Stalled,
    }
}

/// Ping `host` once. `None` when there's no answer either way (ping missing or not allowed).
fn ping(host: &str) -> Option<bool> {
    let status = Command::new("ping")
        .args(["-c", "1", "-W", "1", "-n", host])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    // 0: a reply. 1: no reply. Anything else: ping itself failed.
    match status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

pub struct SrtUnit {
    inner: PipelineUnit,
    host: String,
    port: u16,
    probe: Option<Receiver<Option<bool>>>,
    probed: bool,
    reachable: Option<bool>,
    stalled_since: Option<Instant>,
}

impl SrtUnit {
    /// `inner` runs a pipeline whose `srtsrc` is named [`SRT_ELEMENT`].
    pub fn new(inner: PipelineUnit, host: String, port: u16) -> Self {
        Self {
            inner,
            host,
            port,
            probe: None,
            probed: false,
            reachable: None,
            stalled_since: None,
        }
    }

    pub fn mailbox(&self) -> Mailbox {
        self.inner.mailbox()
    }

    /// Whether the SRT handshake is up: a connected caller's stats carry the negotiated
    /// latency; an unconnected one's only a zero byte count.
    fn connected(&self) -> bool {
        self.inner
            .element(SRT_ELEMENT)
            .and_then(|e| e.property::<Option<gst::Structure>>("stats"))
            .is_some_and(|s| s.has_field("negotiated-latency-ms"))
    }

    /// Whether the host answers a ping: asked once per start, answered by a later call.
    fn reachable(&mut self) -> Option<bool> {
        if let Some(rx) = &self.probe {
            match rx.try_recv() {
                Ok(r) => {
                    self.reachable = r;
                    self.probe = None;
                }
                Err(TryRecvError::Disconnected) => self.probe = None,
                Err(TryRecvError::Empty) => {}
            }
        } else if !self.probed {
            self.probed = true;
            let (tx, rx) = mpsc::channel();
            let host = self.host.clone();
            let _ = std::thread::Builder::new()
                .name("srt ping".into())
                .spawn(move || {
                    let _ = tx.send(ping(&host));
                });
            self.probe = Some(rx);
        }
        self.reachable
    }
}

impl Unit for SrtUnit {
    fn start(&mut self) -> Result<(), String> {
        self.probe = None;
        self.probed = false;
        self.reachable = None;
        self.stalled_since = None;
        self.inner.start()
    }

    fn stop(&mut self) {
        self.inner.stop();
    }

    fn health(&mut self) -> UnitHealth {
        let health = self.inner.health();
        if health != UnitHealth::Stalled {
            self.stalled_since = None;
            return health;
        }
        let since = *self.stalled_since.get_or_insert_with(Instant::now);
        let connected = self.connected();
        let reachable = if connected { None } else { self.reachable() };
        diagnose(connected, reachable, since.elapsed(), &self.host, self.port)
    }

    fn metrics(&self) -> Vec<(&'static str, f64)> {
        self.inner.metrics()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_port_come_from_the_uri() {
        assert_eq!(
            host_port("srt://192.168.7.33:4201"),
            Some(("192.168.7.33".into(), 4201))
        );
        assert_eq!(
            host_port("srt://mevo.lan:4201?streamid=x&latency=200"),
            Some(("mevo.lan".into(), 4201))
        );
        assert_eq!(
            host_port("srt://[fd00::33]:4201"),
            Some(("fd00::33".into(), 4201))
        );
        assert_eq!(
            host_port("srt://:4201"),
            None,
            "a listener has no host to check"
        );
        assert_eq!(host_port("udp://127.0.0.1:5000"), None);
        assert_eq!(host_port("srt://h"), None);
    }

    fn reason(h: UnitHealth) -> String {
        match h {
            UnitHealth::Failed(r) => r,
            other => panic!("expected offline, got {other:?}"),
        }
    }

    #[test]
    fn each_way_of_being_offline_says_so() {
        let (h, p) = ("192.0.2.33", 4201);
        assert_eq!(
            reason(diagnose(false, Some(false), Duration::ZERO, h, p)),
            "192.0.2.33 is unreachable: nothing answers on the network"
        );
        let up = reason(diagnose(false, Some(true), Duration::ZERO, h, p));
        assert!(up.starts_with("192.0.2.33 answers, but nothing is streaming on SRT port 4201"));
        assert!(
            !up.contains(" ("),
            "the control page shows the text before any \" (\""
        );
        assert_eq!(
            reason(diagnose(true, None, Duration::from_secs(6), h, p)),
            "connected, but no video from 192.0.2.33 for 6 s"
        );
    }

    #[test]
    fn a_brief_gap_on_a_live_connection_is_only_a_stall() {
        assert_eq!(
            diagnose(true, None, Duration::from_secs(2), "h", 1),
            UnitHealth::Stalled
        );
    }

    #[test]
    fn with_no_answer_yet_it_stays_stalled() {
        assert_eq!(
            diagnose(false, None, Duration::from_secs(30), "h", 1),
            UnitHealth::Stalled
        );
    }

    #[test]
    fn a_caller_with_nobody_listening_isnt_connected() {
        gst::init().unwrap();
        if gst::ElementFactory::find("srtsrc").is_none() {
            eprintln!("skipping: this machine has no srtsrc");
            return;
        }
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let desc = format!(
            "srtsrc name={SRT_ELEMENT} uri=\"srt://127.0.0.1:{port}?mode=caller\" \
             ! identity name=cw-tap ! fakesink"
        );
        let mut u = SrtUnit::new(
            PipelineUnit::new(desc, Duration::from_millis(300)),
            "127.0.0.1".into(),
            port,
        );
        u.start().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(!u.connected());
        // Stalled, and then the ping says why (when this machine allows ping at all).
        let t0 = Instant::now();
        let h = loop {
            let h = u.health();
            if h != UnitHealth::Stalled || t0.elapsed() > Duration::from_secs(3) {
                break h;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        match h {
            UnitHealth::Stalled => {} // ping unavailable here
            h => assert!(
                reason(h).starts_with("127.0.0.1 answers"),
                "loopback answers"
            ),
        }
        u.stop();
    }
}
