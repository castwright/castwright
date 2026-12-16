// SPDX-License-Identifier: AGPL-3.0-or-later
//! An SRT camera whose encoder has hung says it needs a power cycle (castwright/castwright#508).
//!
//! A hung Mevo stays on the network and accepts every SRT handshake, but sends nothing, and only
//! a power cycle brings it back (#507). Each try ends in the SRT unit's "connected, but no video",
//! and between tries the reason changes with every redial, so nothing tells the operator what to
//! do. Once every try for [`STUCK_AFTER`] has connected without video, the reason says so, and
//! the engine logs it once. A live frame, or any other way of failing, starts the count again.

use std::time::{Duration, Instant};

use castwright_core::model::{CameraKind, Source, SourceKind};
use castwright_core::unit::{Unit, UnitHealth};
use tracing::warn;

/// How long a camera has to keep connecting without video before it's called stuck: what the
/// OBS-era `mevo-watch` waited before it said "needs a power cycle".
pub const STUCK_AFTER: Duration = Duration::from_secs(60);

/// How the SRT unit's reason starts when the handshake is up but no video comes.
const NO_VIDEO: &str = "connected, but no video";

/// `unit`, saying its camera needs a power cycle once it's stuck. Only network cameras (SRT and
/// RTSP sources) are wrapped.
pub fn explained(source: &Source, unit: Box<dyn Unit>) -> Box<dyn Unit> {
    with_wait(source, unit, STUCK_AFTER)
}

pub fn with_wait(source: &Source, unit: Box<dyn Unit>, after: Duration) -> Box<dyn Unit> {
    let camera = match &source.kind {
        SourceKind::Srt {
            camera: Some(CameraKind::Mevo),
            ..
        } => "the Mevo",
        SourceKind::Srt { .. } | SourceKind::Rtsp { .. } => "the camera",
        _ => return unit,
    };
    Box::new(Stuck {
        inner: unit,
        id: source.id.to_string(),
        camera,
        after,
        since: None,
        tries: 0,
        counted: false,
        warned: false,
    })
}

struct Stuck {
    inner: Box<dyn Unit>,
    id: String,
    camera: &'static str,
    after: Duration,
    /// The first try of this run that connected without video.
    since: Option<Instant>,
    /// Tries in a row that connected without video.
    tries: u32,
    /// This try is in `tries` already.
    counted: bool,
    warned: bool,
}

impl Stuck {
    fn reset(&mut self) {
        self.since = None;
        self.tries = 0;
        self.warned = false;
    }

    fn failed(&mut self, reason: String) -> String {
        if !reason.starts_with(NO_VIDEO) {
            self.reset();
            return reason;
        }
        if !self.counted {
            self.counted = true;
            self.tries += 1;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        let gone = since.elapsed();
        if self.tries < 2 || gone < self.after {
            return reason;
        }
        let why = stuck(self.camera, self.tries, gone);
        if !self.warned {
            self.warned = true;
            warn!(source = %self.id, tries = self.tries, "{why}");
        }
        why
    }
}

/// What a stuck camera's source says.
fn stuck(camera: &str, tries: u32, gone: Duration) -> String {
    let mins = gone.as_secs() / 60;
    let over = if mins >= 1 {
        format!("{mins} min")
    } else {
        format!("{} s", gone.as_secs())
    };
    format!(
        "connected {tries} times over {over} but sent no video: {camera} looks stuck — power-cycle it"
    )
}

impl Unit for Stuck {
    fn start(&mut self) -> Result<(), String> {
        self.counted = false;
        self.inner.start()
    }
    fn stop(&mut self) {
        self.inner.stop();
    }
    fn health(&mut self) -> UnitHealth {
        match self.inner.health() {
            UnitHealth::Failed(r) => UnitHealth::Failed(self.failed(r)),
            h @ UnitHealth::Live { .. } => {
                self.reset();
                h
            }
            h => h,
        }
    }
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        self.inner.metrics()
    }
    fn labels(&self) -> Vec<(&'static str, String)> {
        self.inner.labels()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// A unit whose health is whatever the test last set.
    struct Fake(Arc<Mutex<UnitHealth>>);
    impl Unit for Fake {
        fn start(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn stop(&mut self) {}
        fn health(&mut self) -> UnitHealth {
            self.0.lock().unwrap().clone()
        }
    }

    fn mevo() -> Source {
        toml::from_str(
            "id = \"mevo-srt\"\nname = \"Mevo\"\nkind = \"srt\"\nuri = \"srt://mevo.local:4201\"\ncamera = \"mevo\"\n",
        )
        .unwrap()
    }

    const NO: &str = "connected, but no video from mevo.local for 5 s";

    fn reason(h: UnitHealth) -> String {
        match h {
            UnitHealth::Failed(r) => r,
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    /// One redial: start, stall, then the SRT unit's "connected, but no video".
    fn try_once(u: &mut Box<dyn Unit>, h: &Arc<Mutex<UnitHealth>>, fail: &str) -> String {
        u.start().unwrap();
        *h.lock().unwrap() = UnitHealth::Stalled;
        assert_eq!(u.health(), UnitHealth::Stalled);
        *h.lock().unwrap() = UnitHealth::Failed(fail.into());
        let r = reason(u.health());
        // The supervisor may read it more than once before it stops the unit.
        assert_eq!(reason(u.health()), r);
        u.stop();
        r
    }

    #[test]
    fn a_camera_that_keeps_connecting_without_video_needs_a_power_cycle() {
        let h = Arc::new(Mutex::new(UnitHealth::Starting));
        let mut u = with_wait(&mevo(), Box::new(Fake(h.clone())), Duration::ZERO);
        assert_eq!(try_once(&mut u, &h, NO), NO, "one try is only a drop-out");
        let r = try_once(&mut u, &h, NO);
        assert!(r.starts_with("connected 2 times over"), "{r}");
        assert!(r.ends_with("the Mevo looks stuck — power-cycle it"), "{r}");
        assert!(
            try_once(&mut u, &h, NO).starts_with("connected 3 times"),
            "each redial counts once"
        );
    }

    #[test]
    fn video_or_another_failure_starts_the_count_again() {
        let h = Arc::new(Mutex::new(UnitHealth::Starting));
        let mut u = with_wait(&mevo(), Box::new(Fake(h.clone())), Duration::ZERO);
        try_once(&mut u, &h, NO);
        *h.lock().unwrap() = UnitHealth::Live { fps: Some(30.0) };
        assert!(matches!(u.health(), UnitHealth::Live { .. }));
        assert_eq!(try_once(&mut u, &h, NO), NO);

        let unreachable = "mevo.local is unreachable: nothing answers on the network";
        assert_eq!(try_once(&mut u, &h, unreachable), unreachable);
        assert_eq!(try_once(&mut u, &h, NO), NO, "off the network isn't stuck");
    }

    #[test]
    fn it_waits_before_calling_it_stuck() {
        let h = Arc::new(Mutex::new(UnitHealth::Starting));
        let mut u = with_wait(&mevo(), Box::new(Fake(h.clone())), STUCK_AFTER);
        for _ in 0..5 {
            assert_eq!(try_once(&mut u, &h, NO), NO);
        }
    }

    #[test]
    fn other_cameras_and_sources() {
        let mut plain = mevo();
        if let SourceKind::Srt { camera, .. } = &mut plain.kind {
            *camera = None;
        }
        let h = Arc::new(Mutex::new(UnitHealth::Starting));
        let mut u = with_wait(&plain, Box::new(Fake(h.clone())), Duration::ZERO);
        try_once(&mut u, &h, NO);
        assert!(try_once(&mut u, &h, NO).ends_with("the camera looks stuck — power-cycle it"));

        let pixy: Source = toml::from_str(
            "id = \"pixy\"\nname = \"PIXY\"\nkind = \"v4l2\"\ndevice = \"/dev/video0\"\n",
        )
        .unwrap();
        let mut u = with_wait(&pixy, Box::new(Fake(h.clone())), Duration::ZERO);
        try_once(&mut u, &h, NO);
        assert_eq!(
            try_once(&mut u, &h, NO),
            NO,
            "only network cameras are wrapped"
        );

        // An RTSP camera says the same "connected, but no video" (#540).
        let ipcam: Source = toml::from_str(
            "id = \"ipcam\"\nname = \"Overhead\"\nkind = \"rtsp\"\nuri = \"rtsp://192.0.2.64/x\"\n",
        )
        .unwrap();
        let mut u = with_wait(&ipcam, Box::new(Fake(h.clone())), Duration::ZERO);
        try_once(&mut u, &h, NO);
        assert!(try_once(&mut u, &h, NO).ends_with("the camera looks stuck — power-cycle it"));
    }

    #[test]
    fn the_wait_reads_in_minutes() {
        assert_eq!(
            stuck("the Mevo", 9, Duration::from_secs(125)),
            "connected 9 times over 2 min but sent no video: the Mevo looks stuck — power-cycle it"
        );
        assert!(stuck("the Mevo", 2, Duration::from_secs(40)).contains("over 40 s"));
    }
}
