// SPDX-License-Identifier: AGPL-3.0-or-later
//! `[auto_switch]` (#415): scene switching off the scope arm and off window focus, done by
//! the engine itself.
//!
//! The arm: once a look (`interval_ms`) the engine takes the watched source's latest frame,
//! small, and measures how much of the blue work mat is covered by something white (the
//! scope head and boom). Against references calibrated for the arm "in" and "parked", it
//! switches `overhead_scene` → `scope_scene` when the arm swings in and back when it's
//! parked, after `hold` agreeing looks. It acts only on a change of arm position, and only
//! from the other camera scene, so a scene picked by hand is never fought.
//!
//! Focus: a KWin script reports each window activation over D-Bus (Linux only). An app in
//! `apps` gets its scene, the `hud` app gets whichever camera scene the arm says, anything
//! else leaves the scene alone. Only a change of app counts.
//!
//! ```toml
//! [auto_switch]
//! source = "mevo"               # the overhead camera, by source id
//! scope_scene = "scope"         # arm in
//! overhead_scene = "overhead"   # arm parked
//! mat = [0.04, 0.03, 0.625, 0.62]  # left, top, right, bottom, as fractions of the frame
//! interval_ms = 400
//! hold = 3
//! steady = 0.1                 # how much the looks backing a move may wobble (#634)
//! hud = "benchhud"
//!
//! [auto_switch.apps]           # window class (or desktop file name) = scene id
//! "org.sigrok.pulseview" = "logic"
//! openboardview = "board"
//! burnwright = "chip"
//! ```
//!
//! No `[auto_switch]` table: neither runs.
//!
//! The table is the arm detector (`source`, `mat`, `interval_ms`, `hold`, `steady`). `scope_scene`,
//! `overhead_scene`, `apps` and `hud` are the older way to say where to go, and are read as
//! switch rules ([`crate::switch_rules`]); new configs can leave them out and put
//! `arm-in`/`arm-parked`/`focus` rules on scenes instead.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::model::Id;

/// Where the mat is when the config doesn't say: the bench's overhead framing.
pub const DEFAULT_MAT: [f64; 4] = [0.04, 0.03, 0.625, 0.62];
/// The engine has the frames, so a look costs next to nothing: 0.4 s, and with `hold` 3 a
/// switch takes about 1.2 s.
const DEFAULT_INTERVAL_MS: u32 = 400;
const DEFAULT_HOLD: u32 = 3;
/// How far apart (share of the mat in white) the looks backing a move may be, the oldest
/// aside: a real arm settles within about 0.04, a glitch jumps by 0.2 and more.
pub const DEFAULT_STEADY: f64 = 0.1;
const DEFAULT_HUD: &str = "benchhud";
/// The quickest and slowest look.
const INTERVAL_RANGE_MS: std::ops::RangeInclusive<u32> = 100..=60_000;

/// `[auto_switch]` in the config.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoSwitchConfig {
    /// The source to watch: the camera that sees the mat and the arm.
    pub source: Id,
    /// The scene for the arm swung in. Older form: read as an `arm-parked` rule on this
    /// scene and an `arm-in` rule on `overhead_scene` ([`crate::switch_rules::legacy_rules`]).
    /// Leave both out and put `arm-in`/`arm-parked` rules on scenes instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_scene: Option<Id>,
    /// The scene for the arm parked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overhead_scene: Option<Id>,
    /// Where the mat is in the picture: left, top, right, bottom, as fractions of the frame.
    #[serde(default = "default_mat", skip_serializing_if = "is_default_mat")]
    pub mat: [f64; 4],
    /// Milliseconds between looks.
    #[serde(
        default = "default_interval_ms",
        skip_serializing_if = "is_default_interval"
    )]
    pub interval_ms: u32,
    /// Looks in a row that must agree before the arm counts as moved.
    #[serde(default = "default_hold", skip_serializing_if = "is_default_hold")]
    pub hold: u32,
    /// The `hold` looks backing a move must agree in *how much* white too: after the oldest
    /// (the arm may still be on its way), they spread by at most this (#634). A picture glitch
    /// (a smear, a flicker) jumps around and doesn't switch; a real arm settles and does.
    #[serde(default = "default_steady", skip_serializing_if = "is_default_steady")]
    pub steady: f64,
    /// The window class that means "back to the cameras".
    #[serde(default = "default_hud", skip_serializing_if = "is_default_hud")]
    pub hud: String,
    /// Window class (KWin's `resourceClass` or `desktopFileName`, any case) → scene id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub apps: BTreeMap<String, Id>,
}

fn default_mat() -> [f64; 4] {
    DEFAULT_MAT
}
fn is_default_mat(m: &[f64; 4]) -> bool {
    *m == DEFAULT_MAT
}
fn default_interval_ms() -> u32 {
    DEFAULT_INTERVAL_MS
}
fn is_default_interval(v: &u32) -> bool {
    *v == DEFAULT_INTERVAL_MS
}
fn default_hold() -> u32 {
    DEFAULT_HOLD
}
fn is_default_hold(v: &u32) -> bool {
    *v == DEFAULT_HOLD
}
fn default_steady() -> f64 {
    DEFAULT_STEADY
}
fn is_default_steady(v: &f64) -> bool {
    *v == DEFAULT_STEADY
}
fn default_hud() -> String {
    DEFAULT_HUD.into()
}
fn is_default_hud(v: &String) -> bool {
    v == DEFAULT_HUD
}

impl AutoSwitchConfig {
    /// What's wrong with the table against `config`, in plain words.
    pub fn problems(&self, config: &Config) -> Vec<String> {
        let mut out = Vec::new();
        if !config.sources.iter().any(|s| s.id == self.source) {
            out.push(format!(
                "auto_switch.source `{}` isn't a source",
                self.source
            ));
        }
        let scenes: BTreeSet<&Id> = config.scenes.iter().map(|s| &s.id).collect();
        for (key, id) in [
            ("scope_scene", &self.scope_scene),
            ("overhead_scene", &self.overhead_scene),
        ] {
            if let Some(id) = id
                && !scenes.contains(id)
            {
                out.push(format!("auto_switch.{key} `{id}` isn't a scene"));
            }
        }
        match (&self.scope_scene, &self.overhead_scene) {
            (Some(a), Some(b)) if a == b => {
                out.push("auto_switch.scope_scene and overhead_scene are the same scene".into());
            }
            (Some(_), None) | (None, Some(_)) => out.push(
                "auto_switch.scope_scene and overhead_scene go together: set both, or neither and use arm-in/arm-parked rules"
                    .into(),
            ),
            _ => {}
        }
        for (app, id) in &self.apps {
            if !scenes.contains(id) {
                out.push(format!("auto_switch.apps.{app} `{id}` isn't a scene"));
            }
        }
        let [l, t, r, b] = self.mat;
        let unit = |v: f64| (0.0..=1.0).contains(&v);
        if !(self.mat.iter().all(|v| unit(*v)) && l < r && t < b) {
            out.push(
                "auto_switch.mat is left, top, right, bottom: fractions 0 to 1, left < right and top < bottom"
                    .into(),
            );
        }
        if !INTERVAL_RANGE_MS.contains(&self.interval_ms) {
            out.push(format!(
                "auto_switch.interval_ms is {}; it must be {} to {}",
                self.interval_ms,
                INTERVAL_RANGE_MS.start(),
                INTERVAL_RANGE_MS.end()
            ));
        }
        if self.hold == 0 {
            out.push("auto_switch.hold must be at least 1".into());
        }
        if !(self.steady > 0.0 && self.steady <= 1.0) {
            out.push(format!(
                "auto_switch.steady is {}; it must be above 0 and at most 1",
                self.steady
            ));
        }
        out
    }

    /// `apps` with its window classes in lower case, as focus compares them.
    pub fn apps_lower(&self) -> BTreeMap<String, Id> {
        self.apps
            .iter()
            .map(|(k, v)| (k.trim().to_lowercase(), v.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BENCH: &str = r##"
schema_version = 1
[[source]]
id = "mevo"
name = "Mevo"
kind = "color"
color = "#000000"
[[scene]]
id = "scope"
name = "Scope Camera"
[[scene]]
id = "overhead"
name = "Overhead Camera"
[[scene]]
id = "logic"
name = "Logic Analyzer"
"##;

    fn parse(table: &str) -> Result<Config, crate::ConfigError> {
        Config::from_toml(&format!("{BENCH}\n{table}"))
    }

    #[test]
    fn no_table_is_off() {
        let c = parse("").unwrap();
        assert_eq!(c.auto_switch, None);
        assert!(!toml::to_string(&c).unwrap().contains("auto_switch"));
    }

    #[test]
    fn the_least_table_takes_the_defaults() {
        let c = parse(
            "[auto_switch]\nsource = \"mevo\"\nscope_scene = \"scope\"\noverhead_scene = \"overhead\"\n",
        )
        .unwrap();
        let a = c.auto_switch.clone().unwrap();
        assert_eq!(a.mat, DEFAULT_MAT);
        assert_eq!(a.interval_ms, 400);
        assert_eq!(a.hold, 3);
        assert_eq!(a.hud, "benchhud");
        assert!(a.apps.is_empty());
        // Defaults aren't written back.
        let out = toml::to_string(&c).unwrap();
        assert!(
            !out.contains("interval_ms") && !out.contains("mat"),
            "{out}"
        );
        assert_eq!(Config::from_toml(&out).unwrap(), c);
    }

    #[test]
    fn a_full_table_round_trips() {
        let c = parse(
            r#"[auto_switch]
source = "mevo"
scope_scene = "scope"
overhead_scene = "overhead"
mat = [0.1, 0.1, 0.5, 0.5]
interval_ms = 500
hold = 2
hud = "BenchHud"
[auto_switch.apps]
"org.sigrok.PulseView" = "logic"
"#,
        )
        .unwrap();
        let a = c.auto_switch.clone().unwrap();
        assert_eq!(a.mat, [0.1, 0.1, 0.5, 0.5]);
        assert_eq!(
            (a.interval_ms, a.hold, a.hud.as_str()),
            (500, 2, "BenchHud")
        );
        assert_eq!(
            a.apps_lower().get("org.sigrok.pulseview"),
            Some(&Id::new("logic"))
        );
        assert_eq!(Config::from_toml(&toml::to_string(&c).unwrap()).unwrap(), c);
    }

    #[test]
    fn unknown_ids_and_bad_numbers_are_problems() {
        let err = parse(
            r#"[auto_switch]
source = "pixy"
scope_scene = "scope"
overhead_scene = "nope"
mat = [0.5, 0.1, 0.4, 0.5]
interval_ms = 5
hold = 0
steady = 0
[auto_switch.apps]
burnwright = "chip"
"#,
        )
        .unwrap_err()
        .to_string();
        for want in [
            "auto_switch.source `pixy` isn't a source",
            "auto_switch.overhead_scene `nope` isn't a scene",
            "auto_switch.apps.burnwright `chip` isn't a scene",
            "auto_switch.mat",
            "auto_switch.interval_ms is 5",
            "auto_switch.hold must be at least 1",
            "auto_switch.steady is 0",
        ] {
            assert!(err.contains(want), "{want} in {err}");
        }
    }

    #[test]
    fn the_same_scene_twice_is_a_problem() {
        let err = parse(
            "[auto_switch]\nsource = \"mevo\"\nscope_scene = \"scope\"\noverhead_scene = \"scope\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("are the same scene"), "{err}");
    }
}
