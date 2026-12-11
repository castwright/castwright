// SPDX-License-Identifier: AGPL-3.0-or-later
//! A camera's controls — exposure, white balance, focus, zoom — as one model whatever the
//! device speaks (castwright/castwright#439). V4L2 is the first backend; the Mevo (#89) is
//! meant to be the next.
//!
//! Values are integers, as V4L2 keeps them: a bool is 0 or 1, a menu is its item's value.
//! A source keeps the values it was given (`controls` on a `v4l2` source) and the engine
//! applies them each time the camera starts, so a replug doesn't lose them.
//!
//! Order matters when applying: a manual value (`exposure_time_absolute`) only takes while
//! its mode (`auto_exposure`) is manual. [`split_modes`] puts bools and menus first.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// One control and where it stands now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Control {
    /// The device's name for it (`white_balance_temperature`): what values are keyed by.
    pub id: String,
    /// For people: `White balance temperature`.
    pub name: String,
    /// The device's grouping (`User Controls`, `Camera Controls`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    #[serde(flatten)]
    pub kind: ControlKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<i64>,
    /// Set but ignored for now, because another control overrides it: focus while autofocus
    /// is on, a manual exposure while exposure is automatic.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inactive: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub read_only: bool,
    /// For showing an int: the value is in tenths (1) or hundredths (2) of [`Self::unit`].
    /// Exposure compensation is kept as -30..30 and shown as -3.0..3.0 EV.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decimals: Option<u8>,
    /// For showing: `EV`, `%`, `°C`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ControlKind {
    Int {
        min: i64,
        max: i64,
        step: i64,
    },
    Bool,
    Menu {
        options: Vec<MenuOption>,
    },
    /// Does something when written (any value), like "reset pan/tilt".
    Button,
}

/// What applying values did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    /// The controls as they stand after.
    pub controls: Vec<Control>,
    /// Values that didn't take, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuOption {
    pub value: i64,
    pub label: String,
}

impl Control {
    /// Whether `v` is a value this control takes, and if not, why not.
    pub fn check(&self, v: i64) -> Result<(), String> {
        if self.read_only {
            return Err(format!("{} can't be changed", self.id));
        }
        match &self.kind {
            ControlKind::Int { min, max, step } => {
                if v < *min || v > *max {
                    return Err(format!("{} takes {min} to {max}, not {v}", self.id));
                }
                if *step > 1 && (v - min) % step != 0 {
                    return Err(format!(
                        "{} moves in steps of {step} from {min}; {v} isn't on one",
                        self.id
                    ));
                }
                Ok(())
            }
            ControlKind::Bool if v == 0 || v == 1 => Ok(()),
            ControlKind::Bool => Err(format!("{} is on or off (1 or 0), not {v}", self.id)),
            ControlKind::Menu { options } if options.iter().any(|o| o.value == v) => Ok(()),
            ControlKind::Menu { options } => Err(format!(
                "{} has no item {v}; it has {}",
                self.id,
                options
                    .iter()
                    .map(|o| format!("{} ({})", o.value, o.label))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            ControlKind::Button => Ok(()),
        }
    }

    /// A mode: a bool or a menu, which can decide whether other controls are active.
    pub fn is_mode(&self) -> bool {
        matches!(self.kind, ControlKind::Bool | ControlKind::Menu { .. })
    }
}

/// Checks every value against `controls`: all must name a control and be one it takes.
pub fn check(controls: &[Control], values: &BTreeMap<String, i64>) -> Result<(), String> {
    for (id, v) in values {
        let c = controls
            .iter()
            .find(|c| &c.id == id)
            .ok_or_else(|| format!("this device has no control `{id}`"))?;
        c.check(*v)?;
    }
    Ok(())
}

/// The values worth keeping on the source: all but buttons, which act once when pressed and
/// would act again on every start if kept.
pub fn savable(controls: &[Control], values: &BTreeMap<String, i64>) -> BTreeMap<String, i64> {
    values
        .iter()
        .filter(|(id, _)| {
            !controls
                .iter()
                .any(|c| &c.id == *id && c.kind == ControlKind::Button)
        })
        .map(|(id, v)| (id.clone(), *v))
        .collect()
}

/// Values to set, in order: (control, value).
pub type Settings = Vec<(String, i64)>;

/// `values` as (modes, the rest): modes go first, since they decide what the rest can do.
/// Values for controls the device doesn't list are left out.
pub fn split_modes(controls: &[Control], values: &BTreeMap<String, i64>) -> (Settings, Settings) {
    let mut modes = Vec::new();
    let mut rest = Vec::new();
    // In the device's order: it lists a mode before the values it governs.
    for c in controls {
        if let Some(v) = values.get(&c.id) {
            if c.is_mode() {
                modes.push((c.id.clone(), *v));
            } else {
                rest.push((c.id.clone(), *v));
            }
        }
    }
    (modes, rest)
}

/// `white_balance_temperature` → `White balance temperature`.
pub fn display_name(id: &str) -> String {
    let words = id.replace('_', " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Reads `v4l2-ctl --list-ctrls-menus`. Kinds it doesn't model (strings, bitmasks, compound
/// controls) are left out, and so are ints with nothing to choose (`min == max`).
pub fn parse_v4l2_ctl(text: &str) -> Vec<Control> {
    let mut out: Vec<Control> = Vec::new();
    let mut group = String::new();
    // Whether the last control line was a menu that items may follow.
    let mut in_menu = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(c) = parse_control_line(trimmed, &group) {
            in_menu = matches!(c.kind, ControlKind::Menu { .. });
            let useful = match &c.kind {
                ControlKind::Int { min, max, .. } => min < max,
                _ => true,
            };
            if useful || in_menu {
                out.push(c);
            }
            continue;
        }
        // Menu items: `\t\t\t\t1: Manual Mode`, or `0: 100 (0x64)` for an integer menu.
        if in_menu
            && let Some((n, label)) = trimmed.split_once(": ")
            && let Ok(value) = n.parse::<i64>()
        {
            if let Some(Control {
                kind: ControlKind::Menu { options },
                ..
            }) = out.last_mut()
            {
                options.push(MenuOption {
                    value,
                    label: label.trim().to_string(),
                });
            }
            continue;
        }
        // Anything else is a group heading (`User Controls`).
        in_menu = false;
        group = trimmed.to_string();
    }
    out
}

/// `brightness 0x00980900 (int)    : min=0 max=255 step=1 default=128 value=128 flags=has-min-max`
fn parse_control_line(line: &str, group: &str) -> Option<Control> {
    let (head, tail) = line.split_once(" : ").or_else(|| line.split_once(":"))?;
    let mut head = head.split_whitespace();
    let id = head.next()?.to_string();
    let hex = head.next()?;
    if !hex.starts_with("0x") {
        return None;
    }
    let ty = head.next()?.trim_start_matches('(').trim_end_matches(')');
    // `flags=a, b` runs to the end of the line; the rest is `key=value` words, with
    // `(label)` asides after a menu's value.
    let (fields, flags) = match tail.split_once("flags=") {
        Some((f, flags)) => (f, flags),
        None => (tail, ""),
    };
    let flags: Vec<&str> = flags.split(',').map(str::trim).collect();
    let mut kv: BTreeMap<&str, i64> = BTreeMap::new();
    for word in fields.split_whitespace() {
        if let Some((k, v)) = word.split_once('=')
            && let Ok(n) = v.parse::<i64>()
        {
            kv.insert(k, n);
        }
    }
    let kind = match ty {
        "int" | "int64" | "u8" | "u16" | "u32" => ControlKind::Int {
            min: *kv.get("min")?,
            max: *kv.get("max")?,
            step: kv.get("step").copied().unwrap_or(1).max(1),
        },
        "bool" => ControlKind::Bool,
        "menu" | "intmenu" => ControlKind::Menu {
            options: Vec::new(),
        },
        "button" => ControlKind::Button,
        _ => return None,
    };
    let write_only = flags.contains(&"write-only");
    Some(Control {
        name: display_name(&id),
        id,
        group: group.to_string(),
        kind,
        default: kv.get("default").copied(),
        value: if write_only {
            None
        } else {
            kv.get("value").copied()
        },
        inactive: flags.contains(&"inactive"),
        read_only: flags.contains(&"read-only"),
        decimals: None,
        unit: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names() {
        assert_eq!(
            display_name("white_balance_temperature"),
            "White balance temperature"
        );
        assert_eq!(display_name(""), "");
    }

    #[test]
    fn reads_a_button_and_read_only_and_write_only() {
        let text = "Camera Controls\n\n\
            pan_tilt_reset 0x009a0906 (button) : value=0 flags=write-only, execute-on-write\n\
            exposure_time_absolute 0x009a0902 (int) : min=3 max=2047 step=1 default=250 value=250 flags=read-only\n\
            camera_name 0x009a0999 (str) : min=0 max=32 step=1 value='x'\n";
        let c = parse_v4l2_ctl(text);
        assert_eq!(c.len(), 2, "{c:?}");
        assert_eq!(c[0].kind, ControlKind::Button);
        assert_eq!(c[0].value, None);
        assert!(c[1].read_only);
        assert!(c[1].check(250).is_err());
    }

    #[test]
    fn buttons_are_never_kept() {
        let c = parse_v4l2_ctl(
            "Camera Controls\n\
             pan_tilt_reset 0x009a0906 (button) : value=0 flags=write-only, execute-on-write\n\
             zoom_absolute 0x009a090d (int) : min=100 max=150 step=1 default=100 value=113\n",
        );
        let v = BTreeMap::from([("pan_tilt_reset".into(), 1), ("zoom_absolute".into(), 120)]);
        assert_eq!(
            savable(&c, &v),
            BTreeMap::from([("zoom_absolute".into(), 120)])
        );
    }

    #[test]
    fn reads_an_integer_menu() {
        let text = "Camera Controls\n\
            zoom_steps 0x009a0a00 (intmenu): min=0 max=1 default=0 value=1 (200 0xc8)\n\
            \t\t\t\t0: 100 (0x64)\n\
            \t\t\t\t1: 200 (0xc8)\n";
        let c = parse_v4l2_ctl(text);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].value, Some(1));
        let ControlKind::Menu { options } = &c[0].kind else {
            panic!("{c:?}")
        };
        assert_eq!(options.len(), 2);
        assert_eq!(options[1].label, "200 (0xc8)");
    }
}
