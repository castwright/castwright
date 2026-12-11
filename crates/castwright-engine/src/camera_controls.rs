// SPDX-License-Identifier: AGPL-3.0-or-later
//! Camera controls on the running engine (castwright/castwright#439): the API's
//! `/sources/{id}/controls`, saved values applied each time a camera starts, and a
//! controls-only edit applied to the running camera instead of a restart.
//!
//! Applying saved values never fails a source: a camera that came back as another model, or
//! one that's slow to answer, still streams, and what didn't take is logged.

use std::collections::BTreeMap;
use std::sync::Arc;

use castwright_core::device_controls::{Applied, Control};
use castwright_core::model::{Source, SourceKind};
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::v4l2_controls::{self, Ctl, V4l2Ctl};
use tracing::{info, warn};

/// The API's view of the engine's cameras.
pub struct Cameras {
    ctl: Arc<dyn Ctl>,
}

impl Cameras {
    pub fn new() -> Self {
        Self::with_ctl(Arc::new(V4l2Ctl))
    }

    pub fn with_ctl(ctl: Arc<dyn Ctl>) -> Self {
        Self { ctl }
    }
}

impl Default for Cameras {
    fn default() -> Self {
        Self::new()
    }
}

fn device(source: &Source) -> Result<&str, String> {
    match &source.kind {
        SourceKind::V4l2 { device, .. } => Ok(device),
        _ => Err(format!("source `{}` has no camera controls", source.id)),
    }
}

impl castwright_api::device_controls::DeviceControls for Cameras {
    fn list(&self, source: &Source) -> Result<Vec<Control>, String> {
        v4l2_controls::list(&*self.ctl, device(source)?)
    }

    fn set(&self, source: &Source, values: &BTreeMap<String, i64>) -> Result<Applied, String> {
        let a = v4l2_controls::apply(&*self.ctl, device(source)?, values, true)?;
        info!(source = %source.id, set = values.len(), skipped = a.skipped.len(), "camera controls set");
        Ok(a)
    }
}

/// Applies `source`'s saved controls to its camera, logging what didn't take. For each
/// start.
pub fn retune(ctl: &dyn Ctl, source: &Source) {
    let Some(values) = source.kind.controls() else {
        return;
    };
    apply_logged(ctl, source, values);
}

/// A controls-only edit from `before` to `after`: the saved values go on, and a control no
/// longer saved (an undo of its first change) goes back to the camera's default.
pub fn retune_change(ctl: &dyn Ctl, before: &Source, after: &Source) {
    let (Ok(device), Some(old), Some(new)) =
        (device(after), before.kind.controls(), after.kind.controls())
    else {
        return;
    };
    let mut values = new.clone();
    let dropped: Vec<&String> = old.keys().filter(|k| !new.contains_key(*k)).collect();
    if !dropped.is_empty() {
        match v4l2_controls::list(ctl, device) {
            Ok(controls) => {
                for id in dropped {
                    if let Some(d) = controls
                        .iter()
                        .find(|c| &c.id == id)
                        .and_then(|c| c.default)
                    {
                        values.insert(id.clone(), d);
                    }
                }
            }
            Err(e) => warn!(source = %after.id, "camera controls: {e}"),
        }
    }
    apply_logged(ctl, after, &values);
}

fn apply_logged(ctl: &dyn Ctl, source: &Source, values: &BTreeMap<String, i64>) {
    let Ok(device) = device(source) else {
        return;
    };
    if values.is_empty() {
        return;
    }
    match v4l2_controls::apply(ctl, device, values, false) {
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

/// `unit`, applying `source`'s saved controls each time it starts (a replug restarts it).
/// Sources without saved controls are returned as they are.
pub fn with_controls(source: &Source, unit: Box<dyn Unit>) -> Box<dyn Unit> {
    with_controls_ctl(source, unit, Arc::new(V4l2Ctl))
}

pub fn with_controls_ctl(source: &Source, unit: Box<dyn Unit>, ctl: Arc<dyn Ctl>) -> Box<dyn Unit> {
    if source.kind.controls().is_none_or(BTreeMap::is_empty) {
        return unit;
    }
    Box::new(WithControls {
        inner: unit,
        source: source.clone(),
        ctl,
    })
}

struct WithControls {
    inner: Box<dyn Unit>,
    source: Source,
    ctl: Arc<dyn Ctl>,
}

impl Unit for WithControls {
    fn start(&mut self) -> Result<(), String> {
        self.inner.start()?;
        retune(&*self.ctl, &self.source);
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
        let mut unit =
            with_controls_ctl(&pixy(&[("brightness", 140)]), Box::new(Starts), rec.clone());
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
        let mut unit = with_controls_ctl(&pixy(&[("iris", 3)]), Box::new(Fails), rec.clone());
        assert!(unit.start().is_err());
        assert!(rec.0.lock().unwrap().is_empty());

        let mut unit = with_controls_ctl(&pixy(&[("iris", 3)]), Box::new(Starts), rec.clone());
        unit.start().unwrap();
        assert!(!rec.0.lock().unwrap().iter().any(|c| c.contains("--set")));
    }

    #[test]
    fn undoing_a_first_change_puts_the_default_back() {
        let rec = Recorder::default();
        retune_change(&rec, &pixy(&[("brightness", 140)]), &pixy(&[]));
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
        let mut unit = with_controls_ctl(&pixy(&[]), Box::new(Starts), rec.clone());
        unit.start().unwrap();
        assert!(rec.0.lock().unwrap().is_empty());
    }
}
