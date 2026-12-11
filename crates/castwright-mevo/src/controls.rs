// SPDX-License-Identifier: AGPL-3.0-or-later
//! A Mevo's settings as camera controls ([`castwright_core::device_controls`]). Only settings
//! seen working in the app's own traffic are offered (castwright/castwright#89):
//!
//! | Control | Setting | Kept as |
//! |---|---|---|
//! | `ev_correction` | `ev_correction`, -3.0..3.0 | tenths, -30..30 |
//! | `white_balance_preset` | `white_balance_preset` | the camera's own list (Auto, Tungsten, …, 7500K) |
//! | `white_balance_tint` | `white_balance_tint` | the camera's limits (-20..20) |
//! | `zoom` | the crop | 100..300 % |
//! | `pan_x`, `pan_y` | the crop's centre | -100..100 % of the travel the zoom leaves; inactive at 100 % |
//!
//! And read-only: battery %, battery temperature, Wi-Fi signal.
//!
//! Zoom and pan are the camera's crop, cut from the sensor: sharper than scaling up the
//! stream. The camera undoes its crop when a controller disconnects
//! (`reset_crop_on_disconnect`), and Castwright disconnects after each change so the Mevo app
//! can still connect; so setting zoom or pan turns that reset off.

use std::collections::BTreeMap;
use std::io::{Read, Write};

use castwright_core::device_controls::{self, Applied, Control, ControlKind, MenuOption, Skipped};
use serde_json::{Map, Value, json};

use crate::session::Session;

/// The crop's space: the stream's full frame.
pub const FRAME: (f64, f64) = (1920.0, 1080.0);
/// The deepest zoom offered, %. The app went to about 300 %.
pub const MAX_ZOOM: i64 = 300;
/// Steps in a crop move: the camera eases through them, about half a second.
pub const CROP_STEPS: usize = 12;

/// The settings read: never the whole list, which carries the camera's saved platform tokens.
pub const SETTINGS: &[&str] = &[
    "ev_correction",
    "white_balance_preset",
    "white_balance_presets_list",
    "white_balance_tint",
    "white_balance_tint_limits",
    "current_crop_region",
    "reset_crop_on_disconnect",
    "camera_battery_level",
    "battery_temperature",
    "wifi_signal",
];

const PICTURE: &str = "Picture";
const FRAMING: &str = "Framing";
const STATUS: &str = "Status";

/// The crop as the camera reports it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Crop {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Crop {
    pub const FULL: Crop = Crop {
        x: 0.0,
        y: 0.0,
        w: FRAME.0,
        h: FRAME.1,
    };

    fn from_settings(v: &Value) -> Crop {
        let r = &v["current_crop_region"];
        let f = |k: &str, d: f64| r[k].as_f64().unwrap_or(d);
        Crop {
            x: f("current_crop_x", 0.0),
            y: f("current_crop_y", 0.0),
            w: f("current_crop_width", FRAME.0),
            h: f("current_crop_height", FRAME.1),
        }
    }

    /// (zoom %, pan x %, pan y %).
    pub fn framing(&self) -> (i64, i64, i64) {
        let zoom = (FRAME.0 / self.w.max(1.0) * 100.0).round() as i64;
        let pan = |pos: f64, size: f64, full: f64| {
            let travel = (full - size) / 2.0;
            if travel < 0.5 {
                0
            } else {
                (((pos + size / 2.0 - full / 2.0) / travel) * 100.0).round() as i64
            }
        };
        (
            zoom.clamp(100, MAX_ZOOM),
            pan(self.x, self.w, FRAME.0).clamp(-100, 100),
            pan(self.y, self.h, FRAME.1).clamp(-100, 100),
        )
    }

    /// The crop for a framing.
    pub fn of_framing(zoom: i64, pan_x: i64, pan_y: i64) -> Crop {
        let z = zoom.clamp(100, MAX_ZOOM) as f64 / 100.0;
        let (w, h) = (FRAME.0 / z, FRAME.1 / z);
        let centre = |pan: i64, size: f64, full: f64| {
            full / 2.0 + pan.clamp(-100, 100) as f64 / 100.0 * (full - size) / 2.0
        };
        Crop {
            x: centre(pan_x, w, FRAME.0) - w / 2.0,
            y: centre(pan_y, h, FRAME.1) - h / 2.0,
            w,
            h,
        }
    }

    /// `steps` crops from `self` to `to`, eased in and out, ending on `to`.
    pub fn move_to(&self, to: Crop, steps: usize) -> Vec<Crop> {
        let steps = steps.max(1);
        (1..=steps)
            .map(|i| {
                let t = i as f64 / steps as f64;
                let e = t * t * (3.0 - 2.0 * t);
                let l = |a: f64, b: f64| a + (b - a) * e;
                Crop {
                    x: l(self.x, to.x),
                    y: l(self.y, to.y),
                    w: l(self.w, to.w),
                    h: l(self.h, to.h),
                }
            })
            .collect()
    }
}

fn int(
    id: &str,
    name: &str,
    group: &str,
    (min, max): (i64, i64),
    default: Option<i64>,
    value: Option<i64>,
) -> Control {
    Control {
        id: id.into(),
        name: name.into(),
        group: group.into(),
        kind: ControlKind::Int { min, max, step: 1 },
        default,
        value,
        inactive: false,
        read_only: false,
        decimals: None,
        unit: None,
    }
}

/// The controls in a `get_settings_result` for [`SETTINGS`].
pub fn controls(s: &Value) -> Vec<Control> {
    let mut out = Vec::new();
    if let Some(ev) = s["ev_correction"].as_f64() {
        out.push(Control {
            decimals: Some(1),
            unit: Some("EV".into()),
            ..int(
                "ev_correction",
                "Exposure compensation",
                PICTURE,
                (-30, 30),
                Some(0),
                Some((ev * 10.0).round() as i64),
            )
        });
    }
    if let (Some(wb), Some(list)) = (
        s["white_balance_preset"].as_i64(),
        s["white_balance_presets_list"].as_array(),
    ) {
        let options: Vec<MenuOption> = list
            .iter()
            .filter_map(|p| {
                Some(MenuOption {
                    value: p["id"].as_i64()?,
                    label: p["name"].as_str()?.to_string(),
                })
            })
            .collect();
        if !options.is_empty() {
            out.push(Control {
                kind: ControlKind::Menu { options },
                ..int(
                    "white_balance_preset",
                    "White balance",
                    PICTURE,
                    (0, 0),
                    Some(0),
                    Some(wb),
                )
            });
        }
    }
    if let Some(tint) = s["white_balance_tint"].as_f64() {
        let l = &s["white_balance_tint_limits"];
        let range = (
            l["min_val"].as_f64().unwrap_or(-20.0) as i64,
            l["max_val"].as_f64().unwrap_or(20.0) as i64,
        );
        out.push(int(
            "white_balance_tint",
            "White balance tint",
            PICTURE,
            range,
            Some(0),
            Some(tint.round() as i64),
        ));
    }
    if s.get("current_crop_region").is_some() {
        let (zoom, px, py) = Crop::from_settings(s).framing();
        out.push(Control {
            unit: Some("%".into()),
            ..int(
                "zoom",
                "Zoom",
                FRAMING,
                (100, MAX_ZOOM),
                Some(100),
                Some(zoom),
            )
        });
        for (id, name, v) in [
            ("pan_x", "Pan left/right", px),
            ("pan_y", "Pan up/down", py),
        ] {
            out.push(Control {
                inactive: zoom <= 100,
                unit: Some("%".into()),
                ..int(id, name, FRAMING, (-100, 100), Some(0), Some(v))
            });
        }
    }
    if let Some(b) = s["camera_battery_level"].as_i64() {
        out.push(Control {
            read_only: true,
            unit: Some("%".into()),
            ..int("battery", "Battery", STATUS, (0, 100), None, Some(b))
        });
    }
    if let Some(t) = s["battery_temperature"].as_f64() {
        out.push(Control {
            read_only: true,
            decimals: Some(1),
            unit: Some("°C".into()),
            ..int(
                "battery_temperature",
                "Battery temperature",
                STATUS,
                (-400, 1000),
                None,
                Some((t * 10.0).round() as i64),
            )
        });
    }
    if let Some(w) = s["wifi_signal"].as_i64() {
        out.push(Control {
            read_only: true,
            ..int("wifi_signal", "Wi-Fi signal", STATUS, (0, 5), None, Some(w))
        });
    }
    out
}

/// The camera's controls now.
pub fn list<S: Read + Write>(s: &mut Session<S>) -> Result<Vec<Control>, String> {
    Ok(controls(&s.get_settings(SETTINGS)?))
}

/// Sets `values`. `strict` (a person's change): every value must fit, or nothing is set.
/// Otherwise (saved values on start) what doesn't fit is skipped and the rest set.
pub fn apply<S: Read + Write>(
    s: &mut Session<S>,
    values: &BTreeMap<String, i64>,
    strict: bool,
) -> Result<Applied, String> {
    let settings = s.get_settings(SETTINGS)?;
    let before = controls(&settings);
    let mut skipped = Vec::new();
    let mut fit = BTreeMap::new();
    for (id, v) in values {
        match device_controls::check(&before, &BTreeMap::from([(id.clone(), *v)])) {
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

    // Picture: one set_settings.
    let mut picture = Map::new();
    for (id, v) in &fit {
        let value = match id.as_str() {
            "ev_correction" => json!(*v as f64 / 10.0),
            "white_balance_preset" | "white_balance_tint" => json!(*v),
            _ => continue,
        };
        picture.insert(id.clone(), value);
    }
    if !picture.is_empty() {
        for id in s.set_settings(picture)? {
            skipped.push(Skipped {
                id,
                reason: "the camera didn't apply it in its current mode".into(),
            });
        }
    }

    // Framing: one crop move.
    let now = Crop::from_settings(&settings);
    let (zoom0, px0, py0) = now.framing();
    let zoom = fit.get("zoom").copied().unwrap_or(zoom0);
    let mut px = fit.get("pan_x").copied().unwrap_or(px0);
    let mut py = fit.get("pan_y").copied().unwrap_or(py0);
    if zoom <= 100 {
        for id in ["pan_x", "pan_y"] {
            if fit.contains_key(id) {
                skipped.push(Skipped {
                    id: id.into(),
                    reason: "inactive: nothing to pan at 100 % zoom".into(),
                });
            }
        }
        (px, py) = (0, 0);
    }
    let framing = ["zoom", "pan_x", "pan_y"]
        .iter()
        .any(|k| fit.contains_key(*k));
    if framing {
        let target = Crop::of_framing(zoom, px, py);
        // Crops belong to a client with a preview session open.
        s.start()?;
        s.call(json!({ "command": "cancel_crop_move", "delay_frames": 4 }))?;
        let steps: Vec<Value> = now
            .move_to(target, CROP_STEPS)
            .iter()
            .map(|c| json!({ "x": c.x, "y": c.y, "w": c.w, "h": c.h, "a": 0 }))
            .collect();
        let moved = s.call(json!({
            "command": "set_crop",
            "transition_type": "crop_move",
            // Sic: the camera's spelling.
            "transition_aray": steps,
        }));
        match moved {
            // The camera can refuse the crop as a whole ("Someone else is already blocking
            // this camera", error 84): the picture settings above still stand.
            Err(why) => {
                for id in ["zoom", "pan_x", "pan_y"] {
                    if fit.contains_key(id) && !skipped.iter().any(|k| k.id == id) {
                        skipped.push(Skipped {
                            id: id.into(),
                            reason: why.clone(),
                        });
                    }
                }
            }
            Ok(_) => {
                // Only now that the camera took the crop: keep it when Castwright disconnects.
                if settings["reset_crop_on_disconnect"] != false {
                    let mut keep = Map::new();
                    keep.insert("reset_crop_on_disconnect".into(), json!(false));
                    if !s.set_settings(keep)?.is_empty() {
                        tracing::warn!(
                            "the Mevo kept reset_crop_on_disconnect: its zoom resets when Castwright disconnects"
                        );
                    }
                }
                // Let the move finish before letting go and reading back.
                std::thread::sleep(std::time::Duration::from_millis(40 * CROP_STEPS as u64));
                s.call(json!({ "command": "dismiss_crop" }))?;
            }
        }
    }

    let after = list(s)?;
    for (id, v) in &fit {
        if skipped.iter().any(|k| &k.id == id) {
            continue;
        }
        let now = after.iter().find(|c| &c.id == id).and_then(|c| c.value);
        // Pan rounds through the crop's floats: within a step is the same.
        if let Some(n) = now
            && (n - v).abs() > 1
        {
            skipped.push(Skipped {
                id: id.clone(),
                reason: format!("the camera kept {n} instead of {v}"),
            });
        }
    }
    Ok(Applied {
        controls: after,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_round_trips_through_the_crop() {
        for (z, x, y) in [(100, 0, 0), (150, 0, 0), (200, -100, 100), (300, 40, -25)] {
            let c = Crop::of_framing(z, x, y);
            let (z2, x2, y2) = c.framing();
            assert_eq!(
                (z2, x2, y2),
                (z, if z > 100 { x } else { 0 }, if z > 100 { y } else { 0 }),
                "{c:?}"
            );
            assert!(c.x >= -0.01 && c.y >= -0.01, "{c:?}");
            assert!(
                c.x + c.w <= FRAME.0 + 0.01 && c.y + c.h <= FRAME.1 + 0.01,
                "{c:?}"
            );
        }
    }

    #[test]
    fn the_apps_last_zoom_reads_as_300_percent_left_of_centre() {
        // From the capture: the crop the app left after its deepest zoom.
        let c = Crop {
            x: 487.009,
            y: 146.355,
            w: 639.672,
            h: 359.579,
        };
        let (z, x, y) = c.framing();
        assert_eq!(z, 300);
        assert!(x < 0 && y < 0, "{x} {y}");
    }

    #[test]
    fn a_move_eases_and_lands_on_the_target() {
        let to = Crop::of_framing(200, 0, 0);
        let steps = Crop::FULL.move_to(to, CROP_STEPS);
        assert_eq!(steps.len(), CROP_STEPS);
        assert_eq!(*steps.last().unwrap(), to);
        let first = Crop::FULL.w - steps[0].w;
        let mid = steps[5].w - steps[6].w;
        assert!(first < mid, "eases in: {first} < {mid}");
    }
}
