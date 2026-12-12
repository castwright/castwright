// SPDX-License-Identifier: AGPL-3.0-or-later
//! Camera controls on the running engine (castwright/castwright#439): the API's
//! `/sources/{id}/controls`, saved values applied each time a camera starts, and a
//! controls-only edit applied to the running camera instead of a restart.
//!
//! Applying saved values never fails a source: a camera that came back as another model, or
//! one that's slow to answer, still streams, and what didn't take is logged.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use castwright_core::device_controls::{Applied, Control};
use castwright_core::model::{CameraKind, Source, SourceKind};
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::v4l2_controls::{self, Controls};
use castwright_mevo::Mevo;
use tracing::{info, warn};

/// Where a source's controls are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Device<'a> {
    /// A V4L2 device path.
    V4l2(&'a str),
    /// A Mevo's host, from its stream's `uri` (castwright/castwright#444).
    Mevo(&'a str),
}

fn device(source: &Source) -> Result<Device<'_>, String> {
    match &source.kind {
        SourceKind::V4l2 { device, .. } => Ok(Device::V4l2(device)),
        SourceKind::Srt {
            uri,
            camera: Some(CameraKind::Mevo),
            ..
        } => castwright_mevo::host_of_uri(uri)
            .map(Device::Mevo)
            .ok_or_else(|| format!("source `{}`: no host in its uri `{uri}`", source.id)),
        _ => Err(format!("source `{}` has no camera controls", source.id)),
    }
}

/// The ways the engine reaches cameras.
pub struct Cameras {
    ctl: Arc<dyn Controls>,
    /// `None`: the engine's, once [`start_mevo`] has run (looked up when used, so a source
    /// wrapped before it still reaches its Mevo).
    mevo: Option<Arc<Mevo>>,
    /// Tests: no Mevo at all.
    no_mevo: bool,
}

impl Cameras {
    /// The kernel's V4L2 controls (or `v4l2-ctl`), and the engine's Mevos.
    pub fn new() -> Self {
        Self {
            ctl: v4l2_controls::default_controls(),
            mevo: None,
            no_mevo: false,
        }
    }

    pub fn with(ctl: Arc<dyn Controls>, mevo: Option<Arc<Mevo>>) -> Self {
        Self {
            ctl,
            no_mevo: mevo.is_none(),
            mevo,
        }
    }

    fn mevo(&self) -> Result<&Mevo, String> {
        let m = match &self.mevo {
            Some(m) => Some(m),
            None if self.no_mevo => None,
            None => MEVO.get(),
        };
        m.map(|m| &**m)
            .ok_or_else(|| "this engine wasn't started with Mevo support".to_string())
    }

    fn list_device(&self, d: Device<'_>) -> Result<Vec<Control>, String> {
        match d {
            Device::V4l2(dev) => v4l2_controls::list(&*self.ctl, dev),
            Device::Mevo(host) => self.mevo()?.list(host),
        }
    }

    fn apply_device(
        &self,
        d: Device<'_>,
        values: &BTreeMap<String, i64>,
        strict: bool,
    ) -> Result<Applied, String> {
        match d {
            Device::V4l2(dev) => v4l2_controls::apply(&*self.ctl, dev, values, strict),
            Device::Mevo(host) => self.mevo()?.set(host, values, strict),
        }
    }

    /// Applies `source`'s saved controls to its camera, logging what didn't take. For each
    /// start.
    pub fn retune(&self, source: &Source) {
        let Some(values) = source.kind.controls() else {
            return;
        };
        self.apply_logged(source, values);
    }

    /// A controls-only edit from `before` to `after`: the saved values go on, and a control
    /// no longer saved (an undo of its first change) goes back to the camera's default.
    pub fn retune_change(&self, before: &Source, after: &Source) {
        let (Ok(d), Some(old), Some(new)) =
            (device(after), before.kind.controls(), after.kind.controls())
        else {
            return;
        };
        let mut values = new.clone();
        let dropped: Vec<&String> = old.keys().filter(|k| !new.contains_key(*k)).collect();
        if !dropped.is_empty() {
            match self.list_device(d) {
                Ok(controls) => {
                    for id in dropped {
                        if let Some(v) = controls
                            .iter()
                            .find(|c| &c.id == id)
                            .and_then(|c| c.default)
                        {
                            values.insert(id.clone(), v);
                        }
                    }
                }
                Err(e) => warn!(source = %after.id, "camera controls: {e}"),
            }
        }
        self.apply_logged(after, &values);
    }

    fn apply_logged(&self, source: &Source, values: &BTreeMap<String, i64>) {
        let Ok(d) = device(source) else {
            return;
        };
        if values.is_empty() {
            return;
        }
        match self.apply_device(d, values, false) {
            Ok(a) => {
                for s in &a.skipped {
                    warn!(source = %source.id, control = %s.id, "camera control not applied: {}", s.reason);
                }
                info!(
                    source = %source.id,
                    applied = values.len() - a.skipped.len(),
                    skipped = a.skipped.len(),
                    "camera controls applied"
                );
            }
            Err(e) => warn!(source = %source.id, "camera controls not applied: {e}"),
        }
    }
}

impl Default for Cameras {
    fn default() -> Self {
        Self::new()
    }
}

impl castwright_api::device_controls::DeviceControls for Cameras {
    fn list(&self, source: &Source) -> Result<Vec<Control>, String> {
        self.list_device(device(source)?)
    }

    fn set(&self, source: &Source, values: &BTreeMap<String, i64>) -> Result<Applied, String> {
        let a = self.apply_device(device(source)?, values, true)?;
        info!(source = %source.id, set = values.len(), skipped = a.skipped.len(), "camera controls set");
        Ok(a)
    }
}

static MEVO: OnceLock<Arc<Mevo>> = OnceLock::new();

/// Starts watching for Mevos' announcements: each change of a camera's battery, Wi-Fi signal,
/// streaming or held state is logged, beside the sources' dropouts (#436). Call once, before
/// [`Cameras::new`].
pub fn start_mevo() {
    use castwright_mevo::status::Watcher;
    let w = match Watcher::start(Box::new(|now, before| {
        let summary = now.summary();
        if before.map(|b| b.summary()) != Some(summary.clone()) {
            info!(camera = %now.instance, status = %summary, "mevo status");
        }
    })) {
        Ok(w) => w,
        Err(e) => {
            warn!("Mevo status off: {e}");
            Watcher::none()
        }
    };
    let _ = MEVO.set(Arc::new(Mevo::new(Arc::new(w))));
}

/// The Mevo at `host`'s last announcement, for a drop-out report (castwright#457).
pub fn mevo_last_heard(
    host: &str,
) -> Option<(
    castwright_mevo::status::Status,
    Option<castwright_mevo::status::Heard>,
)> {
    MEVO.get()?.status.last_heard(host)
}

/// `unit`, applying `source`'s saved controls each time it starts (a replug restarts it).
/// Sources without saved controls are returned as they are.
pub fn with_controls(source: &Source, unit: Box<dyn Unit>) -> Box<dyn Unit> {
    with_cameras(source, unit, Arc::new(Cameras::new()))
}

pub fn with_cameras(source: &Source, unit: Box<dyn Unit>, cameras: Arc<Cameras>) -> Box<dyn Unit> {
    if source.kind.controls().is_none_or(BTreeMap::is_empty) {
        return unit;
    }
    Box::new(WithControls {
        inner: unit,
        source: source.clone(),
        cameras,
    })
}

struct WithControls {
    inner: Box<dyn Unit>,
    source: Source,
    cameras: Arc<Cameras>,
}

impl Unit for WithControls {
    fn start(&mut self) -> Result<(), String> {
        self.inner.start()?;
        match device(&self.source) {
            // A network camera may be slow to answer, or still waking: never hold up the start.
            Ok(Device::Mevo(_)) => {
                let (cameras, source) = (self.cameras.clone(), self.source.clone());
                let _ = std::thread::Builder::new()
                    .name("camera-controls".into())
                    .spawn(move || cameras.retune(&source));
            }
            _ => self.cameras.retune(&self.source),
        }
        Ok(())
    }
    fn stop(&mut self) {
        self.inner.stop();
    }
    fn health(&mut self) -> UnitHealth {
        self.inner.health()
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
    use std::sync::Mutex;

    use castwright_media::v4l2_controls::Ctl;

    use super::*;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    impl Ctl for Recorder {
        fn run(&self, args: &[String]) -> Result<String, String> {
            self.0.lock().unwrap().push(args.join(" "));
            Ok("User Controls\n\
                brightness 0x00980900 (int) : min=0 max=255 step=1 default=128 value=128\n"
                .into())
        }
    }

    struct Fails;
    impl Unit for Fails {
        fn start(&mut self) -> Result<(), String> {
            Err("no such device".into())
        }
        fn stop(&mut self) {}
        fn health(&mut self) -> UnitHealth {
            UnitHealth::Starting
        }
    }

    struct Starts;
    impl Unit for Starts {
        fn start(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn stop(&mut self) {}
        fn health(&mut self) -> UnitHealth {
            UnitHealth::Starting
        }
    }

    fn cams(rec: &Arc<Recorder>) -> Arc<Cameras> {
        Arc::new(Cameras::with(rec.clone(), None))
    }

    #[test]
    fn a_mevo_is_reached_at_its_streams_host() {
        let s: Source = toml::from_str(
            "id = \"mevo\"\nname = \"Mevo\"\nkind = \"srt\"\nuri = \"srt://192.168.7.33:4201?latency=150\"\ncamera = \"mevo\"\n",
        )
        .unwrap();
        assert_eq!(device(&s), Ok(Device::Mevo("192.168.7.33")));
        let plain: Source = toml::from_str(
            "id = \"relay\"\nname = \"Relay\"\nkind = \"srt\"\nuri = \"srt://192.168.7.33:4201\"\n",
        )
        .unwrap();
        assert!(
            device(&plain).is_err(),
            "an SRT stream without `camera` has no controls"
        );
        assert!(plain.kind.controls().is_none());
        let e = Cameras::with(Arc::new(Recorder::default()), None)
            .list_device(Device::Mevo("192.168.7.33"));
        assert!(e.unwrap_err().contains("Mevo support"));
    }

    fn pixy(controls: &[(&str, i64)]) -> Source {
        let mut s: Source = toml::from_str(
            "id = \"pixy\"\nname = \"PIXY\"\nkind = \"v4l2\"\ndevice = \"/dev/video0\"\n",
        )
        .unwrap();
        if let SourceKind::V4l2 { controls: c, .. } = &mut s.kind {
            c.extend(controls.iter().map(|(k, v)| (k.to_string(), *v)));
        }
        s
    }

    #[test]
    fn saved_controls_go_on_after_each_start() {
        let rec = Arc::new(Recorder::default());
        let mut unit = with_cameras(&pixy(&[("brightness", 140)]), Box::new(Starts), cams(&rec));
        unit.start().unwrap();
        unit.start().unwrap();
        let sets = rec
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("--set-ctrl=brightness=140"))
            .count();
        assert_eq!(sets, 2);
    }

    #[test]
    fn a_failed_start_applies_nothing_and_a_bad_value_fails_nothing() {
        let rec = Arc::new(Recorder::default());
        let mut unit = with_cameras(&pixy(&[("iris", 3)]), Box::new(Fails), cams(&rec));
        assert!(unit.start().is_err());
        assert!(rec.0.lock().unwrap().is_empty());

        let mut unit = with_cameras(&pixy(&[("iris", 3)]), Box::new(Starts), cams(&rec));
        unit.start().unwrap();
        assert!(!rec.0.lock().unwrap().iter().any(|c| c.contains("--set")));
    }

    #[test]
    fn undoing_a_first_change_puts_the_default_back() {
        let rec = Arc::new(Recorder::default());
        cams(&rec).retune_change(&pixy(&[("brightness", 140)]), &pixy(&[]));
        assert!(
            rec.0
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.contains("--set-ctrl=brightness=128")),
            "{:?}",
            rec.0.lock().unwrap()
        );
    }

    #[test]
    fn a_source_without_saved_controls_isnt_wrapped() {
        let rec = Arc::new(Recorder::default());
        let mut unit = with_cameras(&pixy(&[]), Box::new(Starts), cams(&rec));
        unit.start().unwrap();
        assert!(rec.0.lock().unwrap().is_empty());
    }
}
