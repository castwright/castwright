// SPDX-License-Identifier: AGPL-3.0-or-later
//! A V4L2 camera's controls (castwright/castwright#439).
//!
//! Two ways in, behind [`Controls`]: the kernel's own ioctls ([`crate::v4l2_native`], Linux;
//! the default there), and `v4l2-ctl` ([`V4l2Ctl`]; `CASTWRIGHT_V4L2_CTL=1`, or where the
//! native one can't run). Both name controls the same way, so saved values carry over. A
//! camera may hold controls open while `v4l2src` streams from it; V4L2 lets another open set
//! them.
//!
//! Setting goes in two passes: modes first (auto exposure, auto white balance), then a fresh
//! read, then the values those modes leave active. Each value is read back after, since a
//! camera can take a write and keep its own value.

use std::collections::BTreeMap;
use std::process::Command;

use castwright_core::device_controls::{self, Control};
pub use castwright_core::device_controls::{Applied, Skipped};

/// Runs `v4l2-ctl` with `args` and returns what it printed. A trait so tests can stand in a
/// camera.
pub trait Ctl: Send + Sync {
    fn run(&self, args: &[String]) -> Result<String, String>;
}

/// The real `v4l2-ctl` on `$PATH`.
pub struct V4l2Ctl;

impl Ctl for V4l2Ctl {
    fn run(&self, args: &[String]) -> Result<String, String> {
        let out = Command::new("v4l2-ctl").args(args).output().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "v4l2-ctl isn't installed (it's in v4l-utils)".to_string()
            } else {
                format!("v4l2-ctl: {e}")
            }
        })?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() {
            return Err(format!("v4l2-ctl: {}", stderr.trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// A camera's controls: read them all, set some.
pub trait Controls: Send + Sync {
    /// Every control and its value now.
    fn list(&self, device: &str) -> Result<Vec<Control>, String>;
    /// Sets `values` in order.
    fn set(&self, device: &str, values: &[(String, i64)]) -> Result<(), String>;
}

/// Anything that runs `v4l2-ctl` reads and sets through it.
impl<T: Ctl + ?Sized> Controls for T {
    fn list(&self, device: &str) -> Result<Vec<Control>, String> {
        let text = self.run(&["-d".into(), device.into(), "--list-ctrls-menus".into()])?;
        Ok(device_controls::parse_v4l2_ctl(&text))
    }

    fn set(&self, device: &str, values: &[(String, i64)]) -> Result<(), String> {
        if values.is_empty() {
            return Ok(());
        }
        let list = values
            .iter()
            .map(|(id, v)| format!("{id}={v}"))
            .collect::<Vec<_>>()
            .join(",");
        self.run(&["-d".into(), device.into(), format!("--set-ctrl={list}")])
            .map(|_| ())
    }
}

/// The way in for this build: the kernel's ioctls on Linux, unless `CASTWRIGHT_V4L2_CTL=1`
/// asks for `v4l2-ctl`; `v4l2-ctl` elsewhere.
pub fn default_controls() -> std::sync::Arc<dyn Controls> {
    #[cfg(target_os = "linux")]
    if std::env::var_os("CASTWRIGHT_V4L2_CTL").is_none_or(|v| v != "1") {
        // The kernel's controls, and a PIXY's smart ones beside them (#447).
        return std::sync::Arc::new(crate::pixy_hid::WithSmart(crate::v4l2_native::Native));
    }
    std::sync::Arc::new(V4l2Ctl)
}

/// The device's controls and their values now.
pub fn list(c: &dyn Controls, device: &str) -> Result<Vec<Control>, String> {
    c.list(device)
}

/// Sets `values` on `device`.
///
/// `strict` (a person's change): every value must name a control and be one it takes, or
/// nothing is set. Otherwise (saved values on start) the ones that don't fit this camera are
/// skipped, so a camera swapped for another model still gets the rest.
pub fn apply(
    ctl: &dyn Controls,
    device: &str,
    values: &BTreeMap<String, i64>,
    strict: bool,
) -> Result<Applied, String> {
    let before = list(ctl, device)?;
    let mut skipped = Vec::new();
    let mut fit = BTreeMap::new();
    for (id, v) in values {
        let one = BTreeMap::from([(id.clone(), *v)]);
        match device_controls::check(&before, &one) {
            Ok(()) => {
                fit.insert(id.clone(), *v);
            }
            Err(e) if strict => return Err(e),
            Err(reason) => skipped.push(Skipped {
                id: id.clone(),
                reason,
            }),
        }
    }
    let (modes, rest) = device_controls::split_modes(&before, &fit);
    ctl.set(device, &modes)?;
    let mid = if modes.is_empty() {
        before
    } else {
        list(ctl, device)?
    };
    let (active, inactive): (Vec<_>, Vec<_>) = rest.into_iter().partition(|(id, _)| {
        mid.iter()
            .find(|c| &c.id == id)
            .is_some_and(|c| !c.inactive)
    });
    for (id, _) in inactive {
        skipped.push(Skipped {
            id,
            reason: "inactive: another control (an automatic mode) overrides it".into(),
        });
    }
    ctl.set(device, &active)?;
    let controls = list(ctl, device)?;
    // Read back: a camera can take a write and keep its own value.
    for (id, v) in fit {
        let now = controls.iter().find(|c| c.id == id).and_then(|c| c.value);
        let wrote = !skipped.iter().any(|s| s.id == id);
        if wrote && now.is_some() && now != Some(v) {
            skipped.push(Skipped {
                reason: format!("the camera kept {} instead of {v}", now.unwrap_or_default()),
                id,
            });
        }
    }
    Ok(Applied { controls, skipped })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// A camera with an auto-exposure mode that makes the exposure time inactive, and a
    /// `stubborn` control that ignores writes.
    struct FakeCamera {
        values: Mutex<BTreeMap<&'static str, i64>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeCamera {
        fn new() -> Self {
            Self {
                values: Mutex::new(BTreeMap::from([
                    ("brightness", 128),
                    ("auto_exposure", 3),
                    ("exposure_time_absolute", 300),
                    ("stubborn", 5),
                ])),
                calls: Mutex::default(),
            }
        }
    }

    impl Ctl for FakeCamera {
        fn run(&self, args: &[String]) -> Result<String, String> {
            assert_eq!(args[..2], ["-d".to_string(), "/dev/video0".to_string()]);
            self.calls.lock().unwrap().push(args[2].clone());
            let mut v = self.values.lock().unwrap();
            if let Some(list) = args[2].strip_prefix("--set-ctrl=") {
                for pair in list.split(',') {
                    let (id, n) = pair.split_once('=').unwrap();
                    if id != "stubborn" {
                        let key = *v.keys().find(|k| **k == id).unwrap();
                        v.insert(key, n.parse().unwrap());
                    }
                }
                return Ok(String::new());
            }
            let inactive = if v["auto_exposure"] == 3 {
                "inactive, "
            } else {
                ""
            };
            Ok(format!(
                "User Controls\n\n\
                 brightness 0x00980900 (int) : min=0 max=255 step=1 default=128 value={} flags=has-min-max\n\
                 stubborn 0x00980901 (int) : min=0 max=9 step=1 default=5 value={} flags=has-min-max\n\n\
                 Camera Controls\n\n\
                 auto_exposure 0x009a0901 (menu) : min=0 max=3 default=3 value={}\n\
                 \t\t\t\t1: Manual Mode\n\
                 \t\t\t\t3: Aperture Priority Mode\n\
                 exposure_time_absolute 0x009a0902 (int) : min=1 max=5000 step=1 default=300 value={} flags={inactive}has-min-max\n",
                v["brightness"], v["stubborn"], v["auto_exposure"], v["exposure_time_absolute"]
            ))
        }
    }

    fn values(v: &[(&str, i64)]) -> BTreeMap<String, i64> {
        v.iter().map(|(k, n)| (k.to_string(), *n)).collect()
    }

    fn value(a: &Applied, id: &str) -> Option<i64> {
        a.controls.iter().find(|c| c.id == id).and_then(|c| c.value)
    }

    #[test]
    fn sets_the_mode_before_the_value_it_frees() {
        let cam = FakeCamera::new();
        let a = apply(
            &cam,
            "/dev/video0",
            &values(&[("exposure_time_absolute", 550), ("auto_exposure", 1)]),
            true,
        )
        .unwrap();
        assert_eq!(a.skipped, []);
        assert_eq!(value(&a, "auto_exposure"), Some(1));
        assert_eq!(value(&a, "exposure_time_absolute"), Some(550));
        let calls = cam.calls.lock().unwrap();
        assert_eq!(calls[1], "--set-ctrl=auto_exposure=1");
        assert_eq!(calls[3], "--set-ctrl=exposure_time_absolute=550");
    }

    #[test]
    fn an_inactive_value_is_skipped_not_forced() {
        let cam = FakeCamera::new();
        let a = apply(
            &cam,
            "/dev/video0",
            &values(&[("exposure_time_absolute", 550), ("brightness", 140)]),
            true,
        )
        .unwrap();
        assert_eq!(value(&a, "brightness"), Some(140));
        assert_eq!(value(&a, "exposure_time_absolute"), Some(300));
        assert_eq!(a.skipped.len(), 1);
        assert!(a.skipped[0].reason.contains("inactive"), "{:?}", a.skipped);
    }

    #[test]
    fn strict_refuses_a_bad_value_and_sets_nothing() {
        let cam = FakeCamera::new();
        let e = apply(
            &cam,
            "/dev/video0",
            &values(&[("brightness", 140), ("iris", 2)]),
            true,
        )
        .unwrap_err();
        assert!(e.contains("iris"), "{e}");
        assert!(
            !cam.calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("--set"))
        );
    }

    #[test]
    fn saved_values_skip_what_this_camera_lacks_and_set_the_rest() {
        let cam = FakeCamera::new();
        let a = apply(
            &cam,
            "/dev/video0",
            &values(&[("brightness", 140), ("iris", 2), ("brightness_x", 1)]),
            false,
        )
        .unwrap();
        assert_eq!(value(&a, "brightness"), Some(140));
        let skipped: Vec<_> = a.skipped.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(skipped, ["brightness_x", "iris"]);
    }

    #[test]
    fn a_value_the_camera_ignores_is_reported() {
        let cam = FakeCamera::new();
        let a = apply(&cam, "/dev/video0", &values(&[("stubborn", 7)]), true).unwrap();
        assert_eq!(
            a.skipped,
            [Skipped {
                id: "stubborn".into(),
                reason: "the camera kept 5 instead of 7".into()
            }]
        );
    }
}
